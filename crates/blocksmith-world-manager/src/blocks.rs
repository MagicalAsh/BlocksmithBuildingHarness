//! The curated Minecraft block-id list and block-state validation.
//!
//! [`blocks.json`](../blocks.json) at the crate root is the machine-readable
//! source of truth (sorted block objects with bare ids and state variants). It
//! is embedded at compile time so the harness binary is self-contained. At
//! runtime it is parsed once and reused for ID validation and catalog lookup.

use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

#[derive(Deserialize)]
struct BlockCatalogEntry {
    id: String,
    variants: BTreeMap<String, Vec<String>>,
}

/// Every bare block id shipped with the harness (embedded `blocks.json`).
pub static BLOCKS_JSON: &str = include_str!("../blocks.json");

const MAX_BLOCK_PATTERN_LENGTH: usize = 128;
pub const DEFAULT_BLOCK_SEARCH_LIMIT: usize = 50;
pub const MAX_BLOCK_SEARCH_LIMIT: usize = 100;

fn catalog() -> &'static [BlockCatalogEntry] {
    static CATALOG: OnceLock<Vec<BlockCatalogEntry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(BLOCKS_JSON)
            .expect("blocks.json must be a JSON array of block objects")
    })
}

fn canonical_set() -> &'static HashSet<String> {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| {
        catalog()
            .iter()
            .map(|entry| format!("minecraft:{}", entry.id))
            .collect()
    })
}

/// The full set of canonical (`minecraft:<id>`) block ids.
pub fn block_ids() -> &'static HashSet<String> {
    canonical_set()
}

/// Number of valid block ids.
pub fn block_count() -> usize {
    block_ids().len()
}

/// Search the embedded catalog by a whole-ID glob (`*` and `?`).
///
/// Results are sorted bare IDs. `cursor` is an offset into the complete
/// sorted match list; a next cursor is returned only when more results remain.
pub fn search_blocks(
    pattern: &str,
    limit: usize,
    cursor: usize,
) -> Result<(Vec<String>, usize, Option<usize>), String> {
    if limit == 0 || limit > MAX_BLOCK_SEARCH_LIMIT {
        return Err(format!(
            "limit must be between 1 and {MAX_BLOCK_SEARCH_LIMIT}"
        ));
    }
    let pattern = normalize_block_pattern(pattern)?;
    let mut matches: Vec<&str> = catalog()
        .iter()
        .map(|entry| entry.id.as_str())
        .filter(|id| glob_matches(&pattern, id))
        .collect();
    matches.sort_unstable();

    let total = matches.len();
    if cursor > total {
        return Err(format!(
            "cursor {cursor} is past the end of the {total} matching blocks"
        ));
    }
    let end = cursor.saturating_add(limit).min(total);
    let blocks = matches[cursor..end]
        .iter()
        .map(|id| (*id).to_string())
        .collect();
    let next_cursor = (end < total).then_some(end);
    Ok((blocks, total, next_cursor))
}

/// Return the curated state-property values for one exact block ID.
///
/// Bare IDs and the `minecraft:` namespace are accepted. State-bearing IDs
/// are rejected because this is a catalog lookup, not a placed-state query.
pub fn describe_block(id: &str) -> Result<(String, BTreeMap<String, Vec<String>>), String> {
    let normalized = id.trim().to_ascii_lowercase();
    let bare = match normalized.split_once(':') {
        Some(("minecraft", bare)) => bare,
        Some((namespace, _)) => {
            return Err(format!(
                "unsupported namespace '{namespace}:' in block id '{id}'; use a plain id like 'stone'"
            ));
        }
        None => normalized.as_str(),
    };
    if bare.is_empty()
        || !bare
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!(
            "expected an exact block id without state properties: '{id}'"
        ));
    }
    let entry = catalog()
        .iter()
        .find(|entry| entry.id == bare)
        .ok_or_else(|| format!("unknown block id '{id}'"))?;
    Ok((entry.id.clone(), entry.variants.clone()))
}

