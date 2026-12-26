//! Ordered, protocol-independent tool definitions for [`World`].
//!
//! Argument *schemas* use small grammar-friendly shapes (position tuples,
//! bounded enums in descriptions). Block ids and optional state properties
//! use a compact string form; the world canonicalizes it and validates every
//! base id against `blocks.json` at execution time.

use crate::litematic_io::{write_litematic_bytes, SnapshotLayout};
use crate::world::{
    region_selector_from_json, AffectedPositions, Axis, HarnessError, Pos, World, MAX_FILL,
    MAX_SHAPE,
};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

type Handler =
    Arc<dyn Fn(&mut World, &Value) -> Result<Value, HarnessError> + Send + Sync + 'static>;

/// A tool definition independent of any agent or protocol runtime.
#[derive(Clone)]
pub struct WorldTool {
    name: &'static str,
    description: String,
    schema: Value,
    handler: Handler,
}

/// The result of executing a world tool, including optional bounded change data.
pub struct ToolExecution {
    pub result: Result<Value, HarnessError>,
    pub affected_positions: Option<AffectedPositions>,
}

impl WorldTool {
    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn schema(&self) -> &Value {
        &self.schema
    }

    pub fn execute(
        &self,
        world: &mut World,
        args: &Value,
        capture_limit: Option<usize>,
    ) -> ToolExecution {
        if let Some(limit) = capture_limit {
            world.begin_position_capture(limit);
        }
        let result = (self.handler)(world, args);
        let affected_positions = capture_limit.and_then(|_| world.finish_position_capture());
        ToolExecution {
            result,
            affected_positions,
        }
    }
}

