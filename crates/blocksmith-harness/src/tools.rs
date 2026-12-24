//! Rig adapter for the shared world-tool registry.

use crate::io::HarnessIo;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
#[cfg(feature = "render")]
use blocksmith_render::{CameraSpec, RenderScene};
use blocksmith_world_manager::tools::{world_tool_names, WorldTool};
use blocksmith_world_manager::world::{HarnessError, World};
use rig::message::ToolName;
#[cfg(feature = "render")]
use rig::message::{DocumentSourceKind, Image, ImageMediaType, ToolResultContent};
use rig::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The world state shared between the agent loop and every tool callback.
pub type SharedWorld = Arc<Mutex<World>>;

const MAX_FEEDBACK_BYTES: usize = 4_000;

pub fn shared_world(world: World) -> SharedWorld {
    Arc::new(Mutex::new(world))
}

pub fn all_tools(world: &SharedWorld, io: &Arc<dyn HarnessIo>) -> Vec<DynamicTool> {
    tools_for_model(world, io, true)
}

pub(crate) fn tools_for_model(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    render_available: bool,
) -> Vec<DynamicTool> {
    let mut tools = vec![make_feedback_tool(io)];
    for tool in blocksmith_world_manager::tools::world_tools() {
        tools.push(make_world_tool(world, io, tool));
    }
    #[cfg(feature = "render")]
    if render_available {
        tools.push(make_render_tool(world, io));
    }
    #[cfg(not(feature = "render"))]
    let _ = render_available;
    tools
}

pub fn tool_names() -> Vec<&'static str> {
    let mut names = world_tool_names();
    names.insert(0, "request_feedback");
    #[cfg(feature = "render")]
    names.push("render");
    names
}

fn make_world_tool(world: &SharedWorld, io: &Arc<dyn HarnessIo>, tool: WorldTool) -> DynamicTool {
    let name = tool.name();
    let description = match name {
        "paste" => "Insert a .litematic sub-schematic from the schematics directory into the active layer. Optional mirror (x/y/z) and rotate (0/90/180/270 about vertical) apply within the schematic's local box first; then its min corner lands at dest_pos. region selects one region by name (string) or zero-based index (integer); omit for all regions.",
        "export_litematic" => "Serialize the composite world to a .litematic file. Call this last, once the build is finished and validate() passes.",
        _ => tool.description(),
    };
    let schema = harness_schema(&tool);
    let world = world.clone();
    let io = io.clone();
    DynamicTool::new_with_context(
        ToolName::new(name).expect("static tool names are valid"),
        description.to_string(),
        schema,
        move |_context, args| {
            let world = world.clone();
            let io = io.clone();
            let tool = tool.clone();
            Box::pin(async move {
                io.on_tool_call(name, &args);
                let capture_limit = io.affected_positions_limit();
                let execution = execute_harness_tool(&tool, &world, &args, capture_limit);
                match execution {
                    Ok((value, affected)) => {
                        io.on_tool_result_with_positions(name, &value, affected);
                        Ok(ToolOutput::json(value))
                    }
                    Err(error) => {
                        io.on_tool_result(name, &json!({"error": error.0}));
                        Err(ToolExecutionError::invalid_args(error.0))
                    }
                }
            })
        },
    )
}

fn harness_schema(tool: &WorldTool) -> Value {
    match tool.name() {
        "paste" => json!({
            "type": "object",
            "properties": {
                "schematic_ref": {"type": "string", "description": "Schematic file name (or path), e.g. tower.litematic"},
                "dest_pos": position_schema("Destination for the schematic min corner [x,y,z]"),
                "mirror": {"type": ["string", "null"], "enum": ["x", "y", "z", null]},
                "rotate": {"type": "integer", "enum": [0, 90, 180, 270]},
                "region": {"description": "Region name (string) or zero-based index (integer); omit for all"}
            },
            "required": ["schematic_ref", "dest_pos"]
        }),
        "export_litematic" => json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Output file path, e.g. house.litematic"}
            },
            "required": ["path"]
        }),
        _ => tool.schema().clone(),
    }
}

fn position_schema(description: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "integer"},
        "minItems": 3,
        "maxItems": 3,
        "description": description
    })
}

fn execute_harness_tool(
    tool: &WorldTool,
    shared_world: &SharedWorld,
    args: &Value,
    capture_limit: Option<usize>,
) -> Result<
    (
        Value,
        Option<blocksmith_world_manager::world::AffectedPositions>,
    ),
    HarnessError,
