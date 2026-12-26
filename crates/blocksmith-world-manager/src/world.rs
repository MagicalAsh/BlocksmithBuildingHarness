//! The voxel world: layered sparse state plus every deterministic tool the
//! harness exposes.
//!
//! Semantics (see `HarnessPrompt.md`):
//! - The world is an ordered stack of layers, bottom to top. A read-only
//!   `user_provided` layer, when present, is below `default`; `default` is
//!   always enabled and cannot be deleted. At most eight editable layers
//!   (`l1`..=`l8`) may exist.
//! - The composite (what queries and `export_litematic` see) folds enabled
//!   layers bottom-to-top; later layers win on collisions.
//! - Build tools write to the *active* layer. Writing while the active
//!   layer is disabled is an error.
//! - Every mutating tool validates *all* arguments (coordinate ranges,
//!   world bounds, block ids, volumes) before touching state, so a failed
//!   call never partially mutates the world.
//! - Mutating tools return a short JSON summary (`blocks_added`,
//!   `blocks_replaced`, ...). `blocks_added`/`blocks_replaced` are scoped
//!   to the active layer, and `bounds` is that layer's occupied extent
//!   after the call (or `null` when it is empty).
//! - Every block mutation records an undo entry holding the before-state
//!   of only the coordinates it touched (32 entries, FIFO). Layer-stack
//!   operations instead snapshot the stack, which is exactly the state
//!   they touch.

use crate::blocks::{
    block_matches_query, display_block, is_valid_block, missing_block_properties, normalize_block,
    transform_block_state,
};
use crate::litematic_io::{
    read_blocks, read_blocks_from_bytes, transform_blocks, write_litematic, RegionSelector,
    SnapshotLayout,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// A world position `(x, y, z)`.
pub type Pos = [i32; 3];
/// An inclusive region `(min, max)` after normalisation.
pub type Region = (Pos, Pos);

/// A changed layer cell and whether its visible composite value changed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AffectedPosition {
    pub pos: Pos,
    pub composite_changed: bool,
}

#[derive(Debug)]
pub struct AffectedPositions {
    pub layer: String,
    pub total: usize,
    pub positions: Vec<AffectedPosition>,
}

struct PositionCapture {
    limit: usize,
    affected: Option<AffectedPositions>,
}

/// Maximum volume any capped fill/shape call may touch.
pub const MAX_FILL: i64 = 4096;
/// Maximum number of blocks one derived shape primitive may place.
pub const MAX_SHAPE: i64 = 4096;
/// Smallest legal coordinate component (grammar bound `Pos`).
pub const COORD_MIN: i32 = -64;
/// Largest legal coordinate component (grammar bound `Pos`).
pub const COORD_MAX: i32 = 319;
/// Default world extent, inclusive corners.
pub const DEFAULT_BOUNDS_MIN: Pos = [-64, 0, -64];
/// Default world extent, inclusive corners.
pub const DEFAULT_BOUNDS_MAX: Pos = [64, 32, 64];
/// Bounds and operation limits applied to one world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorldPolicy {
    pub bounds_min: Pos,
    pub bounds_max: Pos,
    pub max_fill_blocks: i64,
    pub max_shape_blocks: i64,
}

impl Default for WorldPolicy {
    fn default() -> Self {
        Self {
            bounds_min: DEFAULT_BOUNDS_MIN,
            bounds_max: DEFAULT_BOUNDS_MAX,
            max_fill_blocks: MAX_FILL,
            max_shape_blocks: MAX_SHAPE,
        }
    }
}

impl WorldPolicy {
    pub fn validate(&self) -> Result<()> {
        for axis in 0..3 {
            if axis == 1
                && (!(COORD_MIN..=COORD_MAX).contains(&self.bounds_min[axis])
                    || !(COORD_MIN..=COORD_MAX).contains(&self.bounds_max[axis]))
            {
                return err(format!(
                    "world bounds on the y axis must be within {COORD_MIN}..={COORD_MAX}"
                ));
            }
            if self.bounds_min[axis] > self.bounds_max[axis] {
                return err(format!(
                    "world minimum must not exceed maximum on axis {axis}"
                ));
            }
            let dimension = i64::from(self.bounds_max[axis])
                .checked_sub(i64::from(self.bounds_min[axis]))
                .and_then(|difference| difference.checked_add(1))
                .ok_or_else(|| HarnessError(format!("world dimension on axis {axis} overflows")))?;
            usize::try_from(dimension).map_err(|_| {
                HarnessError(format!(
                    "world dimension on axis {axis} exceeds this platform"
                ))
            })?;
        }
        if self.max_fill_blocks <= 0 {
            return err("world.max_fill_blocks must be greater than zero");
        }
        if self.max_shape_blocks <= 0 {
            return err("world.max_shape_blocks must be greater than zero");
        }
        Ok(())
    }
}

/// Maximum editable layers, excluding `default` and `user_provided`.
pub const MAX_LAYERS: usize = 8;
/// Name of the immutable layer imported for completion runs.
pub const USER_PROVIDED_LAYER: &str = "user_provided";
/// Undo history depth.
pub const UNDO_LIMIT: usize = 32;
/// Maximum individual warnings returned by one tool call or `validate()`.
const MAX_WARNINGS: usize = 32;

/// One axis of the world.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Axis {
    X,
    Y,
    Z,
}

impl Axis {
    pub fn index(self) -> usize {
        match self {
            Axis::X => 0,
            Axis::Y => 1,
            Axis::Z => 2,
        }
    }

    pub fn parse(input: &str) -> std::result::Result<Axis, String> {
        match input.trim().to_ascii_lowercase().as_str() {
            "x" => Ok(Axis::X),
            "y" => Ok(Axis::Y),
            "z" => Ok(Axis::Z),
            other => Err(format!(
                "invalid axis '{other}'; expected \"x\", \"y\", or \"z\""
            )),
        }
    }
}

/// Error type returned by every tool. The message is model-facing.
#[derive(Debug, Clone)]
pub struct HarnessError(pub String);

impl std::fmt::Display for HarnessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HarnessError {}

impl From<String> for HarnessError {
    fn from(s: String) -> Self {
        HarnessError(s)
    }
}

pub type Result<T> = std::result::Result<T, HarnessError>;

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(HarnessError(msg.into()))
}

/// One layer of the stack: a name, a visibility flag, and sparse blocks.
#[derive(Debug, Clone)]
pub struct Layer {
    pub name: String,
    pub enabled: bool,
    pub read_only: bool,
    /// Sparse map from position to canonical block state, such as
    /// `minecraft:oak_stairs[facing=north,half=bottom]`.
    pub blocks: HashMap<Pos, String>,
}

enum UndoKind {
    /// Before-values of the coordinates one block mutation touched:
    /// `(layer_name, pos, before_block_or_none)`.
    Blocks(Vec<(String, Pos, Option<String>)>),
    /// Whole stack snapshot for layer-structure operations (create /
    /// delete / clear_layer / copy_layer toggle the whole layer).
    Layers(Vec<Layer>),
}

struct UndoEntry {
    active_before: String,
    kind: UndoKind,
}

struct SavedSchematic {
    size: Pos,
    revision: u64,
    blocks: HashMap<Pos, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SavedSchematicSummary {
    pub name: String,
    pub size: Pos,
    pub block_count: usize,
    pub revision: u64,
}

/// Counts and state warnings from one applied write set.
#[derive(Debug, Default)]
struct Stats {
    added: usize,
    replaced: usize,
    removed: usize,
    warnings: Vec<String>,
}

fn bounded_warnings(warnings: impl IntoIterator<Item = String>) -> Vec<String> {
    let warnings: BTreeSet<String> = warnings.into_iter().collect();
    let total = warnings.len();
    let mut bounded: Vec<String> = warnings.into_iter().take(MAX_WARNINGS).collect();
    if total > MAX_WARNINGS {
        bounded.push(format!(
            "{} additional warning(s) omitted",
            total - MAX_WARNINGS
        ));
    }
    bounded
}

/// The mutable harness world. All mutation goes through the tool methods.
pub struct World {
    bounds_min: Pos,
    bounds_max: Pos,
    max_fill_blocks: i64,
    max_shape_blocks: i64,
    layers: Vec<Layer>,
    active: String,
    undo: VecDeque<UndoEntry>,
    schematics_dir: PathBuf,
    saved_schematics: HashMap<String, SavedSchematic>,
    exported_path: Option<PathBuf>,
    position_capture: Option<PositionCapture>,
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}

impl World {
    /// A fresh world with a single empty, enabled, undeletable `default`
    /// layer and the default bounds `(-64,0,-64)..(64,32,64)`.
    pub fn new() -> Self {
        Self::with_policy(WorldPolicy::default()).expect("default world policy is valid")
    }

    pub fn with_policy(policy: WorldPolicy) -> Result<Self> {
        policy.validate()?;
        Ok(World {
            bounds_min: policy.bounds_min,
            bounds_max: policy.bounds_max,
            max_fill_blocks: policy.max_fill_blocks,
            max_shape_blocks: policy.max_shape_blocks,
            layers: vec![Layer {
                name: "default".to_string(),
                enabled: true,
                read_only: false,
                blocks: HashMap::new(),
            }],
            active: "default".to_string(),
            undo: VecDeque::new(),
            schematics_dir: PathBuf::from("schematics"),
            saved_schematics: HashMap::new(),
            exported_path: None,
            position_capture: None,
        })
    }

    /// Directory `paste` resolves bare schematic names against.
    pub fn set_schematics_dir(&mut self, dir: impl Into<PathBuf>) {
        self.schematics_dir = dir.into();
    }

    pub fn schematics_dir(&self) -> &Path {
        &self.schematics_dir
    }

    pub fn policy(&self) -> WorldPolicy {
        WorldPolicy {
            bounds_min: self.bounds_min,
            bounds_max: self.bounds_max,
            max_fill_blocks: self.max_fill_blocks,
            max_shape_blocks: self.max_shape_blocks,
        }
    }

    pub fn saved_schematic_summaries(&self) -> Vec<SavedSchematicSummary> {
        let mut summaries = self
            .saved_schematics
            .iter()
            .map(|(name, schematic)| SavedSchematicSummary {
                name: name.clone(),
                size: schematic.size,
                block_count: schematic.blocks.len(),
                revision: schematic.revision,
            })
            .collect::<Vec<_>>();
        summaries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        summaries
    }

    pub fn saved_schematic_snapshot(
        &self,
        name: &str,
    ) -> Option<(Pos, u64, &HashMap<Pos, String>)> {
        self.saved_schematics
            .get(name.trim())
            .map(|schematic| (schematic.size, schematic.revision, &schematic.blocks))
    }

