# Minecraft Build Harness

A tool harness an LLM drives to construct Minecraft builds. The model
calls a small set of deterministic, individually-validated tools
(`fill`, `shell`, `place`, `replace_weighted`, `paste`, ...) against a
layered sparse voxel world; the harness executes each call, reports a
short summary back, and finally exports the composite world as a
`.litematic` schematic (via the `litematica` crate) that loads in
Minecraft through WorldEdit / the Litematica mod.

## Quick start

Configuration comes from the environment (loaded from `.env` when
present, or from the file supplied with `--env-file`; see
`LOCAL_ENVIRONMENT.md`):

- `OPENAI_BASE_URL` — OpenAI-compatible endpoint (local Qwen via Strata)
- `OPENAI_API_KEY`
- `MODEL` — model id served at that endpoint

Build and run (Windows example; any Rust 1.8x+ toolchain with a linker
works — MSVC `link.exe`, or MinGW-w64 with the
`x86_64-pc-windows-gnu` target):

```powershell
cargo build
.\target\debug\blocksmith-harness.exe
```

Interactive mode prompts on stdin ("Describe the Minecraft build:"),
shows every tool call/result as the model works, and lets you add
direction whenever the model pauses without exporting. The program
exits as soon as `export_litematic` succeeds.

If the agent needs a required clarification, it can call
`request_feedback(question)`. The CLI waits for a response on stdin without
blocking the async runtime; closing stdin cancels the run. A file-supplied
initial prompt disables ordinary between-round input, but explicit feedback
can still be answered on stdin when it is available.

Headless mode reads the initial prompt from a file and auto-continues
until export:

```powershell
.\target\debug\blocksmith-harness.exe --prompt house.txt --output house.litematic
```

Options: `--env-file <FILE>` (use this file instead of `.env`),
`--prompt <FILE>`, `--output <PATH>` (default
`build.litematic`), `--schematics <DIR>` (default `schematics`, where
`paste` resolves `.litematic` names), `--max-turns <N>` (default 100
model/tool turns per prompt round),
`--max-rounds <N>`, `--resource-pack <ZIP>`, plus an optional positional
prompt. Resource-pack selection applies to the browser server and, when built
with `--features render`, to the native `render` tool.
`--help` prints usage.

## Browser UI

The optional browser UI provides a build conversation on the left and a
pan/zoom world preview on the right. It is served only on loopback; the
agent remains idle until a prompt is submitted. The world view uses browser
WebGPU through the same Bevy/`wgpu` renderer used for native captures. It
requires a browser with WebGPU enabled and a compatible GPU/driver; WebGL2
fallback is not currently supported.

Build the browser renderer once (repeat after changing `blocksmith-render`):

```powershell
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
cargo build -p blocksmith-render-web --target wasm32-unknown-unknown --release
wasm-bindgen --target web --out-name minecraft_render --out-dir crates\blocksmith-harness\web\renderer target\wasm32-unknown-unknown\release\blocksmith_render_web.wasm
```

The `wasm-bindgen-cli` version must match `wasm-bindgen` in `Cargo.lock`.
The generated files are local build outputs, not a resource pack. Then run:

```powershell
cargo run --features web -- --web
```

Open the printed `http://127.0.0.1:8080/` address. Set `WEB_PORT` to choose
another local port. Configure `MODEL`, `OPENAI_BASE_URL`, and
`OPENAI_API_KEY` as for CLI runs (a `.env` file is loaded automatically, or
select another file with `--env-file <FILE>`).
The usual `--output`, `--schematics`, `--max-turns`, and `--max-rounds`
options also apply, for example:

```powershell
cargo run --features web -- --web --env-file configs\local.env --output builds\garden.litematic
```