> {
    let mut world = shared_world
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if tool.name() == "paste" {
        let reference = string_argument(args, "schematic_ref")?;
        if reference.trim().is_empty() {
            return Err(HarnessError("schematic_ref must not be empty".into()));
        }
        let path = resolve_schematic(&world, &reference);
        let bytes = fs::read(&path).map_err(|error| {
            HarnessError(format!("cannot read schematic {}: {error}", path.display()))
        })?;
        let mut shared_args = args.clone();
        let object = shared_args
            .as_object_mut()
            .ok_or_else(|| HarnessError("arguments must be a JSON object".into()))?;
        object.remove("schematic_ref");
        object.insert(
            "schematic_base64".into(),
            Value::String(STANDARD.encode(bytes)),
        );
        let result = tool.execute(&mut world, &shared_args, capture_limit);
        return result
            .result
            .map(|value| (value, result.affected_positions));
    }

    if tool.name() == "export_litematic" {
        let path = string_argument(args, "path")?;
        if path.trim().is_empty() {
            return Err(HarnessError("path must not be empty".into()));
        }
        let name = Path::new(&path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.trim().is_empty())
            .unwrap_or("build");
        let result = tool.execute(&mut world, &json!({"name": name}), capture_limit);
        let value = result.result?;
        let encoded = value
            .get("schematic_base64")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError("shared export did not return schematic bytes".into()))?;
        let bytes = STANDARD.decode(encoded).map_err(|error| {
            HarnessError(format!("shared export returned invalid base64: {error}"))
        })?;
        write_export(Path::new(&path), &bytes)?;
        world.record_exported_path(PathBuf::from(&path));
        let summary = json!({
            "tool": "export_litematic",
            "path": path,
            "blocks": value.get("blocks"),
            "bounds": value.get("bounds"),
        });
        return Ok((summary, result.affected_positions));
    }

    let result = tool.execute(&mut world, args, capture_limit);
    result
        .result
        .map(|value| (value, result.affected_positions))
}

fn string_argument(args: &Value, name: &str) -> Result<String, HarnessError> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| HarnessError(format!("missing required string argument '{name}'")))
}

fn resolve_schematic(world: &World, reference: &str) -> PathBuf {
    let direct = PathBuf::from(reference);
    if direct.exists() {
        return direct;
    }
    let in_dir = world.schematics_dir().join(reference);
    if in_dir.exists() {
        return in_dir;
    }
    if Path::new(reference).components().count() == 1 {
        in_dir
    } else {
        direct
    }
}

fn write_export(path: &Path, bytes: &[u8]) -> Result<(), HarnessError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            HarnessError(format!(
                "cannot create directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    fs::write(path, bytes)
        .map_err(|error| HarnessError(format!("cannot write {}: {error}", path.display())))
}

fn make_feedback_tool(io: &Arc<dyn HarnessIo>) -> DynamicTool {
    let io = io.clone();
    DynamicTool::new_with_context(
        ToolName::new("request_feedback").expect("static tool names are valid"),
        "Ask the user a necessary clarification question and wait for their response before continuing.",
        json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_FEEDBACK_BYTES,
                    "description": "A concise question needed to complete the user's request correctly"
                }
            },
            "required": ["question"]
        }),
        move |_context, args| {
            let io = io.clone();
            Box::pin(async move {
                io.on_tool_call("request_feedback", &args);
                let result = feedback_question(&args);
                let result = match result {
                    Ok(question) => match io.request_feedback(&question).await {
                        Some(feedback) if feedback.len() <= MAX_FEEDBACK_BYTES => {
                            Ok(json!({"feedback": feedback}))
                        }
                        Some(_) => Err(HarnessError(format!(
                            "feedback must be at most {MAX_FEEDBACK_BYTES} bytes"
                        ))),
                        None => {
                            io.cancel_session();
                            Err(HarnessError("user input closed while awaiting feedback".into()))
                        }
                    },
                    Err(error) => Err(error),
                };
                match result {
                    Ok(value) => {
                        io.on_tool_result("request_feedback", &value);
                        Ok(ToolOutput::json(value))
                    }
                    Err(error) => {
                        io.on_tool_result("request_feedback", &json!({"error": error.0}));
                        Err(ToolExecutionError::invalid_args(error.0))
                    }
                }
            })
        },
    )
}

fn feedback_question(args: &Value) -> Result<String, HarnessError> {
    let question = string_argument(args, "question")?;
    let question = question.trim();
    if question.is_empty() {
        return Err(HarnessError("question must not be empty".into()));
    }
    if question.len() > MAX_FEEDBACK_BYTES {
        return Err(HarnessError(format!(
            "question must be at most {MAX_FEEDBACK_BYTES} bytes"
        )));
    }
    Ok(question.to_string())
}

