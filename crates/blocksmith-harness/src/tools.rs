//! Rig tool definitions wrapping the [`World`].
//!
//! Each harness tool becomes a rig [`DynamicTool`] whose callback:
//! 1. reports the call through the [`HarnessIo`] seam,
//! 2. parses/validates JSON arguments (failures return a structured
//!     `invalid_args` tool error — the model sees the message and can
//!     correct itself),
//! 3. locks the shared world and executes the matching deterministic
//!     [`World`] method,
//! 4. reports the result summary through the same IO seam and returns it
//!     to the model as JSON.
//!
//! Argument *schemas* use small grammar-friendly shapes (position tuples,
//! bounded enums in descriptions). Block ids and optional state properties
//! use a compact string form; the world canonicalizes it and validates every
//! base id against `blocks.json` at execution time.

use crate::io::HarnessIo;
use crate::world::{
    region_selector_from_json, Axis, HarnessError, Pos, World, MAX_FILL, MAX_SHAPE,
};
#[cfg(feature = "render")]
use blocksmith_render::{CameraSpec, RenderScene};
use rig::message::ToolName;
#[cfg(feature = "render")]
use rig::message::{DocumentSourceKind, Image, ImageMediaType, ToolResultContent};
use rig::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The world state shared between the agent loop and every tool callback.
pub type SharedWorld = Arc<Mutex<World>>;

/// Wrap a world for sharing with tools and the session loop.
pub fn shared_world(world: World) -> SharedWorld {
    Arc::new(Mutex::new(world))
}

type Handler =
    Arc<dyn Fn(&mut World, &Value) -> Result<Value, HarnessError> + Send + Sync + 'static>;

const MAX_FEEDBACK_BYTES: usize = 4_000;

fn make_tool(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    name: &'static str,
    description: &str,
    parameters: Value,
    handler: impl Fn(&mut World, &Value) -> Result<Value, HarnessError> + Send + Sync + 'static,
) -> DynamicTool {
    let world = world.clone();
    let io = io.clone();
    let handler: Handler = Arc::new(handler);
    DynamicTool::new_with_context(
        ToolName::new(name).expect("static tool names are valid"),
        description.to_string(),
        parameters,
        move |_context, args| {
            let world = world.clone();
            let io = io.clone();
            let handler = handler.clone();
            Box::pin(async move {
                io.on_tool_call(name, &args);
                let (result, affected) = {
                    let mut world = world
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(limit) = io.affected_positions_limit() {
                        world.begin_position_capture(limit);
                    }
                    let result = handler(&mut world, &args);
                    let affected = world.finish_position_capture();
                    (result, affected)
                };
                match result {
                    Ok(value) => {
                        io.on_tool_result_with_positions(name, &value, affected);
                        Ok(ToolOutput::json(value))
                    }
                    Err(e) => {
                        io.on_tool_result(name, &json!({"error": e.0}));
                        Err(ToolExecutionError::invalid_args(e.0))
                    }
                }
            })
        },
    )
}

fn make_feedback_tool(io: &Arc<dyn HarnessIo>) -> DynamicTool {
    let io = io.clone();
    DynamicTool::new_with_context(
        ToolName::new("request_feedback").expect("static tool names are valid"),
        "Ask the user a necessary clarification question and wait for their response before continuing.",
        obj(
            json!({
                "question": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_FEEDBACK_BYTES,
                    "description": "A concise question needed to complete the user's request correctly"
                }
            }),
            &["question"],
        ),
        move |_context, args| {
            let io = io.clone();
            Box::pin(async move {
                io.on_tool_call("request_feedback", &args);
                let result = match feedback_question(&args) {
                    Ok(question) => request_feedback(io.as_ref(), question).await,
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
    let question = str_at(args, "question")?;
    let question = question.trim();
    if question.is_empty() {
        return Err(bad("question must not be empty"));
    }
    if question.len() > MAX_FEEDBACK_BYTES {
        return Err(bad(format!(
            "question must be at most {MAX_FEEDBACK_BYTES} bytes"
        )));
    }
    Ok(question.to_string())
}

async fn request_feedback(io: &dyn HarnessIo, question: String) -> Result<Value, HarnessError> {
    match io.request_feedback(&question).await {
        Some(feedback) if feedback.len() <= MAX_FEEDBACK_BYTES => Ok(json!({"feedback": feedback})),
        Some(_) => Err(bad(format!(
            "feedback must be at most {MAX_FEEDBACK_BYTES} bytes"
        ))),
        None => {
            io.cancel_session();
            Err(bad("user input closed while awaiting feedback"))
        }
    }
}

// -- argument parsing helpers ----------------------------------------------

fn bad(msg: impl Into<String>) -> HarnessError {
    HarnessError(msg.into())
}

fn pos_at(args: &Value, key: &str) -> Result<Pos, HarnessError> {
    let v = args
        .get(key)
        .ok_or_else(|| bad(format!("missing required argument '{key}'")))?;
    let arr = v
        .as_array()
        .ok_or_else(|| bad(format!("argument '{key}' must be a [x, y, z] array")))?;
    if arr.len() != 3 {
        return Err(bad(format!(
            "argument '{key}' must have exactly 3 components, got {}",
            arr.len()
        )));
    }
    let mut pos = [0i32; 3];
    for (i, c) in arr.iter().enumerate() {
        pos[i] = c
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| bad(format!("argument '{key}[{i}]' must be an integer")))?;
    }
    Ok(pos)
}

fn str_at(args: &Value, key: &str) -> Result<String, HarnessError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| bad(format!("missing required string argument '{key}'")))
}

fn optional_usize_at(args: &Value, key: &str, default: usize) -> Result<usize, HarnessError> {
    let Some(value) = args.get(key) else {
        return Ok(default);
    };
    let value = value
        .as_u64()
        .ok_or_else(|| bad(format!("argument '{key}' must be a non-negative integer")))?;
    usize::try_from(value).map_err(|_| bad(format!("argument '{key}' is out of range")))
}

fn opt_str_at(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn i64_at(args: &Value, key: &str) -> Result<i64, HarnessError> {
    args.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| bad(format!("missing required integer argument '{key}'")))
}

fn opt_i64_at(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

fn bool_at(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_region(args: &Value) -> Result<Option<(Pos, Pos)>, HarnessError> {
    match (args.get("from_pos"), args.get("to_pos")) {
        (Some(_), Some(_)) => Ok(Some((pos_at(args, "from_pos")?, pos_at(args, "to_pos")?))),
        (None, None) => Ok(None),
        _ => Err(bad("from_pos and to_pos must be provided together")),
    }
}

fn palette_at(args: &Value) -> Result<BTreeMap<String, i64>, HarnessError> {
    let obj = args
        .get("palette")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("missing required object argument 'palette'"))?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let w = v
            .as_i64()
            .ok_or_else(|| bad(format!("palette weight for '{k}' must be an integer")))?;
        out.insert(k.clone(), w);
    }
    Ok(out)
}

fn axis_at(args: &Value, key: &str) -> Result<Axis, HarnessError> {
    Axis::parse(&str_at(args, key)?).map_err(bad)
}

fn i32_at(args: &Value, key: &str) -> Result<i32, HarnessError> {
    let n = i64_at(args, key)?;
    i32::try_from(n).map_err(|_| bad(format!("argument '{key}' is out of range")))
}

// -- schema fragments --------------------------------------------------------

fn pos_schema(desc: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "integer"},
        "minItems": 3,
        "maxItems": 3,
        "description": desc,
    })
}