Submit another prompt while the agent is working to queue direction for its
next round; without queued direction it continues automatically. When the
agent calls `request_feedback`, the question appears above the prompt field
and the next submitted prompt is delivered as the answer, resuming the active
agent turn. Select **Stop agent** to cancel the active run; the current world
remains visible, and a later build starts a fresh world. As soon as the world
contains blocks, **Download current schematic** creates a snapshot of the
current composite, including partial builds; it remains available after a
stop or agent error. This download does not call the agent's export tool,
write the configured output file, or mark the run complete. The agent must
still successfully call `export_litematic` to complete its run. Choose model
and thinking effort before starting a build. The model field suggests models
listed by the configured provider and also accepts a manually entered model ID;
leave it blank to use `MODEL`. Listing is provider-dependent, and if it is
unavailable, manual model IDs remain available. Model credentials stay on the
server. A selected model applies only to a new build, not queued directions or
an active run. Model settings are ordered **Model**, **Thinking**,
**Temperature**, and **Render Supported**. The **Temperature** slider ranges
from `0` to `2` in increments of `0.1` and defaults to `0.2`. For OpenRouter
models, a `default_parameters.temperature` value within that range sets the
initial slider value, rounded to the nearest slider increment; missing, null, or
out-of-range defaults use `0.2`. It appears when Rig's OpenAI model catalog
indicates sampling is supported, including models that support it only when
thinking is explicitly **Off**. When `OPENAI_BASE_URL` contains `openrouter`,
the harness also reads OpenRouter's `/models` metadata and uses its
`supported_parameters` list when available, falling back to Rig otherwise. If
support is still unknown or unavailable, the slider is replaced by **Not
supported by model** and no temperature is sent, so the provider default
applies. Selected settings apply only to a new build. The CLI omits its default
temperature when OpenRouter explicitly reports that the model does not support
it. The disabled **Render Supported** checkbox reports whether the selected
model accepts image input, using OpenRouter metadata when available and
otherwise Rig's model specification. An indeterminate checkbox means support
is unknown; the harness still treats unknown image support conservatively and
does not register `render`.

To continue an existing build, upload a `.litematic` file (up to 16 MiB) beside
the **Start building** button, then describe the requested changes. Without an
upload, the same prompt starts a new build. The uploaded file is parsed in
memory and immediately appears in the live view after it is validated; the
preview does not replace or save the current world. The file must contain
non-air blocks that fit the harness world bounds after import. Completion
requires a vision-capable model: before the first agent turn, the server
captures a front and an elevated diagonal view of the full uploaded build, then
sends both PNG images alongside the prompt. Models known not to support image
input are rejected before the run; unknown support is left to the provider to
validate.
The original schematic is loaded as the enabled, read-only `user_provided`
bottom layer. The agent builds in the editable layers above it, and
`export_litematic` includes both the original build and all completion work.
Capturing the initial views requires a working server-side GPU/wgpu adapter;
capture errors are reported without starting the run or replacing the current
world.

Thinking effort's default leaves the model endpoint in control, while **Off**,
**Low**, **Medium**, and **High** request the
corresponding OpenAI-compatible reasoning effort (`Off` is sent as `none`).
Thinking-effort support depends on the configured model endpoint; unsupported
settings are reported as build errors. Catalog facts may be incomplete or stale,
and OpenAI-compatible local servers or gateways can differ from OpenAI's models;
supported temperature values may also vary, and provider errors are reported.
The build log shows only reasoning text the
configured provider explicitly returns: streamed reasoning updates as it arrives,
while a provider-supplied summary appears when the response completes.
Some providers and models expose no reasoning content. Focus the world view
and hold W/A/S/D to fly through it in noclip; W/S follow the view direction,
including its vertical angle, while A/D strafe. Hold Shift to move straight
down or Space to move straight up; these vertical controls can be combined
with W/A/S/D. Drag to orbit, right-drag (or Shift-drag) to pan, and scroll to
zoom. The preview uses full
cubes with flat block colours by default
and resource-pack models/textures when available. It remains a visual
approximation rather than a full Minecraft renderer. Camera movement is
rendered locally at the browser's animation-frame rate; voxel data is
refreshed only when the world changes.

