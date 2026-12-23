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
present, see `LOCAL_ENVIRONMENT.md`):

- `OPENAI_BASE_URL` — OpenAI-compatible endpoint (local Qwen via Strata)
- `OPENAI_API_KEY`
- `MODEL` — model id served at that endpoint

Build and run (Windows example; any Rust 1.8x+ toolchain with a linker
works — MSVC `link.exe`, or MinGW-w64 with the
`x86_64-pc-windows-gnu` target):

```powershell
cargo build
.\target\debug\minecraft-build-harness.exe
```

Interactive mode prompts on stdin ("Describe the Minecraft build:"),
shows every tool call/result as the model works, and lets you add
direction whenever the model pauses without exporting. The program
exits as soon as `export_litematic` succeeds.

Headless mode reads the initial prompt from a file and auto-continues
until export:

```powershell
.\target\debug\minecraft-build-harness.exe --prompt house.txt --output house.litematic
```

Options: `--prompt <FILE>`, `--output <PATH>` (default
`build.litematic`), `--schematics <DIR>` (default `schematics`, where
`paste` resolves `.litematic` names), `--max-turns <N>`,
`--max-rounds <N>`, plus an optional positional prompt.
`--help` prints usage.

## Browser UI

The optional browser UI provides a build conversation on the left and a
pan/zoom world preview on the right. It is served only on loopback; the
agent remains idle until a prompt is submitted. The world view uses browser
WebGL2 to draw voxel snapshots and animate camera movement locally; a native
`wgpu` adapter is not required for the browser preview. The optional PNG
capture endpoint remains available for the render tool.

```powershell
cargo run --features web -- --web
```

Open the printed `http://127.0.0.1:8080/` address. Set `WEB_PORT` to choose
another local port. Configure `MODEL`, `OPENAI_BASE_URL`, and
`OPENAI_API_KEY` as for CLI runs (a `.env` file is loaded automatically).
The usual `--output`, `--schematics`, `--max-turns`, and `--max-rounds`
options also apply, for example:

```powershell
cargo run --features web -- --web --output builds\garden.litematic
```

Submit another prompt while the agent is working to queue direction for its
next round; without queued direction it continues automatically. Once the
agent successfully exports to the configured output path, use **Download
schematic**. Drag to orbit, right-drag (or Shift-drag) to pan, and scroll to
zoom. The preview draws full cubes with flat block colours in WebGL2 and is a
visual approximation rather than a full Minecraft renderer. Camera movement
is rendered locally at the browser's animation-frame rate; voxel data is
refreshed only when the world changes.

## Optional renderer

The offscreen `render` tool is opt-in and is not included in the default
build. Enable it with `cargo run --features render` (or add
`--features render` to a Cargo build/test command). It returns a PNG image
alongside a JSON summary, so the configured model endpoint must accept
image inputs for the model to inspect the result. Native capture requires a
working `wgpu` graphics adapter (a hardware or supported software adapter);
adapter and capture failures are reported as tool errors.

Call `render` with `camera_pos: [x,y,z]`, `yaw`, and `pitch`; optional
`width` and `height` default to 512 and must each be in `16..=2048`.
Yaw 0 looks toward -Z, 90 toward -X, and positive pitch looks upward.
Rendering is a visual aid only: every block is shown as a full cube in one
flat colour, so block-specific shapes and properties are not represented.

## Example session

Prompt-file mode (abridged actual output):

```text
$ minecraft-build-harness --prompt house.txt --output house.litematic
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
| `src/world.rs` | The world: layered sparse state, compositing, undo, and every deterministic tool implementation. All argument validation happens before any mutation. |
| `src/blocks.rs` + `blocks.json` | Curated block-id list (machine-readable `BlockID` enum, embedded at compile time). Ids are validated on every call. |
| `src/litematic_io.rs` | `.litematic` reading/writing on top of the `litematica` crate (single-region writer layout; multi-region reader for `paste`). |
| `src/tools.rs` | Rig `DynamicTool` definitions binding tool names/schemas to `World` methods over a shared `Arc<Mutex<World>>`. |
| `src/io.rs` | `HarnessIo` trait — the front-end seam. `CliIo` prints to the terminal; `WebIo` backs the local browser UI. |
| `src/session.rs` | The agentic loop (rig `Agent`): prompt rounds with chat history until `export_litematic` succeeds, asking the user for extra input between rounds in interactive mode. |
| `src/main.rs` | CLI parsing, env loading, model construction (OpenAI chat wire via rig). |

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
```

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