    /// Save a composite region to this world's session-local schematic pool.
    pub fn save_region(&mut self, name: &str, from: Pos, to: Pos) -> Result<Value> {
        let name = name.trim();
        if name.is_empty() {
            return err("name must not be empty");
        }
        let (min, max, _) = self.check_region(from, to, None)?;
        let mut size = [0; 3];
        for axis in 0..3 {
            size[axis] =
                i32::try_from(i64::from(max[axis]) - i64::from(min[axis]) + 1).map_err(|_| {
                    HarnessError("saved region size exceeds supported dimensions".into())
                })?;
        }
        let blocks = self
            .composite()
            .into_iter()
            .filter(|(pos, _)| in_region(*pos, min, max))
            .map(|(pos, block)| {
                Ok((
                    position_from_i64(
                        [
                            i64::from(pos[0]) - i64::from(min[0]),
                            i64::from(pos[1]) - i64::from(min[1]),
                            i64::from(pos[2]) - i64::from(min[2]),
                        ],
                        "saved schematic offset",
                    )?,
                    block,
                ))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        if blocks.is_empty() {
            return err("cannot save an empty region");
        }

        let count = blocks.len();
        let revision = self
            .saved_schematics
            .get(name)
            .map_or(1, |schematic| schematic.revision.saturating_add(1));
        self.saved_schematics.insert(
            name.to_string(),
            SavedSchematic {
                size,
                revision,
                blocks,
            },
        );
        Ok(json!({
            "tool": "save",
            "name": name,
            "blocks": count,
            "revision": revision,
            "bounds": [min[0], min[1], min[2], max[0], max[1], max[2]],
        }))
    }

    /// Load a saved session-local schematic, placing its region minimum at `dest`.
    pub fn load_region(&mut self, name: &str, dest: Pos) -> Result<Value> {
        let name = name.trim();
        if name.is_empty() {
            return err("name must not be empty");
        }
        let schematic = self.saved_schematics.get(name).ok_or_else(|| {
            HarnessError(format!(
                "saved schematic '{name}' does not exist in this session"
            ))
        })?;
        let idx = self.writable_active_idx()?;
        self.check_pos(dest, "dest_pos")?;
        let max = [
            i64::from(dest[0]) + i64::from(schematic.size[0]) - 1,
            i64::from(dest[1]) + i64::from(schematic.size[1]) - 1,
            i64::from(dest[2]) + i64::from(schematic.size[2]) - 1,
        ];
        if max
            .iter()
            .any(|coordinate| i32::try_from(*coordinate).is_err())
        {
            return err("loaded region exceeds coordinate range");
        }
        let max = max.map(|coordinate| coordinate as i32);
        self.check_pos(max, "loaded region max")?;
        let writes = schematic
            .blocks
            .iter()
            .map(|(local, block)| {
                Ok((
                    translate_pos(
                        dest,
                        [
                            i64::from(local[0]),
                            i64::from(local[1]),
                            i64::from(local[2]),
                        ],
                        "loaded schematic",
                    )?,
                    Some(block.clone()),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary("load", stats, idx))
    }

    /// Add a validated, immutable schematic as the bottom layer.
    pub fn load_user_provided(&mut self, blocks: Vec<(Pos, String)>) -> Result<()> {
        if self
            .layers
            .iter()
            .any(|layer| layer.name == USER_PROVIDED_LAYER)
        {
            return err("the user_provided layer is already loaded");
        }
        if blocks.is_empty() {
            return err("the uploaded schematic contains no non-air blocks");
        }

        let mut layer_blocks = HashMap::with_capacity(blocks.len());
        for (pos, block) in blocks {
            self.check_pos(pos, "schematic position")?;
            let canonical = normalize_block(&block).map_err(HarnessError)?;
            layer_blocks.insert(pos, canonical);
        }
        if layer_blocks.is_empty() {
            return err("the uploaded schematic contains no non-air blocks");
        }

        self.layers.insert(
            0,
            Layer {
                name: USER_PROVIDED_LAYER.to_string(),
                enabled: true,
                read_only: true,
                blocks: layer_blocks,
            },
        );
        self.active = "default".to_string();
        self.undo.clear();
        self.exported_path = None;
        Ok(())
    }

    /// Path of the last successful `export_litematic`, if any.
    pub fn exported_path(&self) -> Option<&Path> {
        self.exported_path.as_deref()
    }

    /// Record a successful harness-managed export without coupling world state
    /// to filesystem operations.
    pub fn record_exported_path(&mut self, path: impl Into<PathBuf>) {
        self.exported_path = Some(path.into());
    }

    /// Inclusive world bounds as `[x0, y0, z0, x1, y1, z1]`.
    pub fn world_bounds(&self) -> [i32; 6] {
        [
            self.bounds_min[0],
            self.bounds_min[1],
            self.bounds_min[2],
            self.bounds_max[0],
            self.bounds_max[1],
            self.bounds_max[2],
        ]
    }

    pub fn max_fill_blocks(&self) -> i64 {
        self.max_fill_blocks
    }

    pub fn max_shape_blocks(&self) -> i64 {
        self.max_shape_blocks
    }

    pub fn active_layer(&self) -> &str {
        &self.active
    }

    /// The composite block map (enabled layers, bottom-to-top, later wins).
    pub fn composite(&self) -> HashMap<Pos, String> {
        self.composite_excluding_layers(&HashSet::new())
    }

    /// The enabled-layer composite with viewer-hidden layers omitted.
    pub fn composite_excluding_layers(
        &self,
        hidden_layers: &HashSet<String>,
    ) -> HashMap<Pos, String> {
        let mut out = HashMap::new();
        for layer in &self.layers {
            if layer.enabled && !hidden_layers.contains(&layer.name) {
                out.extend(layer.blocks.iter().map(|(p, b)| (*p, b.clone())));
            }
        }
        out
    }

    /// The composite block at `pos`, if any.
    pub fn composite_at(&self, pos: Pos) -> Option<&str> {
        self.layers
            .iter()
            .rev()
            .filter(|l| l.enabled)
            .find_map(|l| l.blocks.get(&pos).map(String::as_str))
    }

    // -- validation helpers -------------------------------------------------

    fn check_coord_range(&self, pos: Pos, what: &str) -> Result<()> {
        let y = pos[1];
        if !(COORD_MIN..=COORD_MAX).contains(&y) {
            return err(format!(
                "{what} coordinate y = {y} is outside the valid range [{COORD_MIN}, {COORD_MAX}]"
            ));
        }
        Ok(())
    }

    fn in_world(&self, pos: Pos) -> bool {
        (0..3).all(|a| pos[a] >= self.bounds_min[a] && pos[a] <= self.bounds_max[a])
    }

    fn check_in_world(&self, pos: Pos) -> Result<()> {
        if self.in_world(pos) {
            Ok(())
        } else {
            err(format!(
                "position {} is outside world bounds {:?}..{:?}",
                fmt_pos(pos),
                self.bounds_min,
                self.bounds_max
            ))
        }
    }

    fn check_pos(&self, pos: Pos, what: &str) -> Result<()> {
        self.check_coord_range(pos, what)?;
        self.check_in_world(pos)
    }

    /// Validate one layer name against the fixed grammar set.
    fn check_layer_name(name: &str) -> Result<()> {
        const NAMES: [&str; 10] = [
            "default",
            USER_PROVIDED_LAYER,
            "l1",
            "l2",
            "l3",
            "l4",
            "l5",
            "l6",
            "l7",
            "l8",
        ];
        if NAMES.contains(&name) {
            Ok(())
        } else {
            err(format!(
                "invalid layer name '{name}'; expected \"default\", \"{USER_PROVIDED_LAYER}\", or one of \"l1\"..=\"l8\""
            ))
        }
    }

    fn editable_layer_count(&self) -> usize {
        self.layers
            .iter()
            .filter(|layer| layer.name != "default" && !layer.read_only)
            .count()
    }

    /// Validate and normalise a region. When `cap` is set, reject volumes
    /// above it with a "split the call" message.
    fn check_region(&self, from: Pos, to: Pos, cap: Option<i64>) -> Result<(Pos, Pos, u128)> {
        self.check_pos(from, "from_pos")?;
        self.check_pos(to, "to_pos")?;
        let min = [from[0].min(to[0]), from[1].min(to[1]), from[2].min(to[2])];
        let max = [from[0].max(to[0]), from[1].max(to[1]), from[2].max(to[2])];
        let mut volume = 1u128;
        for axis in 0..3 {
            let dimension = (i64::from(max[axis]) - i64::from(min[axis]) + 1) as u128;
            volume = volume
                .checked_mul(dimension)
                .ok_or_else(|| HarnessError("region volume exceeds the supported range".into()))?;
        }
        if let Some(cap) = cap {
            if volume > cap as u128 {
                return err(format!(
                    "region volume {volume} exceeds fill block limit ({cap}); split the call into smaller regions"
                ));
            }
        }
        Ok((min, max, volume))
    }

    fn layer_idx(&self, name: &str) -> Result<usize> {
        Self::check_layer_name(name)?;
        self.layers
            .iter()
            .position(|l| l.name == name)
            .ok_or_else(|| HarnessError(format!("layer '{name}' does not exist")))
    }

    fn active_idx(&self) -> usize {
        self.layers
            .iter()
            .position(|l| l.name == self.active)
            .expect("active layer invariant")
    }

    /// Index of the active layer for a build tool: it must exist (invariant)
    /// and be enabled.
    fn writable_active_idx(&self) -> Result<usize> {
        let idx = self.active_idx();
        if self.layers[idx].read_only {
            err(format!(
                "active layer '{}' is read-only; select an editable layer before building",
                self.active
            ))
        } else if self.layers[idx].enabled {
            Ok(idx)
        } else {
            err(format!(
                "active layer '{}' is disabled; enable it with layer_set_enabled or select another layer",
                self.active
            ))
        }
    }

    // -- mutation plumbing --------------------------------------------------

    pub(crate) fn begin_position_capture(&mut self, limit: usize) {
        self.position_capture = Some(PositionCapture {
            limit,
            affected: None,
        });
    }

    pub(crate) fn finish_position_capture(&mut self) -> Option<AffectedPositions> {
        self.position_capture
            .take()
            .and_then(|capture| capture.affected)
    }

    fn push_undo(&mut self, entry: UndoEntry) {
        self.undo.push_back(entry);
        while self.undo.len() > UNDO_LIMIT {
            self.undo.pop_front();
        }
    }

    fn layer_snapshot(&self) -> (Vec<Layer>, String) {
        (self.layers.clone(), self.active.clone())
    }

    fn push_layers_undo(&mut self, snapshot: (Vec<Layer>, String)) {
        self.push_undo(UndoEntry {
            active_before: snapshot.1,
            kind: UndoKind::Layers(snapshot.0),
        });
    }

    /// Apply a pre-validated write set to one layer as a single undoable
    /// mutation. `None` removes a block. Duplicate positions: last wins.
    fn apply_writes(&mut self, layer_idx: usize, writes: Vec<(Pos, Option<String>)>) -> Stats {
        let layer_name = self.layers[layer_idx].name.clone();
        let mut deduped: HashMap<Pos, Option<String>> = HashMap::new();
        for (pos, block) in writes {
            deduped.insert(pos, block);
        }
        let mut affected = self.position_capture.as_ref().map(|capture| {
            (
                capture.limit,
                AffectedPositions {
                    layer: layer_name.clone(),
                    total: 0,
                    positions: Vec::new(),
                },
            )
        });
        let mut stats = Stats::default();
        let mut state_warnings = BTreeSet::new();
        let mut before: Vec<(String, Pos, Option<String>)> = Vec::new();
        for (pos, after) in &deduped {
            let prior = self.layers[layer_idx].blocks.get(pos).cloned();
            if let Some(block) = after {
                let missing = missing_block_properties(block);
                if !missing.is_empty() {
                    state_warnings.insert(format!(
                        "{} is missing catalog properties: {}; the state may not render as intended (catalog metadata may be incomplete)",
                        display_block(block),
                        missing.join(", ")
                    ));
                }
            }
            match (&prior, after) {
                (None, Some(_)) => stats.added += 1,
                (Some(_), Some(_)) => stats.replaced += 1,
                (Some(_), None) => stats.removed += 1,
                (None, None) => {}
            }
            if prior != *after {
                if let Some((limit, affected)) = &mut affected {
                    affected.total += 1;
                    if affected.positions.len() < *limit {
                        let before_composite = self.composite_at(*pos);
                        let after_composite = self
                            .layers
                            .iter()
                            .enumerate()
                            .rev()
                            .filter(|(_, layer)| layer.enabled)
                            .find_map(|(idx, layer)| {
                                if idx == layer_idx {
                                    after.as_deref()
                                } else {
                                    layer.blocks.get(pos).map(String::as_str)
                                }
                            });
                        affected.positions.push(AffectedPosition {
                            pos: *pos,
                            composite_changed: before_composite != after_composite,
                        });
                    }
                }
                before.push((layer_name.clone(), *pos, prior));
            }
        }
        stats.warnings = state_warnings.into_iter().collect();
        if let Some((_, mut affected)) = affected {
            affected.positions.sort_unstable_by_key(|entry| entry.pos);
            self.position_capture.as_mut().unwrap().affected = Some(affected);
        }
        if !before.is_empty() {
            let active_before = self.active.clone();
            self.push_undo(UndoEntry {
                active_before,
                kind: UndoKind::Blocks(before),
            });
        }
        for (pos, after) in deduped {
            match after {
                Some(block) => {
                    self.layers[layer_idx].blocks.insert(pos, block);
                }
                None => {
                    self.layers[layer_idx].blocks.remove(&pos);
                }
            }
        }
        stats
    }

    fn layer_bounds(&self, layer_idx: usize) -> Option<[i32; 6]> {
        occupied_bounds(&self.layers[layer_idx].blocks)
    }

    fn summary(&self, tool: &str, stats: Stats, layer_idx: usize) -> Value {
        json!({
            "tool": tool,
            "blocks_added": stats.added,
            "blocks_replaced": stats.replaced,
            "blocks_removed": stats.removed,
            "bounds": self.layer_bounds(layer_idx),
            "warnings": bounded_warnings(stats.warnings),
        })
    }

    fn summary_active(&self, tool: &str, stats: Stats) -> Value {
        let idx = self.active_idx();
        self.summary(tool, stats, idx)
    }

    // -- query tools --------------------------------------------------------

    /// `bounds()` — occupied extent of the composite, or null if empty.
    pub fn bounds_tool(&self) -> Value {
        let composite = self.composite();
        json!({
            "tool": "bounds",
            "bounds": occupied_bounds(&composite),
            "blocks": composite.len(),
        })
    }

    /// `count(block_id)` — composite count matching a block id and optional
    /// state properties.
    pub fn count(&self, block: &str) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        let n = self
            .composite()
            .values()
            .filter(|b| block_matches_query(b, &canonical))
            .count();
        Ok(json!({
            "tool": "count",
            "block": display_block(&canonical),
            "count": n,
        }))
    }

    /// `inspect(region)` — counts, samples and occupied bounds of the
    /// composite within `region` (whole world when omitted).
    pub fn inspect(&self, region: Option<(Pos, Pos)>) -> Result<Value> {
        let (min, max) = match region {
            Some((a, b)) => {
                let (min, max, _) = self.check_region(a, b, None)?;
                (min, max)
            }
            None => (self.bounds_min, self.bounds_max),
        };
        let composite = self.composite();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut inside: Vec<(&Pos, &String)> = Vec::new();
        for (pos, block) in &composite {
            if in_region(*pos, min, max) {
                *counts.entry(display_block(block).to_string()).or_default() += 1;
                inside.push((pos, block));
            }
        }
        inside.sort_by_key(|(p, _)| **p);
        let samples: Vec<Value> = inside
            .iter()
            .take(16)
            .map(|(p, b)| json!({"pos": p, "block": display_block(b)}))
            .collect();
        let occupied: Option<HashMap<Pos, String>> = if inside.is_empty() {
            None
        } else {
            Some(inside.iter().map(|(p, b)| (**p, (*b).clone())).collect())
        };
        Ok(json!({
            "tool": "inspect",
            "region": [min, max],
            "total_blocks": inside.len(),
            "counts": counts,
            "occupied_bounds": occupied.and_then(|m| occupied_bounds(&m)),
            "samples": samples,
            "samples_truncated": inside.len() > 16,
        }))
    }

    /// `find(block_id, region)` — up to 256 matching composite positions
    /// (sorted) plus the total count.
    pub fn find(&self, block: &str, region: Option<(Pos, Pos)>) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        let (min, max) = match region {
            Some((a, b)) => {
                let (min, max, _) = self.check_region(a, b, None)?;
                (min, max)
            }
            None => (self.bounds_min, self.bounds_max),
        };
        let composite = self.composite();
        let mut hits: Vec<Pos> = composite
            .iter()
            .filter(|(p, b)| block_matches_query(b, &canonical) && in_region(**p, min, max))
            .map(|(p, _)| *p)
            .collect();
        hits.sort();
        let total = hits.len();
        Ok(json!({
            "tool": "find",
            "block": display_block(&canonical),
            "total": total,
            "truncated": total > 256,
            "positions": hits.into_iter().take(256).collect::<Vec<_>>(),
        }))
    }

    // -- layer tools --------------------------------------------------------

    /// `layer_list()` — stack order, enabled flags, per-layer counts.
    pub fn layer_list(&self) -> Value {
        json!({
            "tool": "layer_list",
            "active_layer": self.active,
            "layers": self.layers.iter().map(|l| json!({
                "name": l.name,
                "enabled": l.enabled,
                "read_only": l.read_only,
                "blocks": l.blocks.len(),
            })).collect::<Vec<_>>(),
        })
    }

    /// `layer_create(name)` — new empty enabled layer on top of the stack.
    pub fn layer_create(&mut self, name: &str) -> Result<Value> {
        Self::check_layer_name(name)?;
        if name == "default" {
            return err("layer 'default' already exists");
        }
        if name == USER_PROVIDED_LAYER {
            return err(format!(
                "layer '{USER_PROVIDED_LAYER}' is reserved for uploaded schematics"
            ));
        }
        if self.layers.iter().any(|l| l.name == name) {
            return err(format!("layer '{name}' already exists"));
        }
        if self.editable_layer_count() >= MAX_LAYERS {
            return err(format!(
                "layer cap reached ({MAX_LAYERS} editable layers; default and user_provided do not count)"
            ));
        }
        let snapshot = self.layer_snapshot();
        self.layers.push(Layer {
            name: name.to_string(),
            enabled: true,
            read_only: false,
            blocks: HashMap::new(),
        });
        self.push_layers_undo(snapshot);
        Ok(json!({
            "tool": "layer_create",
            "layer": name,
            "enabled": true,
            "layers": self.editable_layer_count(),
        }))
    }

    /// `layer_delete(name)` — remove a layer and its blocks.
    pub fn layer_delete(&mut self, name: &str) -> Result<Value> {
        Self::check_layer_name(name)?;
        if name == "default" {
            return err("layer 'default' cannot be deleted");
        }
        let idx = self.layer_idx(name)?;
        if self.layers[idx].read_only {
            return err(format!("layer '{name}' is read-only and cannot be deleted"));
        }
        let snapshot = self.layer_snapshot();
        let removed = self.layers.remove(idx);
        if self.active == name {
            self.active = "default".to_string();
        }
        self.push_layers_undo(snapshot);
        Ok(json!({
            "tool": "layer_delete",
            "layer": name,
            "blocks_removed": removed.blocks.len(),
        }))
    }

    /// `layer_set_enabled(name, enabled)` — toggle composite visibility.
    pub fn layer_set_enabled(&mut self, name: &str, enabled: bool) -> Result<Value> {
        let idx = self.layer_idx(name)?;
        if name == "default" && !enabled {
            return err("layer 'default' is always enabled");
        }
        if self.layers[idx].read_only && !enabled {
            return err(format!(
                "layer '{name}' is read-only and cannot be disabled"
            ));
        }
        if self.layers[idx].enabled == enabled {
            return Ok(json!({
                "tool": "layer_set_enabled",
                "layer": name,
                "enabled": enabled,
            }));
        }
        let snapshot = self.layer_snapshot();
        self.layers[idx].enabled = enabled;
        self.push_layers_undo(snapshot);
        Ok(json!({
            "tool": "layer_set_enabled",
            "layer": name,
            "enabled": enabled,
        }))
    }

    /// `layer_select(name)` — set the active (writing) layer.
    pub fn layer_select(&mut self, name: &str) -> Result<Value> {
        let idx = self.layer_idx(name)?;
        if self.layers[idx].read_only {
            return err(format!(
                "layer '{name}' is read-only and cannot be selected"
            ));
        }
        if self.active != name {
            let snapshot = self.layer_snapshot();
            self.active = name.to_string();
            self.push_layers_undo(snapshot);
        }
        Ok(json!({
            "tool": "layer_select",
            "active_layer": name,
        }))
    }

    /// `clear_layer(name)` — empty a layer, keeping name/flag/position.
    pub fn clear_layer(&mut self, name: &str) -> Result<Value> {
        let idx = self.layer_idx(name)?;
        if self.layers[idx].read_only {
            return err(format!("layer '{name}' is read-only and cannot be cleared"));
        }
        let removed = self.layers[idx].blocks.len();
        if removed > 0 {
            let snapshot = self.layer_snapshot();
            self.layers[idx].blocks.clear();
            self.push_layers_undo(snapshot);
        }
        Ok(json!({
            "tool": "clear_layer",
            "layer": name,
            "blocks_removed": removed,
        }))
    }

    /// `copy_layer(name, new_name)` — snapshot a layer's blocks into a new
    /// layer on top of the stack (same enabled flag as the source).
    pub fn copy_layer(&mut self, name: &str, new_name: &str) -> Result<Value> {
        Self::check_layer_name(new_name)?;
        if new_name == "default" {
            return err("layer 'default' already exists");
        }
        if new_name == USER_PROVIDED_LAYER {
            return err(format!(
                "layer '{USER_PROVIDED_LAYER}' is reserved for uploaded schematics"
            ));
        }
        let src = self.layer_idx(name)?;
        if self.layers.iter().any(|l| l.name == new_name) {
            return err(format!("layer '{new_name}' already exists"));
        }
        if self.editable_layer_count() >= MAX_LAYERS {
            return err(format!(
                "layer cap reached ({MAX_LAYERS} editable layers; default and user_provided do not count)"
            ));
        }
        let snapshot = self.layer_snapshot();
        let copy = Layer {
            name: new_name.to_string(),
            enabled: self.layers[src].enabled,
            read_only: false,
            blocks: self.layers[src].blocks.clone(),
        };
        let n = copy.blocks.len();
        self.layers.push(copy);
        self.push_layers_undo(snapshot);
        Ok(json!({
            "tool": "copy_layer",
            "layer": new_name,
            "source": name,
            "blocks": n,
        }))
    }

    // -- placement primitives ----------------------------------------------

    /// `place(block, pos)` — place a single block in the active layer.
    pub fn place(&mut self, block: &str, pos: Pos) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        self.check_pos(pos, "pos")?;
        let idx = self.writable_active_idx()?;
        let stats = self.apply_writes(idx, vec![(pos, Some(canonical))]);
        Ok(self.summary_active("place", stats))
    }

    /// `fill(block, from, to)` — solid box, volume ≤ `MAX_FILL`.
    pub fn fill(&mut self, block: &str, from: Pos, to: Pos) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        let (min, max, _) = self.check_region(from, to, Some(self.max_fill_blocks))?;
        let idx = self.writable_active_idx()?;
        let writes = region_positions(min, max)
            .into_iter()
            .map(|p| (p, Some(canonical.clone())))
            .collect();
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("fill", stats))
    }

