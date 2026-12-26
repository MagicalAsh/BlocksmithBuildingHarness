# Task: Build a Minecraft Schematic Generation Tool Harness

You are building a **tool harness** that an LLM will drive to construct Minecraft builds. The harness exposes a set of deterministic primitives for building structures in a 3D voxel world, and is designed so that a language model can compose builds from a short sequence of tool calls instead of emitting raw block data.

## Context and design goals

- The end goal (elsewhere in the project) is training/fine-tuning a model to produce Minecraft builds from plain-English descriptions. This harness is the **action space** the model will learn to call.
- Every tool call must be **deterministic, side-effect-checkable, and individually validatable**. The harness should report state changes so the model can inspect and correct itself.
- Argument values must be **small and grammar-enforceable**: enums, bounded integers, and small tuples. Block states use a bounded `id[key=value,...]` string form; other free-form strings should be avoided.
- Coverage comes primarily from **composition** of primitives, but the primitive set may grow with derived shape tools (see "Optional tools") when composing boxes alone would be error-prone for the model.

## World state

The harness holds one mutable world composed of an ordered stack of layers:

- `bounds`: the world extent as six inclusive integers
  `(x0, y0, z0, x1, y1, z1)`. Default: `(-64, 0, -64, 64, 32, 64)`. Bounds
  apply to every layer.
- `layers`: an ordered stack of layers, bottom to top. Each layer has a name,
  an enabled flag, and a sparse map from `(x, y, z)` coordinates to a block
  block state (block ID plus optional properties). Use a hash map / dictionary
  structure, not a dense 3D array.
- The harness starts with exactly one layer named `default`, which is always
  enabled and undeletable. Simple builds never need to interact with layers.

Compositing (photo-editing semantics):

- The visible world is the composite of all **enabled** layers, evaluated
  bottom-to-top; **later (higher) layers win** on coordinate collisions.
- There is no explicit composite step — the world always reflects the current
  stack. A scratch workspace is simply a layer that is disabled, or one that
  is deleted without ever being enabled into the final product.
- Query tools read the composite; build tools write to the **active layer**
  (set by `layer_select`, defaulting to `default`).

- Coordinates are inclusive integers within world bounds.
- All mutations go through the tools below; nothing else writes to world state.

## Required tools

### Query tools (read-only)

All query tools read the **composite** of enabled layers (later layers win),
not any individual layer.

- **`inspect(region)`** — Report what's currently in a region: block ID
  counts, a few sample blocks, and the region's occupied bounds.
- **`bounds()`** — Current occupied extent of the world as
  `(x0, y0, z0, x1, y1, z1)`, or null/none if empty.
- **`count(block_id)`** — Number of blocks matching the ID and any supplied
  state properties currently placed; an ID without properties matches all
  states of that block.
- **`find(block_id, region)`** — List the coordinates of every block matching
  the ID and any supplied state properties inside `region` (composite view).
  Returns up to 256 positions
  plus a total count; if the result is truncated, report `truncated: true`
  so the caller knows to narrow the region.

### Layer tools

- **`layer_create(name)`** — Create an empty layer at the top of the stack
  (highest priority). `name` comes from the fixed set `{"l1", ..., "l8"}`;
  at most 8 layers besides `default`. Error if the name already exists or
  the cap is reached.
- **`layer_delete(name)`** — Remove a layer and all its blocks. `default`
  cannot be deleted.
- **`layer_set_enabled(name, enabled)`** — Toggle a layer's visibility in
  the composite. Disabling hides a layer without destroying it — this is how
  a scratch component is kept out of the final product, or how a finished
  component is temporarily hidden while reworking it.
- **`layer_select(name)`** — Set the active layer that all build tools write
  to. Defaults to `default`.
- **`layer_list()`** — Inspection: layer names in stack order, enabled
  flags, and per-layer block counts.
- **`clear_layer(name)`** — Remove every block from a layer but keep the
  layer itself (name, enabled flag, stack position). `default` can be
  cleared (blocks removed, layer remains enabled and undeletable). Error if
  the layer does not exist.
- **`copy_layer(name, new_name)`** — Duplicate a layer's blocks into a new
  layer placed at the top of the stack. `new_name` must not already exist
  and the 8-layer cap applies. The copy is a snapshot: later edits to the
  source layer do not affect it.