fn make_tool(
    name: &'static str,
    description: impl Into<String>,
    schema: Value,
    handler: impl Fn(&mut World, &Value) -> Result<Value, HarnessError> + Send + Sync + 'static,
) -> WorldTool {
    WorldTool {
        name,
        description: description.into(),
        schema,
        handler: Arc::new(handler),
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

fn bytes_at(args: &Value, key: &str) -> Result<Vec<u8>, HarnessError> {
    let encoded = str_at(args, key)?;
    STANDARD
        .decode(encoded)
        .map_err(|error| bad(format!("argument '{key}' must be valid base64: {error}")))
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

/// Return all shared world tools in their established registration order.
pub fn world_tools() -> Vec<WorldTool> {
    world_tools_with_limits(MAX_FILL, MAX_SHAPE)
}

/// Return shared tools whose limit descriptions match the supplied world policy.
pub fn world_tools_with_limits(max_fill_blocks: i64, max_shape_blocks: i64) -> Vec<WorldTool> {
    let mut tools = Vec::new();

    tools.push(make_tool("inspect",
        "Report what is in a region of the composite world: block counts, a few sample blocks, and occupied bounds. Omit the region for the whole world.",
        obj(region_props(), &[]),
        |w, a| w.inspect(opt_region(a)?)));

    tools.push(make_tool("bounds",
        "Current occupied extent of the composite world as [x0,y0,z0,x1,y1,z1], or null when empty.",
        obj(json!({}), &[]),
        |w, _a| Ok(w.bounds_tool())));

    tools.push(make_tool(
        "count",
        "Count blocks matching an id and any supplied state properties in the composite world. Omitting properties matches all states of that id.",
        obj(
            json!({"block": block_schema("Block id, e.g. stone")}),
            &["block"],
        ),
        |w, a| w.count(&str_at(a, "block")?),
    ));

    tools.push(make_tool("find",
        "List positions (up to 256, plus total and a truncated flag) of every block matching the block id and any supplied state properties inside a region of the composite.",
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("block".into(),
                block_schema("Block id, e.g. oak_log"));
            p
        }, &["block"]),
        |w, a| w.find(&str_at(a, "block")?, opt_region(a)?)));

    tools.push(make_tool(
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

    tools.push(make_tool("layer_create",
        "Create an empty enabled layer on top of the stack. Name must be l1..l8 (max 8 layers besides default).",
        obj(json!({"name": {"type": "string", "enum": ["l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.layer_create(&str_at(a, "name")?)));

    tools.push(make_tool("layer_delete",
        "Remove a layer and all its blocks. The default layer cannot be deleted.",
        obj(json!({"name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.layer_delete(&str_at(a, "name")?)));

    tools.push(make_tool("layer_set_enabled",
        "Toggle a layer's visibility in the composite. Disabled layers keep their blocks but are hidden; build tools cannot write to a disabled active layer. Default is always enabled.",
        obj(json!({
            "name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]},
            "enabled": {"type": "boolean"},
        }), &["name", "enabled"]),
        |w, a| w.layer_set_enabled(&str_at(a, "name")?, bool_at(a, "enabled", true))));

    tools.push(make_tool("layer_select",
        "Select the active layer that build tools write to (default: default).",
        obj(json!({"name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.layer_select(&str_at(a, "name")?)));

    tools.push(make_tool(
        "layer_list",
        "List layers in stack order with enabled flags and per-layer block counts.",
        obj(json!({}), &[]),
        |w, _a| Ok(w.layer_list()),
    ));

    tools.push(make_tool("clear_layer",
        "Remove every block from a layer but keep the layer itself.",
        obj(json!({"name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]}}), &["name"]),
        |w, a| w.clear_layer(&str_at(a, "name")?)));

    tools.push(make_tool("copy_layer",
        "Duplicate a layer's blocks into a new layer on top of the stack (a snapshot; later edits to the source do not affect it).",
        obj(json!({
            "name": {"type": "string", "enum": ["default","l1","l2","l3","l4","l5","l6","l7","l8"]},
            "new_name": {"type": "string", "enum": ["l1","l2","l3","l4","l5","l6","l7","l8"]},
        }), &["name", "new_name"]),
        |w, a| w.copy_layer(&str_at(a, "name")?, &str_at(a, "new_name")?)));

    tools.push(make_tool(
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

    tools.push(make_tool("fill",
        &format!("Fill an axis-aligned box with one block. Volume must be at most {max_fill_blocks}; split larger fills."),
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("block".into(), block_schema("Block id, e.g. stone"));
            p
        }, &["block", "from_pos", "to_pos"]),
        |w, a| w.fill(&str_at(a, "block")?, pos_at(a, "from_pos")?, pos_at(a, "to_pos")?)));

    tools.push(make_tool("replace",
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

    tools.push(make_tool("fill_weighted",
        &format!("Fill a box (volume at most {max_fill_blocks}) with a deterministic weighted-random mix. Same seed+palette+region always gives the same pattern. Returns per-block counts."),
        obj({
            let mut p = region_props();
            let o = p.as_object_mut().unwrap();
            o.insert("palette".into(), palette_schema());
            o.insert("seed".into(), json!({"type": "integer", "description": "Optional seed (default 0)"}));
            p
        }, &["palette", "from_pos", "to_pos"]),
        |w, a| w.fill_weighted(&palette_at(a)?, pos_at(a, "from_pos")?, pos_at(a, "to_pos")?, opt_i64_at(a, "seed"))));

    tools.push(make_tool("replace_weighted",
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
        tools.push(make_tool(name,
            &format!("{desc} Volume (whole box) must be at most {max_fill_blocks}."),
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
        "outline",
        &format!("Only the 12 edges of a box. Volume must be at most {max_fill_blocks}."),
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

    tools.push(make_tool("slope",
        &format!("Fill a ramp/wedge between two positions. direction is the axis along which height progresses (\"x\" or \"z\" for roofs: height interpolates from from.y to to.y). Volume at most {max_fill_blocks}."),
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
    tools.push(make_tool("ball",
        &format!("Place all blocks whose distance from center is between inner_radius and outer_radius (squared-distance comparison). inner_radius=0 is a solid ball; radii in [0,16]. At most {max_shape_blocks} blocks per call."),
        obj(json!({
            "block": block_schema("Ball block id"),
            "center": pos_schema("Ball centre [x,y,z]"),
            "inner_radius": {"type": "integer", "minimum": 0, "maximum": 16},
            "outer_radius": {"type": "integer", "minimum": 0, "maximum": 16},
        }), &["block", "center", "inner_radius", "outer_radius"]),
        |w, a| w.ball(&str_at(a, "block")?, pos_at(a, "center")?, i32_at(a, "inner_radius")?, i32_at(a, "outer_radius")?)));

    tools.push(make_tool("cylinder",
        &format!("Solid cylinder: base disk perpendicular to axis at center, extending height blocks along axis. axis is a non-zero direction vector (only its direction matters), radius in [1,16], height in [1,32]. At most {max_shape_blocks} blocks per call."),
        obj(json!({
            "block": block_schema("Cylinder block id"),
            "center": pos_schema("Base disk centre [x,y,z]"),
            "axis": pos_schema("Direction vector [dx,dy,dz], e.g. [0,1,0] for a vertical column"),
            "radius": {"type": "integer", "minimum": 1, "maximum": 16},
            "height": {"type": "integer", "minimum": 1, "maximum": 32},
        }), &["block", "center", "axis", "radius", "height"]),
        |w, a| w.cylinder(&str_at(a, "block")?, pos_at(a, "center")?, pos_at(a, "axis")?, i32_at(a, "radius")?, i32_at(a, "height")?)));

    tools.push(make_tool("cone",
        &format!("Solid cone with apex at center, extending height blocks along axis, radius growing linearly to base_radius at the far end. axis is a non-zero direction vector (only its direction matters), base_radius in [1,16], height in [1,32]. At most {max_shape_blocks} blocks per call."),
        obj(json!({
            "block": block_schema("Cone block id"),
            "center": pos_schema("Apex centre [x,y,z]"),
            "axis": pos_schema("Direction vector [dx,dy,dz], e.g. [0,1,0] for a cone rising upward"),
            "base_radius": {"type": "integer", "minimum": 1, "maximum": 16},
            "height": {"type": "integer", "minimum": 1, "maximum": 32},
        }), &["block", "center", "axis", "base_radius", "height"]),
        |w, a| w.cone(&str_at(a, "block")?, pos_at(a, "center")?, pos_at(a, "axis")?, i32_at(a, "base_radius")?, i32_at(a, "height")?)));

    tools.push(make_tool("torus",
        &format!("Ring (donut) in the plane through center normal to axis: blocks at distance major_radius from the axis with a circular cross-section of minor_radius. axis is a non-zero direction vector (only its direction matters), radii in [1,16]. At most {max_shape_blocks} blocks per call."),
        obj(json!({
            "block": block_schema("Torus block id"),
            "center": pos_schema("Torus centre [x,y,z]"),
            "axis": pos_schema("Direction vector out of the donut hole [dx,dy,dz], e.g. [0,1,0] for a flat ring"),
            "major_radius": {"type": "integer", "minimum": 1, "maximum": 16},
            "minor_radius": {"type": "integer", "minimum": 1, "maximum": 16},
        }), &["block", "center", "axis", "major_radius", "minor_radius"]),
        |w, a| w.torus(&str_at(a, "block")?, pos_at(a, "center")?, pos_at(a, "axis")?, i32_at(a, "major_radius")?, i32_at(a, "minor_radius")?)));

    tools.push(make_tool("copy",
        "Duplicate the active layer's blocks in a region, translating so the region's min corner lands at dest_pos.",
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("dest_pos".into(), pos_schema("Destination for the region min corner [x,y,z]"));
            p
        }, &["from_pos", "to_pos", "dest_pos"]),
        |w, a| w.copy((pos_at(a, "from_pos")?, pos_at(a, "to_pos")?), pos_at(a, "dest_pos")?)));

    tools.push(make_tool("move",
        "Copy then clear, atomically: remove the active layer's blocks in a region and place them with the region min corner at dest_pos.",
        obj({
            let mut p = region_props();
            p.as_object_mut().unwrap().insert("dest_pos".into(), pos_schema("Destination for the region min corner [x,y,z]"));
            p
        }, &["from_pos", "to_pos", "dest_pos"]),
        |w, a| w.move_region((pos_at(a, "from_pos")?, pos_at(a, "to_pos")?), pos_at(a, "dest_pos")?)));

    tools.push(make_tool("mirror",
        "Reflect the active layer across an axis-aligned plane at plane_pos (originals kept; other layers untouched).",
        obj(json!({
            "axis": {"type": "string", "enum": ["x","y","z"]},
            "plane_pos": {"type": "integer", "description": "Coordinate of the mirror plane along axis"},
        }), &["axis", "plane_pos"]),
        |w, a| w.mirror(axis_at(a, "axis")?, i32_at(a, "plane_pos")?)));

    tools.push(make_tool("rotate",
        "Rotate the whole active layer around an axis through pivot (right-hand rule). degrees is 90, 180, or 270.",
        obj(json!({
            "degrees": {"type": "integer", "enum": [90, 180, 270]},
            "axis": {"type": "string", "enum": ["x","y","z"]},
            "pivot": pos_schema("Pivot point [x,y,z]"),
        }), &["degrees", "axis", "pivot"]),
        |w, a| w.rotate(i32_at(a, "degrees")?, axis_at(a, "axis")?, pos_at(a, "pivot")?)));

    tools.push(make_tool(
        "clear",
        "Remove all blocks of the active layer in a region.",
        obj(region_props(), &["from_pos", "to_pos"]),
        |w, a| w.clear(pos_at(a, "from_pos")?, pos_at(a, "to_pos")?),
    ));

    tools.push(make_tool(
        "save",
        "Save the enabled-layer composite inside an inclusive region to a named schematic in this session. Saving the same name replaces that entry.",
        obj(
            {
                let mut p = region_props();
                p.as_object_mut()
                    .unwrap()
                    .insert("name".into(), json!({"type": "string", "description": "Name to use with load"}));
                p
            },
            &["name", "from_pos", "to_pos"],
        ),
        |w, a| {
            w.save_region(
                &str_at(a, "name")?,
                pos_at(a, "from_pos")?,
                pos_at(a, "to_pos")?,
            )
        },
    ));

    tools.push(make_tool(
        "load",
        "Load a named schematic saved in this session into the active layer. The saved region's min corner lands at dest_pos; a saved schematic can be loaded repeatedly.",
        obj(
            json!({
                "name": {"type": "string", "description": "Name passed to save"},
                "dest_pos": pos_schema("Destination for the saved region's min corner [x,y,z]"),
            }),
            &["name", "dest_pos"],
        ),
        |w, a| w.load_region(&str_at(a, "name")?, pos_at(a, "dest_pos")?),
    ));

    tools.push(make_tool("paste",
        "Insert an in-memory .litematic sub-schematic into the active layer. schematic_base64 is the standard base64 encoding of the file bytes. Optional mirror (x/y/z) and rotate (0/90/180/270 about vertical) apply within the schematic's local box first; then its min corner lands at dest_pos. region selects one region by name (string) or zero-based index (integer); omit for all regions.",
        obj(json!({
            "schematic_base64": {"type": "string", "contentEncoding": "base64", "description": "The complete .litematic file contents encoded as base64"},
            "dest_pos": pos_schema("Destination for the schematic min corner [x,y,z]"),
            "mirror": {"type": ["string","null"], "enum": ["x","y","z", null]},
            "rotate": {"type": "integer", "enum": [0, 90, 180, 270]},
            "region": {"description": "Region name (string) or zero-based index (integer); omit for all"},
        }), &["schematic_base64", "dest_pos"]),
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
            w.paste_bytes(
                &bytes_at(a, "schematic_base64")?,
                pos_at(a, "dest_pos")?,
                mirror,
                rotate,
                region,
            )
        }));

    tools.push(make_tool("export_litematic",
        "Serialize the composite world to an in-memory .litematic binary and return its base64 encoding. Call this last, once the build is finished and validate() passes.",
        obj(json!({"name": {"type": "string", "description": "Schematic name embedded in the binary"}}), &["name"]),
        |w, a| {
            let name = str_at(a, "name")?;
            if name.trim().is_empty() {
                return Err(bad("name must not be empty"));
            }
            let composite = w.composite();
            let blocks = composite.len();
            let Some((layout, bounds)) =
                SnapshotLayout::try_from_blocks(composite).map_err(bad)?
            else {
                return Err(bad("cannot export an empty world; place some blocks first"));
            };
            let bytes = write_litematic_bytes(&name, &layout).map_err(bad)?;
            Ok(json!({
                "tool": "export_litematic",
                "name": name,
                "blocks": blocks,
                "bounds": bounds,
                "schematic_base64": STANDARD.encode(bytes),
            }))
        }));

    tools.push(make_tool("validate",
        "Check every layer for blocks outside world bounds and invalid IDs. Returns {ok, errors, warnings}; barrier blocks in the composite produce warnings.",
        obj(json!({}), &[]),
        |w, _a| Ok(w.validate())));

    tools.push(make_tool(
        "undo",
        "Revert the most recent mutating tool call. Errors (does not crash) when history is empty.",
        obj(json!({}), &[]),
        |w, _a| w.undo(),
    ));

    tools
}

/// Canonical shared tool names in registration order.
pub fn world_tool_names() -> Vec<&'static str> {
    vec![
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
        "save",
        "load",
        "paste",
        "export_litematic",
        "validate",
        "undo",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_descriptions_use_the_supplied_world_limits() {
        let tools = world_tools_with_limits(123, 456);
        let fill = tools.iter().find(|tool| tool.name() == "fill").unwrap();
        let ball = tools.iter().find(|tool| tool.name() == "ball").unwrap();
        assert!(fill.description().contains("123"));
        assert!(ball.description().contains("456"));
    }

    #[test]
    fn failed_execution_finishes_position_capture() {
        let paste = world_tools()
            .into_iter()
            .find(|tool| tool.name() == "paste")
            .unwrap();
        let mut world = World::new();
        let result = paste.execute(
            &mut world,
            &json!({"schematic_base64": "not base64", "dest_pos": [0, 0, 0]}),
            Some(8),
        );

        assert!(result.result.is_err());
        world.place("stone", [1, 1, 1]).unwrap();
        assert!(world.finish_position_capture().is_none());
    }
}