    /// `replace(block, from, to, only_matching, target)` — overwrite a
    /// region, optionally only cells whose current id equals `target`
    /// (required when `only_matching` is set).
    pub fn replace(
        &mut self,
        block: &str,
        from: Pos,
        to: Pos,
        only_matching: bool,
        target: Option<&str>,
    ) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        let target_canonical = if only_matching {
            let t = target.ok_or_else(|| {
                HarnessError("target is required when only_matching is true".to_string())
            })?;
            Some(normalize_block(t).map_err(HarnessError)?)
        } else {
            None
        };
        let region_cap = if only_matching {
            None
        } else {
            Some(self.max_fill_blocks)
        };
        let (min, max, _) = self.check_region(from, to, region_cap)?;
        let idx = self.writable_active_idx()?;
        let writes: Vec<(Pos, Option<String>)> = match &target_canonical {
            Some(target) => self.layers[idx]
                .blocks
                .iter()
                .filter(|(p, b)| in_region(**p, min, max) && block_matches_query(b, target))
                .map(|(p, _)| (*p, Some(canonical.clone())))
                .collect(),
            None => region_positions(min, max)
                .into_iter()
                .map(|p| (p, Some(canonical.clone())))
                .collect(),
        };
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("replace", stats))
    }

    /// `fill_weighted(palette, from, to, seed)` — deterministic weighted
    /// mix. The block at each coordinate derives from `hash(seed, x, y, z)`
    /// (see [`cell_hash`]), so the result is independent of call order and
    /// region splitting.
    pub fn fill_weighted(
        &mut self,
        palette: &BTreeMap<String, i64>,
        from: Pos,
        to: Pos,
        seed: Option<i64>,
    ) -> Result<Value> {
        let entries = validate_palette(palette)?;
        let (min, max, _) = self.check_region(from, to, Some(self.max_fill_blocks))?;
        let idx = self.writable_active_idx()?;
        let seed = seed.unwrap_or(0);
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut writes = Vec::new();
        for pos in region_positions(min, max) {
            let block = choose_weighted(&entries, seed, pos);
            *counts.entry(display_block(&block).to_string()).or_default() += 1;
            writes.push((pos, Some(block)));
        }
        let stats = self.apply_writes(idx, writes);
        let mut out = self.summary_active("fill_weighted", stats);
        out["counts"] = json!(counts);
        Ok(out)
    }

    /// `replace_weighted(palette, from, to, target, seed)` — texture pass:
    /// replace only cells matching `target` (active layer) with a weighted
    /// mix. Zero matches is a zero-count summary, not an error.
    pub fn replace_weighted(
        &mut self,
        palette: &BTreeMap<String, i64>,
        from: Pos,
        to: Pos,
        target: &str,
        seed: Option<i64>,
    ) -> Result<Value> {
        let entries = validate_palette(palette)?;
        let target = normalize_block(target).map_err(HarnessError)?;
        let (min, max, _) = self.check_region(from, to, None)?;
        let idx = self.writable_active_idx()?;
        let seed = seed.unwrap_or(0);
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut writes = Vec::new();
        let cells: Vec<Pos> = self.layers[idx]
            .blocks
            .iter()
            .filter(|(p, b)| in_region(**p, min, max) && block_matches_query(b, &target))
            .map(|(p, _)| *p)
            .collect();
        for pos in cells {
            let block = choose_weighted(&entries, seed, pos);
            *counts.entry(display_block(&block).to_string()).or_default() += 1;
            writes.push((pos, Some(block)));
        }
        let stats = self.apply_writes(idx, writes);
        let mut out = self.summary_active("replace_weighted", stats);
        out["counts"] = json!(counts);
        out["matched_before"] = json!(out["counts"]
            .as_object()
            .map(|m| { m.values().filter_map(|v| v.as_u64()).sum::<u64>() }));
        Ok(out)
    }

    // -- structural primitives ---------------------------------------------

    /// `shell(block, thickness, from, to)` — hollow box (walls, floor and
    /// ceiling), `thickness` blocks deep. Volume ≤ `MAX_FILL`.
    pub fn shell(&mut self, block: &str, thickness: i32, from: Pos, to: Pos) -> Result<Value> {
        self.shape("shell", block, thickness, from, to)
    }

    /// `hollow_shell(block, thickness, from, to)` — walls only.
    pub fn hollow_shell(
        &mut self,
        block: &str,
        thickness: i32,
        from: Pos,
        to: Pos,
    ) -> Result<Value> {
        self.shape("hollow_shell", block, thickness, from, to)
    }

    /// `outline(block, from, to)` — only the 12 edges of the box.
    pub fn outline(&mut self, block: &str, from: Pos, to: Pos) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        let (min, max, _) = self.check_region(from, to, Some(self.max_fill_blocks))?;
        let idx = self.writable_active_idx()?;
        let writes: Vec<(Pos, Option<String>)> = region_positions(min, max)
            .into_iter()
            .filter(|p| {
                let on_boundary = (0..3)
                    .map(|a| p[a] == min[a] || p[a] == max[a])
                    .filter(|&b| b)
                    .count();
                on_boundary >= 2
            })
            .map(|p| (p, Some(canonical.clone())))
            .collect();
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("outline", stats))
    }

    fn shape(
        &mut self,
        tool: &str,
        block: &str,
        thickness: i32,
        from: Pos,
        to: Pos,
    ) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        if thickness < 1 {
            return err(format!("thickness must be at least 1, got {thickness}"));
        }
        let t = thickness;
        let (min, max, _) = self.check_region(from, to, Some(self.max_fill_blocks))?;
        let idx = self.writable_active_idx()?;
        let writes: Vec<(Pos, Option<String>)> = region_positions(min, max)
            .into_iter()
            .filter(|p| {
                let in_wall_band = i64::from(p[0]) - i64::from(min[0]) < i64::from(t)
                    || i64::from(max[0]) - i64::from(p[0]) < i64::from(t)
                    || i64::from(p[2]) - i64::from(min[2]) < i64::from(t)
                    || i64::from(max[2]) - i64::from(p[2]) < i64::from(t);
                if tool == "shell" {
                    in_wall_band
                        || i64::from(p[1]) - i64::from(min[1]) < i64::from(t)
                        || i64::from(max[1]) - i64::from(p[1]) < i64::from(t)
                } else {
                    // hollow_shell: walls only, every height
                    in_wall_band
                }
            })
            .map(|p| (p, Some(canonical.clone())))
            .collect();
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active(tool, stats))
    }

    /// `line(block, from, to)` — straight 3D line (DDA with rounding;
    /// axis-aligned lines are exact 1D runs).
    pub fn line(&mut self, block: &str, from: Pos, to: Pos) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        self.check_pos(from, "from_pos")?;
        self.check_pos(to, "to_pos")?;
        let steps = (0..3)
            .map(|axis| (i64::from(to[axis]) - i64::from(from[axis])).abs())
            .max()
            .unwrap_or(0);
        let line_length = steps + 1;
        if line_length > self.max_fill_blocks {
            return err(format!(
                "line length {} exceeds fill block limit ({}); split the call",
                line_length, self.max_fill_blocks
            ));
        }
        let idx = self.writable_active_idx()?;
        let mut writes = Vec::new();
        for i in 0..=steps {
            let pos = if steps == 0 {
                from
            } else {
                std::array::from_fn(|axis| {
                    let start = i64::from(from[axis]);
                    let delta = i64::from(to[axis]) - start;
                    (start as f64 + delta as f64 * i as f64 / steps as f64).round() as i32
                })
            };
            writes.push((pos, Some(canonical.clone())));
        }
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("line", stats))
    }

    /// `slope(block, from, to, direction)` — wedge/ramp. For `direction`
    /// `"x"`/`"z"` the top height interpolates (floored) between `from.y`
    /// at the `from` end of the progression axis and `to.y` at the `to`
    /// end; each column fills from the region's base `y` up to that top.
    /// For `"y"` the progression axis falls back to `x` (then `z`), which
    /// still yields a linearly rising wedge. Volume ≤ `MAX_FILL`.
    pub fn slope(&mut self, block: &str, from: Pos, to: Pos, direction: Axis) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        let (min, max, _) = self.check_region(from, to, Some(self.max_fill_blocks))?;
        let idx = self.writable_active_idx()?;
        let prog = match direction {
            Axis::X | Axis::Z => direction.index(),
            Axis::Y => {
                if min[0] != max[0] {
                    0
                } else {
                    2
                }
            }
        };
        let (d0, d1) = (from[prog] as i64, to[prog] as i64);
        let (y0, y1) = (from[1] as i64, to[1] as i64);
        let base_y = min[1];
        let mut writes = Vec::new();
        for pos in region_positions(min, max) {
            let top = if d1 == d0 {
                y0
            } else {
                let num = (pos[prog] as i64 - d0) * (y1 - y0);
                floor_div(num, d1 - d0) + y0
            };
            let top = top.clamp(base_y as i64, max[1] as i64) as i32;
            if pos[1] <= top {
                writes.push((pos, Some(canonical.clone())));
            }
        }
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("slope", stats))
    }

    // -- derived shape primitives (optional tools) --------------------------
    //
    // Integer arithmetic only: every predicate compares squared distances
    // (scaled by |axis|^2 for irrational axis lengths), so results are
    // deterministic across languages. `axis` arguments are direction
    // vectors — only their direction matters, never their magnitude.

    /// `ball(block, center, inner_radius, outer_radius)` — blocks whose
    /// distance from `center` lies in `[inner_radius, outer_radius]`.
    /// `inner_radius = 0` is a solid ball.
    pub fn ball(
        &mut self,
        block: &str,
        center: Pos,
        inner_radius: i32,
        outer_radius: i32,
    ) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        check_radius("inner_radius", inner_radius, 0, 16)?;
        check_radius("outer_radius", outer_radius, 0, 16)?;
        if inner_radius > outer_radius {
            return err(format!(
                "inner_radius ({inner_radius}) must not exceed outer_radius ({outer_radius})"
            ));
        }
        self.check_pos(center, "center")?;
        let (lo2, hi2) = ((inner_radius as i64).pow(2), (outer_radius as i64).pow(2));
        let points = shape_points(center, outer_radius, |r| {
            let d2 = dot3(r, r);
            d2 >= lo2 && d2 <= hi2
        })?;
        self.apply_shape("ball", canonical, points)
    }

    /// `cylinder(block, center, axis, radius, height)` — solid cylinder:
    /// base disk perpendicular to `axis` at `center`, extending `height`
    /// blocks along the (normalised) `axis` direction.
    pub fn cylinder(
        &mut self,
        block: &str,
        center: Pos,
        axis: Pos,
        radius: i32,
        height: i32,
    ) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        check_radius("radius", radius, 1, 16)?;
        check_radius("height", height, 1, 32)?;
        let axis = AxisVec::parse(axis)?;
        self.check_pos(center, "center")?;
        let points = shape_points(center, height + radius, |r| {
            let (_, perp_num) = axial_and_perp(r, axis);
            perp_num <= radius as i64 * radius as i64 * axis.len2
        })?
        .into_iter()
        .filter(|p| in_axial_range(*p, center, axis, height))
        .collect();
        self.apply_shape("cylinder", canonical, points)
    }

    /// `cone(block, center, axis, base_radius, height)` — solid cone with
    /// apex at `center`, extending `height` blocks along `axis`; the
    /// radius grows linearly from 0 at the apex to `base_radius` at the
    /// far layer. Layer `k` (0-based from the apex) has radius
    /// `floor(base_radius * k / (height - 1))` (`height = 1` is a single
    /// disk of `base_radius`).
    pub fn cone(
        &mut self,
        block: &str,
        center: Pos,
        axis: Pos,
        base_radius: i32,
        height: i32,
    ) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        check_radius("base_radius", base_radius, 1, 16)?;
        check_radius("height", height, 1, 32)?;
        let axis = AxisVec::parse(axis)?;
        self.check_pos(center, "center")?;
        let points = shape_points(center, height + base_radius, |r| {
            let (t, perp_num) = axial_and_perp(r, axis);
            if t < 0 {
                return false;
            }
            // Axial layer index: floor of the distance along the
            // normalised axis, via integer square root.
            let layer = isqrt((t * t / axis.len2) as u64) as i64;
            let layer_radius = if height == 1 {
                base_radius as i64
            } else {
                base_radius as i64 * layer / (height - 1) as i64
            };
            perp_num <= layer_radius * layer_radius * axis.len2
        })?
        .into_iter()
        .filter(|p| in_axial_range(*p, center, axis, height))
        .collect();
        self.apply_shape("cone", canonical, points)
    }

    /// `torus(block, center, axis, major_radius, minor_radius)` — ring in
    /// the plane through `center` normal to `axis`: points at distance
    /// `major_radius` from the axis with a circular cross-section of
    /// `minor_radius`. The predicate is the squared form of
    /// `(perp_dist - major)^2 + axial_dist^2 <= minor^2`, rearranged to
    /// integer comparisons only (see `torus_contains`).
    pub fn torus(
        &mut self,
        block: &str,
        center: Pos,
        axis: Pos,
        major_radius: i32,
        minor_radius: i32,
    ) -> Result<Value> {
        let canonical = normalize_block(block).map_err(HarnessError)?;
        check_radius("major_radius", major_radius, 1, 16)?;
        check_radius("minor_radius", minor_radius, 1, 16)?;
        let axis = AxisVec::parse(axis)?;
        self.check_pos(center, "center")?;
        let points = shape_points(center, major_radius + minor_radius, |r| {
            torus_contains(r, axis, major_radius as i64, minor_radius as i64)
        })?;
        self.apply_shape("torus", canonical, points)
    }

    /// Shared tail of every shape tool: enforce `MAX_SHAPE`, world bounds
    /// and an enabled active layer, then apply as one undoable mutation.
    fn apply_shape(&mut self, tool: &str, canonical: String, points: Vec<Pos>) -> Result<Value> {
        if points.len() as i64 > self.max_shape_blocks {
            return err(format!(
                "shape volume {} exceeds MAX_SHAPE (configured limit: {}); reduce the radius or split the build",
                points.len(),
                self.max_shape_blocks
            ));
        }
        for pos in &points {
            self.check_in_world(*pos).map_err(|_| {
                HarnessError(format!(
                    "{tool} would place a block outside world bounds at {}",
                    fmt_pos(*pos)
                ))
            })?;
        }
        let idx = self.writable_active_idx()?;
        let writes = points
            .into_iter()
            .map(|p| (p, Some(canonical.clone())))
            .collect();
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active(tool, stats))
    }

    /// `copy(source_region, dest_pos)` — duplicate the active layer's
    /// blocks in `source_region` so the region's min corner lands at
    /// `dest_pos`.
    pub fn copy(&mut self, source: (Pos, Pos), dest: Pos) -> Result<Value> {
        let cells = self.capture_region(source, dest)?;
        let idx = self.writable_active_idx()?;
        let writes = cells
            .into_iter()
            .map(|(pos, block)| (pos, Some(block)))
            .collect();
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("copy", stats))
    }

    /// `move(source_region, dest_pos)` — copy then clear, atomically and
    /// as a single undoable mutation. Overlapping destinations keep the
    /// copied block (the snapshot is taken before anything is cleared).
    pub fn move_region(&mut self, source: (Pos, Pos), dest: Pos) -> Result<Value> {
        let (min, max, _) = self.check_region(source.0, source.1, None)?;
        self.check_pos(dest, "dest_pos")?;
        let idx = self.writable_active_idx()?;
        let offset = std::array::from_fn(|axis| i64::from(dest[axis]) - i64::from(min[axis]));
        let captured: Vec<(Pos, String)> = self.layers[idx]
            .blocks
            .iter()
            .filter(|(p, _)| in_region(**p, min, max))
            .map(|(p, b)| (*p, b.clone()))
            .collect();
        let destinations = captured
            .iter()
            .map(|(pos, _)| {
                let d = translate_pos(*pos, offset, "move")?;
                self.check_in_world(d)?;
                Ok(d)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut writes: Vec<(Pos, Option<String>)> =
            captured.iter().map(|(p, _)| (*p, None)).collect();
        for ((_, block), d) in captured.into_iter().zip(destinations) {
            writes.push((d, Some(block)));
        }
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("move", stats))
    }

    /// Capture the active layer's blocks in `source`, translated so the
    /// source min corner lands at `dest` (all destinations validated).
    fn capture_region(&self, source: (Pos, Pos), dest: Pos) -> Result<Vec<(Pos, String)>> {
        let (min, max, _) = self.check_region(source.0, source.1, None)?;
        self.check_pos(dest, "dest_pos")?;
        let idx = self.writable_active_idx()?;
        let offset = std::array::from_fn(|axis| i64::from(dest[axis]) - i64::from(min[axis]));
        let mut out = Vec::new();
        for (pos, block) in &self.layers[idx].blocks {
            if in_region(*pos, min, max) {
                let d = translate_pos(*pos, offset, "copy")?;
                self.check_in_world(d)?;
                out.push((d, block.clone()));
            }
        }
        Ok(out)
    }

    /// `mirror(axis, plane_pos)` — reflect the active layer across the
    /// axis-aligned plane at `plane_pos` (originals are kept). Any mirrored
    /// block landing outside the world rejects the whole call.
    pub fn mirror(&mut self, axis: Axis, plane_pos: i32) -> Result<Value> {
        if axis == Axis::Y {
            self.check_coord_range([0, plane_pos, 0], "plane_pos")?;
        }
        let idx = self.writable_active_idx()?;
        let a = axis.index();
        let mut writes = Vec::new();
        for (pos, block) in &self.layers[idx].blocks {
            let mut reflected = pos.map(i64::from);
            reflected[a] = 2 * i64::from(plane_pos) - i64::from(pos[a]);
            let d = position_from_i64(reflected, "mirrored")?;
            self.check_in_world(d).map_err(|_| {
                HarnessError(format!(
                    "mirroring block at {} across plane {plane_pos} would leave world bounds at {}",
                    fmt_pos(*pos),
                    fmt_pos(d)
                ))
            })?;
            let transformed = transform_block_state(block, Some(a), None, 0).map_err(|error| {
                HarnessError(format!(
                    "cannot mirror block state '{}' at {}: {error}",
                    display_block(block),
                    fmt_pos(*pos)
                ))
            })?;
            writes.push((d, Some(transformed)));
        }
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("mirror", stats))
    }

    /// `rotate(degrees, axis, pivot)` — rotate the whole active layer
    /// around `axis` through `pivot` (right-hand rule). Original positions
    /// are vacated unless a rotated block lands there.
    pub fn rotate(&mut self, degrees: i32, axis: Axis, pivot: Pos) -> Result<Value> {
        if !matches!(degrees, 90 | 180 | 270) {
            return err(format!(
                "degrees must be one of 90, 180, 270; got {degrees}"
            ));
        }
        self.check_coord_range(pivot, "pivot")?;
        let idx = self.writable_active_idx()?;
        let originals: Vec<(Pos, String)> = self.layers[idx]
            .blocks
            .iter()
            .map(|(p, b)| (*p, b.clone()))
            .collect();
        let mut writes: Vec<(Pos, Option<String>)> =
            originals.iter().map(|(p, _)| (*p, None)).collect();
        for (pos, block) in &originals {
            let rel = [
                i64::from(pos[0]) - i64::from(pivot[0]),
                i64::from(pos[1]) - i64::from(pivot[1]),
                i64::from(pos[2]) - i64::from(pivot[2]),
            ];
            let r = rotate_point(rel, axis, degrees);
            let d = position_from_i64(
                [
                    i64::from(pivot[0]) + r[0],
                    i64::from(pivot[1]) + r[1],
                    i64::from(pivot[2]) + r[2],
                ],
                "rotated",
            )?;
            self.check_in_world(d)?;
            let transformed = transform_block_state(block, None, Some(axis.index()), degrees)
                .map_err(|error| {
                    HarnessError(format!(
                        "cannot rotate block state '{}' at {}: {error}",
                        display_block(block),
                        fmt_pos(*pos)
                    ))
                })?;
            writes.push((d, Some(transformed)));
        }
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("rotate", stats))
    }

    /// `clear(from, to)` — remove every block of the active layer in a
    /// region.
    pub fn clear(&mut self, from: Pos, to: Pos) -> Result<Value> {
        let (min, max, _) = self.check_region(from, to, None)?;
        let idx = self.writable_active_idx()?;
        let writes: Vec<(Pos, Option<String>)> = self.layers[idx]
            .blocks
            .keys()
            .filter(|p| in_region(**p, min, max))
            .map(|p| (*p, None))
            .collect();
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("clear", stats))
    }

    /// `paste(schematic_ref, dest_pos, mirror, rotate, region)` — insert a
    /// `.litematic` sub-schematic into the active layer. `schematic_ref`
    /// resolves against the schematics directory unless it names an
    /// existing path. Transforms apply within the schematic's local box
    /// first; then its min corner lands at `dest_pos`.
    pub fn paste(
        &mut self,
        schematic_ref: &str,
        dest: Pos,
        mirror: Option<Axis>,
        rotate_degrees: i32,
        region: Option<RegionSelector>,
    ) -> Result<Value> {
        if !matches!(rotate_degrees, 0 | 90 | 180 | 270) {
            return err(format!(
                "rotate must be one of 0, 90, 180, 270; got {rotate_degrees}"
            ));
        }
        self.check_pos(dest, "dest_pos")?;
        let _idx = self.writable_active_idx()?;
        if schematic_ref.trim().is_empty() {
            return err("schematic_ref must not be empty");
        }
        let path = self.resolve_schematic(schematic_ref);
        let selector = region.unwrap_or(RegionSelector::All);
        let blocks = read_blocks(&path, &selector).map_err(HarnessError)?;
        self.paste_blocks(blocks, dest, mirror, rotate_degrees, schematic_ref)
    }

    /// Paste a schematic from memory without resolving or reading a path.
    pub fn paste_bytes(
        &mut self,
        schematic: &[u8],
        dest: Pos,
        mirror: Option<Axis>,
        rotate_degrees: i32,
        region: Option<RegionSelector>,
    ) -> Result<Value> {
        if !matches!(rotate_degrees, 0 | 90 | 180 | 270) {
            return err(format!(
                "rotate must be one of 0, 90, 180, 270; got {rotate_degrees}"
            ));
        }
        self.check_pos(dest, "dest_pos")?;
        let _idx = self.writable_active_idx()?;
        let selector = region.unwrap_or(RegionSelector::All);
        let blocks = read_blocks_from_bytes(schematic, &selector).map_err(HarnessError)?;
        self.paste_blocks(blocks, dest, mirror, rotate_degrees, "schematic bytes")
    }

    fn paste_blocks(
        &mut self,
        blocks: Vec<(Pos, String)>,
        dest: Pos,
        mirror: Option<Axis>,
        rotate_degrees: i32,
        source: &str,
    ) -> Result<Value> {
        let idx = self.writable_active_idx()?;
        let blocks = transform_blocks(blocks, mirror, rotate_degrees).map_err(HarnessError)?;
        let mut writes = Vec::with_capacity(blocks.len());
        for (local, block) in blocks {
            let d = translate_pos(
                dest,
                [
                    i64::from(local[0]),
                    i64::from(local[1]),
                    i64::from(local[2]),
                ],
                "paste",
            )?;
            self.check_in_world(d).map_err(|_| {
                HarnessError(format!(
                    "pasting {} from {source} would place a block outside world bounds at {}",
                    display_block(&block),
                    fmt_pos(d)
                ))
            })?;
            writes.push((d, Some(block)));
        }
        let stats = self.apply_writes(idx, writes);
        Ok(self.summary_active("paste", stats))
    }

    fn resolve_schematic(&self, schematic_ref: &str) -> PathBuf {
        let direct = PathBuf::from(schematic_ref);
        if direct.exists() {
            return direct;
        }
        let in_dir = self.schematics_dir.join(schematic_ref);
        if in_dir.exists() {
            return in_dir;
        }
        // Neither exists: prefer the schematics-dir candidate when the ref
        // is a bare file name, else the literal path (read error reports it).
        if Path::new(schematic_ref).components().count() == 1 {
            in_dir
        } else {
            direct
        }
    }

    // -- utility ------------------------------------------------------------

    /// `validate()` — bounds/id checks for every layer. Remaining `barrier`
    /// blocks in the composite and states with omitted catalog properties
    /// produce warnings, not errors.
    pub fn validate(&self) -> Value {
        let mut errors: Vec<String> = Vec::new();
        let mut total_errors: usize = 0;
        let mut warnings = BTreeSet::new();
        let add = |errors: &mut Vec<String>, total: &mut usize, msg: String| {
            *total += 1;
            if errors.len() < 32 {
                errors.push(msg);
            }
        };

        for layer in &self.layers {
            let mut positions: Vec<Pos> = layer.blocks.keys().copied().collect();
            positions.sort();
            for pos in &positions {
                let block = &layer.blocks[pos];
                if !self.in_world(*pos) {
                    add(
                        &mut errors,
                        &mut total_errors,
                        format!(
                            "layer '{}': block {} at {} is outside world bounds",
                            layer.name,
                            display_block(block),
                            fmt_pos(*pos)
                        ),
                    );
                }
                if !is_valid_block(block) {
                    add(
                        &mut errors,
                        &mut total_errors,
                        format!(
                            "layer '{}': invalid block id '{}' at {}",
                            layer.name,
                            block,
                            fmt_pos(*pos)
                        ),
                    );
                }
                let missing = missing_block_properties(block);
                if !missing.is_empty() {
                    warnings.insert(format!(
                        "layer '{}': {} is missing catalog properties: {}; the state may not render as intended (catalog metadata may be incomplete)",
                        layer.name,
                        display_block(block),
                        missing.join(", ")
                    ));
                }
            }
        }

        let composite = self.composite();
        let barriers = composite
            .values()
            .filter(|block| block_matches_query(block, "minecraft:barrier"))
            .count();

        if barriers > 0 {
            warnings.insert(format!(
                "{barriers} barrier block(s) remain; a filler shape was probably never resolved with replace_weighted"
            ));
        }

        json!({
            "tool": "validate",
            "ok": total_errors == 0,
            "errors": errors,
            "error_count": total_errors,
            "warnings": bounded_warnings(warnings),
        })
    }

    /// `export_litematic(path)` — serialise the composite to a `.litematic`
    /// file. Sets [`exported_path`](World::exported_path) on success.
    pub fn export_litematic(&mut self, path: &str) -> Result<Value> {
        if path.trim().is_empty() {
            return err("path must not be empty");
        }
        let composite = self.composite();
        if composite.is_empty() {
            return err("cannot export an empty world; place some blocks first");
        }
        let block_count = composite.len();
        let (layout, occ) = SnapshotLayout::try_from_blocks(composite)
            .map_err(HarnessError)?
            .ok_or_else(|| {
                HarnessError("cannot export an empty world; place some blocks first".into())
            })?;
        let name = Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("build")
            .to_string();
        write_litematic(Path::new(path), &name, &layout).map_err(HarnessError)?;
        self.exported_path = Some(PathBuf::from(path));
        Ok(json!({
            "tool": "export_litematic",
            "path": path,
            "blocks": block_count,
            "bounds": occ,
        }))
    }

    /// `undo()` — revert the most recent mutating tool call.
    pub fn undo(&mut self) -> Result<Value> {
        let Some(entry) = self.undo.pop_back() else {
            return err("nothing to undo: history is empty");
        };
        let mut restored = 0usize;
        match entry.kind {
            UndoKind::Blocks(changes) => {
                for (layer_name, pos, before) in changes {
                    if let Some(layer) = self
                        .layers
                        .iter_mut()
                        .find(|l| l.name == layer_name && !l.read_only)
                    {
                        match before {
                            Some(block) => {
                                layer.blocks.insert(pos, block);
                            }
                            None => {
                                layer.blocks.remove(&pos);
                            }
                        }
                        restored += 1;
                    }
                }
            }
            UndoKind::Layers(layers) => {
                let protected = self.layers.iter().find(|layer| layer.read_only).cloned();
                restored = layers.iter().map(|l| l.blocks.len()).sum();
                self.layers = layers;
                if let Some(protected) = protected {
                    if let Some(idx) = self
                        .layers
                        .iter()
                        .position(|layer| layer.name == protected.name)
                    {
                        self.layers[idx] = protected;
                    } else {
                        self.layers.insert(0, protected);
                    }
                }
            }
        }
        if self.layers.iter().any(|l| l.name == entry.active_before) {
            self.active = entry.active_before;
        } else {
            self.active = "default".to_string();
        }
        Ok(json!({
            "tool": "undo",
            "blocks_restored": restored,
            "active_layer": self.active,
        }))
    }

    /// Number of undo entries currently retained (diagnostics/tests).
    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }
}

