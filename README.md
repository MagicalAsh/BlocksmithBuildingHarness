<p align="center">
  <img src="docs/BlocksmithLogo.svg" alt="Blocksmith logo" width="280">
</p>

# Blocksmith

Blocksmith is an AI-driven Minecraft build studio. Describe the build you
want in plain language and an AI agent designs it block by block in a
shared 3D world. The agent can plan, render previews, and inspect its own
work, so you can guide the result over multiple turns and refine details as
the build takes shape. When it looks right, download a `.litematic`
schematic you can load with Litematica in Minecraft Java Edition, or keep
collaborating with other players and agents in the same live world.

<p align="center">
  <img src="docs/Dragon.png" alt="Blocksmith build example" width="100%">
</p>

## Features

- **Natural-language builds:** Describe a scene or structure and let the
  agent plan, build, refine, and validate it across multiple turns.
- **Visual feedback:** The agent can render views of the world and inspect
  its own work, and you can explore the build in a 3D viewport.
- **Detailed block editing:** Work with weighted block palettes,
  primitives, outlines, and cubic shapes; copy, move, mirror, rotate,
  save, load, paste, and undo changes.
- **Layers:** Organize builds into up to eight named layers you can
  select, hide, clear, delete, or copy, and save or restore regions of a
  build within a session.
- **Browser studio:** Chat with agents, follow the build log, adjust model
  settings, browse layers and saved builds, and download the current
  schematic.
- **Collaboration:** Share a session ID so other people or agents can
  join the same live world and build together.
- **Completions:** Upload an existing `.litematic` schematic and ask the
  agent to extend or finish it.
- **Flexible integration:** Run interactively in the terminal, headlessly
  from a prompt file, in the browser studio, or through an MCP endpoint.

## Quickstart

### Prerequisites

- A recent stable [Rust](https://rustup.rs) toolchain.
- An OpenAI-compatible model endpoint and model ID.
- Optional: a Minecraft Java resource pack ZIP to enable textured
  renders.
  [The Default Texture Pack by Truyty](https://www.curseforge.com/minecraft/texture-packs/default-template-resource-pack-vanilla-minecraft)
  is recommended.
- Optional for the browser studio: the `wasm32-unknown-unknown` Rust
  target and `wasm-bindgen-cli` version `0.2.130`.

### Terminal

Set your model provider settings in the environment (see
[Configuration](#configuration) for config file alternatives):

```sh
export OPENAI_BASE_URL="https://your-provider.example/v1"
export OPENAI_API_KEY="your-api-key"
export MODEL="your-model-id"
```

Start an interactive session and describe the build:

```sh
cargo run --release -- "A cozy hillside cabin with a stone chimney"
```

Enter follow-up instructions whenever the agent yields, or leave the
response blank to finish and save. By default the schematic is written to
`build.litematic`; use `--output path/to/build.litematic` to change it.

To run headlessly from a prompt file, which saves the schematic at the
first yield:

```sh
cargo run --release -- --prompt prompt.txt --output build.litematic
```

To let the terminal agent render previews, build with the `render`
feature and pass a resource pack. Image input also depends on the model:

```sh
cargo run --release --features render -- \
  --resource-pack path/to/resource-pack.zip "Build a small watchtower"
```

### Browser studio

Build the web interface (the first build compiles the WebAssembly
renderer), then start it on localhost:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130
cargo run --release --features web -- --web \
  --resource-pack path/to/resource-pack.zip
```

Open <http://127.0.0.1:8080/> (set `WEB_PORT` to choose another port).
Provider settings come from the environment or `server.toml`; the UI lets
you choose the model and generation settings, and load a resource pack.

### MCP endpoint

Build with the `mcp` feature and start the streamable HTTP server:

```sh
cargo run --release --features mcp -- --mcp --mcp-address 127.0.0.1:8081
```

Point management-only MCP clients at
`http://127.0.0.1:8081/mcp/manage` and build clients at
`http://127.0.0.1:8081/mcp/build`. The management endpoint exposes session
controls, subagents, and exports without direct world-building or render
tools; the build endpoint includes all tools. Passing `--web` together
with `--mcp` (using `--features web,mcp`) serves both endpoints on the web
port. Disable either endpoint with `manage_enabled = false` or
`build_enabled = false` under `[mcp]` in `server.toml`; at least one must
stay enabled.

## Configuration

Settings come from environment variables, an optional `server.toml` file,
and optional `[env]` defaults in that file. Environment variables override
`[env]` values. Generate a documented starting file with:

```sh
cargo run --release -- --write-config server.toml
```

The app reads `./server.toml` automatically, or pass
`--server-config path/to/server.toml`. Settings load at startup, so
restart after changes. See `server.example.toml` for every option.

### Environment variables

| Variable | Purpose |
| --- | --- |
| `OPENAI_BASE_URL` | Base URL of the OpenAI-compatible API. |
| `OPENAI_API_KEY` | API key for the model provider. |
| `MODEL` | Model ID used for builds. |
| `DEFAULT_RESOURCE_PACK` | Path to the default resource pack ZIP. |
| `WEB_PORT` | Browser studio port (default `8080`). |
| `MCP_LISTEN_ADDR` | Standalone MCP listen address. |
| `MCP_SESSION_IDLE_SECS` | MCP transport session idle timeout. |
| `MCP_MAX_TRANSPORT_SESSIONS` | Maximum simultaneous MCP sessions. |
| `WEB_MAX_SESSIONS` | Maximum shared build sessions. |
| `WEB_MAX_AGENTS_PER_SESSION` | Maximum agents per build session. |
| `WEB_SESSION_IDLE_SECS` | Build session idle timeout. |
| `WEB_MAX_UPLOAD_BYTES` | Maximum browser schematic upload size. |

### Command-line options

| Option | Default | Purpose |
| --- | --- | --- |
| `--prompt <FILE>` | - | Headless mode; read the prompt from `FILE`. |
| `--output <PATH>` | `build.litematic` | Where the CLI saves after yield. |
| `--schematics <DIR>` | `schematics` | Directory for paste names. |
| `--export-dir <DIR>` | `exports` | Directory for MCP exports. |
| `--resource-pack <ZIP>` | - | Default resource pack for renders. |
| `--max-turns <N>` | `100` | Turns per prompt round. |
| `--max-rounds <N>` | `20` / `6` | Prompt rounds (interactive / headless). |
| `--web` | off | Start the browser studio (`web` feature). |
| `--mcp` | off | Start the MCP endpoint (`mcp` feature). |
| `--mcp-address <IP:PORT>` | `127.0.0.1:8081` | Standalone MCP address. |
| `--server-config <FILE>` | `./server.toml` | Load settings from `FILE`. |
| `--write-config <FILE>` | - | Write the default config and exit. |

### `server.toml`

An example `server.toml` can be found in
[`./server.example.toml`](./server.example.toml). It has documentation for
all settings, which should include all of the settings in the tables above.
Command-line options such as `--schematics`, `--max-turns`, and
`--max-rounds` override file values.