fn normalize_block_pattern(pattern: &str) -> Result<String, String> {
    let normalized = pattern.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("pattern must not be empty".to_string());
    }
    if normalized.len() > MAX_BLOCK_PATTERN_LENGTH {
        return Err(format!(
            "pattern is too long (maximum {MAX_BLOCK_PATTERN_LENGTH} bytes)"
        ));
    }
    let bare = match normalized.split_once(':') {
        Some(("minecraft", bare)) => bare,
        Some((namespace, _)) => {
            return Err(format!(
                "unsupported namespace '{namespace}:' in block pattern; use bare IDs or 'minecraft:'"
            ));
        }
        None => normalized.as_str(),
    };
    if bare.is_empty()
        || !bare.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '*' || c == '?'
        })
    {
        return Err(
            "pattern may contain only letters, digits, underscores, '*' and '?'".to_string(),
        );
    }
    Ok(bare.to_string())
}

fn glob_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut pattern_index, mut value_index) = (0, 0);
    let mut star_index = None;
    let mut star_match_index = 0;

    while value_index < value.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == b'?' || pattern[pattern_index] == value[value_index])
        {
            pattern_index += 1;
            value_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star_index = Some(pattern_index);
            pattern_index += 1;
            star_match_index = value_index;
        } else if let Some(star) = star_index {
            pattern_index = star + 1;
            star_match_index += 1;
            value_index = star_match_index;
        } else {
            return false;
        }
    }
    pattern[pattern_index..].iter().all(|byte| *byte == b'*')
}

/// Normalise a user/model-supplied block to canonical `minecraft:<id>` form,
/// with sorted state properties, and validate its id against the curated list.
///
/// Accepts bare or namespaced ids and optional properties such as
/// `oak_stairs[facing=north,half=bottom]`. Property names and values are
/// syntax-checked, but their block-specific semantics are not curated here.
pub fn normalize_block(input: &str) -> Result<String, String> {
    let (canonical, properties) = parse_block_state(input)?;
    if !block_ids().contains(&canonical) {
        return Err(format!(
            "unknown block id '{input}'; use a common Minecraft block id (e.g. stone, oak_planks, glass)"
        ));
    }
    Ok(format_block_state(&canonical, &properties))
}

/// Return catalog-listed properties omitted from a parsed block state.
/// Blocks without curated property metadata do not produce warnings.
pub(crate) fn missing_block_properties(input: &str) -> Vec<String> {
    let Ok((canonical, properties)) = parse_block_state(input) else {
        return Vec::new();
    };
    let Some(id) = canonical.strip_prefix("minecraft:") else {
        return Vec::new();
    };
    let Some(entry) = catalog().iter().find(|entry| entry.id == id) else {
        return Vec::new();
    };

    entry
        .variants
        .keys()
        .filter(|property| !properties.contains_key(*property))
        .cloned()
        .collect()
}

/// Parse and canonicalize an id and its optional properties without checking
/// whether the id is in the harness's curated block list.
pub(crate) fn parse_block_state(input: &str) -> Result<(String, BTreeMap<String, String>), String> {
    const MAX_STATE_LENGTH: usize = 512;
    const MAX_PROPERTIES: usize = 32;
    const MAX_PROPERTY_PART_LENGTH: usize = 64;

    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("block id must not be empty".to_string());
    }
    if trimmed.len() > MAX_STATE_LENGTH {
        return Err(format!(
            "block state is too long (maximum {MAX_STATE_LENGTH} bytes)"
        ));
    }
    let (id, raw_properties) = match trimmed.split_once('[') {
        Some((id, raw)) => {
            let properties = raw
                .strip_suffix(']')
                .ok_or_else(|| format!("invalid block state '{input}': missing closing ']'"))?;
            if id.contains('[') || properties.chars().any(|c| matches!(c, '[' | ']')) {
                return Err(format!("invalid block state '{input}'"));
            }
            (id, Some(properties))
        }
        None if trimmed.contains(']') => return Err(format!("invalid block state '{input}'")),
        None => (trimmed.as_str(), None),
    };
    let bare = match id.split_once(':') {
        Some(("minecraft", bare)) => bare,
        Some((ns, _)) => {
            return Err(format!(
                "unsupported namespace '{ns}:' in block id '{input}'; use a plain id like 'stone'"
            ));
        }
        None => id,
    };
    if bare.is_empty()
        || !bare
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!("invalid block id '{input}'"));
    }

    let mut properties = BTreeMap::new();
    if let Some(raw_properties) = raw_properties.filter(|properties| !properties.is_empty()) {
        for property in raw_properties.split(',') {
            if properties.len() == MAX_PROPERTIES {
                return Err(format!(
                    "block state has more than {MAX_PROPERTIES} properties"
                ));
            }
            let (key, value) = property
                .split_once('=')
                .ok_or_else(|| format!("invalid block state property '{property}'"))?;
            if key.is_empty()
                || value.is_empty()
                || key.len() > MAX_PROPERTY_PART_LENGTH
                || value.len() > MAX_PROPERTY_PART_LENGTH
                || !valid_property_part(key)
                || !valid_property_part(value)
            {
                return Err(format!("invalid block state property '{property}'"));
            }
            if properties
                .insert(key.to_string(), value.to_string())
                .is_some()
            {
                return Err(format!("duplicate block state property '{key}'"));
            }
        }
    }

    Ok((format!("minecraft:{bare}"), properties))
}