fn block_schema(desc: &str) -> Value {
    json!({
        "type": "string",
        "description": format!(
            "{desc}; optionally add state properties as id[key=value,...], e.g. oak_stairs[facing=north,half=bottom]"
        )
    })
}

fn region_props() -> Value {
    json!({
        "from_pos": pos_schema("Region min/max corner [x,y,z] (order does not matter), inclusive"),
        "to_pos": pos_schema("Region other corner [x,y,z], inclusive"),
    })
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
    })
}

fn palette_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": {"type": "integer", "minimum": 0, "maximum": 100},
        "description": "Map of block id or id[key=value,...] -> weight (0-100), at most 8 entries, at least one positive",
    })
}

/// Build every harness tool bound to `world`, reporting through `io`.
pub fn all_tools(world: &SharedWorld, io: &Arc<dyn HarnessIo>) -> Vec<DynamicTool> {
    tools_for_model(world, io, true)
}

pub(crate) fn tools_for_model(
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    render_available: bool,
) -> Vec<DynamicTool> {
    let mut tools = Vec::new();

    tools.push(make_feedback_tool(io));

    tools.push(make_tool(world, io, "inspect",
        "Report what is in a region of the composite world: block counts, a few sample blocks, and occupied bounds. Omit the region for the whole world.",
        obj(region_props(), &[]),
        |w, a| w.inspect(opt_region(a)?)));

    tools.push(make_tool(world, io, "bounds",
        "Current occupied extent of the composite world as [x0,y0,z0,x1,y1,z1], or null when empty.",
        obj(json!({}), &[]),
        |w, _a| Ok(w.bounds_tool())));

    tools.push(make_tool(
        world,
        io,
        "count",
        "Count blocks matching an id and any supplied state properties in the composite world. Omitting properties matches all states of that id.",
        obj(
            json!({"block": block_schema("Block id, e.g. stone")}),
            &["block"],
        ),
        |w, a| w.count(&str_at(a, "block")?),
    ));

    tools.push(make_tool(world, io, "find",
        "List positions (up to 256, plus total and a truncated flag) of every block matching the block id and any supplied state properties inside a region of the composite.",
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("block".into(),
                block_schema("Block id, e.g. oak_log"));
            p
        }, &["block"]),
        |w, a| w.find(&str_at(a, "block")?, opt_region(a)?)));

    tools.push(make_tool(
        world,
        io,
        "search_blocks",
        "Search the embedded block catalog by whole-ID glob. Use '*' for any sequence and '?' for one character; optionally prefix with minecraft:. Returns sorted bare IDs, total matches, and a numeric next_cursor when another page remains. This searches catalog names, not blocks placed in the world.",
        obj(
            json!({
                "pattern": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 128,
                    "description": "Whole block ID glob, e.g. *stairs or minecraft:oak_*; '*' matches any sequence and '?' matches one character"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": crate::blocks::MAX_BLOCK_SEARCH_LIMIT,
                    "description": format!("Maximum results per page (default {})", crate::blocks::DEFAULT_BLOCK_SEARCH_LIMIT)
                },
                "cursor": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Numeric offset returned as next_cursor by the previous page; default 0"
                }
            }),
            &["pattern"],
        ),
        |_, args| {
            let limit = optional_usize_at(
                args,
                "limit",
                crate::blocks::DEFAULT_BLOCK_SEARCH_LIMIT,
            )?;
            let cursor = optional_usize_at(args, "cursor", 0)?;
            let (blocks, total, next_cursor) =
                crate::blocks::search_blocks(&str_at(args, "pattern")?, limit, cursor)
                    .map_err(bad)?;
            Ok(json!({
                "blocks": blocks,
                "total": total,
                "next_cursor": next_cursor,
            }))
        },
    ));

    tools.push(make_tool(
        world,
        io,
        "describe_block",
        "Return the curated property names and allowed string values for one exact block catalog ID. Accepts a bare ID or minecraft: prefix; do not include state properties. An empty variants object means the catalog has no property metadata for that block. This reference does not validate property combinations during placement.",
        obj(
            json!({
                "id": {
                    "type": "string",
                    "description": "Exact bare block ID or namespaced Minecraft ID, e.g. oak_stairs or minecraft:oak_stairs"
                }
            }),
            &["id"],
        ),
        |_, args| {
            let (id, variants) = crate::blocks::describe_block(&str_at(args, "id")?).map_err(bad)?;
            Ok(json!({"id": id, "variants": variants}))
        },
    ));

    tools.push(make_tool(world, io, "layer_create",
        "Create an empty enabled layer on top of the stack. Name must be l1..l8 (max 8 layers besides default).",
        obj(json!({"name": {"type": "string", "enum": ["l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.layer_create(&str_at(a, "name")?)));

    tools.push(make_tool(world, io, "layer_delete",
        "Remove a layer and all its blocks. The default layer cannot be deleted.",
        obj(json!({"name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.layer_delete(&str_at(a, "name")?)));

    tools.push(make_tool(world, io, "layer_set_enabled",
        "Toggle a layer's visibility in the composite. Disabled layers keep their blocks but are hidden; build tools cannot write to a disabled active layer. Default is always enabled.",
        obj(json!({
            "name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]},
            "enabled": {"type": "boolean"},
        }), &["name", "enabled"]),
        |w, a| w.layer_set_enabled(&str_at(a, "name")?, bool_at(a, "enabled", true))));

    tools.push(make_tool(world, io, "layer_select",
        "Select the active layer that build tools write to (default: default).",
        obj(json!({"name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.layer_select(&str_at(a, "name")?)));

    tools.push(make_tool(
        world,
        io,
        "layer_list",
        "List layers in stack order with enabled flags and per-layer block counts.",
        obj(json!({}), &[]),
        |w, _a| Ok(w.layer_list()),
    ));

    tools.push(make_tool(world, io, "clear_layer",
        "Remove every block from a layer but keep the layer itself.",
        obj(json!({"name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.clear_layer(&str_at(a, "name")?)));

    tools.push(make_tool(world, io, "copy_layer",
        "Duplicate a layer's blocks into a new layer on top of the stack (a snapshot; later edits to the source do not affect it).",
        obj(json!({
            "name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]},
            "new_name": {"type": "string", "enum": ["l1","l2","l3","l4","l5","l6","l7","l8"]},
        }), &["name", "new_name"]),
        |w, a| w.copy_layer(&str_at(a, "name")?, &str_at(a, "new_name")?)));

    tools.push(make_tool(
        world,
        io,
        "place",
        "Place a single block in the active layer.",
        obj(
            json!({
                "block": block_schema("Block id, e.g. oak_log"),
                "pos": pos_schema("Position [x,y,z]"),
            }),
            &["block", "pos"],
        ),
        |w, a| w.place(&str_at(a, "block")?, pos_at(a, "pos")?),
    ));

    tools.push(make_tool(world, io, "fill",
        &format!("Fill an axis-aligned box with one block. Volume must be at most {MAX_FILL}; split larger fills."),
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("block".into(), block_schema("Block id, e.g. stone"));
            p
        }, &["block", "from_pos", "to_pos"]),
        |w, a| w.fill(&str_at(a, "block")?, pos_at(a, "from_pos")?, pos_at(a, "to_pos")?)));

    tools.push(make_tool(world, io, "replace",
        "Overwrite a region with one block. When only_matching is true, only blocks whose id equals target are replaced (target required); otherwise everything in the region is overwritten.",
        obj({
            let mut p = region_props();
            let o = p.as_object_mut().unwrap();
            o.insert("block".into(), block_schema("Replacement block id"));
            o.insert("only_matching".into(), json!({"type": "boolean", "description": "Replace only blocks equal to target"}));
            o.insert("target".into(), block_schema("Block id to match when only_matching is true"));
            p
        }, &["block", "from_pos", "to_pos"]),
        |w, a| w.replace(
            &str_at(a, "block")?,
            pos_at(a, "from_pos")?,
            pos_at(a, "to_pos")?,
            bool_at(a, "only_matching", false),
            opt_str_at(a, "target").as_deref(),
        )));

    tools.push(make_tool(world, io, "fill_weighted",
        &format!("Fill a box (volume at most {MAX_FILL}) with a deterministic weighted-random mix. Same seed+palette+region always gives the same pattern. Returns per-block counts."),
        obj({
            let mut p = region_props();
            let o = p.as_object_mut().unwrap();
            o.insert("palette".into(), palette_schema());
            o.insert("seed".into(), json!({"type": "integer", "description": "Optional seed (default 0)"}));
            p
        }, &["palette", "from_pos", "to_pos"]),
        |w, a| w.fill_weighted(&palette_at(a)?, pos_at(a, "from_pos")?, pos_at(a, "to_pos")?, opt_i64_at(a, "seed"))));

    tools.push(make_tool(world, io, "replace_weighted",
        "Texture pass: replace only blocks matching target in the region with a deterministic weighted-random mix (same seed rules as fill_weighted). Returns per-block counts; zero matches is a zero summary.",
        obj({
            let mut p = region_props();
            let o = p.as_object_mut().unwrap();
            o.insert("palette".into(), palette_schema());
            o.insert("target".into(), block_schema("Block id to replace, e.g. barrier"));
            o.insert("seed".into(), json!({"type": "integer", "description": "Optional seed (default 0)"}));
            p
        }, &["palette", "from_pos", "to_pos", "target"]),
        |w, a| w.replace_weighted(&palette_at(a)?, pos_at(a, "from_pos")?, pos_at(a, "to_pos")?, &str_at(a, "target")?, opt_i64_at(a, "seed"))));

    for (name, desc) in [
        (
            "shell",
            "Hollow box: walls + floor + ceiling, thickness blocks deep.",
        ),
        (
            "hollow_shell",
            "Walls only (no floor or ceiling), thickness blocks deep, all heights in the region.",
        ),
    ] {
        tools.push(make_tool(world, io, name,
            &format!("{desc} Volume (whole box) must be at most {MAX_FILL}."),
            obj({
                let mut p = region_props();
                let o = p.as_object_mut().unwrap();
                o.insert("block".into(), block_schema("Wall block id"));
                o.insert("thickness".into(), json!({"type": "integer", "minimum": 1, "description": "Shell thickness in blocks"}));
                p
            }, &["block", "thickness", "from_pos", "to_pos"]),
            move |w, a| {
                let block = str_at(a, "block")?;
                let t = i32_at(a, "thickness")?;
                let from = pos_at(a, "from_pos")?;
                let to = pos_at(a, "to_pos")?;
                if name == "shell" {
                    w.shell(&block, t, from, to)
                } else {
                    w.hollow_shell(&block, t, from, to)
                }
            }));
    }

    tools.push(make_tool(
        world,
        io,
        "outline",
        &format!("Only the 12 edges of a box. Volume must be at most {MAX_FILL}."),
        obj(
            {
                let mut p = region_props();
                p.as_object_mut()
                    .unwrap()
                    .insert("block".into(), block_schema("Edge block id"));
                p
            },
            &["block", "from_pos", "to_pos"],
        ),
        |w, a| {
            w.outline(
                &str_at(a, "block")?,
                pos_at(a, "from_pos")?,
                pos_at(a, "to_pos")?,
            )
        },
    ));

    tools.push(make_tool(
        world,
        io,
        "line",
        "Fill the straight line of blocks between two positions (beams, ridges).",
        obj(
            {
                let mut p = region_props();
                p.as_object_mut()
                    .unwrap()
                    .insert("block".into(), block_schema("Line block id"));
                p
            },
            &["block", "from_pos", "to_pos"],
        ),
        |w, a| {
            w.line(
                &str_at(a, "block")?,
                pos_at(a, "from_pos")?,
                pos_at(a, "to_pos")?,
            )
        },
    ));

    tools.push(make_tool(world, io, "slope",
        &format!("Fill a ramp/wedge between two positions. direction is the axis along which height progresses (\"x\" or \"z\" for roofs: height interpolates from from.y to to.y). Volume at most {MAX_FILL}."),
        obj({
            let mut p = region_props();
            let o = p.as_object_mut().unwrap();
            o.insert("block".into(), block_schema("Ramp block id"));
            o.insert("direction".into(), json!({"type": "string", "enum": ["x","y","z"]}));
            p
        }, &["block", "from_pos", "to_pos", "direction"]),
        |w, a| w.slope(&str_at(a, "block")?, pos_at(a, "from_pos")?, pos_at(a, "to_pos")?, axis_at(a, "direction")?)));

    // Derived shape primitives (optional tools): integer-only geometry,
    // block counts capped at MAX_SHAPE.
    tools.push(make_tool(world, io, "ball",
        &format!("Place all blocks whose distance from center is between inner_radius and outer_radius (squared-distance comparison). inner_radius=0 is a solid ball; radii in [0,16]. At most {MAX_SHAPE} blocks per call."),
        obj(json!({
            "block": block_schema("Ball block id"),
            "center": pos_schema("Ball centre [x,y,z]"),
            "inner_radius": {"type": "integer", "minimum": 0, "maximum": 16},
            "outer_radius": {"type": "integer", "minimum": 0, "maximum": 16},
        }), &["block", "center", "inner_radius", "outer_radius"]),
        |w, a| w.ball(&str_at(a, "block")?, pos_at(a, "center")?, i32_at(a, "inner_radius")?, i32_at(a, "outer_radius")?)));

    tools.push(make_tool(world, io, "cylinder",
        &format!("Solid cylinder: base disk perpendicular to axis at center, extending height blocks along axis. axis is a non-zero direction vector (only its direction matters), radius in [1,16], height in [1,32]. At most {MAX_SHAPE} blocks per call."),
        obj(json!({
            "block": block_schema("Cylinder block id"),
            "center": pos_schema("Base disk centre [x,y,z]"),
            "axis": pos_schema("Direction vector [dx,dy,dz], e.g. [0,1,0] for a vertical column"),
            "radius": {"type": "integer", "minimum": 1, "maximum": 16},
            "height": {"type": "integer", "minimum": 1, "maximum": 32},
        }), &["block", "center", "axis", "radius", "height"]),
        |w, a| w.cylinder(&str_at(a, "block")?, pos_at(a, "center")?, pos_at(a, "axis")?, i32_at(a, "radius")?, i32_at(a, "height")?)));

    tools.push(make_tool(world, io, "cone",
        &format!("Solid cone with apex at center, extending height blocks along axis, radius growing linearly to base_radius at the far end. axis is a non-zero direction vector (only its direction matters), base_radius in [1,16], height in [1,32]. At most {MAX_SHAPE} blocks per call."),
        obj(json!({
            "block": block_schema("Cone block id"),
            "center": pos_schema("Apex centre [x,y,z]"),
            "axis": pos_schema("Direction vector [dx,dy,dz], e.g. [0,1,0] for a cone rising upward"),
            "base_radius": {"type": "integer", "minimum": 1, "maximum": 16},
            "height": {"type": "integer", "minimum": 1, "maximum": 32},
        }), &["block", "center", "axis", "base_radius", "height"]),
        |w, a| w.cone(&str_at(a, "block")?, pos_at(a, "center")?, pos_at(a, "axis")?, i32_at(a, "base_radius")?, i32_at(a, "height")?)));

    tools.push(make_tool(world, io, "torus",
        &format!("Ring (donut) in the plane through center normal to axis: blocks at distance major_radius from the axis with a circular cross-section of minor_radius. axis is a non-zero direction vector (only its direction matters), radii in [1,16]. At most {MAX_SHAPE} blocks per call."),
        obj(json!({
            "block": block_schema("Torus block id"),
            "center": pos_schema("Torus centre [x,y,z]"),
            "axis": pos_schema("Direction vector out of the donut hole [dx,dy,dz], e.g. [0,1,0] for a flat ring"),
            "major_radius": {"type": "integer", "minimum": 1, "maximum": 16},
            "minor_radius": {"type": "integer", "minimum": 1, "maximum": 16},
        }), &["block", "center", "axis", "major_radius", "minor_radius"]),
        |w, a| w.torus(&str_at(a, "block")?, pos_at(a, "center")?, pos_at(a, "axis")?, i32_at(a, "major_radius")?, i32_at(a, "minor_radius")?)));

    tools.push(make_tool(world, io, "copy",
        "Duplicate the active layer's blocks in a region, translating so the region's min corner lands at dest_pos.",
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("dest_pos".into(), pos_schema("Destination for the region min corner [x,y,z]"));
            p
        }, &["from_pos", "to_pos", "dest_pos"]),
        |w, a| w.copy((pos_at(a, "from_pos")?, pos_at(a, "to_pos")?), pos_at(a, "dest_pos")?)));

    tools.push(make_tool(world, io, "move",
        "Copy then clear, atomically: remove the active layer's blocks in a region and place them with the region min corner at dest_pos.",
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("dest_pos".into(), pos_schema("Destination for the region min corner [x,y,z]"));
            p
        }, &["from_pos", "to_pos", "dest_pos"]),
        |w, a| w.move_region((pos_at(a, "from_pos")?, pos_at(a, "to_pos")?), pos_at(a, "dest_pos")?)));

    tools.push(make_tool(world, io, "mirror",
        "Reflect the active layer across an axis-aligned plane at plane_pos (originals kept; other layers untouched).",
        obj(json!({
            "axis": {"type": "string", "enum": ["x","y","z"]},
            "plane_pos": {"type": "integer", "description": "Coordinate of the mirror plane along axis"},
        }), &["axis", "plane_pos"]),
        |w, a| w.mirror(axis_at(a, "axis")?, i32_at(a, "plane_pos")?)));

    tools.push(make_tool(world, io, "rotate",
        "Rotate the whole active layer around an axis through pivot (right-hand rule). degrees is 90, 180, or 270.",
        obj(json!({
            "degrees": {"type": "integer", "enum": [90, 180, 270]},
            "axis": {"type": "string", "enum": ["x","y","z"]},
            "pivot": pos_schema("Pivot point [x,y,z]"),
        }), &["degrees", "axis", "pivot"]),
        |w, a| w.rotate(i32_at(a, "degrees")?, axis_at(a, "axis")?, pos_at(a, "pivot")?)));

    tools.push(make_tool(
        world,
        io,
        "clear",
        "Remove all blocks of the active layer in a region.",
        obj(region_props(), &["from_pos", "to_pos"]),
        |w, a| w.clear(pos_at(a, "from_pos")?, pos_at(a, "to_pos")?),
    ));

    tools.push(make_tool(world, io, "paste",
        "Insert a .litematic sub-schematic from the schematics directory into the active layer. Optional mirror (x/y/z) and rotate (0/90/180/270 about vertical) apply within the schematic's local box first; then its min corner lands at dest_pos. region selects one region by name (string) or zero-based index (integer); omit for all regions.",
        obj(json!({
            "schematic_ref": {"type": "string", "description": "Schematic file name (or path), e.g. tower.litematic"},
            "dest_pos": pos_schema("Destination for the schematic min corner [x,y,z]"),
            "mirror": {"type": ["string","null"], "enum": ["x","y","z", null]},
            "rotate": {"type": "integer", "enum": [0, 90, 180, 270]},
            "region": {"description": "Region name (string) or zero-based index (integer); omit for all"},
        }), &["schematic_ref", "dest_pos"]),
        |w, a| {
            let mirror = match a.get("mirror") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(Axis::parse(s).map_err(bad)?),
                Some(_) => return Err(bad("mirror must be \"x\", \"y\", \"z\", or null")),
            };
            let region = match a.get("region") {
                None => None,
                Some(v) => region_selector_from_json(v)?,
            };
            let rotate = a.get("rotate").and_then(Value::as_i64).unwrap_or(0);
            let rotate = i32::try_from(rotate).map_err(|_| bad("rotate is out of range"))?;
            w.paste(
                &str_at(a, "schematic_ref")?,
                pos_at(a, "dest_pos")?,
                mirror,
                rotate,
                region,
            )
        }));

    tools.push(make_tool(world, io, "export_litematic",
        "Serialize the composite world to a .litematic file. Call this last, once the build is finished and validate() passes.",
        obj(json!({"path": {"type": "string", "description": "Output file path, e.g. house.litematic"}}), &["path"]),
        |w, a| w.export_litematic(&str_at(a, "path")?)));

    tools.push(make_tool(world, io, "validate",
        "Check every layer for blocks outside world bounds and invalid IDs. Returns {ok, errors, warnings}; barrier blocks in the composite produce warnings.",
        obj(json!({}), &[]),
        |w, _a| Ok(w.validate())));

    tools.push(make_tool(
        world,
        io,
        "undo",
        "Revert the most recent mutating tool call. Errors (does not crash) when history is empty.",
        obj(json!({}), &[]),
        |w, _a| w.undo(),
    ));

    #[cfg(feature = "render")]
    if render_available {
        tools.push(make_render_tool(world, io));
    }
    #[cfg(not(feature = "render"))]
    let _ = render_available;

    tools
}

/// The optional `render` tool (feature `render`): snapshot the composite
/// world, render it headlessly with Bevy to PNG bytes, and return the
/// image as multimodal tool content for vision-capable models. Unlike
/// the JSON tools it releases the world lock before rendering.
#[cfg(feature = "render")]
fn render_args(args: &Value) -> Result<(CameraSpec, u32, u32), HarnessError> {
    let camera_pos = pos_at(args, "camera_pos")?;
    let yaw = args
        .get("yaw")
        .and_then(Value::as_f64)
        .ok_or_else(|| bad("argument 'yaw' must be a number"))?;
    let pitch = args
        .get("pitch")
        .and_then(Value::as_f64)
        .ok_or_else(|| bad("argument 'pitch' must be a number"))?;
    let width = render_dimension(args, "width")?;
    let height = render_dimension(args, "height")?;
    let camera = CameraSpec::new(camera_pos, yaw, pitch);
    camera.validate().map_err(bad)?;
    Ok((camera, width, height))
}

#[cfg(feature = "render")]
fn render_dimension(args: &Value, name: &str) -> Result<u32, HarnessError> {
    let Some(value) = args.get(name) else {
        return Ok(512);
    };
    let dimension = value.as_u64().ok_or_else(|| {
        bad(format!(
            "argument '{name}' must be an integer in [16, 2048]"
        ))
    })?;
    if !(16..=2048).contains(&dimension) {
        return Err(bad(format!(
            "argument '{name}' must be in [16, 2048], got {dimension}"
        )));
    }
    Ok(dimension as u32)
}

#[cfg(feature = "render")]
fn render_snapshot(world: &SharedWorld) -> (RenderScene, usize) {
    let guard = world
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let scene = RenderScene::from_map(&guard.composite());
    let blocks = scene.len();
    (scene, blocks)
}

#[cfg(feature = "render")]
fn report_render_error(io: &dyn HarnessIo, message: &str) {
    io.on_tool_result("render", &json!({"error": message}));
}

#[cfg(feature = "render")]
fn make_render_tool(world: &SharedWorld, io: &Arc<dyn HarnessIo>) -> DynamicTool {
    let world = world.clone();
    let io = io.clone();
    DynamicTool::new_with_context(
        ToolName::new("render").expect("static tool name is valid"),
        "Render the current composite world as a PNG image from the given viewpoint, for visual verification. camera_pos is [x,y,z]; yaw 0 faces -Z and increases counter-clockwise from above; pitch is elevation in [-90,90] (positive looks up). Uses the selected resource pack when available, otherwise flat-colour cubes. Optional width/height (default 512, range 16..=2048).",
        obj(json!({
            "camera_pos": pos_schema("Camera position [x,y,z]"),
            "yaw": {"type": "number", "description": "Yaw in degrees; 0 faces -Z, 90 faces -X, 180 faces +Z"},
            "pitch": {"type": "number", "minimum": -90, "maximum": 90, "description": "Pitch/elevation in degrees, positive looks up"},
            "width": {"type": "integer", "minimum": 16, "maximum": 2048},
            "height": {"type": "integer", "minimum": 16, "maximum": 2048},
        }), &["camera_pos", "yaw", "pitch"]),
        move |_context, args| {
            let world = world.clone();
            let io = io.clone();
            Box::pin(async move {
                io.on_tool_call("render", &args);
                let (camera, width, height) = match render_args(&args) {
                    Ok(render_args) => render_args,
                    Err(error) => {
                        report_render_error(io.as_ref(), &error.0);
                        return Err(ToolExecutionError::invalid_args(error.0));
                    }
                };
                let (scene, blocks) = render_snapshot(&world);
                if blocks == 0 {
                    let message = "render scene contains no blocks";
                    report_render_error(io.as_ref(), message);
                    return Err(ToolExecutionError::other(message.to_string()));
                }
                let camera_pos = camera.position;
                let yaw = camera.yaw_degrees;
                let pitch = camera.pitch_degrees;
                let pack = io.resource_pack();
                let png = match tokio::task::spawn_blocking(move || {
                    blocksmith_render::render_to_png_with_pack(&scene, &camera, width, height, pack.as_deref())
                })
                .await
                {
                    Ok(Ok(png)) => png,
                    Ok(Err(message)) => {
                        report_render_error(io.as_ref(), &message);
                        return Err(ToolExecutionError::other(message));
                    }
                    Err(error) => {
                        let message = format!("render task failed: {error}");
                        report_render_error(io.as_ref(), &message);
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

/// The canonical harness tool names, in registration order. `render`
/// is included only with the `render` feature.
pub fn tool_names() -> Vec<&'static str> {
    #[allow(unused_mut)]
    let mut names = vec![
        "request_feedback",
        "inspect",
        "bounds",
        "count",
        "find",
        "search_blocks",
        "describe_block",
        "layer_create",
        "layer_delete",
        "layer_set_enabled",
        "layer_select",
        "layer_list",
        "clear_layer",
        "copy_layer",
        "place",
        "fill",
        "replace",
        "fill_weighted",
        "replace_weighted",
        "shell",
        "hollow_shell",
        "outline",
        "line",
        "slope",
        "ball",
        "cylinder",
        "cone",
        "torus",
        "copy",
        "move",
        "mirror",
        "rotate",
        "clear",
        "paste",
        "export_litematic",
        "validate",
        "undo",
    ];
    #[cfg(feature = "render")]
    names.push("render");
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{IoFuture, NullIo, SessionCancellation};
    use crate::litematic_io::RegionSelector;

    struct FeedbackTestIo {
        response: Mutex<Option<tokio::sync::oneshot::Receiver<String>>>,
        cancellation: SessionCancellation,
    }

    impl FeedbackTestIo {
        fn new() -> (Self, tokio::sync::oneshot::Sender<String>) {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            (
                Self {
                    response: Mutex::new(Some(receiver)),
                    cancellation: SessionCancellation::default(),
                },
                sender,
            )
        }
    }

    impl HarnessIo for FeedbackTestIo {
        fn on_tool_call(&self, _tool: &str, _args: &Value) {}
        fn on_tool_result(&self, _tool: &str, _result: &Value) {}
        fn on_assistant_text(&self, _text: &str) {}
        fn read_line(&self, _prompt: &str) -> Option<String> {
            None
        }
        fn request_feedback(&self, _question: &str) -> IoFuture<'_, Option<String>> {
            let receiver = self.response.lock().unwrap().take();
            Box::pin(async move {
                match receiver {
                    Some(receiver) => receiver.await.ok(),
                    None => None,
                }
            })
        }
        fn cancel_session(&self) {
            self.cancellation.cancel();
        }
        fn session_cancelled(&self) -> IoFuture<'_, ()> {
            self.cancellation.cancelled()
        }
    }

    #[test]
    fn every_named_tool_is_registered_once() {
        let world = shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(NullIo::default());
        let tools = all_tools(&world, &io);
        let names: Vec<String> = tools
            .iter()
            .map(|t| t.name().as_str().to_string())
            .collect();
        assert_eq!(names.len(), tool_names().len());
        for expected in tool_names() {
            assert!(
                names.iter().any(|n| n == expected),
                "missing tool {expected}"
            );
        }
        #[cfg(feature = "render")]
        assert!(names.iter().any(|name| name == "render"));
        #[cfg(not(feature = "render"))]
        assert!(!names.iter().any(|name| name == "render"));
    }

    #[tokio::test]
    async fn catalog_tools_search_describe_and_leave_world_unchanged() {
        let world = shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(NullIo::default());
        let tools = all_tools(&world, &io);
        let before = world.lock().unwrap().bounds_tool();

        let search = tools
            .iter()
            .find(|tool| tool.name().as_str() == "search_blocks")
            .unwrap();
        let result = search
            .run(json!({"pattern": "minecraft:oak_stairs", "limit": 10}))
            .await
            .unwrap();
        let content = format!("{:?}", result.as_content());
        assert!(content.contains("oak_stairs"), "{content}");
        assert!(content.contains("total"), "{content}");

        let describe = tools
            .iter()
            .find(|tool| tool.name().as_str() == "describe_block")
            .unwrap();
        let result = describe.run(json!({"id": "oak_stairs"})).await.unwrap();
        let content = format!("{:?}", result.as_content());
        assert!(content.contains("variants"), "{content}");
        assert!(content.contains("facing"), "{content}");
        assert!(content.contains("north"), "{content}");

        assert!(search
            .run(json!({"pattern": "oak_*", "limit": 101}))
            .await
            .is_err());
        assert!(describe
            .run(json!({"id": "oak_stairs[facing=north]"}))
            .await
            .is_err());
        assert_eq!(world.lock().unwrap().bounds_tool(), before);
    }

    #[tokio::test]
    async fn request_feedback_waits_then_returns_the_user_response() {
        let (io_state, response_sender) = FeedbackTestIo::new();
        let io_state = Arc::new(io_state);
        let io: Arc<dyn HarnessIo> = io_state.clone();
        let tool = make_feedback_tool(&io);
        let task = tokio::spawn(async move {
            tool.run(json!({"question": "Which entrance should face the path?"}))
                .await
        });

        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        response_sender
            .send("Face the entrance east.".to_string())
            .unwrap();

        let output = task.await.unwrap().unwrap();
        let content = format!("{:?}", output.as_content());
        assert!(content.contains("feedback"), "{content}");
        assert!(content.contains("Face the entrance east."), "{content}");
    }

    #[tokio::test]
    async fn request_feedback_input_closure_cancels_the_session() {
        let (io_state, response_sender) = FeedbackTestIo::new();
        let io_state = Arc::new(io_state);
        let io: Arc<dyn HarnessIo> = io_state.clone();
        let tool = make_feedback_tool(&io);
        drop(response_sender);

        let result = tool
            .run(json!({"question": "Which style do you prefer?"}))
            .await;

        assert!(result.is_err());
        io_state.session_cancelled().await;
    }

    #[test]
    fn feedback_questions_must_be_nonempty_and_bounded() {
        assert!(feedback_question(&json!({"question": "  "})).is_err());
        assert!(feedback_question(&json!({
            "question": "x".repeat(MAX_FEEDBACK_BYTES + 1)
        }))
        .is_err());
        assert_eq!(
            feedback_question(&json!({"question": "  Which side?  "})).unwrap(),
            "Which side?"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_arguments_validate_dimensions_and_camera() {
        let valid = json!({"camera_pos": [0, 3, 8], "yaw": 0, "pitch": -20});
        let (camera, width, height) = render_args(&valid).unwrap();
        assert_eq!(camera.position, [0, 3, 8]);
        assert_eq!((width, height), (512, 512));

        for invalid in [
            json!({"camera_pos": [0, 3, 8], "yaw": 0, "pitch": 0, "width": null}),
            json!({"camera_pos": [0, 3, 8], "yaw": 0, "pitch": 0, "width": "512"}),
            json!({"camera_pos": [0, 3, 8], "yaw": 0, "pitch": 0, "width": -1}),
            json!({"camera_pos": [0, 3, 8], "yaw": 0, "pitch": 0, "width": 15}),
            json!({"camera_pos": [0, 3, 8], "yaw": 0, "pitch": 0, "height": 2049}),
            json!({"camera_pos": [0, 3, 8], "yaw": 0, "pitch": 91}),
            json!({"camera_pos": [0, 3, 8], "yaw": "north", "pitch": 0}),
        ] {
            assert!(render_args(&invalid).is_err(), "accepted {invalid}");
        }

        let (camera, width, height) = render_args(&json!({
            "camera_pos": [0, 3, 8], "yaw": 0, "pitch": 0,
            "width": 16, "height": 2048
        }))
        .unwrap();
        assert_eq!(camera.position, [0, 3, 8]);
        assert_eq!((width, height), (16, 2048));
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_snapshot_uses_only_enabled_composite_layers() {
        let mut world = World::new();
        world.place("stone", [0, 0, 0]).unwrap();
        world.layer_create("l1").unwrap();
        world.layer_select("l1").unwrap();
        world.place("dirt", [0, 0, 0]).unwrap();
        world.place("glass", [1, 0, 0]).unwrap();
        let world = shared_world(world);

        let (scene, blocks) = render_snapshot(&world);
        assert_eq!(blocks, 2);
        assert_eq!(scene.len(), 2);
        assert_eq!(
            scene
                .voxels
                .iter()
                .find(|voxel| voxel.pos == [0, 0, 0])
                .unwrap()
                .block,
            "minecraft:dirt"
        );

        world
            .lock()
            .unwrap()
            .layer_set_enabled("l1", false)
            .unwrap();
        let (scene, blocks) = render_snapshot(&world);
        assert_eq!(blocks, 1);
        assert_eq!(scene.voxels[0].block, "minecraft:stone");
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_errors_are_reported_through_io() {
        #[derive(Default)]
        struct RecordingIo(Mutex<Option<Value>>);

        impl HarnessIo for RecordingIo {
            fn on_tool_call(&self, _tool: &str, _args: &Value) {}
            fn on_tool_result(&self, _tool: &str, result: &Value) {
                *self.0.lock().unwrap() = Some(result.clone());
            }
            fn on_assistant_text(&self, _text: &str) {}
            fn read_line(&self, _prompt: &str) -> Option<String> {
                None
            }
            fn request_feedback(&self, _question: &str) -> IoFuture<'_, Option<String>> {
                Box::pin(async { None })
            }
            fn cancel_session(&self) {}
            fn session_cancelled(&self) -> IoFuture<'_, ()> {
                Box::pin(std::future::pending())
            }
        }

        let io = RecordingIo::default();
        report_render_error(&io, "invalid render dimensions");
        assert_eq!(
            io.0.lock().unwrap().as_ref(),
            Some(&json!({"error": "invalid render dimensions"}))
        );
    }

    #[cfg(feature = "render")]
    #[tokio::test]
    async fn render_tool_rejects_empty_and_disabled_only_composites() {
        #[derive(Default)]
        struct RecordingIo(Mutex<Option<Value>>);

        impl HarnessIo for RecordingIo {
            fn on_tool_call(&self, _tool: &str, _args: &Value) {}
            fn on_tool_result(&self, _tool: &str, result: &Value) {
                *self.0.lock().unwrap() = Some(result.clone());
            }
            fn on_assistant_text(&self, _text: &str) {}
            fn read_line(&self, _prompt: &str) -> Option<String> {
                None
            }
            fn request_feedback(&self, _question: &str) -> IoFuture<'_, Option<String>> {
                Box::pin(async { None })
            }
            fn cancel_session(&self) {}
            fn session_cancelled(&self) -> IoFuture<'_, ()> {
                Box::pin(std::future::pending())
            }
        }

        let empty_world = World::new();
        let mut disabled_layer_world = World::new();
        disabled_layer_world.layer_create("l1").unwrap();
        disabled_layer_world.layer_select("l1").unwrap();
        disabled_layer_world.place("stone", [0, 0, 0]).unwrap();
        disabled_layer_world.layer_set_enabled("l1", false).unwrap();

        for world in [empty_world, disabled_layer_world] {
            let world = shared_world(world);
            let io_state = Arc::new(RecordingIo::default());
            let io: Arc<dyn HarnessIo> = io_state.clone();
            let tool = make_render_tool(&world, &io);
            let result = tool
                .run(json!({"camera_pos": [0, 3, 6], "yaw": 0, "pitch": -20}))
                .await;

            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("expected render to reject an empty composite"),
            };
            assert!(
                error
                    .to_string()
                    .contains("render scene contains no blocks"),
                "{error}"
            );
            assert_eq!(
                io_state.0.lock().unwrap().as_ref(),
                Some(&json!({"error": "render scene contains no blocks"}))
            );
        }

        let world = shared_world(World::new());
        let io_state = Arc::new(RecordingIo::default());
        let io: Arc<dyn HarnessIo> = io_state.clone();
        let tool = make_render_tool(&world, &io);
        let result = tool.run(json!({"camera_pos": [0, 3, 6], "yaw": 0})).await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("expected missing pitch to be rejected"),
        };
        assert!(error
            .to_string()
            .contains("argument 'pitch' must be a number"));
        assert_eq!(
            io_state.0.lock().unwrap().as_ref(),
            Some(&json!({"error": "argument 'pitch' must be a number"}))
        );
    }

    #[cfg(feature = "render")]
    #[tokio::test]
    #[ignore = "needs a GPU/wgpu adapter"]
    async fn render_tool_returns_json_summary_and_png_image() {
        let mut world = World::new();
        world.place("stone", [0, 0, 0]).unwrap();
        let world = shared_world(world);
        let io: Arc<dyn HarnessIo> = Arc::new(NullIo::default());
        let tool = make_render_tool(&world, &io);

        let output = tool
            .run(json!({
                "camera_pos": [0, 3, 6],
                "yaw": 0,
                "pitch": -25,
                "width": 64,
                "height": 64
            }))
            .await
            .unwrap();

        let contents = output.as_content();
        assert_eq!(contents.len(), 2);
        let summary = match &contents[0] {
            ToolResultContent::Text(text) => serde_json::from_str::<Value>(&text.text).unwrap(),
            other => panic!("expected text summary, got {other:?}"),
        };
        assert_eq!(summary["blocks"], 1);
        assert_eq!(summary["width"], 64);
        assert_eq!(summary["height"], 64);
        let image = match &contents[1] {
            ToolResultContent::Image(image) => image,
            other => panic!("expected PNG image, got {other:?}"),
        };
        assert_eq!(image.media_type, Some(ImageMediaType::PNG));
        let png = match &image.data {
            DocumentSourceKind::Raw(png) => png,
            _ => panic!("expected raw PNG bytes"),
        };
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn region_selector_parses_name_and_index() {
        assert_eq!(
            region_selector_from_json(&json!("main")).unwrap(),
            Some(RegionSelector::Name("main".into()))
        );
        assert_eq!(
            region_selector_from_json(&json!(1)).unwrap(),
            Some(RegionSelector::Index(1))
        );
        assert_eq!(region_selector_from_json(&Value::Null).unwrap(), None);
    }
}