- **`shell(block, thickness, from_pos, to_pos)`** — Hollow box: walls +
  floor + ceiling, `thickness` blocks deep. Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "shell", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`hollow_shell(block, thickness, from_pos, to_pos)`** — Walls only (no
  floor or ceiling). Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "hollow_shell", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`outline(block, from_pos, to_pos)`** — Only the 12 edges of the box.
  Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "outline", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`line(block, from_pos, to_pos)`** — Fill the straight line of blocks
  between two positions (Bresenham-style; for axis-aligned lines this is
  just a 1D run). Useful for beams, fences, and roof ridges. Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "line", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`slope(block, from_pos, to_pos, direction)`** — Fill a ramp between two
  positions. `direction` in `{"x", "y", "z"}` is the axis the ramp rises
  along. For every column parallel to `direction` inside the region, fill
  the cells from the low end up to a height `h` computed as integer
  interpolation (rounded down):
  `h = floor((coord - low_coord) * (high_coord - low_coord) / max(1, abs(high_coord - low_coord)) + low_coord)`
  where `coord` is the column's position along `direction`, and `low_coord`
  / `high_coord` are the `from_pos` / `to_pos` values along that axis (the lower
  end is flat, the higher end reaches full height). The result is a wedge:
  flat at the low end, full-height at the high end. Classic use: a roof sloping
  from eave to ridge. Subject to the `MAX_FILL` cap.
- **`copy(source_region, dest_pos)`** — Duplicate a region, translating it
  so `source_region`'s min corner lands at `dest_pos`.
  Returns: `{"tool": "copy", "blocks_added": N, "bounds": [...]}`.
- **`move(source_region, dest_pos)`** — Copy then clear, in one atomic call:
  the region's blocks are removed from their current location and placed at
  `dest_pos`. Same translation rule as `copy`. If the destination overlaps
  the source, the source is cleared first so blocks are not lost; otherwise
  the source is cleared after the copy is placed.
  Returns: `{"tool": "move", "blocks_added": N, "blocks_removed": M, "bounds": [...]}`.