fn valid_property_part(part: &str) -> bool {
    part.bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}

fn format_block_state(id: &str, properties: &BTreeMap<String, String>) -> String {
    if properties.is_empty() {
        id.to_string()
    } else {
        let properties = properties
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(",");
        format!("{id}[{properties}]")
    }
}

/// Whether `actual` has the same block id and includes every property in the
/// (possibly partial) query. An id-only query matches every state of that id.
pub fn block_matches_query(actual: &str, query: &str) -> bool {
    let Ok((actual_id, actual_properties)) = parse_block_state(actual) else {
        return false;
    };
    let Ok((query_id, query_properties)) = parse_block_state(query) else {
        return false;
    };
    actual_id == query_id
        && query_properties
            .iter()
            .all(|(key, value)| actual_properties.get(key) == Some(value))
}

/// Transform supported directional properties in the same order as a block
/// transform: mirror first, then a right-hand-rule quarter-turn rotation.
/// `axis` values are X=0, Y=1, Z=2. Unsupported orientations fail rather than
/// silently preserving a state that no longer describes the transformed block.
pub(crate) fn transform_block_state(
    input: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    degrees: i32,
) -> Result<String, String> {
    let (id, properties) = parse_block_state(input)?;
    if mirror_axis.is_some_and(|axis| axis > 2) || rotate_axis.is_some_and(|axis| axis > 2) {
        return Err("invalid block-state transform axis".to_string());
    }
    if !matches!(degrees.rem_euclid(360), 0 | 90 | 180 | 270) {
        return Err(format!(
            "unsupported block-state rotation: {degrees} degrees"
        ));
    }
    let turns = degrees.rem_euclid(360) / 90;
    if turns != 0 && rotate_axis.is_none() {
        return Err("a block-state rotation axis is required for a non-zero turn".into());
    }
    if mirror_axis.is_none() && turns == 0 {
        return Ok(format_block_state(&id, &properties));
    }

    let mut transformed = BTreeMap::new();
    for (key, value) in properties {
        let new_key = direction_vector(&key)
            .map(|direction| {
                direction_name(transform_direction(
                    direction,
                    mirror_axis,
                    rotate_axis,
                    turns,
                ))
            })
            .flatten()
            .map(str::to_string)
            .unwrap_or_else(|| key.clone());
        let new_value = match key.as_str() {
            "facing" => {
                if rotate_axis.is_some_and(|axis| axis != 1) && turns != 0 {
                    return Err(
                        "cannot safely rotate a block's facing property around X or Z".into(),
                    );
                }
                transform_direction_value(&value, mirror_axis, rotate_axis, turns)?
            }
            "vertical_direction" => {
                transform_direction_value(&value, mirror_axis, rotate_axis, turns)?
            }
            "orientation" => transform_orientation(&value, mirror_axis, rotate_axis, turns)?,
            "axis" => transform_axis_value(&value, mirror_axis, rotate_axis, turns)?,
            "rotation" => transform_rotation_value(&value, mirror_axis, rotate_axis, turns)?,
            "shape" => transform_shape_value(&value, mirror_axis, rotate_axis, turns)?,
            "half" | "type" if matches!(value.as_str(), "top" | "bottom" | "upper" | "lower") => {
                transform_half_value(&value, mirror_axis, rotate_axis, turns)?
            }
            "hinge" if matches!(value.as_str(), "left" | "right") => {
                if rotate_axis.is_some_and(|axis| axis != 1) && turns != 0 {
                    return Err(format!(
                        "cannot safely rotate block state property {key} with a non-vertical quarter turn"
                    ));
                }
                if mirror_axis.is_some_and(|axis| axis != 1) {
                    swap_left_right(&value)
                } else {
                    value.clone()
                }
            }
            "face" => transform_face_value(&value, mirror_axis, rotate_axis, turns)?,
            _ => value.clone(),
        };
        if transformed.insert(new_key.clone(), new_value).is_some() {
            return Err(format!(
                "block-state transform maps multiple properties to '{new_key}'"
            ));
        }
    }
    Ok(format_block_state(&id, &transformed))
}