The world-view footer shows the block count and a centered summary of completed
model-call token usage and the running estimated cost, updated as soon as Rig
returns pricing for a call.
Rig uses provider-reported costs when available and otherwise its model
catalog pricing; catalog estimates use
standard-tier token prices and may exclude long-context tiers or hosted-tool
fees, so they can be lower than the provider bill. Missing usage or pricing is
shown as a known-cost subtotal or unavailable rather than treated as zero.
In-flight requests that fail or are cancelled may not report usage. CLI runs
print the cumulative usage and estimate after each completed model request.

Expand a successful `render` call in the build log and choose **View viewpoint**
to move the current world view to that call's camera position and orientation.
The world may have changed since the call; no rendered image is stored.
Placement cards can highlight the positions they changed; selecting another
card replaces the highlight, and selecting it again clears it. Highlights mark
historical positions even if those blocks were later changed or removed. Very
large changes and older log entries may have limited or unavailable position
history, as indicated on the card.

Use **Load resource pack** to choose a Java Edition resource-pack `.zip` in
the browser, or set `DEFAULT_RESOURCE_PACK` to a ZIP path before starting the
server to load a default pack automatically. The equivalent
`--resource-pack <ZIP>` option overrides the environment setting.
`WEB_RESOURCE_PACK` remains supported as a legacy fallback when
`DEFAULT_RESOURCE_PACK` is unset. The application does not include or download
a resource pack; the default ZIP is served only by the loopback web UI, and is
limited to 64 MiB. A selected pack is uploaded to the local
server so that the agent's `render` tool and other open views use it too.
The shared renderer uses its block textures, inherited block models, blockstate variants/multipart,
face UVs, model rotations, and partial element geometry where the referenced
assets are present. Missing models or textures continue to render as flat
colour cubes.

Block arguments may include state properties in `id[key=value,...]` form,
such as `oak_stairs[facing=north,half=bottom,shape=straight]` or
`oak_log[axis=y]`. Namespaced and bare IDs are both accepted. Property syntax
is validated, but the harness does not have a complete schema of every
block's legal properties and values. Queries without properties match every
state of that block; queries with properties match states containing all
specified key/value pairs. Rotation and mirror operations update supported
directional properties and reject known state combinations they cannot
represent safely.

For resource-pack variants, an ID without properties chooses the empty/default
variant when present, otherwise the lexicographically first variant. With
partial properties, the renderer selects the most-specific matching variant;
multipart conditions requiring unspecified properties do not match. The
renderer remains a visual approximation: neighbor-dependent shapes can differ
from Minecraft. Resource packs that only override a few vanilla assets may
not include the base Minecraft models/textures those overrides depend on;
UV-locked quarter-turn block variants and forced-translucency model textures
are supported. Animated textures and biome/entity tinting are not reproduced.
ZIP64 and archives above 64 MiB compressed, 128 MiB expanded, or 20,000
entries are rejected.

In PowerShell, configure a default pack before launching with either form.
Use the environment-variable form:

```powershell
$env:DEFAULT_RESOURCE_PACK = 'C:\packs\my-resource-pack.zip'
cargo run --features web -- --web
```

Or override it for one launch with the CLI option:

```powershell
cargo run --features web -- --web --resource-pack 'C:\packs\another-pack.zip'
```

The precedence is `--resource-pack`, `DEFAULT_RESOURCE_PACK`, then the legacy
`WEB_RESOURCE_PACK`. Clear the environment variables or start a new shell to
return to the no-default behavior.

## Optional renderer

The offscreen `render` tool is opt-in and is not included in the default
build. Enable it with `cargo run --features render` (or add
`--features render` to a Cargo build/test command). It returns a PNG image
alongside a JSON summary, so the configured model endpoint must accept
image inputs for the model to inspect the result. The harness registers the
tool only when the selected model accepts image input. For OpenRouter endpoints,
the harness uses `/models` `architecture.input_modalities` when available,
falling back to Rig's model spec otherwise. Models without known image support
are treated as text-only. Native capture requires a
working `wgpu` graphics adapter (a hardware or supported software adapter);
adapter and capture failures are reported as tool errors. The tool also returns
an error when the enabled-layer composite contains no blocks, including when
blocks exist only in disabled layers.

