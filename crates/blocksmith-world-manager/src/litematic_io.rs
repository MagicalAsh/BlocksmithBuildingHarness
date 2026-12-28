//! Litematic reading/writing on top of the `litematica` crate.
//!
//! Writing: the composite world snapshot is exposed as a
//! [`litematica::task::writer::Layout`] (single region) and serialised with
//! [`litematica::task::writer::write`]. Files are assumed correct unless the
//! crate reports an error — errors are surfaced, never ignored.
//!
//! Reading (for `paste`): the document is decompressed with
//! [`gzip_with_limit`](litematica::task::decompress::gzip_with_limit) and
//! parsed with [`Document::parse`](litematica::model::document::Document::parse);
//! every non-air voxel of the selected regions becomes a
//! `(local_pos, canonical_block_state)` pair with the schematic's minimum
//! corner normalised to the origin. Block-state properties are preserved.

use crate::blocks::{normalize_block, parse_block_state, transform_block_state};
use crate::world::{Axis, Pos};
use litematica::knowledge::mc::{BlockPos, BlockSize, BlockState};
use litematica::model::document::Document;
use litematica::task::decompress::gzip_with_limit;
use litematica::task::writer::{Layout, WriteOptions};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Minecraft data version written into exported files (1.21.4).
pub const MINECRAFT_DATA_VERSION: i32 = 4189;
/// Author credited in exported file metadata.
pub const SCHEMATIC_AUTHOR: &str = "blocksmith-harness";
/// Hard cap on voxels read from one schematic file. The world volume itself
/// is at most ~549k cells, so anything larger cannot paste fully in-bounds;
/// the cap only guards against hostile/absurd declared sizes.
const MAX_PASTE_VOXELS: u64 = 4_000_000;
/// Decompression cap for schematic files (512 MiB, matching the crate docs).
const MAX_DECOMPRESSED: u64 = 512 * 1024 * 1024;

/// Which region(s) of a schematic to paste.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionSelector {
    /// All regions.
    All,
    /// One region by name.
    Name(String),
    /// One region by zero-based index in file order.
    Index(usize),
}

/// A snapshot of world blocks exposed to the litematica writer as a
/// single-region layout. Coordinates handed to `block_at` are local
/// (0-based from `min`); `position()` reports the world-space minimum so the
/// exported region keeps its world coordinates.
pub struct SnapshotLayout {
    min: Pos,
    size: BlockSize,
    blocks: HashMap<Pos, String>,
}

impl SnapshotLayout {
    pub fn new(min: Pos, size: Pos, blocks: HashMap<Pos, String>) -> Self {
        Self {
            min,
            size: BlockSize::new(size[0] as u32, size[1] as u32, size[2] as u32),
            blocks,
        }
    }

    /// Builds a snapshot when its inclusive bounds fit the schematic format.
    /// Returns `None` for an empty block map or unrepresentable dimensions;
    /// use [`Self::try_from_blocks`] when the failure reason matters.
    pub fn from_blocks(blocks: HashMap<Pos, String>) -> Option<(Self, [i32; 6])> {
        Self::try_from_blocks(blocks).ok().flatten()
    }

    /// Builds a snapshot and reports dimensions that exceed the file format.
    pub fn try_from_blocks(
        blocks: HashMap<Pos, String>,
    ) -> Result<Option<(Self, [i32; 6])>, String> {
        let mut positions = blocks.keys();
        let Some(first) = positions.next().copied() else {
            return Ok(None);
        };
        let mut min = first;
        let mut max = first;
        for pos in positions {
            for axis in 0..3 {
                min[axis] = min[axis].min(pos[axis]);
                max[axis] = max[axis].max(pos[axis]);
            }
        }
        let bounds = [min[0], min[1], min[2], max[0], max[1], max[2]];
        let mut size = [0; 3];
        for axis in 0..3 {
            size[axis] =
                i32::try_from(i64::from(max[axis]) - i64::from(min[axis]) + 1).map_err(|_| {
                    format!("schematic dimension on axis {axis} exceeds the format limit")
                })?;
        }
        Ok(Some((Self::new(min, size, blocks), bounds)))
    }
}