fn direction_vector(name: &str) -> Option<[i32; 3]> {
    Some(match name {
        "east" => [1, 0, 0],
        "west" => [-1, 0, 0],
        "up" => [0, 1, 0],
        "down" => [0, -1, 0],
        "south" => [0, 0, 1],
        "north" => [0, 0, -1],
        _ => return None,
    })
}

fn direction_name(direction: [i32; 3]) -> Option<&'static str> {
    Some(match direction {
        [1, 0, 0] => "east",
        [-1, 0, 0] => "west",
        [0, 1, 0] => "up",
        [0, -1, 0] => "down",
        [0, 0, 1] => "south",
        [0, 0, -1] => "north",
        _ => return None,
    })
}

fn transform_direction(
    mut direction: [i32; 3],
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    quarter_turns: i32,
) -> [i32; 3] {
    if let Some(axis) = mirror_axis {
        direction[axis] = -direction[axis];
    }
    for _ in 0..quarter_turns {
        let [x, y, z] = direction;
        direction = match rotate_axis {
            Some(0) => [x, -z, y],
            Some(1) => [z, y, -x],
            Some(2) => [-y, x, z],
            _ => direction,
        };
    }
    direction
}

fn transform_direction_value(
    value: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    turns: i32,
) -> Result<String, String> {
    let direction = direction_vector(value)
        .ok_or_else(|| format!("cannot safely transform unsupported facing value '{value}'"))?;
    direction_name(transform_direction(
        direction,
        mirror_axis,
        rotate_axis,
        turns,
    ))
    .map(str::to_string)
    .ok_or_else(|| format!("cannot represent transformed facing value '{value}'"))
}

fn transform_axis_value(
    value: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    turns: i32,
) -> Result<String, String> {
    let direction = match value {
        "x" => [1, 0, 0],
        "y" => [0, 1, 0],
        "z" => [0, 0, 1],
        _ => {
            return Err(format!(
                "cannot safely transform unsupported axis value '{value}'"
            ))
        }
    };
    let transformed = transform_direction(direction, mirror_axis, rotate_axis, turns);
    Ok(if transformed[0] != 0 {
        "x"
    } else if transformed[1] != 0 {
        "y"
    } else {
        "z"
    }
    .to_string())
}

fn transform_rotation_value(
    value: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    turns: i32,
) -> Result<String, String> {
    if rotate_axis.is_some_and(|axis| axis != 1) && turns != 0 {
        return Err("cannot safely rotate a horizontal 'rotation' state around X or Z".into());
    }
    let mut rotation = value
        .parse::<i32>()
        .ok()
        .filter(|value| (0..16).contains(value))
        .ok_or_else(|| format!("cannot safely transform unsupported rotation value '{value}'"))?;
    match mirror_axis {
        Some(0) => rotation = (16 - rotation) % 16,
        Some(2) => rotation = (8 - rotation).rem_euclid(16),
        _ => {}
    }
    if rotate_axis == Some(1) {
        rotation = (rotation - turns * 4).rem_euclid(16);
    }
    Ok(rotation.to_string())
}

