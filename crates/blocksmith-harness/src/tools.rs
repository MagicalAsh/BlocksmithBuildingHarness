//! Rig adapter for the shared world-tool registry.

use crate::io::{HarnessIo, IoFuture};
use crate::litematic_io::SnapshotLayout;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
#[cfg(feature = "render")]
use blocksmith_render::{CameraSpec, RenderScene};
use blocksmith_world_manager::tools::{world_tool_names, world_tools_with_limits, WorldTool};
use blocksmith_world_manager::world::{HarnessError, Pos, World, COORD_MAX, COORD_MIN};
use rig::message::ToolName;
#[cfg(feature = "render")]
use rig::message::{DocumentSourceKind, Image, ImageMediaType, ToolResultContent};
use rig::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The world state shared between the agent loop and every tool callback.
pub type SharedWorld = Arc<Mutex<World>>;

#[derive(Clone)]
pub struct HarnessToolPolicy {
    pub disabled_tools: BTreeSet<String>,
    pub render_max_width: u32,
    pub render_max_height: u32,
    /// Present only when this agent is allowed to spawn building subagents.
    pub building_subagent: Option<Arc<dyn BuildingSubagentSpawner>>,
}

impl std::fmt::Debug for HarnessToolPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HarnessToolPolicy")
            .field("disabled_tools", &self.disabled_tools)
            .field("render_max_width", &self.render_max_width)
            .field("render_max_height", &self.render_max_height)
            .field(
                "building_subagent",
                &self.building_subagent.as_ref().map(|_| "<spawner>"),
            )
            .finish()
    }
}

impl PartialEq for HarnessToolPolicy {
    fn eq(&self, other: &Self) -> bool {
        self.disabled_tools == other.disabled_tools
            && self.render_max_width == other.render_max_width
            && self.render_max_height == other.render_max_height
            && match (&self.building_subagent, &other.building_subagent) {
                (None, None) => true,
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                _ => false,
            }
    }
}

impl Eq for HarnessToolPolicy {}

impl Default for HarnessToolPolicy {
    fn default() -> Self {
        Self {
            disabled_tools: BTreeSet::new(),
            render_max_width: MAX_RENDER_WIDTH,
            render_max_height: MAX_RENDER_HEIGHT,
            building_subagent: None,
        }
    }
}

/// Inclusive normalized region for a building subagent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildingRegion {
    pub min: Pos,
    pub max: Pos,
}

/// Validated model-facing arguments for `building_subagent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildingSubagentRequest {
    pub prompt: String,
    pub region: BuildingRegion,
    pub allow_subagents: bool,
}

/// Launches one building subagent for the current shared build. Transports
/// implement this without coupling the harness to server lifecycle types.
pub trait BuildingSubagentSpawner: Send + Sync {
    fn spawn<'a>(&'a self, request: BuildingSubagentRequest)
        -> IoFuture<'a, Result<Value, String>>;
}

pub const BUILDING_SUBAGENT_TOOL: &str = "building_subagent";
pub const EXPORT_LITEMATIC_TOOL: &str = "export_litematic";
pub const EXPORT_JSON_TOOL: &str = "export_json";
const MAX_SUBAGENT_PROMPT_BYTES: usize = 4_000;

/// Writes a snapshot of the current build to a transport-owned destination.
pub trait BuildExporter: Send + Sync {
    fn export(&self, litematic: bool, name: &str, layout: &SnapshotLayout)
        -> Result<Value, String>;
}

pub fn export_tool_description(litematic: bool) -> &'static str {
    if litematic {
        "Export the current shared build as a .litematic schematic to the server export directory and return its path."
    } else {
        "Export the current shared build as JSON containing block coordinates, block IDs and block-state properties suitable for rebuilding it with a script, and return its path."
    }
}

pub fn export_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "description": "Optional file name without extension; defaults to build."
            }
        },
        "required": [],
        "additionalProperties": false
    })
}