impl Layout for SnapshotLayout {
    fn size(&self) -> BlockSize {
        self.size
    }

    fn position(&self) -> BlockPos {
        BlockPos::new(self.min[0], self.min[1], self.min[2])
    }

    fn block_at(&self, pos: BlockPos) -> Option<BlockState> {
        let world = [
            self.min[0] + pos.x,
            self.min[1] + pos.y,
            self.min[2] + pos.z,
        ];
        self.blocks
            .get(&world)
            .map(|state| block_state_for_litematic(state))
    }

    fn block_palette(&self) -> HashSet<BlockState> {
        self.blocks
            .values()
            .map(|state| block_state_for_litematic(state))
            .collect()
    }
}

fn block_state_for_litematic(state: &str) -> BlockState {
    let (name, properties) =
        parse_block_state(state).expect("world block states are normalized before export");
    BlockState {
        name: Cow::Owned(name),
        properties: properties
            .into_iter()
            .map(|(key, value)| (Cow::Owned(key), Cow::Owned(value)))
            .collect(),
    }
}

/// Write `layout` as a `.litematic` file at `path`, creating parent
/// directories as needed. `name` becomes the schematic/region name.
pub fn write_litematic(path: &Path, name: &str, layout: &SnapshotLayout) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create directory {}: {e}", parent.display()))?;
        }
    }
    let file = std::fs::File::create(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let mut options = WriteOptions::new(name, MINECRAFT_DATA_VERSION);
    options.author = SCHEMATIC_AUTHOR.to_string();
    litematica::task::writer::write(layout, &options, file)
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

/// Serialise `layout` as a `.litematic` document in memory.
pub fn write_litematic_bytes(name: &str, layout: &SnapshotLayout) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut options = WriteOptions::new(name, MINECRAFT_DATA_VERSION);
    options.author = SCHEMATIC_AUTHOR.to_string();
    litematica::task::writer::write(layout, &options, &mut bytes)
        .map_err(|e| format!("failed to write schematic: {e}"))?;
    Ok(bytes)
}

/// Write `layout` as a JSON document at `path`, creating parent directories
/// as needed. Coordinates are local to the schematic's minimum corner; the
/// world-space minimum is recorded as `origin`.
pub fn write_json(path: &Path, name: &str, layout: &SnapshotLayout) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create directory {}: {e}", parent.display()))?;
        }
    }
    let bytes = write_json_bytes(name, layout)?;
    std::fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Serialise `layout` as a JSON representation suitable for rebuilding the