fn transform_orientation(
    value: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    turns: i32,
) -> Result<String, String> {
    let mut directions = Vec::new();
    for part in value.split('_') {
        let direction = direction_vector(part)
            .ok_or_else(|| format!("cannot safely transform unsupported orientation '{value}'"))?;
        let transformed = transform_direction(direction, mirror_axis, rotate_axis, turns);
        directions.push(
            direction_name(transformed)
                .ok_or_else(|| format!("cannot represent transformed orientation '{value}'"))?,
        );
    }
    if directions.is_empty()
        || directions.len() > 2
        || (directions.len() == 2 && directions[0] == directions[1])
    {
        return Err(format!(
            "cannot represent transformed orientation '{value}'"
        ));
    }
    Ok(directions.join("_"))
}

fn transform_shape_value(
    value: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    turns: i32,
) -> Result<String, String> {
    if matches!(
        value,
        "inner_left" | "inner_right" | "outer_left" | "outer_right"
    ) {
        if rotate_axis.is_some_and(|axis| axis != 1) && turns != 0 {
            return Err(format!(
                "cannot safely rotate shape '{value}' around X or Z"
            ));
        }
        if mirror_axis.is_some_and(|axis| axis != 1) {
            return Ok(swap_left_right(value));
        }
        return Ok(value.to_string());
    }
    if let Some(direction) = value.strip_prefix("ascending_") {
        let transformed = transform_direction_value(direction, mirror_axis, rotate_axis, turns)?;
        if matches!(transformed.as_str(), "up" | "down") {
            return Err(format!("cannot represent transformed rail shape '{value}'"));
        }
        return Ok(format!("ascending_{transformed}"));
    }
    let directions = match value {
        "north_south" => Some(("north", "south")),
        "east_west" => Some(("east", "west")),
        "north_east" => Some(("north", "east")),
        "north_west" => Some(("north", "west")),
        "south_east" => Some(("south", "east")),
        "south_west" => Some(("south", "west")),
        _ => None,
    };
    if let Some((a, b)) = directions {
        let a = transform_direction_value(a, mirror_axis, rotate_axis, turns)?;
        let b = transform_direction_value(b, mirror_axis, rotate_axis, turns)?;
        let mut pair = [a.as_str(), b.as_str()];
        pair.sort_unstable();
        return match pair {
            ["east", "west"] => Ok("east_west".into()),
            ["north", "south"] => Ok("north_south".into()),
            ["east", "north"] => Ok("north_east".into()),
            ["north", "west"] => Ok("north_west".into()),
            ["east", "south"] => Ok("south_east".into()),
            ["south", "west"] => Ok("south_west".into()),
            _ => Err(format!(
                "cannot represent transformed block shape '{value}'"
            )),
        };
    }
    if rotate_axis.is_some_and(|axis| axis != 1) && turns != 0 {
        return Err(format!(
            "cannot safely rotate unsupported block shape '{value}' around X or Z"
        ));
    }
    Ok(value.to_string())
}

fn transform_half_value(
    value: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    turns: i32,
) -> Result<String, String> {
    let upward = matches!(value, "top" | "upper");
    let direction = if upward { [0, 1, 0] } else { [0, -1, 0] };
    let transformed = transform_direction(direction, mirror_axis, rotate_axis, turns);
    if transformed[0] != 0 || transformed[2] != 0 {
        return Err(format!(
            "cannot represent transformed vertical half '{value}'"
        ));
    }
    let upper = transformed[1] > 0;
    Ok(match (value, upper) {
        ("top" | "bottom", true) => "top",
        ("top" | "bottom", false) => "bottom",
        ("upper" | "lower", true) => "upper",
        _ => "lower",
    }
    .to_string())
}