OpenRouter metadata is fetched once at CLI session or web server startup, with
an eight-second timeout. If the request fails or a field is missing, existing
Rig capability checks apply; restart the web server to refresh the metadata.

Call `render` with `camera_pos: [x,y,z]`, `yaw`, and `pitch`; optional
`width` and `height` default to 512 and must each be in `16..=2048`.
Yaw 0 looks toward -Z, 90 toward -X, and positive pitch looks upward.
The `--resource-pack` option and `DEFAULT_RESOURCE_PACK` setting also apply to
command-line runs with `--features render`; `WEB_RESOURCE_PACK` remains a
legacy fallback. Without a pack, blocks use flat-colour cubes; see the
resource-pack limitations above.

## Example session

Prompt-file mode (abridged actual output):

```text
$ blocksmith-harness --prompt house.txt --output house.litematic
[tool] fill({"block":"stone","from_pos":[-3,0,-3],"to_pos":[3,0,3]})
[result] fill: {"blocks_added":49,"blocks_replaced":0,...}
[tool] hollow_shell({"block":"oak_planks","from_pos":[-3,1,-3],"thickness":1,"to_pos":[3,3,3]})
...
[tool] validate({})
[result] validate: {"ok":true,"errors":[],"warnings":[]}
[tool] export_litematic({"path":"house.litematic"})
Wrote house.litematic
```

The spec's house sequence (foundation, shell walls, corner posts, roof,
weighted foundation texture, validate, export) is covered end-to-end by
the `example_house_session_and_litematic_round_trip` test.

## Architecture

| File | Role |
| --- | --- |
| `crates/blocksmith-world-manager/src/world.rs` | The shared world: layered sparse state, compositing, undo, and deterministic world operations. All argument validation happens before any mutation. |
| `crates/blocksmith-world-manager/src/blocks.rs` + `crates/blocksmith-world-manager/blocks.json` | Curated block catalog (IDs and Minecraft state-property values, embedded at compile time). Ids are validated on every call. |
| `crates/blocksmith-world-manager/src/litematic_io.rs` | Shared `.litematic` byte reading/writing on top of the `litematica` crate (single-region writer layout; multi-region reader for `paste`). |
| `crates/blocksmith-world-manager/src/tools.rs` | Ordered, protocol-independent world-tool definitions and execution; schematic tools consume bytes rather than accessing the filesystem. |
| `crates/blocksmith-harness/src/tools.rs` | Rig adapter plus harness-owned feedback and optional rendering; the adapter owns locking, reporting, and filesystem path translation. |
| `crates/blocksmith-harness/src/io.rs` | `HarnessIo` trait — the front-end seam. `CliIo` prints to the terminal; `WebIo` backs the local browser UI. |
| `crates/blocksmith-harness/src/session.rs` | The agentic loop (rig `Agent`): prompt rounds with chat history until `export_litematic` succeeds, asking the user for extra input between rounds in interactive mode. |
| `crates/blocksmith-harness/src/main.rs` | CLI parsing, env loading, model construction (OpenAI chat wire via rig). |

### Block catalog discovery

The model-facing `search_blocks` tool searches the embedded block catalog by
whole-ID glob: `*` matches any sequence and `?` matches one character. Patterns
can use bare IDs or the `minecraft:` prefix, for example `*stairs` or
`minecraft:oak_*`. Results are sorted bare IDs and include `total` plus a
`next_cursor` offset when more matches remain. The default page size is 50;
`limit` can be set from 1 to 100, and the next request passes the returned
`next_cursor` as `cursor`. `describe_block` takes one exact ID (bare or
`minecraft:`-prefixed) and returns its curated `variants` property/value map;
blocks with no catalog metadata return an empty map. These tools search
reference data, while `find` searches blocks currently placed in the composite
world. Catalog variants are not exhaustive validation of placement states.

The block catalog is a sorted JSON array of objects with an `id` and a
`variants` map. Each property maps to its possible values as strings (for
example, `true`/`false` and numeric values remain strings); blocks without
properties use an empty map. Runtime validation continues to validate block
IDs and property syntax, not block-specific property semantics. The curated ID
scope comes from the `id` fields in `crates/blocksmith-world-manager/blocks.json`;
the generator uses those IDs as input and replaces variants from source
metadata when available. To add a curated block, add an object with its `id`
before running the generator; its `variants` field may be omitted only if the
ID exists in a pinned source.