fn position_from_i64(pos: [i64; 3], operation: &str) -> Result<Pos> {
    let mut result = [0; 3];
    for axis in 0..3 {
        result[axis] = i32::try_from(pos[axis]).map_err(|_| {
            HarnessError(format!(
                "{operation} coordinate {} = {} is outside the i32 range",
                ["x", "y", "z"][axis],
                pos[axis]
            ))
        })?;
    }
    Ok(result)
}

fn translate_pos(pos: Pos, offset: [i64; 3], operation: &str) -> Result<Pos> {
    position_from_i64(
        [
            i64::from(pos[0]) + offset[0],
            i64::from(pos[1]) + offset[1],
            i64::from(pos[2]) + offset[2],
        ],
        operation,
    )
}

fn fmt_pos(pos: Pos) -> String {
    format!("({}, {}, {})", pos[0], pos[1], pos[2])
}

fn in_region(pos: Pos, min: Pos, max: Pos) -> bool {
    (0..3).all(|a| pos[a] >= min[a] && pos[a] <= max[a])
}

fn region_positions(min: Pos, max: Pos) -> Vec<Pos> {
    let mut out = Vec::new();
    for y in min[1]..=max[1] {
        for z in min[2]..=max[2] {
            for x in min[0]..=max[0] {
                out.push([x, y, z]);
            }
        }
    }
    out
}