fn transform_face_value(
    value: &str,
    mirror_axis: Option<usize>,
    rotate_axis: Option<usize>,
    turns: i32,
) -> Result<String, String> {
    if rotate_axis.is_some_and(|axis| axis != 1) && turns != 0 {
        return Err(format!(
            "cannot safely rotate block face '{value}' around X or Z"
        ));
    }
    match value {
        "floor" if mirror_axis == Some(1) => Ok("ceiling".into()),
        "ceiling" if mirror_axis == Some(1) => Ok("floor".into()),
        "floor" | "ceiling" | "wall" => Ok(value.to_string()),
        _ => Err(format!(
            "cannot safely transform unsupported face value '{value}'"
        )),
    }
}

fn swap_left_right(value: &str) -> String {
    if let Some(prefix) = value.strip_suffix("left") {
        format!("{prefix}right")
    } else if let Some(prefix) = value.strip_suffix("right") {
        format!("{prefix}left")
    } else {
        value.to_string()
    }
}

/// Whether a canonical id is in the curated list.
pub fn is_valid_block(canonical: &str) -> bool {
    normalize_block(canonical).is_ok_and(|normalized| normalized == canonical)
}

/// Display form of a canonical id: strip the `minecraft:` namespace.
pub fn display_block(canonical: &str) -> &str {
    canonical.strip_prefix("minecraft:").unwrap_or(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_list_covers_example_blocks() {
        for id in [
            "stone",
            "oak_planks",
            "oak_log",
            "cobblestone",
            "mossy_cobblestone",
            "stone_bricks",
            "glass",
            "barrier",
            "white_wool",
            "oak_slab",
            "oak_stairs",
            "oak_door",
        ] {
            assert!(normalize_block(id).is_ok(), "{id} should be valid");
            assert!(normalize_block(&format!("minecraft:{id}")).is_ok());
        }
        assert!(block_count() >= 100);
    }

    #[test]
    fn shipped_catalog_has_sorted_ids_and_block_state_variants() {
        let catalog: Vec<BlockCatalogEntry> =
            serde_json::from_str(BLOCKS_JSON).expect("blocks.json must have valid catalog entries");
        let ids: Vec<_> = catalog.iter().map(|block| block.id.as_str()).collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));

        let stairs = catalog
            .iter()
            .find(|block| block.id == "oak_stairs")
            .expect("oak_stairs should be in the catalog");
        assert!(stairs.variants["facing"]
            .iter()
            .any(|value| value == "north"));
        assert!(stairs.variants["facing"]
            .iter()
            .any(|value| value == "east"));
        assert!(stairs.variants["half"]
            .iter()
            .any(|value| value == "bottom"));
        assert!(stairs.variants["half"].iter().any(|value| value == "top"));

        let stone = catalog
            .iter()
            .find(|block| block.id == "stone")
            .expect("stone should be in the catalog");
        assert!(stone.variants.is_empty());
        assert_eq!(catalog.len(), block_count());
        assert!(normalize_block("oak_stairs[facing=north,half=bottom]").is_ok());
    }

    #[test]
    fn block_catalog_search_supports_sorted_globs_and_namespaces() {
        let (blocks, total, next_cursor) = search_blocks("*stairs", 100, 0).unwrap();
        assert!(blocks.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(blocks.len(), total);
        assert!(next_cursor.is_none());
        assert!(blocks.iter().any(|id| id == "oak_stairs"));

        let (prefixed, prefixed_total, _) = search_blocks("minecraft:oak_?tairs", 10, 0).unwrap();
        assert_eq!(prefixed_total, 1);
        assert_eq!(prefixed, ["oak_stairs"]);

        let (missing, missing_total, cursor) = search_blocks("not_a_block*", 10, 0).unwrap();
        assert!(missing.is_empty());
        assert_eq!(missing_total, 0);
        assert!(cursor.is_none());
    }

    #[test]
    fn block_catalog_search_paginates_and_rejects_invalid_input() {
        let (first, total, next) = search_blocks("oak_*", 3, 0).unwrap();
        assert_eq!(first.len(), 3);
        assert!(first.windows(2).all(|pair| pair[0] < pair[1]));
        let next = next.expect("more oak blocks should remain");
        let (second, second_total, _) = search_blocks("oak_*", 3, next).unwrap();
        assert_eq!(second_total, total);
        assert!(second.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(first.last().unwrap() < second.first().unwrap());

        for invalid in [
            "",
            "mod:oak_*",
            "oak-[*]",
            &"a".repeat(MAX_BLOCK_PATTERN_LENGTH + 1),
        ] {
            assert!(search_blocks(invalid, 10, 0).is_err(), "{invalid}");
        }
        assert!(search_blocks("oak_*", 0, 0).is_err());
        assert!(search_blocks("oak_*", MAX_BLOCK_SEARCH_LIMIT + 1, 0).is_err());
        assert!(search_blocks("not_a_block", 10, 1).is_err());
    }

    #[test]
    fn exact_block_description_returns_variants_and_rejects_non_ids() {
        let (id, variants) = describe_block("minecraft:oak_stairs").unwrap();
        assert_eq!(id, "oak_stairs");
        assert!(variants["facing"].contains(&"north".to_string()));
        assert!(variants["half"].contains(&"bottom".to_string()));

        let (id, variants) = describe_block("stone").unwrap();
        assert_eq!(id, "stone");
        assert!(variants.is_empty());

        for invalid in ["", "mod:stone", "oak_stairs[facing=north]", "unknown_block"] {
            assert!(describe_block(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn rejects_unknown_and_namespaced_foreign_ids() {
        assert!(normalize_block("not_a_block_xyz").is_err());
        assert!(normalize_block("mod:stone").is_err());
        assert!(normalize_block("").is_err());
        assert_eq!(display_block("minecraft:oak_planks"), "oak_planks");
    }

    #[test]
    fn normalizes_state_properties_and_rejects_malformed_states() {
        assert_eq!(
            normalize_block("OAK_STAIRS[HALF=Bottom,FACING=North]").unwrap(),
            "minecraft:oak_stairs[facing=north,half=bottom]"
        );
        assert_eq!(
            normalize_block("minecraft:oak_stairs[]").unwrap(),
            "minecraft:oak_stairs"
        );
        for invalid in [
            "oak_stairs[facing=north",
            "oak_stairs[facing=north]]",
            "oak_stairs[facing=north,facing=south]",
            "oak_stairs[facing=]",
            "oak_stairs[half=top, bad=value]",
            "oak_stairs[half=top][facing=north]",
            "unknown_block[facing=north]",
        ] {
            assert!(normalize_block(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn state_queries_match_by_id_and_supplied_properties() {
        let actual = "minecraft:oak_stairs[facing=east,half=bottom,shape=straight]";
        assert!(block_matches_query(actual, "oak_stairs"));
        assert!(block_matches_query(actual, "oak_stairs[half=bottom]"));
        assert!(!block_matches_query(actual, "oak_stairs[facing=north]"));
        assert!(!block_matches_query(actual, "stone"));
    }

    #[test]
    fn transforms_facing_axis_rotations_shapes_and_mirrored_hinges() {
        assert_eq!(
            transform_block_state("oak_stairs[facing=north,half=bottom]", None, Some(1), 90)
                .unwrap(),
            "minecraft:oak_stairs[facing=west,half=bottom]"
        );
        assert_eq!(
            transform_block_state("oak_log[axis=x]", None, Some(1), 90).unwrap(),
            "minecraft:oak_log[axis=z]"
        );
        assert_eq!(
            transform_block_state("oak_stairs[shape=ascending_north]", Some(0), None, 0).unwrap(),
            "minecraft:oak_stairs[shape=ascending_north]"
        );
        assert_eq!(
            transform_block_state("oak_stairs[hinge=left]", Some(0), None, 0).unwrap(),
            "minecraft:oak_stairs[hinge=right]"
        );
        assert_eq!(
            transform_block_state("oak_sign[rotation=0]", None, Some(1), 90).unwrap(),
            "minecraft:oak_sign[rotation=12]"
        );
        assert_eq!(
            transform_block_state("oak_fence[north=true,east=false]", None, Some(1), 90).unwrap(),
            "minecraft:oak_fence[north=false,west=true]"
        );
        assert!(transform_block_state("oak_slab[type=top]", None, Some(0), 90).is_err());
    }
}