/// Parse the optional `name` argument and return a validated plain file name
/// without the export extension.
pub fn parse_export_arguments(arguments: &Value, litematic: bool) -> Result<String, String> {
    let object = arguments
        .as_object()
        .ok_or_else(|| "export arguments must be a JSON object".to_string())?;
    if object.keys().any(|key| key != "name") {
        return Err("export arguments accept only the optional name argument".to_string());
    }
    let requested_name = match object.get("name") {
        None => "build".to_string(),
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "name must be a non-empty string".to_string())?
            .to_string(),
    };
    let extension = if litematic { ".litematic" } else { ".json" };
    let name = requested_name
        .strip_suffix(extension)
        .unwrap_or(&requested_name)
        .to_string();
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', '\0']) {
        return Err("name must be a plain file name without a directory".to_string());
    }
    Ok(name)
}

pub fn building_subagent_description() -> &'static str {
    "Spawn a building subagent to work on an inclusive region of the shared world. The subagent has its own model run and build tools. By default the subagent cannot spawn further subagents; set allow_subagents to true to allow it."
}

pub fn building_subagent_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_SUBAGENT_PROMPT_BYTES,
                "description": "Task instructions for the building subagent"
            },
            "region": {
                "type": "object",
                "properties": {
                    "from_pos": position_schema("Region corner [x,y,z], inclusive"),
                    "to_pos": position_schema("Other region corner [x,y,z], inclusive")
                },
                "required": ["from_pos", "to_pos"],
                "additionalProperties": false,
                "description": "Inclusive region the subagent should work within"
            },
            "allow_subagents": {
                "type": "boolean",
                "default": false,
                "description": "Allow the spawned subagent to spawn further building subagents (default false)"
            }
        },
        "required": ["prompt", "region"],
        "additionalProperties": false
    })
}

/// Parse and validate model-facing `building_subagent` arguments. World
/// bounds are checked separately once the target world is known.
pub fn parse_building_subagent_request(args: &Value) -> Result<BuildingSubagentRequest, String> {
    let object = args
        .as_object()
        .ok_or_else(|| "building_subagent arguments must be a JSON object".to_string())?;
    for key in object.keys() {
        if !matches!(key.as_str(), "prompt" | "region" | "allow_subagents") {
            return Err(format!("unknown building_subagent argument '{key}'"));
        }
    }
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing required string argument 'prompt'".to_string())?
        .trim();
    if prompt.is_empty() {
        return Err("prompt must not be empty".to_string());
    }
    if prompt.len() > MAX_SUBAGENT_PROMPT_BYTES {
        return Err(format!(
            "prompt must be at most {MAX_SUBAGENT_PROMPT_BYTES} bytes"
        ));
    }
    let region = parse_building_region(
        object
            .get("region")
            .ok_or_else(|| "missing required region argument".to_string())?,
    )?;
    let allow_subagents = match object.get("allow_subagents") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| "allow_subagents must be a boolean".to_string())?,
    };
    Ok(BuildingSubagentRequest {
        prompt: prompt.to_string(),
        region,
        allow_subagents,
    })
}

fn parse_building_region(value: &Value) -> Result<BuildingRegion, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "region must be an object with from_pos and to_pos".to_string())?;
    if object.len() != 2 {
        return Err("region requires only from_pos and to_pos".to_string());
    }
    let from = object
        .get("from_pos")
        .ok_or_else(|| "region requires from_pos and to_pos".to_string())?;
    let to = object
        .get("to_pos")
        .ok_or_else(|| "region requires from_pos and to_pos".to_string())?;
    let from = parse_building_pos(from, "from_pos")?;
    let to = parse_building_pos(to, "to_pos")?;
    Ok(BuildingRegion {
        min: std::array::from_fn(|axis| from[axis].min(to[axis])),
        max: std::array::from_fn(|axis| from[axis].max(to[axis])),
    })
}

fn parse_building_pos(value: &Value, name: &str) -> Result<Pos, String> {
    let array = value
        .as_array()
        .filter(|array| array.len() == 3)
        .ok_or_else(|| format!("{name} must be a [x,y,z] integer array"))?;
    let mut pos = [0i32; 3];
    for (axis, value) in array.iter().enumerate() {
        pos[axis] = value
            .as_i64()
            .and_then(|number| i32::try_from(number).ok())
            .ok_or_else(|| format!("{name}[{axis}] must be an integer"))?;
    }
    Ok(pos)
}