fn occupied_bounds(blocks: &HashMap<Pos, String>) -> Option<[i32; 6]> {
    let mut iter = blocks.keys();
    let first = iter.next()?;
    let mut min = *first;
    let mut max = *first;
    for p in iter {
        for a in 0..3 {
            min[a] = min[a].min(p[a]);
            max[a] = max[a].max(p[a]);
        }
    }
    Some([min[0], min[1], min[2], max[0], max[1], max[2]])
}

/// Validate a weighted palette: 1..=8 entries, weights in `[0,100]`, at
/// least one positive. Returns `(canonical_id, weight)` pairs sorted by id
/// (the selection order, so results are deterministic).
fn validate_palette(palette: &BTreeMap<String, i64>) -> Result<Vec<(String, i64)>> {
    if palette.is_empty() {
        return err("palette must contain at least one block");
    }
    if palette.len() > 8 {
        return err(format!(
            "palette has {} entries; at most 8 are allowed",
            palette.len()
        ));
    }
    let mut by_canonical: BTreeMap<String, i64> = BTreeMap::new();
    for (id, weight) in palette {
        if !(0..=100).contains(weight) {
            return err(format!(
                "palette weight for '{id}' is {weight}; expected 0..=100"
            ));
        }
        let canonical = normalize_block(id).map_err(HarnessError)?;
        if by_canonical.insert(canonical.clone(), *weight).is_some() {
            return err(format!("palette contains duplicate block '{id}'"));
        }
    }
    if by_canonical.values().all(|w| *w == 0) {
        return err("palette weights must include at least one positive weight");
    }
    Ok(by_canonical.into_iter().collect())
}