The pinned 1.21.4 summary is the primary metadata source; a pinned 1.21.11
summary supplies IDs added later. For legacy/non-vanilla curated IDs absent
from both sources, the generator retains their existing catalog variants,
including empty maps where no block-state metadata is available. These
fallback variants must be maintained directly in the catalog.

Regenerate `blocks.json` using the pinned Minecraft Java 1.21.4 block-state
summary in `misode/mcmeta` (commit
`1b221f1ccc1c12b6f995496eab448ba56d397f0d`), plus the later-version fallback
for added blocks (1.21.11 commit
`c976eb3b2cfcb9f205171527dec46b266afa3ac9`):

```powershell
python crates\blocksmith-world-manager\tools\generate_blocks.py
python crates\blocksmith-world-manager\tools\generate_blocks.py --check
```

The generator reads and writes `blocks.json` by default, downloads both pinned
summaries, and fails if a catalog ID is absent from them and has no catalog
variants, or if the input format is unexpected. Pass `--catalog <FILE>` to
read IDs from a different catalog when generating to another output file. Its
tests can be run with:

```powershell
python -m unittest discover -s crates\blocksmith-world-manager\tools -p "test_*.py"
```

World semantics in brief (see `HarnessPrompt.md`):

- Bounds `(-64,0,-64)..(64,32,64)` inclusive; coordinates must be in
  `[-64,319]` per axis.
- Layer stack bottom-to-top (`default`, then `l1`..=`l8`); the composite
  folds enabled layers with later layers winning. Build tools write to
  the active layer; writing to a disabled layer is an error.
- `fill`/`shell`/`hollow_shell`/`outline`/`slope`/`fill_weighted` are
  capped at `MAX_FILL = 4096` box volume per call.
- Derived shape primitives (`ball`, `cylinder`, `cone`, `torus`) place
  at most `MAX_SHAPE = 4096` blocks per call, use integer-only
  squared-distance geometry, and take arbitrary direction vectors for
  `axis` (only the direction matters, never the magnitude).
- Weighted fills are deterministic: the block at each coordinate comes
  from a documented SplitMix64-style `hash(seed, x, y, z)`, independent
  of call order and region splitting.
- Every mutation is one undo entry (before-state of touched coordinates;
  whole-stack snapshots for layer-structure ops), 32 deep.
- Tool results are small JSON summaries scoped to the active layer
  (`blocks_added`/`blocks_replaced`/`blocks_removed`, occupied `bounds`).

## Tests

```powershell
cargo test
cargo test -p blocksmith-world-manager
cargo test -p blocksmith-harness
cargo test -p blocksmith-render
```

The renderer tests cover ZIP input, model inheritance, blockstate selection,
UVs and rotations, partial geometry, missing assets and pack replacement.

31 tests: fill/bounds rejection without mutation, shell and
hollow-shell correctness, outline edges, mirror/copy/move (including
overlap), line and slope geometry, `find` vs brute force (with
truncation), validate catching an injected out-of-bounds block,
layer compositing/disable/delete rules, `clear_layer`/`copy_layer`
snapshot and cap semantics, paste mirror/rotate + region selection,
undo, weighted determinism (same seed, different seed, split-region
independence), shape geometry for `ball`/`cylinder`/`cone`/`torus`
(cardinal and diagonal axes, axis-magnitude invariance, caps), the full
example build, and a litematic round-trip
(export → paste into a fresh world → identical composite).

## Notes

- Schematic files written by the harness are gzip-compressed NBT
  (Litematica format version 6, Minecraft data version 4189) produced
  by the `litematica` crate and assumed correct unless it reports an
  error.
- `paste` reads any regions of a `.litematic` file; block-state
  properties from the source file are dropped (the world stores plain
  block ids).
- Generated `*.litematic` outputs are git-ignored.