/// Ensure a parsed region lies inside the target world's validated bounds.
pub fn validate_building_region(
    region: &BuildingRegion,
    bounds_min: Pos,
    bounds_max: Pos,
) -> Result<(), String> {
    for axis in 0..3 {
        if axis == 1
            && (!(COORD_MIN..=COORD_MAX).contains(&region.min[axis])
                || !(COORD_MIN..=COORD_MAX).contains(&region.max[axis]))
        {
            return Err(format!(
                "building_subagent region on axis {axis} must be within {COORD_MIN}..={COORD_MAX}"
            ));
        }
        if region.min[axis] < bounds_min[axis] || region.max[axis] > bounds_max[axis] {
            return Err(format!(
                "building_subagent region on axis {axis} must be within world bounds {}..={}",
                bounds_min[axis], bounds_max[axis]
            ));
        }
    }
    Ok(())
}

/// Observes successful world tool operations without coupling the harness to a
/// transport or registry. Both hooks are called for reads as well as mutations.
pub trait WorldObserver: Send + Sync {
    /// Called while the world lock is held, so revision updates are atomic
    /// with the operation. Implementations must not attempt to lock the world.
    fn on_success(&self, tool: &str, world: &World);

    /// Called after releasing the world lock; activity callbacks may overlap.
    fn on_activity(&self, tool: &str);
}

const MAX_FEEDBACK_BYTES: usize = 4_000;
const MAX_RENDER_WIDTH: u32 = 960;
const MAX_RENDER_HEIGHT: u32 = 540;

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
    tools_for_model_with_policy(world, io, render_available, HarnessToolPolicy::default())
}

pub(crate) fn tools_for_model_with_policy(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    render_available: bool,
    tool_policy: HarnessToolPolicy,
) -> Vec<DynamicTool> {
    tools_for_agent_context(world, io, render_available, None, tool_policy)
}

pub(crate) fn tools_for_session_agent(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    render_available: bool,
    observer: Option<Arc<dyn WorldObserver>>,
    tool_policy: HarnessToolPolicy,
) -> Vec<DynamicTool> {
    tools_for_agent_context(world, io, render_available, observer, tool_policy)
}

fn tools_for_agent_context(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    render_available: bool,
    observer: Option<Arc<dyn WorldObserver>>,
    tool_policy: HarnessToolPolicy,
) -> Vec<DynamicTool> {
    let mut tools = vec![make_yield_tool(io)];
    if !tool_policy.disabled_tools.contains("request_feedback") {
        tools.insert(0, make_feedback_tool(io));
    }
    let policy = world
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .policy();
    for tool in world_tools_with_limits(policy.max_fill_blocks, policy.max_shape_blocks) {
        if tool.name() == "export_litematic" || tool_policy.disabled_tools.contains(tool.name()) {
            continue;
        }
        tools.push(make_world_tool(
            world,
            io,
            tool,
            observer.clone(),
            tool_policy.clone(),
        ));
    }
    #[cfg(feature = "render")]
    if render_available && !tool_policy.disabled_tools.contains("render") {
        tools.push(make_render_tool(
            world,
            io,
            tool_policy.render_max_width,
            tool_policy.render_max_height,
        ));
    }
    if let Some(spawner) = tool_policy.building_subagent.clone() {
        if !tool_policy.disabled_tools.contains(BUILDING_SUBAGENT_TOOL) {
            tools.push(make_building_subagent_tool(world, io, spawner));
        }
    }
    #[cfg(not(feature = "render"))]
    let _ = render_available;
    tools
}

pub fn tool_names() -> Vec<&'static str> {
    let mut names = world_tool_names()
        .into_iter()
        .filter(|name| *name != "export_litematic")
        .collect::<Vec<_>>();
    names.insert(0, "yield");
    names.insert(0, "request_feedback");
    #[cfg(feature = "render")]
    names.push("render");
    names
}