#[cfg(feature = "render")]
fn render_args(args: &Value) -> Result<(CameraSpec, u32, u32), HarnessError> {
    let camera_pos = args
        .get("camera_pos")
        .and_then(Value::as_array)
        .filter(|array| array.len() == 3)
        .map(|array| {
            let mut pos = [0; 3];
            for (index, value) in array.iter().enumerate() {
                pos[index] = value
                    .as_i64()
                    .and_then(|number| i32::try_from(number).ok())
                    .ok_or_else(|| HarnessError("camera_pos components must be integers".into()))?;
            }
            Ok::<_, HarnessError>(pos)
        })
        .transpose()?
        .ok_or_else(|| HarnessError("camera_pos must be a [x,y,z] array".into()))?;
    let yaw = args
        .get("yaw")
        .and_then(Value::as_f64)
        .ok_or_else(|| HarnessError("argument 'yaw' must be a number".into()))?;
    let pitch = args
        .get("pitch")
        .and_then(Value::as_f64)
        .ok_or_else(|| HarnessError("argument 'pitch' must be a number".into()))?;
    let dimension = |name: &str| -> Result<u32, HarnessError> {
        let Some(value) = args.get(name) else {
            return Ok(512);
        };
        let value = value.as_u64().ok_or_else(|| {
            HarnessError(format!(
                "argument '{name}' must be an integer in [16, 2048]"
            ))
        })?;
        if !(16..=2048).contains(&value) {
            return Err(HarnessError(format!(
                "argument '{name}' must be in [16, 2048], got {value}"
            )));
        }
        Ok(value as u32)
    };
    let camera = CameraSpec::new(camera_pos, yaw, pitch);
    camera.validate().map_err(HarnessError)?;
    Ok((camera, dimension("width")?, dimension("height")?))
}

#[cfg(feature = "render")]
fn make_render_tool(world: &SharedWorld, io: &Arc<dyn HarnessIo>) -> DynamicTool {
    let world = world.clone();
    let io = io.clone();
    DynamicTool::new_with_context(
        ToolName::new("render").expect("static tool name is valid"),
        "Render the current composite world as a PNG image from the given viewpoint, for visual verification.",
        json!({
            "type": "object",
            "properties": {
                "camera_pos": position_schema("Camera position [x,y,z]"),
                "yaw": {"type": "number"},
                "pitch": {"type": "number", "minimum": -90, "maximum": 90},
                "width": {"type": "integer", "minimum": 16, "maximum": 2048},
                "height": {"type": "integer", "minimum": 16, "maximum": 2048}
            },
            "required": ["camera_pos", "yaw", "pitch"]
        }),
        move |_context, args| {
            let world = world.clone();
            let io = io.clone();
            Box::pin(async move {
                io.on_tool_call("render", &args);
                let (camera, width, height) = render_args(&args).map_err(|error| {
                    io.on_tool_result("render", &json!({"error": error.0}));
                    ToolExecutionError::invalid_args(error.0)
                })?;
                let (scene, blocks) = {
                    let guard = world
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let scene = RenderScene::from_map(&guard.composite());
                    let blocks = scene.len();
                    (scene, blocks)
                };
                if blocks == 0 {
                    let message = "render scene contains no blocks";
                    io.on_tool_result("render", &json!({"error": message}));
                    return Err(ToolExecutionError::other(message.to_string()));
                }
                let camera_pos = camera.position;
                let yaw = camera.yaw_degrees;
                let pitch = camera.pitch_degrees;
                let pack = io.resource_pack();
                let png = match tokio::task::spawn_blocking(move || {
                    blocksmith_render::render_to_png_with_pack(
                        &scene,
                        &camera,
                        width,
                        height,
                        pack.as_deref(),
                    )
                })
                .await
                {
                    Ok(Ok(png)) => png,
                    Ok(Err(message)) => {
                        io.on_tool_result("render", &json!({"error": message}));
                        return Err(ToolExecutionError::other(message));
                    }
                    Err(error) => {
                        let message = format!("render task failed: {error}");
                        io.on_tool_result("render", &json!({"error": message}));
                        return Err(ToolExecutionError::other(message));
                    }
                };
                let summary = json!({
                    "tool": "render",
                    "blocks": blocks,
                    "width": width,
                    "height": height,
                    "camera_pos": camera_pos,
                    "yaw": yaw,
                    "pitch": pitch,
                });
                io.on_tool_result("render", &summary);
                let image = Image {
                    data: DocumentSourceKind::Raw(png),
                    media_type: Some(ImageMediaType::PNG),
                    detail: None,
                    native: None,
                };
                ToolOutput::content(vec![
                    ToolResultContent::text(summary.to_string()),
                    ToolResultContent::Image(image),
                ])
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_path_schemas_stay_outside_shared_tool_schemas() {
        let shared_tools = blocksmith_world_manager::tools::world_tools();
        let shared_paste = shared_tools
            .iter()
            .find(|tool| tool.name() == "paste")
            .unwrap();
        let paste = harness_schema(shared_paste);
        assert!(paste["properties"].get("schematic_ref").is_some());
        assert!(paste["properties"].get("schematic_base64").is_none());
        assert!(shared_paste.schema()["properties"]
            .get("schematic_base64")
            .is_some());

        let shared_export = shared_tools
            .iter()
            .find(|tool| tool.name() == "export_litematic")
            .unwrap();
        let export = harness_schema(shared_export);
        assert!(export["properties"].get("path").is_some());
        assert!(shared_export.schema()["properties"].get("path").is_none());
    }
}