/// build in Minecraft with a script.
pub fn write_json_bytes(name: &str, layout: &SnapshotLayout) -> Result<Vec<u8>, String> {
    let mut blocks: Vec<(&Pos, &String)> = layout.blocks.iter().collect();
    blocks.sort_unstable_by_key(|(pos, _)| **pos);
    let mut entries = Vec::with_capacity(blocks.len());
    for (pos, state) in blocks {
        let (id, properties) = parse_block_state(state)
            .map_err(|e| format!("cannot serialise block state '{state}': {e}"))?;
        let local = [
            pos[0].saturating_sub(layout.min[0]),
            pos[1].saturating_sub(layout.min[1]),
            pos[2].saturating_sub(layout.min[2]),
        ];
        let mut entry = serde_json::Map::new();
        entry.insert("pos".to_string(), serde_json::json!(local));
        entry.insert("block".to_string(), serde_json::json!(id));
        if !properties.is_empty() {
            entry.insert("properties".to_string(), serde_json::json!(properties));
        }
        entries.push(serde_json::Value::Object(entry));
    }
    let size = [
        layout.size.x as i32,
        layout.size.y as i32,
        layout.size.z as i32,
    ];
    let document = serde_json::json!({
        "format": "blocksmith-schematic-json",
        "version": 1,
        "name": name,
        "author": SCHEMATIC_AUTHOR,
        "minecraft_data_version": MINECRAFT_DATA_VERSION,
        "size": size,
        "origin": layout.min,
        "blocks": entries,
    });
    let mut bytes = serde_json::to_vec_pretty(&document)
        .map_err(|e| format!("failed to serialise schematic JSON: {e}"))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// The world-space start corner of a parsed region, honouring a declared
/// negative size (the region extends back from its `Position`).
fn region_start(position: BlockPos, declared: BlockPos) -> Result<Pos, String> {
    let axis = |p: i32, s: i32| {
        let start = if s >= 0 {
            i64::from(p)
        } else {
            i64::from(p) + i64::from(s) + 1
        };
        i32::try_from(start).map_err(|_| "schematic region start exceeds the i32 range")
    };
    Ok([
        axis(position.x, declared.x)?,
        axis(position.y, declared.y)?,
        axis(position.z, declared.z)?,
    ])
}

/// Read every non-air block of the selected regions of a `.litematic` file.
///
/// Returns `(local_pos, canonical_block_state)` pairs normalised so the
/// selected regions' minimum corner is `(0,0,0)`. Air variants are skipped.
/// An unknown block id or malformed state anywhere in the selected regions
/// is an error (the whole paste is rejected before any mutation).
pub fn read_blocks(path: &Path, selector: &RegionSelector) -> Result<Vec<(Pos, String)>, String> {
    let raw = std::fs::read(path)
        .map_err(|e| format!("cannot read schematic {}: {e}", path.display()))?;
    read_blocks_bytes(&raw, path, selector)
}

/// Read a schematic directly from memory without writing the upload to disk.
pub fn read_blocks_from_bytes(
    raw: &[u8],
    selector: &RegionSelector,
) -> Result<Vec<(Pos, String)>, String> {
    read_blocks_bytes(raw, Path::new("uploaded schematic"), selector)
}

fn read_blocks_bytes(
    raw: &[u8],
    path: &Path,
    selector: &RegionSelector,
) -> Result<Vec<(Pos, String)>, String> {
    let nbt = gzip_with_limit(&raw, MAX_DECOMPRESSED)
        .map_err(|e| format!("{} is not a valid gzip litematic: {e}", path.display()))?;
    let doc =
        Document::parse(&nbt).map_err(|e| format!("failed to parse {}: {e}", path.display()))?;

    let selected: Vec<usize> = match selector {
        RegionSelector::All => (0..doc.regions.len()).collect(),
        RegionSelector::Name(name) => match doc.regions.iter().position(|r| &r.name == name) {
            Some(i) => vec![i],
            None => {
                return Err(format!(
                    "schematic {} has no region named '{name}' (regions: {})",
                    path.display(),
                    doc.regions
                        .iter()
                        .map(|r| r.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        },
        RegionSelector::Index(i) => {
            if *i < doc.regions.len() {
                vec![*i]
            } else {
                return Err(format!(
                    "region index {i} out of range for {} ({} region(s))",
                    path.display(),
                    doc.regions.len()
                ));
            }
        }
    };
    if selected.is_empty() {
        return Err(format!("schematic {} contains no regions", path.display()));
    }

    let starts: Vec<Pos> = selected
        .iter()
        .map(|&i| region_start(doc.regions[i].position, doc.regions[i].declared_size()))
        .collect::<Result<_, _>>()?;
    let doc_min: Pos = [
        starts.iter().map(|s| s[0]).min().unwrap_or(0),
        starts.iter().map(|s| s[1]).min().unwrap_or(0),
        starts.iter().map(|s| s[2]).min().unwrap_or(0),
    ];

    let mut total_volume: u64 = 0;
    for &i in &selected {
        total_volume = total_volume.saturating_add(doc.regions[i].volume());
        if total_volume > MAX_PASTE_VOXELS {
            return Err(format!(
                "schematic {} is too large to paste (volume exceeds {MAX_PASTE_VOXELS} voxels)",
                path.display()
            ));
        }
    }

    let mut out: Vec<(Pos, String)> = Vec::new();
    for (sel_pos, &i) in selected.iter().enumerate() {
        let region = &doc.regions[i];
        let start = starts[sel_pos];
        let size = region.size();
        for y in 0..size.y {
            for z in 0..size.z {
                for x in 0..size.x {
                    let local = BlockPos::new(x as i32, y as i32, z as i32);
                    let Some(state) = region.state_at(local) else {
                        continue;
                    };
                    if state.is_air_variant() {
                        continue;
                    }
                    let state_text = if state.properties.is_empty() {
                        state.name.to_string()
                    } else {
                        let properties = state
                            .properties
                            .iter()
                            .map(|(key, value)| format!("{key}={value}"))
                            .collect::<Vec<_>>()
                            .join(",");
                        format!("{}[{properties}]", state.name)
                    };
                    let canonical = normalize_block(&state_text).map_err(|e| {
                        format!("schematic {} region '{}': {e}", path.display(), region.name)
                    })?;
                    let mut local = [0; 3];
                    for axis in 0..3 {
                        local[axis] = i32::try_from(
                            i64::from(start[axis]) + [x, y, z][axis] as i64
                                - i64::from(doc_min[axis]),
                        )
                        .map_err(|_| {
                            format!(
                                "schematic {} region '{}' exceeds the supported coordinate range",
                                path.display(),
                                region.name
                            )
                        })?;
                    }
                    out.push((local, canonical));
                }
            }
        }
    }
    Ok(out)
}

/// Apply paste transforms to normalised local blocks: an optional mirror
/// across the centre plane of `axis` within the schematic's own bounding
/// box, then a rotation about the vertical (y) axis. The result is
/// re-normalised so its minimum corner is the origin. Rotation convention
/// (looking down +y): 90° maps `(x,z) -> (sz-1-z, x)`.
pub fn transform_blocks(
    blocks: Vec<(Pos, String)>,
    mirror: Option<Axis>,
    rotate_degrees: i32,
) -> Result<Vec<(Pos, String)>, String> {
    if blocks.is_empty() {
        return Ok(blocks);
    }
    let mut max: Pos = [0, 0, 0];
    for (p, _) in &blocks {
        for a in 0..3 {
            max[a] = max[a].max(p[a]);
        }
    }
    let size = max.map(|dimension| i64::from(dimension) + 1);
    let mut out: Vec<(Pos, String)> = Vec::with_capacity(blocks.len());
    for (p, id) in blocks {
        let mut p = p.map(i64::from);
        if let Some(axis) = mirror {
            let a = axis.index();
            p[a] = i64::from(max[a]) - p[a];
        }
        let transformed = match rotate_degrees {
            90 => [size[2] - 1 - p[2], p[1], p[0]],
            180 => [size[0] - 1 - p[0], p[1], size[2] - 1 - p[2]],
            270 => [p[2], p[1], size[0] - 1 - p[0]],
            _ => p,
        };
        let mut transformed_pos = [0; 3];
        for axis in 0..3 {
            transformed_pos[axis] = i32::try_from(transformed[axis])
                .map_err(|_| "transformed schematic coordinate exceeds the i32 range")?;
        }
        out.push((transformed_pos, id));
    }
    let mut min: Pos = [i32::MAX; 3];
    for (p, _) in &out {
        for a in 0..3 {
            min[a] = min[a].min(p[a]);
        }
    }
    out.into_iter()
        .map(|(p, id)| {
            let state = transform_block_state(
                &id,
                mirror.map(Axis::index),
                Some(Axis::Y.index()),
                -rotate_degrees,
            )?;
            let mut local = [0; 3];
            for axis in 0..3 {
                local[axis] = i32::try_from(i64::from(p[axis]) - i64::from(min[axis]))
                    .map_err(|_| "transformed schematic dimension exceeds the i32 range")?;
            }
            Ok((local, state))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<(Pos, String)> {
        vec![
            ([0, 0, 0], "minecraft:stone".into()),
            ([2, 0, 0], "minecraft:glass".into()),
            ([0, 0, 1], "minecraft:oak_log".into()),
        ]
    }

    #[test]
    fn paste_rotate_90_swaps_xz_extents() {
        let rotated = transform_blocks(sample(), None, 90).unwrap();
        let mut positions: Vec<Pos> = rotated.iter().map(|(p, _)| *p).collect();
        positions.sort();
        // sx=3, sz=2: (0,0,0)->(1,0,0); (2,0,0)->(1,0,2); (0,0,1)->(0,0,0)
        assert_eq!(positions, vec![[0, 0, 0], [1, 0, 0], [1, 0, 2]]);
    }

    #[test]
    fn paste_mirror_x_flips_within_bbox() {
        let mirrored = transform_blocks(sample(), Some(Axis::X), 0).unwrap();
        let mut positions: Vec<Pos> = mirrored.iter().map(|(p, _)| *p).collect();
        positions.sort();
        assert_eq!(positions, vec![[0, 0, 0], [2, 0, 0], [2, 0, 1]]);
    }

    #[test]
    fn schematic_round_trip_preserves_palette_properties() {
        let state = normalize_block("oak_stairs[half=top,facing=east,shape=inner_left]").unwrap();
        let layout = SnapshotLayout::new(
            [12, 4, -7],
            [1, 1, 1],
            HashMap::from([([12, 4, -7], state.clone())]),
        );
        let bytes = write_litematic_bytes("state-round-trip", &layout).unwrap();
        let blocks = read_blocks_from_bytes(&bytes, &RegionSelector::All).unwrap();
        assert_eq!(blocks, vec![([0, 0, 0], state)]);
    }

    #[test]
    fn paste_transforms_directional_properties_with_coordinates() {
        let state = normalize_block("oak_stairs[facing=north,half=bottom]").unwrap();
        let transformed = transform_blocks(vec![([0, 0, 0], state)], None, 90).unwrap();
        assert_eq!(
            transformed[0].1,
            "minecraft:oak_stairs[facing=east,half=bottom]"
        );
    }

    #[test]
    fn paste_rejects_unsupported_directional_values() {
        let state = normalize_block("oak_stairs[facing=sideways]").unwrap();
        assert!(transform_blocks(vec![([0, 0, 0], state)], Some(Axis::X), 0).is_err());
    }

    #[test]
    fn json_export_matches_the_litematic_layout() {
        let state = normalize_block("oak_stairs[half=top,facing=east]").unwrap();
        let layout = SnapshotLayout::new(
            [12, 4, -7],
            [2, 1, 1],
            HashMap::from([
                ([12, 4, -7], state),
                ([13, 4, -7], "minecraft:stone".to_string()),
            ]),
        );
        let bytes = write_json_bytes("json-export", &layout).unwrap();
        let document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document["format"], "blocksmith-schematic-json");
        assert_eq!(document["size"], serde_json::json!([2, 1, 1]));
        assert_eq!(document["origin"], serde_json::json!([12, 4, -7]));
        assert_eq!(document["blocks"][0]["pos"], serde_json::json!([0, 0, 0]));
        assert_eq!(document["blocks"][0]["block"], "minecraft:oak_stairs");
        assert_eq!(
            document["blocks"][0]["properties"]["half"],
            serde_json::json!("top")
        );
        assert_eq!(document["blocks"][1]["pos"], serde_json::json!([1, 0, 0]));
        assert_eq!(document["blocks"][1]["block"], "minecraft:stone");
    }

    #[test]
    fn schematic_layout_rejects_dimensions_outside_format_limit() {
        let blocks = HashMap::from([
            ([i32::MIN, 0, 0], "minecraft:stone".to_string()),
            ([i32::MAX, 0, 0], "minecraft:dirt".to_string()),
        ]);
        assert!(matches!(
            SnapshotLayout::try_from_blocks(blocks),
            Err(error) if error.contains("format limit")
        ));
    }
}