fn make_building_subagent_tool(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    spawner: Arc<dyn BuildingSubagentSpawner>,
) -> DynamicTool {
    let world = world.clone();
    let io = io.clone();
    DynamicTool::new_with_context(
        ToolName::new(BUILDING_SUBAGENT_TOOL).expect("static tool names are valid"),
        building_subagent_description().to_string(),
        building_subagent_schema(),
        move |_context, args| {
            let world = world.clone();
            let io = io.clone();
            let spawner = spawner.clone();
            Box::pin(async move {
                io.on_tool_call(BUILDING_SUBAGENT_TOOL, &args);
                let request = match parse_building_subagent_request(&args) {
                    Ok(request) => request,
                    Err(error) => {
                        io.on_tool_result(BUILDING_SUBAGENT_TOOL, &json!({"error": error}));
                        return Err(ToolExecutionError::invalid_args(error));
                    }
                };
                let bounds = {
                    let world = world
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let policy = world.policy();
                    (policy.bounds_min, policy.bounds_max)
                };
                if let Err(error) = validate_building_region(&request.region, bounds.0, bounds.1) {
                    io.on_tool_result(BUILDING_SUBAGENT_TOOL, &json!({"error": error}));
                    return Err(ToolExecutionError::invalid_args(error));
                }
                match spawner.spawn(request).await {
                    Ok(value) => {
                        io.on_tool_result(BUILDING_SUBAGENT_TOOL, &value);
                        Ok(ToolOutput::json(value))
                    }
                    Err(error) => {
                        io.on_tool_result(BUILDING_SUBAGENT_TOOL, &json!({"error": error}));
                        Err(ToolExecutionError::other(error))
                    }
                }
            })
        },
    )
}