/// Deterministic per-coordinate hash for weighted fills: a SplitMix64-style
/// mix of `(seed, x, y, z)`. Same seed + palette + coordinate always yields
/// the same block, independent of call order or region splitting.
pub fn cell_hash(seed: i64, pos: Pos) -> u64 {
    fn splitmix(mut v: u64) -> u64 {
        v = (v ^ (v >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        v = (v ^ (v >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        v ^ (v >> 31)
    }
    let mut h = (seed as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    for c in pos {
        let v = (c as i64 as u64)
            .wrapping_add(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(h.rotate_left(27));
        h = splitmix(v);
    }
    h
}

fn choose_weighted(entries: &[(String, i64)], seed: i64, pos: Pos) -> String {
    let total: u64 = entries.iter().map(|(_, w)| *w as u64).sum();
    let mut r = cell_hash(seed, pos) % total;
    for (id, w) in entries {
        let w = *w as u64;
        if w == 0 {
            continue;
        }
        if r < w {
            return id.clone();
        }
        r -= w;
    }
    entries
        .iter()
        .rev()
        .find(|(_, w)| *w > 0)
        .expect("palette has a positive weight")
        .0
        .clone()
}

fn floor_div(a: i64, b: i64) -> i64 {
    (a as f64 / b as f64).floor() as i64
}

/// Validate a bounded shape radius/height argument.
fn check_radius(name: &str, value: i32, lo: i32, hi: i32) -> Result<()> {
    if (lo..=hi).contains(&value) {
        Ok(())
    } else {
        err(format!("{name} must be in [{lo}, {hi}], got {value}"))
    }
}

/// A shape direction vector. Only its direction matters: all shape
/// predicates are invariant under positive rescaling of the vector.
#[derive(Debug, Clone, Copy)]
struct AxisVec {
    v: Pos,
    len2: i64,
}

impl AxisVec {
    fn parse(v: Pos) -> Result<Self> {
        for (i, &c) in v.iter().enumerate() {
            if !(-64..=64).contains(&c) {
                return err(format!(
                    "axis component {} = {c} is outside the valid range [-64, 64]",
                    ["x", "y", "z"][i]
                ));
            }
        }
        let len2 = v.iter().map(|&c| (c as i64).pow(2)).sum::<i64>();
        if len2 == 0 {
            return err("axis must be a non-zero direction vector");
        }
        Ok(AxisVec { v, len2 })
    }
}

fn dot3(a: [i64; 3], b: [i64; 3]) -> i64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn rel_pos(p: Pos, center: Pos) -> [i64; 3] {
    [
        p[0] as i64 - center[0] as i64,
        p[1] as i64 - center[1] as i64,
        p[2] as i64 - center[2] as i64,
    ]
}

/// For offset `r` from a shape centre: `(t, perp_num)` where
/// `t = r · axis` and `perp_num = |axis|²·|r|² − t²`, so the squared
/// perpendicular distance is the rational `perp_num / |axis|²` and the
/// squared axial distance is `t² / |axis|²` — comparisons stay integral.
fn axial_and_perp(r: [i64; 3], axis: AxisVec) -> (i64, i64) {
    let avec = [axis.v[0] as i64, axis.v[1] as i64, axis.v[2] as i64];
    let t = dot3(r, avec);
    (t, dot3(r, r) * axis.len2 - t * t)
}

/// Whether `p` lies in the axial slab `0 ≤ axial_distance < height`
/// (distance measured along the normalised axis direction).
fn in_axial_range(p: Pos, center: Pos, axis: AxisVec, height: i32) -> bool {
    let (t, _) = axial_and_perp(rel_pos(p, center), axis);
    t >= 0 && t * t < (height as i64).pow(2) * axis.len2
}

/// Torus predicate in integer form. With `D` the squared perpendicular
/// distance and `|r|² = D + axial²`, the defining inequality
/// `(√D − major)² + axial² ≤ minor²` rearranges to
/// `|r|² + major² − minor² ≤ 2·major·√D`; squaring (when the left side
/// is positive) and clearing the denominator of `D` gives the test
/// below. Exact for every axis direction and magnitude.
fn torus_contains(r: [i64; 3], axis: AxisVec, major: i64, minor: i64) -> bool {
    let (_, perp_num) = axial_and_perp(r, axis);
    let lhs = dot3(r, r) + major * major - minor * minor;
    lhs <= 0 || axis.len2 * lhs * lhs <= 4 * major * major * perp_num
}

/// Enumerate lattice points in the cube `center ± extent` satisfying
/// `pred` (called with the offset from `center`).
fn shape_points(center: Pos, extent: i32, pred: impl Fn([i64; 3]) -> bool) -> Result<Vec<Pos>> {
    let mut out = Vec::new();
    let extent = i64::from(extent);
    for y in i64::from(center[1]) - extent..=i64::from(center[1]) + extent {
        for z in i64::from(center[2]) - extent..=i64::from(center[2]) + extent {
            for x in i64::from(center[0]) - extent..=i64::from(center[0]) + extent {
                let offset = [
                    x - i64::from(center[0]),
                    y - i64::from(center[1]),
                    z - i64::from(center[2]),
                ];
                if pred(offset) {
                    out.push(position_from_i64([x, y, z], "shape")?);
                }
            }
        }
    }
    Ok(out)
}

/// Integer square root (floor) by Newton's method — no floating point.
fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Rotate `rel` by `degrees` (90/180/270) about `axis`, right-hand rule.
fn rotate_point(rel: [i64; 3], axis: Axis, degrees: i32) -> [i64; 3] {
    let (x, y, z) = (rel[0], rel[1], rel[2]);
    match (axis, degrees) {
        (Axis::X, 90) => [x, -z, y],
        (Axis::X, 180) => [x, -y, -z],
        (Axis::X, 270) => [x, z, -y],
        (Axis::Y, 90) => [z, y, -x],
        (Axis::Y, 180) => [-x, y, -z],
        (Axis::Y, 270) => [-z, y, x],
        (Axis::Z, 90) => [-y, x, z],
        (Axis::Z, 180) => [-x, -y, z],
        (Axis::Z, 270) => [y, -x, z],
        _ => rel,
    }
}

/// Layer names accepted by the grammar (`default`, `user_provided`, `l1`..=`l8`).
pub fn is_layer_name(name: &str) -> bool {
    World::check_layer_name(name).is_ok()
}

/// Resolve a `paste` region selector from a JSON value: string name,
/// integer index, or null/absent for all regions.
pub fn region_selector_from_json(value: &Value) -> Result<Option<RegionSelector>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(RegionSelector::Name(s.clone()))),
        Value::Number(n) => match n.as_u64() {
            Some(i) => Ok(Some(RegionSelector::Index(i as usize))),
            None => err("paste region index must be a non-negative integer"),
        },
        _ => err("paste region must be a string name, an integer index, or omitted"),
    }
}

/// Block ids may be referenced with or without the `minecraft:` namespace;
/// this set is used by `validate` on raw (possibly injected) layers.
pub fn canonical_block_set() -> &'static HashSet<String> {
    crate::blocks::block_ids()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::litematic_io::write_litematic_bytes;

    #[test]
    fn user_provided_layer_name_is_reserved() {
        let mut world = World::new();
        assert!(world.layer_create("user_provided").is_err());
    }

    #[test]
    fn user_provided_layer_cannot_be_written_even_if_selected() {
        let mut world = World::new();
        world.layers.insert(
            0,
            Layer {
                name: "user_provided".to_string(),
                enabled: true,
                read_only: true,
                blocks: HashMap::from([([0, 0, 0], "minecraft:stone".to_string())]),
            },
        );
        world.active = "user_provided".to_string();

        assert!(world.place("glass", [1, 0, 0]).is_err());
        assert_eq!(world.layers[0].blocks.len(), 1);
    }

    #[test]
    fn user_provided_layer_is_bottom_immutable_and_survives_undo() {
        let mut world = World::new();
        world
            .load_user_provided(vec![
                ([0, 0, 0], "stone".to_string()),
                ([1, 0, 0], "oak_planks".to_string()),
            ])
            .unwrap();

        let layers = world.layer_list();
        assert_eq!(layers["layers"][0]["name"], USER_PROVIDED_LAYER);
        assert_eq!(layers["layers"][0]["read_only"], true);
        assert_eq!(layers["layers"][1]["name"], "default");
        assert_eq!(layers["active_layer"], "default");
        assert!(world.layer_select(USER_PROVIDED_LAYER).is_err());
        assert!(world.layer_delete(USER_PROVIDED_LAYER).is_err());
        assert!(world.clear_layer(USER_PROVIDED_LAYER).is_err());
        assert!(world.layer_set_enabled(USER_PROVIDED_LAYER, false).is_err());

        world.place("glass", [0, 0, 0]).unwrap();
        assert_eq!(world.composite()[&[0, 0, 0]], "minecraft:glass");
        world.undo().unwrap();
        assert_eq!(world.composite()[&[0, 0, 0]], "minecraft:stone");
        assert_eq!(world.layers[0].name, USER_PROVIDED_LAYER);
        assert_eq!(world.layers[0].blocks.len(), 2);

        for i in 1..=MAX_LAYERS {
            let result = world.layer_create(&format!("l{i}")).unwrap();
            if i == 1 {
                assert_eq!(result["layers"], 1);
            }
        }
        assert_eq!(world.editable_layer_count(), MAX_LAYERS);
        assert!(world.layer_create("l1").is_err());
    }

    #[test]
    fn user_provided_import_rejects_empty_or_out_of_bounds_blocks_atomically() {
        let mut world = World::new();
        assert!(world.load_user_provided(Vec::new()).is_err());
        assert!(world
            .load_user_provided(vec![
                ([0, 0, 0], "stone".to_string()),
                ([65, 0, 0], "glass".to_string()),
            ])
            .is_err());
        assert_eq!(world.layers.len(), 1);
        assert!(world.layers[0].blocks.is_empty());
    }

    fn bounded_world(max_fill_blocks: i64, max_shape_blocks: i64) -> World {
        World::with_policy(WorldPolicy {
            bounds_min: [0, 0, 0],
            bounds_max: [2, 2, 2],
            max_fill_blocks,
            max_shape_blocks,
        })
        .unwrap()
    }

    #[test]
    fn configured_world_bounds_are_inclusive_and_reject_outside_coordinates() {
        let mut world = bounded_world(8, 7);
        world.place("stone", [0, 0, 0]).unwrap();
        world.place("glass", [2, 2, 2]).unwrap();
        assert!(world.place("dirt", [-1, 0, 0]).is_err());
        assert!(world.place("dirt", [0, 3, 0]).is_err());
        assert_eq!(world.composite().len(), 2);
        assert_eq!(world.world_bounds(), [0, 0, 0, 2, 2, 2]);
    }

    #[test]
    fn configured_fill_and_shape_caps_accept_the_limit_and_reject_overages_atomically() {
        let mut fill_world = bounded_world(8, 7);
        fill_world.fill("stone", [0, 0, 0], [1, 1, 1]).unwrap();
        assert_eq!(fill_world.composite().len(), 8);
        let before = fill_world.composite();
        assert!(fill_world.fill("glass", [0, 0, 0], [2, 2, 0]).is_err());
        assert_eq!(fill_world.composite(), before);

        let mut shape_at_limit = bounded_world(8, 7);
        shape_at_limit.ball("stone", [1, 1, 1], 0, 1).unwrap();
        assert_eq!(shape_at_limit.composite().len(), 7);

        let mut shape_over_limit = bounded_world(8, 6);
        assert!(shape_over_limit.ball("stone", [1, 1, 1], 0, 1).is_err());
        assert!(shape_over_limit.composite().is_empty());
    }

    #[test]
    fn configured_import_and_paste_rejections_do_not_partially_mutate() {
        let mut imported = bounded_world(8, 7);
        assert!(imported
            .load_user_provided(vec![
                ([0, 0, 0], "stone".to_string()),
                ([3, 0, 0], "glass".to_string()),
            ])
            .is_err());
        assert_eq!(imported.layers.len(), 1);
        assert!(imported.composite().is_empty());

        let layout = SnapshotLayout::new(
            [0, 0, 0],
            [2, 1, 1],
            HashMap::from([
                ([0, 0, 0], "minecraft:stone".to_string()),
                ([1, 0, 0], "minecraft:glass".to_string()),
            ]),
        );
        let schematic = write_litematic_bytes("test", &layout).unwrap();
        let mut pasted = bounded_world(8, 7);
        assert!(pasted
            .paste_bytes(&schematic, [2, 0, 0], None, 0, None)
            .is_err());
        assert!(pasted.composite().is_empty());
    }

    #[test]
    fn copying_with_user_provided_layer_keeps_all_eight_editable_slots() {
        let mut world = World::new();
        world
            .load_user_provided(vec![([0, 0, 0], "stone".to_string())])
            .unwrap();
        for i in 1..=7 {
            world.layer_create(&format!("l{i}")).unwrap();
        }

        world.copy_layer(USER_PROVIDED_LAYER, "l8").unwrap();
        assert_eq!(world.editable_layer_count(), MAX_LAYERS);
        assert_eq!(world.composite().len(), 1);
        assert!(world.copy_layer("l1", USER_PROVIDED_LAYER).is_err());
    }

    #[test]
    fn export_litematic_includes_the_user_build_and_new_layers() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "mbh-completion-round-trip-{}-{}.litematic",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let mut world = World::new();
        world
            .load_user_provided(vec![
                ([0, 0, 0], "stone".to_string()),
                ([1, 0, 0], "oak_planks".to_string()),
            ])
            .unwrap();
        world.place("glass", [0, 0, 1]).unwrap();

        world
            .export_litematic(path.to_str().unwrap())
            .expect("the composite should export");
        let blocks = crate::litematic_io::read_blocks(&path, &RegionSelector::All).unwrap();
        std::fs::remove_file(path).unwrap();

        let mut blocks = blocks;
        blocks.sort_by_key(|(pos, _)| *pos);
        assert_eq!(
            blocks,
            vec![
                ([0, 0, 0], "minecraft:stone".to_string()),
                ([0, 0, 1], "minecraft:glass".to_string()),
                ([1, 0, 0], "minecraft:oak_planks".to_string()),
            ]
        );
    }

    #[test]
    fn affected_positions_track_actual_writes_removals_and_composite() {
        let mut world = World::new();
        world.fill("stone", [0, 0, 0], [2, 0, 0]).unwrap();
        world.begin_position_capture(100);
        world
            .replace("glass", [0, 0, 0], [3, 0, 0], true, Some("stone"))
            .unwrap();
        let affected = world.finish_position_capture().unwrap();
        assert_eq!(affected.layer, "default");
        assert_eq!(affected.total, 3);
        assert_eq!(
            affected.positions.iter().map(|p| p.pos).collect::<Vec<_>>(),
            vec![[0, 0, 0], [1, 0, 0], [2, 0, 0]]
        );
        assert!(affected.positions.iter().all(|p| p.composite_changed));

        world.begin_position_capture(100);
        world
            .move_region(([0, 0, 0], [2, 0, 0]), [1, 0, 0])
            .unwrap();
        let affected = world.finish_position_capture().unwrap();
        assert_eq!(
            affected.positions.iter().map(|p| p.pos).collect::<Vec<_>>(),
            vec![[0, 0, 0], [3, 0, 0]]
        );
        assert!(affected.positions.iter().all(|p| p.composite_changed));

        world.layer_create("l1").unwrap();
        world.layer_select("l1").unwrap();
        world.place("stone", [1, 0, 0]).unwrap();
        world.layer_select("default").unwrap();
        world.begin_position_capture(100);
        world.clear([1, 0, 0], [2, 0, 0]).unwrap();
        let affected = world.finish_position_capture().unwrap();
        assert_eq!(
            affected.positions,
            vec![
                AffectedPosition {
                    pos: [1, 0, 0],
                    composite_changed: false
                },
                AffectedPosition {
                    pos: [2, 0, 0],
                    composite_changed: true
                },
            ]
        );
    }

    #[test]
    fn affected_positions_capture_noops_failures_shapes_and_limits() {
        let mut world = World::new();
        world.begin_position_capture(100);
        world.outline("stone", [0, 0, 0], [2, 2, 2]).unwrap();
        let affected = world.finish_position_capture().unwrap();
        assert_eq!(affected.total, 20);
        assert!(!affected
            .positions
            .iter()
            .any(|entry| entry.pos == [1, 1, 1]));

        world.begin_position_capture(100);
        world.outline("stone", [0, 0, 0], [2, 2, 2]).unwrap();
        assert_eq!(world.finish_position_capture().unwrap().total, 0);

        world.begin_position_capture(100);
        assert!(world.place("invalid_block", [0, 0, 0]).is_err());
        assert!(world.finish_position_capture().is_none());

        world.begin_position_capture(2);
        world.fill("glass", [0, 0, 0], [3, 0, 0]).unwrap();
        let affected = world.finish_position_capture().unwrap();
        assert_eq!(affected.total, 4);
        assert_eq!(affected.positions.len(), 2);
    }

    #[test]
    fn stateful_blocks_are_placed_counted_found_and_replaced_by_partial_state() {
        let mut world = World::new();
        world
            .place(
                "oak_stairs[half=bottom,facing=north,shape=straight]",
                [0, 0, 0],
            )
            .unwrap();
        world
            .place(
                "oak_stairs[facing=east,half=bottom,shape=straight]",
                [1, 0, 0],
            )
            .unwrap();

        assert_eq!(world.count("oak_stairs").unwrap()["count"], 2);
        assert_eq!(world.count("oak_stairs[facing=north]").unwrap()["count"], 1);
        assert_eq!(
            world.find("oak_stairs[half=bottom]", None).unwrap()["total"],
            2
        );
        let result = world
            .replace(
                "stone",
                [0, 0, 0],
                [1, 0, 0],
                true,
                Some("oak_stairs[facing=north]"),
            )
            .unwrap();
        assert_eq!(result["blocks_replaced"], 1);
        assert_eq!(world.layers[0].blocks[&[0, 0, 0]], "minecraft:stone");
        assert_eq!(
            world.layers[0].blocks[&[1, 0, 0]],
            "minecraft:oak_stairs[facing=east,half=bottom,shape=straight]"
        );
        assert_eq!(world.validate()["ok"], true);
    }

    #[test]
    fn rotate_and_mirror_update_directional_state_properties_atomically() {
        let mut world = World::new();
        world
            .place("oak_stairs[facing=north,half=bottom]", [1, 0, 0])
            .unwrap();
        world.rotate(90, Axis::Y, [0, 0, 0]).unwrap();
        assert_eq!(
            world.layers[0].blocks[&[0, 0, -1]],
            "minecraft:oak_stairs[facing=west,half=bottom]"
        );

        let mut mirrored = World::new();
        mirrored
            .place("oak_door[facing=east,hinge=left,half=lower]", [0, 0, 0])
            .unwrap();
        mirrored.mirror(Axis::X, 0).unwrap();
        assert_eq!(
            mirrored.layers[0].blocks[&[0, 0, 0]],
            "minecraft:oak_door[facing=west,half=lower,hinge=right]"
        );

        let mut invalid = World::new();
        invalid
            .place("oak_stairs[facing=sideways]", [0, 0, 0])
            .unwrap();
        assert!(invalid.rotate(90, Axis::Y, [0, 0, 0]).is_err());
        assert_eq!(
            invalid.layers[0].blocks[&[0, 0, 0]],
            "minecraft:oak_stairs[facing=sideways]"
        );
        assert!(invalid.undo().is_ok());
        assert!(invalid.layers[0].blocks.is_empty());
    }

    #[test]
    fn validate_catches_injected_out_of_bounds_block() {
        let mut w = World::new();
        w.layers[0]
            .blocks
            .insert([0, 99, 0], "minecraft:stone".into());
        w.layers[0]
            .blocks
            .insert([1, 99, 0], "minecraft:stone".into());
        let v = w.validate();
        assert_eq!(v["ok"], false);
        let errors = v["errors"].as_array().unwrap();
        assert!(errors
            .iter()
            .any(|e| e.as_str().unwrap().contains("outside world bounds")));
    }

    #[test]
    fn validate_allows_isolated_blocks_across_layers_and_warns_for_barriers() {
        let mut w = World::new();
        w.place("stone", [0, 0, 0]).unwrap();
        w.layer_create("l1").unwrap();
        w.layer_select("l1").unwrap();
        w.place("glass", [4, 0, 0]).unwrap();
        w.layer_set_enabled("l1", false).unwrap();
        w.layer_select("default").unwrap();
        w.place("barrier", [8, 0, 0]).unwrap();

        let v = w.validate();
        assert_eq!(v["ok"], true);
        assert!(v["errors"].as_array().unwrap().is_empty());
        assert!(v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap().contains("barrier")));
    }

    #[test]
    fn validate_catches_injected_invalid_block_id() {
        let mut w = World::new();
        w.layers[0]
            .blocks
            .insert([0, 0, 0], "minecraft:not_a_block".into());

        let v = w.validate();

        assert_eq!(v["ok"], false);
        assert!(v["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap().contains("invalid block id")));
    }
}