- **`mirror(axis, plane_pos)`** — Reflect the active layer across an
  axis-aligned plane. `axis` in `{"x", "y", "z"}`; `plane_pos` is the
  integer coordinate of the plane. Only the active layer is affected; other
  layers are untouched.
  Returns: `{"tool": "mirror", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`rotate(degrees, axis, pivot)`** — Rotate a region (default: the active
  layer) around an axis through a pivot point. `degrees` in
  `{90, 180, 270}`; `axis` in `{"x", "y", "z"}`; `pivot` is a `Pos` tuple
  `(x, y, z)` specifying the rotation pivot in world coordinates.
  Returns: `{"tool": "rotate", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`clear(from_pos, to_pos)`** — Remove all blocks in a region.
  Returns: `{"tool": "clear", "blocks_removed": N, "bounds": [...]}`.
- **`paste(schematic_ref, dest_pos, mirror=None, rotate=0, region=None)`** — Insert a
  pre-made sub-schematic (`.litematic` file) from the schematics directory
  into the active layer. `region` optionally selects one region by name
  (string) or zero-based index (int); if omitted, all regions are pasted.
  Optional transforms apply to the whole paste: `mirror` in `{"x", "y", "z", None}`
  reflects the schematic across an axis-aligned plane before placement;
  `rotate` in `{0, 90, 180, 270}` rotates it around the vertical axis.
  Transforms are applied first (relative to the schematic's local origin),
  then the schematic is translated so its min corner lands at `dest_pos`.
  Returns: `{"tool": "paste", "blocks_added": N, "bounds": [...]}`.
- **`save(name, from_pos, to_pos)`** — Save the enabled-layer composite inside
  an inclusive region to a named schematic available only in the current
  session. Saving an existing name replaces it; empty regions are rejected.
- **`load(name, dest_pos)`** — Place a named schematic saved in this session
  into the active layer, aligning the saved region's min corner with
  `dest_pos`. Loading does not consume the saved schematic, so it can be reused.
- **`validate()`** — Check every layer for blocks outside world bounds and
  invalid IDs. Returns `{ok, errors, warnings}`. Also emit a **warning** (not
  an error) if any `barrier` blocks remain in the composite — that
  usually means a filler shape was never resolved by `replace_weighted`.
- **`undo()`** — Revert the most recent mutating tool call, restoring the
  world to its state before that call. Keep a stack of at least the last
  32 mutations; each entry stores the before-state of only the coordinates
  the call touched (not a full world snapshot). Query tools and `undo`
  itself are not recorded. `undo` on an empty history returns an error,
  not a crash.

## Session controls and schematic saving

- **`yield(message)`** — Finish the current agentic turn set and wait for the
  user's next instruction. After the user responds, continue from the same
  world and conversation with a fresh turn budget. Use this after validating
  the requested changes; the user can download a schematic snapshot from the
  web interface. This is separate from `request_feedback(question)`, which is
  only for a necessary ambiguity that blocks correct work.
- Use `save` and `load` for named, session-local sub-schematics when reusing a
  region is helpful. These entries are not files and are discarded when the
  session ends. The browser's download control snapshots the current composite
  world; the CLI writes its configured output after the user ends a yielded run.

### Placement primitives

- **`fill(block, from_pos, to_pos)`** — Fill an axis-aligned box with one
  block ID. `from_pos`/`to_pos` inclusive. Constraint: volume ≤ `MAX_FILL`
  (4096). Reject larger fills with an error telling the caller to split the
  call.
- **`place(block, pos)`** — Place a single block.
- **`replace(block, from_pos, to_pos, only_matching=False, target=None)`** — Overwrite a
  region. If `only_matching` is true, replace only blocks whose ID matches
  `target` (required in that case); otherwise overwrite everything in the
  region and `target` is ignored if present.
- **`fill_weighted(palette, from_pos, to_pos, seed)`** — Fill the region with
  a weighted-random mix of block IDs. `palette` is a map of block ID →
  integer weight (0–100); weights are normalized at selection time (any
  positive weights are valid, see "Argument constraints" for grammar).
  `seed` is an optional integer. The block chosen for each coordinate is
  derived from `hash(seed, x, y, z)` using a documented integer RNG, so the
  same seed + palette + region always yields the same pattern, and the
  result is independent of call order or region splitting. Subject to the
  same `MAX_FILL` cap as `fill`. Returns the standard summary plus
  per-block counts (e.g. `{"stone": 40, "cobblestone": 35, ...}`) so the
  model can inspect the pattern and re-roll with a different seed.
- **`replace_weighted(palette, from_pos, to_pos, target, seed)`** — Replace
  only blocks matching `target` within the region with a weighted-random
  mix from `palette` (same grammar and seed derivation as `fill_weighted`).
  This is the texture pass: design a shape with a shape tool using a filler
  ID (e.g. `barrier`), then resolve the whole shape in one call. Blocks not
  matching `target` are left untouched, so the shape survives exactly. Zero
  matching blocks returns a zero-count summary, not an error.

### Structural primitives

- **`shell(block, thickness, from_pos, to_pos)`** — Hollow box: walls +
  floor + ceiling, `thickness` blocks deep. Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "shell", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`hollow_shell(block, thickness, from_pos, to_pos)`** — Walls only (no
  floor or ceiling). Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "hollow_shell", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`outline(block, from_pos, to_pos)`** — Only the 12 edges of the box.
  Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "outline", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`line(block, from_pos, to_pos)`** — Fill the straight line of blocks
  between two positions (Bresenham-style; for axis-aligned lines this is
  just a 1D run). Useful for beams, fences, and roof ridges. Volume ≤ `MAX_FILL` (4096).
  Returns: `{"tool": "line", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`slope(block, from_pos, to_pos, direction)`** — Fill a ramp between two
  positions. `direction` in `{"x", "y", "z"}` is the axis the ramp rises
  along. For every column parallel to `direction` inside the region, fill
  the cells from the low end up to a height `h` computed as integer
  interpolation (rounded down):
  `h = floor((coord - low_coord) * (high_coord - low_coord) / max(1, abs(high_coord - low_coord)) + low_coord)`
  where `coord` is the column's position along `direction`, and `low_coord`
  / `high_coord` are the `from_pos` / `to_pos` values along that axis (the lower
  end is flat, the higher end reaches full height). The result is a wedge:
  flat at the low end, full-height at the high end. Classic use: a roof sloping
  from eave to ridge. Subject to the `MAX_FILL` cap.
- **`copy(source_region, dest_pos)`** — Duplicate a region, translating it
  so `source_region`'s min corner lands at `dest_pos`.
  Returns: `{"tool": "copy", "blocks_added": N, "bounds": [...]}`.
- **`move(source_region, dest_pos)`** — Copy then clear, in one atomic call:
  the region's blocks are removed from their current location and placed at
  `dest_pos`. Same translation rule as `copy`. If the destination overlaps
  the source, the source is cleared first so blocks are not lost; otherwise
  the source is cleared after the copy is placed.
  Returns: `{"tool": "move", "blocks_added": N, "blocks_removed": M, "bounds": [...]}`.
- **`mirror(axis, plane_pos)`** — Reflect the active layer across an
  axis-aligned plane. `axis` in `{"x", "y", "z"}`; `plane_pos` is the
  integer coordinate of the plane. Only the active layer is affected; other
  layers are untouched.
  Returns: `{"tool": "mirror", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.
- **`rotate(degrees, axis, pivot)`** — Rotate a region (default: the active
  layer) around an axis through a pivot point. `degrees` in
  `{90, 180, 270}`; `axis` in `{"x", "y", "z"}`; `pivot` is a `Pos` tuple
  `(x, y, z)` specifying the rotation pivot in world coordinates.
  Returns: `{"tool": "rotate", "blocks_added": N, "blocks_replaced": M, "bounds": [...]}`.

### Utility primitives

- **`clear(from_pos, to_pos)`** — Remove all blocks in a region.
  Returns: `{"tool": "clear", "blocks_removed": N, "bounds": [...]}`.
- **`paste(schematic_ref, dest_pos, mirror=None, rotate=0, region=None)`** — Insert a
  pre-made sub-schematic (`.litematic` file) from the schematics directory
  into the active layer. `region` optionally selects one region by name
  (string) or zero-based index (int); if omitted, all regions are pasted.
  Optional transforms apply to the whole paste: `mirror` in `{"x", "y", "z", None}`
  reflects the schematic across an axis-aligned plane before placement;
  `rotate` in `{0, 90, 180, 270}` rotates it around the vertical axis.
  Transforms are applied first (relative to the schematic's local origin),
  then the schematic is translated so its min corner lands at `dest_pos`.
  Returns: `{"tool": "paste", "blocks_added": N, "bounds": [...]}`.
- **`save(name, from_pos, to_pos)`** — Save the enabled-layer composite inside
  an inclusive region to a named schematic available only in the current
  session. Saving an existing name replaces it; empty regions are rejected.
- **`load(name, dest_pos)`** — Place a named schematic saved in this session
  into the active layer, aligning the saved region's min corner with
  `dest_pos`. Loading does not consume the saved schematic, so it can be reused.
- **`validate()`** — Check every layer for blocks outside world bounds and
  invalid IDs. Returns `{ok, errors, warnings}`. Also emit a **warning** (not
  an error) if any `barrier` blocks remain in the composite — that
  usually means a filler shape was never resolved by `replace_weighted`.
- **`undo()`** — Revert the most recent mutating tool call, restoring the
  world to its state before that call. Keep a stack of at least the last
  32 mutations; each entry stores the before-state of only the coordinates
  the call touched (not a full world snapshot). Query tools and `undo`
  itself are not recorded. `undo` on an empty history returns an error,
  not a crash.

## Optional tools

The harness may conditionally include extra tools based on the calling model's
capabilities and the target build distribution. Two groups:

- **Shape primitives** — derived geometric tools that collapse multi-step
  box compositions into a single atomic, validated call. Include them when
  the target builds contain shapes that are awkward to compose from boxes
  (domes, spheres, cylinders, cones).
- **`render`** — visual verification, only exposed to models that support
  image input.

### Shape primitives

All shape tools take bounded integer arguments and must enforce a volume cap
(`MAX_SHAPE`, e.g. 4096) — reject oversized calls with an error telling the
caller to reduce the radius or split the build. Every shape tool returns the
same summary format as `fill`.

- **`ball(block, center, inner_radius, outer_radius)`** — Place blocks whose
  distance from `center` is ≥ `inner_radius` and ≤ `outer_radius` (squared
  distance comparison; no floating point). `inner_radius = 0` gives a solid
  ball; `inner_radius = outer_radius - 1` gives a hollow shell. Radii bounded
  to `[0, 16]`.
- **`cylinder(block, center, axis, radius, height)`** — Solid cylinder whose
  `axis` is a direction vector `(dx, dy, dz)` normal to the cylinder's starting
  plane and pointing along the direction it extends. The base disk is centered
  at `center`, lies perpendicular to `axis`, and the cylinder extends `height`
  blocks along `axis`. Radius bounded to `[1, 16]`, height to `[1, 32]`.
- **`cone(block, center, axis, base_radius, height)`** — Solid cone with the
  apex at `center`; `axis` is a direction vector `(dx, dy, dz)` and the cone
  extends `height` blocks along it, base radius `base_radius` at the far end.
  Same bounds as `cylinder`.
- **`torus(block, center, axis, major_radius, minor_radius)`** — Ring of
  blocks lying in the plane through `center` that is normal to `axis`, a
  direction vector `(dx, dy, dz)` pointing out of the donut hole. Blocks sit at
  distance `major_radius` from the axis, with a circular cross-section of
  `minor_radius`. Radii bounded to `[1, 16]`.

Design notes:

- Use integer arithmetic only (compare squared distances) so results are
  fully deterministic across languages.
- The `axis` vector on `cylinder`, `cone`, and `torus` is a direction
  `(dx, dy, dz)` with integer components; it must be non-zero and only its
  direction matters (the harness normalizes it when placing blocks).
- Shapes overwrite existing blocks in the affected region; the summary reports
  `blocks_added` and `blocks_replaced` like `fill`.
- These are convenience primitives, not a mini-DSL: no free-form equations.
  If a build needs an arbitrary surface, express it as a pre-made `.litematic`
  and use `paste`.

### `render(camera_pos, yaw, pitch)` — Visual verification

Render the current world state as an image from a specified viewpoint.

**Arguments:**
- `camera_pos`: `(x, y, z)` — the camera position in world coordinates
- `yaw`: horizontal rotation angle in degrees (0–360)
- `pitch`: vertical rotation angle in degrees (−90 to 90)

**Returns:**
- An image (PNG format) showing the build from the specified viewpoint
- Use simplified textures (solid colors per block type) rather than full
  Minecraft texture packs

**Implementation notes:**
- Rendering code should be in a separate module/file, not embedded in the
  main harness logic
- Use an external rendering library if available in the implementation
  language (e.g., for Python: `matplotlib`, `PIL`/`Pillow`, or a 3D
  rendering library like `pyrender` or `trimesh`)
- Fall back to manual rendering (isometric projection with solid colors)
  if no suitable library is available
- Handle empty worlds gracefully (return a blank canvas or error message)
- Downsample or clip very large builds to a reasonable resolution

**When to use:**
- After a series of placement calls, to verify the build matches the
  model's intent
- This is a verification tool, not a generation tool — the model still
  builds via `fill`, `shell`, `place`, etc.

## Argument constraints (enforce in code, and document for grammar generation)

- `BlockState`: a curated Minecraft block ID, optionally followed by
  `[key=value,...]` (for example `oak_stairs[facing=north,half=bottom]`).
  Validate the ID and property syntax; block-specific property/value
  combinations are not exhaustively curated. Ship a curated list of at
  least the common building blocks (stone, cobblestone, oak_planks, oak_log,
  glass, wool colors, slabs, stairs, doors, etc. — a few hundred entries is
  fine). Store it in a machine-readable data file (e.g.
  `blocks.json` or `block_ids.py`) or a language constant, so it can also
  be extracted into a decoding grammar later.
- `Pos`: `(int, int, int)` with each component in `[-64, 319]`.
- `Region`: `(Pos, Pos)`; the harness must normalize so min/max corners are
  ordered regardless of argument order.
- `LayerName`: one of `{"default", "l1", ..., "l8"}`.
- `Palette` (for `fill_weighted` / `replace_weighted`): a map of block state →
  integer weight in `[0, 100]`, at most 8 entries, at least one non-zero
  weight. Keys must use valid `BlockState` syntax. Weights are normalized at
  selection time, so any positive weights are valid.
- Every tool must **reject** out-of-bounds or invalid-ID arguments with a
  clear error message (never raise an unhandled exception). All tool
  errors are returned as structured error objects (or exceptions, if the
  language's standard practice) with a `"error"` field containing a
  human-readable message; no tool may partially mutate state when an
  argument is invalid.

## Return values

Every mutating tool returns a short summary object, e.g. (shown as JSON, but
use your language's native structured form):

```json
{"tool": "fill", "blocks_added": 500, "blocks_replaced": 12, "bounds": [...]}
```

This lets the calling model see the effect of each call and decide the next
one. Keep summaries under ~10 fields. Build-tool summaries are scoped to the
active layer; `blocks_replaced` counts blocks overwritten in that layer
(overwriting a block that was visible only via a higher layer still counts
as added in the active layer).

## Litematic I/O (the only schematic format)

`.litematic` files are gzip-compressed NBT. For reading and writing them you
have two options — pick whichever fits your implementation language:

1. **Use an existing library.** If a well-maintained NBT or litematic
   library exists for your language, use it. Verify it can read real
   `.litematic` files from asset packs and write files that Minecraft
   (World Edit / Litematica mod) accepts.
2. **Implement it directly.** Write a minimal NBT reader/writer yourself.
   The format facts you need:
   - Root compound `Minecraft` with `DataVersion` (int), `MetaData`
     (compound: at least `Author`, `Name`, `SchematicAuthor`), and `Regions`
     (a list of compounds).
   - Each region has `Blocks` (compound: `Palette` list of block-state IDs
     as strings, plus one `PALETTE_INDEX`-style int array tag per axis
     dimension holding palette indices in row-major order) and `Data` (a 2D
     int array of palette indices, `[y][z][x]` ordering within the region).
   - Block-state properties are part of each palette state and must be
     preserved when reading, writing, and pasting schematics.
   - Coordinates in a region are relative to the region's own origin; store
     the region position in the region compound (`Location` in newer
     versions, or infer from `Size`/`TotalBlocks` — handle both if feasible,
     otherwise document which you support).

Whichever path you take, the round-trip test below is the acceptance gate:
exported files must be valid gzip NBT and paste back identically.

## Deliverables

1. Harness module — the world state and all tools, in any language. Prefer
   no external dependencies beyond the language standard library, unless you
   chose a litematic library (see "Litematic I/O" above).
2. Block ID list — the block enum in a machine-readable data file or
   language constant.
3. Litematic support — either a thin wrapper around a chosen library, or a
   self-contained NBT reader/writer module used by application snapshot
   saving and `paste`.
4. Tests — covering: fill bounds rejection, shell correctness (hollow
   interior), mirror symmetry, copy translation, move (source cleared,
   destination filled, overlap case), line and slope correctness (slope
   wedge heights increase linearly along `direction`), find results match
   a brute-force scan, validate() catching an out-of-bounds block, a full
   example build, layer compositing (a higher layer wins on collision;
   disabling a layer removes its blocks from the composite; writing to a
   disabled layer errors; `default` cannot be deleted), clear_layer and
   copy_layer (snapshot semantics; cap and name-collision errors),
   paste mirror/rotate transforms, undo (reverts exactly one mutation;
   empty-history error), weighted-fill determinism (same seed + palette +
   region → identical pattern; different seed → different pattern), and a
   litematic round-trip (export to a file → paste back into
   a fresh world → identical world state).
5. `README.md` — how to run the tests and a short example session showing
   the tool-call sequence for building a small house, yielding, and saving a
   snapshot through the application.
6. (Optional) Render module — a separate file implementing `render()` for
   vision-capable models. Only build this if you target VLMs; skip it
   otherwise. Keep it out of the main harness module either way.

## Example session (must work end-to-end in the tests)

Build a 12×6×12 house: stone foundation slab, oak plank walls 4 blocks tall
with oak log corner posts, oak plank roof layer:

```text
fill("stone", (-6, 0, -6), (6, 0, 6))           # foundation
shell("oak_planks", 1, (-6, 1, -6), (6, 4, 6))  # walls
place("oak_log", (-6, 1, -6))                    # corner posts (all 4)
place("oak_log", (6, 1, -6))
place("oak_log", (-6, 1, 6))
place("oak_log", (6, 1, 6))
fill("oak_planks", (-6, 5, -6), (6, 5, 6))  # roof
replace_weighted({"cobblestone": 60, "mossy_cobblestone": 40},
                 (-6, 0, -6), (6, 0, 6), "stone", seed=7)  # weathered foundation
validate()                                       # -> {"ok": true, "errors": []}
yield("The house is ready for review.")          # user saves a snapshot
```

## Acceptance criteria

- All tests pass with the standard test runner for your implementation
  language.
- No tool can produce an invalid world state: every mutation is bounds-checked
  and ID-checked before applying.
- The example session above runs without errors and `validate()` returns ok.
- Application snapshot saving produces a file that is valid gzip NBT, and
  pasting it back into a fresh world reproduces the identical block state
  (round-trip test).
- Code is readable and commented enough that a second agent could extend the
  primitive set later.

## Out of scope (do not build)

- The older `.schem` format (litematic only).
- Any machine learning, training, or model-loading code.
- A web UI or CLI beyond a minimal runnable demo entry point.