fn make_world_tool(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    tool: WorldTool,
    observer: Option<Arc<dyn WorldObserver>>,
    tool_policy: HarnessToolPolicy,
) -> DynamicTool {
    let name = tool.name();
    let description = match name {
        "paste" => "Insert a .litematic sub-schematic from the schematics directory into the active layer. Optional mirror (x/y/z) and rotate (0/90/180/270 about vertical) apply within the schematic's local box first; then its min corner lands at dest_pos. region selects one region by name (string) or zero-based index (integer); omit for all regions.",
        _ => tool.description(),
    };
    let schema = harness_schema(&tool);
    let world = world.clone();
    let io = io.clone();
    let observer = observer.clone();
    let tool_policy = tool_policy.clone();
    DynamicTool::new_with_context(
        ToolName::new(name).expect("static tool names are valid"),
        description.to_string(),
        schema,
        move |_context, args| {
            let world = world.clone();
            let io = io.clone();
            let tool = tool.clone();
            let observer = observer.clone();
            let tool_policy = tool_policy.clone();
            Box::pin(async move {
                io.on_tool_call(name, &args);
                let capture_limit = io.affected_positions_limit();
                let execution = execute_harness_tool(
                    &tool,
                    &world,
                    &args,
                    capture_limit,
                    observer.as_deref(),
                    &tool_policy,
                );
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
                "schematic_ref": {"type": "string", "description": "Schematic file name or relative path under the schematics directory, e.g. tower.litematic"},
                "dest_pos": position_schema("Destination for the schematic min corner [x,y,z]"),
                "mirror": {"type": ["string", "null"], "enum": ["x", "y", "z", null]},
                "rotate": {"type": "integer", "enum": [0, 90, 180, 270]},
                "region": {"description": "Region name (string) or zero-based index (integer); omit for all"}
            },
            "required": ["schematic_ref", "dest_pos"]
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
    observer: Option<&dyn WorldObserver>,
    tool_policy: &HarnessToolPolicy,
) -> Result<
    (
        Value,
        Option<blocksmith_world_manager::world::AffectedPositions>,
    ),
    HarnessError,
> {
    if tool_policy.disabled_tools.contains(tool.name()) {
        return Err(HarnessError(format!(
            "tool '{}' is disabled by server policy",
            tool.name()
        )));
    }
    if tool.name() == "paste" {
        let reference = string_argument(args, "schematic_ref")?;
        if reference.trim().is_empty() {
            return Err(HarnessError("schematic_ref must not be empty".into()));
        }
        let schematics_dir = shared_world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .schematics_dir()
            .to_path_buf();
        let path = resolve_schematic(&schematics_dir, &reference)?;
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
        return execute_world_tool(tool, shared_world, &shared_args, capture_limit, observer);
    }

    execute_world_tool(tool, shared_world, args, capture_limit, observer)
}

fn execute_world_tool(
    tool: &WorldTool,
    shared_world: &SharedWorld,
    args: &Value,
    capture_limit: Option<usize>,
    observer: Option<&dyn WorldObserver>,
) -> Result<
    (
        Value,
        Option<blocksmith_world_manager::world::AffectedPositions>,
    ),
    HarnessError,
> {
    let result = {
        let mut world = shared_world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = tool.execute(&mut world, args, capture_limit);
        if result.result.is_ok() {
            if let Some(observer) = observer {
                observer.on_success(tool.name(), &world);
            }
        }
        result
    };
    let value = result.result?;
    if let Some(observer) = observer {
        observer.on_activity(tool.name());
    }
    Ok((value, result.affected_positions))
}

fn string_argument(args: &Value, name: &str) -> Result<String, HarnessError> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| HarnessError(format!("missing required string argument '{name}'")))
}

fn resolve_schematic(schematics_dir: &Path, reference: &str) -> Result<PathBuf, HarnessError> {
    let reference_path = Path::new(reference);
    if reference_path.is_absolute()
        || reference_path.has_root()
        || reference_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(HarnessError(format!(
            "schematic_ref must be a relative path under the schematics directory: {reference}"
        )));
    }
    let base = fs::canonicalize(schematics_dir).map_err(|error| {
        HarnessError(format!(
            "cannot resolve schematics directory {}: {error}",
            schematics_dir.display()
        ))
    })?;
    let candidate = base.join(reference_path);
    let resolved = fs::canonicalize(&candidate).map_err(|error| {
        HarnessError(format!(
            "cannot read schematic {}: {error}",
            candidate.display()
        ))
    })?;
    if !resolved.starts_with(&base) {
        return Err(HarnessError(format!(
            "schematic_ref must resolve inside the schematics directory: {reference}"
        )));
    }
    Ok(resolved)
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

fn make_yield_tool(io: &Arc<dyn HarnessIo>) -> DynamicTool {
    let io = io.clone();
    DynamicTool::new_with_context(
        ToolName::new("yield").expect("static tool names are valid"),
        "Finish this agentic turn set and wait for the user's next instruction. Call this only after validating the current build. In the message, give the user a short, plain-language summary of the result; do not mention the size of the changes or validation. The user can download the current schematic from the web interface.",
        json!({
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "maxLength": MAX_FEEDBACK_BYTES,
                    "description": "One short, non-technical summary of the result for the user. Omit change size, implementation details, and validation or test results."
                }
            }
        }),
        move |_context, args| {
            let io = io.clone();
            Box::pin(async move {
                io.on_tool_call("yield", &args);
                let message = args
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("I have finished making changes for now.");
                if message.len() > MAX_FEEDBACK_BYTES {
                    let error = format!("message must be at most {MAX_FEEDBACK_BYTES} bytes");
                    io.on_tool_result("yield", &json!({"error": error}));
                    return Err(ToolExecutionError::invalid_args(error));
                }
                if !io.begin_yield(message) {
                    let error = "yield is unavailable for this interaction";
                    io.on_tool_result("yield", &json!({"error": error}));
                    return Err(ToolExecutionError::invalid_args(error));
                }
                io.on_tool_result("yield", &json!({"yielded": true, "message": message}));
                std::future::pending::<()>().await;
                unreachable!()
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
fn render_args(
    args: &Value,
    max_width: u32,
    max_height: u32,
) -> Result<(CameraSpec, u32, u32), HarnessError> {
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
        let max = match name {
            "width" => max_width,
            "height" => max_height,
            _ => unreachable!("only render dimensions are requested"),
        };
        let min = 16.min(max);
        let Some(value) = args.get(name) else {
            return Ok(512.min(max));
        };
        let value = value.as_u64().ok_or_else(|| {
            HarnessError(format!(
                "argument '{name}' must be an integer in [{min}, {max}]"
            ))
        })?;
        if !(u64::from(min)..=u64::from(max)).contains(&value) {
            return Err(HarnessError(format!(
                "argument '{name}' must be in [{min}, {max}], got {value}"
            )));
        }
        Ok(value as u32)
    };
    let camera = CameraSpec::new(camera_pos, yaw, pitch);
    camera.validate().map_err(HarnessError)?;
    Ok((camera, dimension("width")?, dimension("height")?))
}

#[cfg(feature = "render")]
fn render_schema(max_width: u32, max_height: u32) -> Value {
    let min_width = 16.min(max_width);
    let min_height = 16.min(max_height);
    json!({
        "type": "object",
        "properties": {
            "camera_pos": position_schema("Camera position [x,y,z]"),
            "yaw": {"type": "number"},
            "pitch": {"type": "number", "minimum": -90, "maximum": 90},
            "width": {"type": "integer", "minimum": min_width, "maximum": max_width},
            "height": {"type": "integer", "minimum": min_height, "maximum": max_height}
        },
        "required": ["camera_pos", "yaw", "pitch"]
    })
}

#[cfg(feature = "render")]
fn make_render_tool(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    max_width: u32,
    max_height: u32,
) -> DynamicTool {
    let world = world.clone();
    let io = io.clone();
    let description = format!(
        "Render the current composite world as a PNG image up to {max_width}×{max_height} pixels from the given viewpoint."
    );
    DynamicTool::new_with_context(
        ToolName::new("render").expect("static tool name is valid"),
        description,
        render_schema(max_width, max_height),
        move |_context, args| {
            let world = world.clone();
            let io = io.clone();
            Box::pin(async move {
                io.on_tool_call("render", &args);
                let (camera, width, height) =
                    render_args(&args, max_width, max_height).map_err(|error| {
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
                let render_guard = match io.render_lock() {
                    Some(lock) => Some(lock.lock_owned().await),
                    None => None,
                };
                let png = match tokio::task::spawn_blocking(move || {
                    let _render_guard = render_guard;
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

    struct RecordingObserver {
        world: SharedWorld,
        events: Mutex<Vec<String>>,
    }

    impl WorldObserver for RecordingObserver {
        fn on_success(&self, tool: &str, _world: &World) {
            assert!(self.world.try_lock().is_err());
            self.events.lock().unwrap().push(format!("success:{tool}"));
        }

        fn on_activity(&self, tool: &str) {
            assert!(self.world.try_lock().is_ok());
            self.events.lock().unwrap().push(format!("activity:{tool}"));
        }
    }

    fn test_tool(name: &str) -> WorldTool {
        blocksmith_world_manager::tools::world_tools()
            .into_iter()
            .find(|tool| tool.name() == name)
            .unwrap()
    }

    #[test]
    fn observer_sees_only_successful_operations_in_lock_order() {
        let world = shared_world(World::new());
        let observer = RecordingObserver {
            world: world.clone(),
            events: Mutex::new(Vec::new()),
        };
        let place = test_tool("place");
        assert!(execute_harness_tool(
            &place,
            &world,
            &json!({"block": "stone", "pos": [0, 0, 0]}),
            None,
            Some(&observer),
            &HarnessToolPolicy::default()
        )
        .is_ok());
        assert!(execute_harness_tool(
            &place,
            &world,
            &json!({"block": "not_a_block", "pos": [0, 0, 0]}),
            None,
            Some(&observer),
            &HarnessToolPolicy::default()
        )
        .is_err());
        assert_eq!(
            *observer.events.lock().unwrap(),
            ["success:place", "activity:place"]
        );
    }

    #[test]
    fn model_toolset_exposes_yield_but_never_schematic_export() {
        let world = shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(crate::io::NullIo::default());
        let tools = all_tools(&world, &io);
        let names = tools.iter().map(DynamicTool::name).collect::<Vec<_>>();
        assert!(names.iter().any(|name| name.as_ref() == "yield"));
        assert!(!names.iter().any(|name| name.as_ref() == "export_litematic"));
        assert!(!names.iter().any(|name| name.as_ref() == "export_json"));
        assert!(tool_names().contains(&"yield"));
        assert!(!tool_names().contains(&"export_litematic"));
        assert!(!tool_names().contains(&"export_json"));
    }

    #[test]
    fn building_subagent_tool_requires_policy_spawner_and_valid_arguments() {
        let world = shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(crate::io::NullIo::default());
        let default_tools =
            tools_for_model_with_policy(&world, &io, false, HarnessToolPolicy::default());
        assert!(!default_tools
            .iter()
            .any(|tool| tool.name().as_str() == BUILDING_SUBAGENT_TOOL));

        let policy = HarnessToolPolicy {
            building_subagent: Some(Arc::new(StubSubagentSpawner)),
            ..HarnessToolPolicy::default()
        };
        let tools = tools_for_model_with_policy(&world, &io, false, policy.clone());
        assert!(tools
            .iter()
            .any(|tool| tool.name().as_str() == BUILDING_SUBAGENT_TOOL));
        let mut disabled = policy;
        disabled
            .disabled_tools
            .insert(BUILDING_SUBAGENT_TOOL.to_string());
        let tools = tools_for_model_with_policy(&world, &io, false, disabled);
        assert!(!tools
            .iter()
            .any(|tool| tool.name().as_str() == BUILDING_SUBAGENT_TOOL));

        let request = parse_building_subagent_request(&json!({
            "prompt": "Build a small tower.",
            "region": {"from_pos": [3, 4, 5], "to_pos": [-1, 0, 2]}
        }))
        .unwrap();
        assert_eq!(request.prompt, "Build a small tower.");
        assert_eq!(request.region.min, [-1, 0, 2]);
        assert_eq!(request.region.max, [3, 4, 5]);
        assert!(!request.allow_subagents);

        let allowed = parse_building_subagent_request(&json!({
            "prompt": "Build a tower.",
            "region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1]},
            "allow_subagents": true
        }))
        .unwrap();
        assert!(allowed.allow_subagents);

        for invalid in [
            json!({"region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1]}}),
            json!({"prompt": "   ", "region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1]}}),
            json!({"prompt": "Build", "region": {"from_pos": [0, 0], "to_pos": [1, 1, 1]}}),
            json!({"prompt": "Build", "region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1], "extra": 1}}),
            json!({"prompt": "Build", "region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1]}, "allow_subagents": "yes"}),
            json!({"prompt": "Build", "region": [[0, 0, 0], [1, 1, 1]]}),
        ] {
            assert!(
                parse_building_subagent_request(&invalid).is_err(),
                "{invalid}"
            );
        }

        let region = BuildingRegion {
            min: [0, -64, 0],
            max: [1, 320, 1],
        };
        assert!(validate_building_region(&region, [-64, -64, -64], [319, 319, 319]).is_err());
        let region = BuildingRegion {
            min: [-1, 0, 0],
            max: [1, 1, 1],
        };
        assert!(validate_building_region(&region, [0, 0, 0], [16, 16, 16]).is_err());
        assert!(validate_building_region(&region, [-1, 0, 0], [16, 16, 16]).is_ok());
    }

    #[test]
    fn export_arguments_are_validated() {
        assert_eq!(parse_export_arguments(&json!({}), true).unwrap(), "build");
        assert_eq!(
            parse_export_arguments(&json!({"name": "house.litematic"}), true).unwrap(),
            "house"
        );
        assert_eq!(
            parse_export_arguments(&json!({"name": "house.json"}), false).unwrap(),
            "house"
        );
        for invalid in [
            json!([]),
            json!({"name": "  "}),
            json!({"name": "../escape"}),
            json!({"name": "dir/name"}),
            json!({"name": "name", "extra": true}),
        ] {
            assert!(parse_export_arguments(&invalid, true).is_err(), "{invalid}");
        }
    }

    #[test]
    fn schematic_paths_are_limited_to_children_of_the_schematics_directory() {
        let root = std::env::temp_dir().join(format!(
            "blocksmith-schematic-paths-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let schematics = root.join("schematics");
        let nested = schematics.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let child = schematics.join("tower.litematic");
        let nested_child = nested.join("tower.litematic");
        let outside = root.join("outside.litematic");
        fs::write(&child, b"child").unwrap();
        fs::write(&nested_child, b"nested").unwrap();
        fs::write(&outside, b"outside").unwrap();

        assert_eq!(
            resolve_schematic(&schematics, "tower.litematic").unwrap(),
            fs::canonicalize(&child).unwrap()
        );
        assert_eq!(
            resolve_schematic(&schematics, "nested/tower.litematic").unwrap(),
            fs::canonicalize(&nested_child).unwrap()
        );
        for reference in [
            "../outside.litematic",
            "nested/../../outside.litematic",
            outside.to_str().unwrap(),
        ] {
            assert!(
                resolve_schematic(&schematics, reference).is_err(),
                "{reference}"
            );
        }

        let _ = fs::remove_dir_all(root);
    }

    struct StubSubagentSpawner;

    impl BuildingSubagentSpawner for StubSubagentSpawner {
        fn spawn<'a>(
            &'a self,
            request: BuildingSubagentRequest,
        ) -> IoFuture<'a, Result<Value, String>> {
            Box::pin(async move { Ok(json!({"prompt": request.prompt})) })
        }
    }

    #[test]
    fn disabled_world_tools_are_hidden_and_rejected_by_execution() {
        let world = shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(crate::io::NullIo::default());
        let policy = HarnessToolPolicy {
            disabled_tools: BTreeSet::from(["place".to_string()]),
            ..HarnessToolPolicy::default()
        };
        let tools = tools_for_model_with_policy(&world, &io, false, policy.clone());
        let names = tools.iter().map(DynamicTool::name).collect::<Vec<_>>();
        assert!(!names.iter().any(|name| name.as_ref() == "place"));
        assert!(names.iter().any(|name| name.as_ref() == "yield"));
        assert!(names.iter().any(|name| name.as_ref() == "request_feedback"));

        assert!(execute_harness_tool(
            &test_tool("place"),
            &world,
            &json!({"block": "stone", "pos": [0, 0, 0]}),
            None,
            None,
            &policy,
        )
        .unwrap_err()
        .0
        .contains("disabled by server policy"));
        assert!(world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .composite()
            .is_empty());
    }

    #[cfg(feature = "render")]
    #[test]
    fn disabled_render_tool_is_not_registered_even_when_image_input_is_available() {
        let world = shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(crate::io::NullIo::default());
        let policy = HarnessToolPolicy {
            disabled_tools: BTreeSet::from(["render".to_string()]),
            ..HarnessToolPolicy::default()
        };
        let tools = tools_for_model_with_policy(&world, &io, true, policy);
        assert!(!tools.iter().any(|tool| tool.name().as_str() == "render"));
    }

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
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_arguments_preserve_defaults_and_enforce_540p_bounds() {
        let camera = json!({"camera_pos": [0, 0, 0], "yaw": 0, "pitch": 0});
        let (_, default_width, default_height) = render_args(&camera, 960, 540).unwrap();
        assert_eq!((default_width, default_height), (512, 512));

        let (_, width, height) = render_args(
            &json!({
                "camera_pos": [0, 0, 0], "yaw": 0, "pitch": 0, "width": 960, "height": 540
            }),
            960,
            540,
        )
        .unwrap();
        assert_eq!((width, height), (960, 540));

        assert!(render_args(
            &json!({
                "camera_pos": [0, 0, 0], "yaw": 0, "pitch": 0, "width": 961, "height": 16
            }),
            960,
            540
        )
        .is_err());
        assert!(render_args(
            &json!({
                "camera_pos": [0, 0, 0], "yaw": 0, "pitch": 0, "width": 16, "height": 541
            }),
            960,
            540
        )
        .is_err());

        let schema = render_schema(960, 540);
        assert_eq!(schema["properties"]["width"]["maximum"], MAX_RENDER_WIDTH);
        assert_eq!(schema["properties"]["height"]["maximum"], MAX_RENDER_HEIGHT);

        let (_, width, height) = render_args(
            &json!({
                "camera_pos": [0, 0, 0], "yaw": 0, "pitch": 0, "width": 320, "height": 200
            }),
            320,
            200,
        )
        .unwrap();
        assert_eq!((width, height), (320, 200));
        assert!(render_args(
            &json!({
                "camera_pos": [0, 0, 0], "yaw": 0, "pitch": 0, "width": 321, "height": 200
            }),
            320,
            200,
        )
        .is_err());
        let schema = render_schema(320, 200);
        assert_eq!(schema["properties"]["width"]["maximum"], 320);
        assert_eq!(schema["properties"]["height"]["maximum"], 200);
    }
}
