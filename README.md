# Minecraft Build Harness

Minecraft Build Harness turns a written description into a Minecraft build. It asks an AI model to place blocks in a local 3D workspace, shows the work as it happens, and lets you save the current result as a `.litematic` schematic.

The harness does **not** connect to or change a running Minecraft world. Open a downloaded schematic with a compatible Minecraft schematic tool or mod to use it in-game.

## What you need

- Rust and Cargo installed so you can build the application from this repository.
- For model-driven CLI or browser builds, access to a chat model through an OpenAI-compatible API endpoint, plus the endpoint URL, API key, and model ID. The model service must support tool/function calls. MCP-only mode does not require model credentials.
- For the optional browser preview: a browser with WebGPU enabled and a compatible graphics driver.

The examples below use PowerShell on Windows.

## Configure the model

Set these environment variables with the values supplied by your model
provider:

```powershell
$env:OPENAI_BASE_URL = 'REPLACE_WITH_PROVIDER_BASE_URL'
$env:OPENAI_API_KEY = 'REPLACE_WITH_YOUR_API_KEY'
$env:MODEL = 'REPLACE_WITH_MODEL_ID'
```

Replace the example values before running the program. Keep your API key
private. Alternatively, put these settings in `[env]` in `server.toml` as
described below.

## Build with the command line

From the repository folder, start an interactive build:

```powershell
cargo run
```

Enter a description when prompted. The command-line view reports the model's building actions and results. When the agent yields, it has finished its current turn set; enter a response to start another turn set, or leave the response blank to finish and save the schematic to `--output`.

You can also provide the prompt directly:

```powershell
cargo run -- "A small stone cottage with a peaked roof and a garden path"
```

For a prompt-file run, create a text file containing the description and pass its path. This headless mode automatically saves the current schematic at the first yield or stops with an error if it reaches its round limit first:

```powershell
cargo run -- --prompt .\cottage-prompt.txt --output .\cottage.litematic
```

The default output path is `build.litematic`. The CLI application writes the snapshot after the user ends a yielded run; stopping early or reaching an error/limit may leave no output file. The model has no schematic export tool. See [Browser interface](#browser-interface) to download a snapshot at any time, including while an agent is yielded or still working.

### Command-line options

| Option | What it does |
| --- | --- |
| `--prompt <FILE>` | Read the initial prompt from a file and run without ordinary between-round prompts. |
| `--output <PATH>` | Choose where the CLI saves the schematic after the user ends a yielded run. Default: `build.litematic`. |
| `--schematics <DIR>` | Choose the directory used when the agent pastes a schematic by name. Default: `schematics`. |
| `--export-dir <DIR>` | Choose where MCP `export_litematic` and `export_json` write files. Default: `exports`. |
| `--max-turns <N>` | Set the maximum model/tool turns per prompt round. Default: `100`. |
| `--max-rounds <N>` | Set the prompt-round limit. Default: `20` for interactive runs and `6` with `--prompt`. |
| `--resource-pack <ZIP>` | Select a Java resource-pack ZIP; requires `--features render`, `--features web`, or `--features 'mcp,render'`. |
| `--web` | Start the browser interface; requires building with `--features web`. |
| `--mcp` | Start the model-independent Streamable HTTP MCP server; requires building with `--features mcp`. |
| `--mcp-address <IP:PORT>` | Set the standalone MCP listener address; defaults to `127.0.0.1:8081`. Requires `--mcp` or `server.mcp_enabled = true`. Ignored when web is enabled; MCP then shares `WEB_PORT`. |
| `--server-config <FILE>` | Load shared server settings from a TOML file, including listener enablement and environment defaults. Without it, an optional `server.toml` in the working directory is used. |
| `--write-config <FILE>` | Write a documented default server configuration to a new file and exit; does not require server features and never overwrites an existing file. |
| `--help` | Print all available options. |

For example, use a separate server settings file and choose a different
output:

```powershell
cargo run -- --server-config .\server.toml --output .\garden.litematic
```

Generate a commented configuration file with the server defaults:

```powershell
cargo run -- --write-config .\server.toml
```

This command exits after writing the file; it does not load settings or start
a server. The destination must not already exist, and its parent directory
must already exist. The generated file matches
[`server.example.toml`](server.example.toml).

### Shared server properties

You can generate `server.toml` with `--write-config`, copy
[`server.example.toml`](server.example.toml), or specify another file with
`--server-config`. With no explicit path, a missing `server.toml` is optional
and current defaults are used; a specified file that is missing or unreadable,
malformed TOML, unknown properties, or invalid values stop startup with an
error. Settings are loaded once at startup and shared by browser and MCP
sessions; restart the server to apply changes. Existing environment values
take precedence over `[env]` in the TOML file, which in turn supplies values
not otherwise set. Explicit `--mcp-address` takes precedence over
`MCP_LISTEN_ADDR` and `mcp.listen_addr` when MCP runs alone.

Set `server.web_enabled` and/or `server.mcp_enabled` to `true` to start the
corresponding listeners without passing `--web` or `--mcp`; both are `false`
by default. CLI flags can still enable listeners, and the executable must
include the corresponding Cargo feature. When both are enabled, MCP is
served on the browser port at `/mcp`, and the standalone MCP listen address
is ignored. For example, after putting the desired settings and provider
credentials in `server.toml`, start the browser server with MCP mounted on
the same port:

```powershell
cargo run --features 'web,mcp' -- --server-config .\server.toml
```

The file supports these settings (all values shown in the example are the defaults):

- `tools.disabled`: names of optional world/render/subagent tools to hide and
  reject. An empty or omitted list preserves current availability. MCP
  session-control tools and the agent's `yield` and `request_feedback`
  controls cannot be disabled this way; existing adapter-specific
  restrictions still apply.
- `world.min` and `world.max`: inclusive `[x, y, z]` corners, defaulting to `[-64, 0, -64]` and `[64, 32, 64]`. Y remains within `-64..=319`; X and Z may use the full i32 range. The configured region limits where models can read and modify, even when it is very large.
- `world.max_fill_blocks` and `world.max_shape_blocks`: separate positive block-count limits for fill operations and derived shapes, each defaulting to `4096`.
- `render.tool_max_width` and `render.tool_max_height`: positive maximum dimensions for native/harness and MCP render tools, defaulting to `960` by `540`. `render.web_max_pixels` separately limits browser render requests and defaults to `786432` pixels. Fixed completion images and rendering availability are unchanged.
- `sessions.max_sessions`, `sessions.max_agents_per_session`, and `sessions.idle_timeout_secs`: shared session capacity and idle lifetime; defaults are `32`, `4`, and `1800` seconds.
- `mcp.listen_addr`, `mcp.max_transport_sessions`,
  `mcp.idle_timeout_secs`, and `mcp.max_request_body_bytes`: MCP listener
  and transport settings; defaults are `127.0.0.1:8081`, `128`, `1800`
  seconds, and `1048576` bytes. `mcp.listen_addr` applies only when MCP
  runs alone; with web enabled, MCP shares `WEB_PORT`. The request body
  ceiling cannot exceed 1 MiB.
- `mcp.export_dir`: directory where the MCP `export_litematic` and
  `export_json` tools write files; default is `exports`. `--export-dir`
  overrides this value.
- `mcp.management_only`: when `true`, the MCP server exposes only
  management tools such as `building_subagent`, `create_build_session`,
  `join_session`, and the export tools. Direct world-building and render
  tools stay hidden and are rejected if called. Defaults to `false`.
- `server.web_enabled` and `server.mcp_enabled`: whether the respective listeners start from file configuration; both default to `false`.
- `server.max_upload_bytes`: maximum schematic upload size for the
  browser interface, in bytes. Defaults to `1048576` (1 MiB). Set to `0`
  to disable schematic uploads; the upload button is hidden and uploads
  are rejected.
- `server.public_sessions`: when `true`, the browser interface lists every
  active session so users can open sessions without knowing their IDs.
  This is for trusted internal deployments. Defaults to `false`.
- `[env]` supports `model`, `openai_base_url`, `openai_api_key`,
  `default_resource_pack`, and `web_port`. They provide the corresponding
  environment variables when those are not already set in the inherited
  environment. This lets one TOML file provide model credentials, a default
  resource pack, and the browser port. Treat a file containing an API key as a
  secret: restrict its filesystem permissions and do not commit it; the
  generated example contains no credentials.

The existing environment overrides `WEB_MAX_SESSIONS`,
`WEB_MAX_AGENTS_PER_SESSION`, `WEB_SESSION_IDLE_SECS`,
`WEB_MAX_UPLOAD_BYTES`, `MCP_LISTEN_ADDR`, `MCP_MAX_TRANSPORT_SESSIONS`,
and `MCP_SESSION_IDLE_SECS` take precedence over their corresponding file
settings. `MCP_LISTEN_ADDR` applies only when MCP runs alone. Session and
transport counts/timeouts, operation caps, and
render caps must be positive; `WEB_MAX_UPLOAD_BYTES` may be zero to disable
uploads. Increasing operation, render, or upload limits can increase
server CPU, memory, or GPU usage.

## Browser interface

The browser interface includes a build log and a 3D preview. It is served on this computer only at `http://127.0.0.1:8080/` by default; set `WEB_PORT` in the environment or `[env]` in the server config to use another local port.

### Browser renderer assets

The web-enabled executable embeds the browser renderer, including its JavaScript and WebAssembly. Cargo regenerates the renderer when its source, manifests, lockfile, workspace Cargo configuration, or Rust flags change, and caches the generated files in its build output. The build strips WebAssembly metadata and gzip-compresses the module before embedding it; the server decompresses it on the first request and reuses the result, preserving the normal `application/wasm` response. Once built, the executable does not need a source checkout, a WebAssembly target, or `wasm-bindgen` at runtime.

Building with the `web` feature requires the `wasm32-unknown-unknown` target and a `wasm-bindgen-cli` version matching the one in `Cargo.lock` (currently `0.2.130`) on the build machine. The build script verifies that version before generating the bindings; these requirements do not apply to downstream users running an already-built executable.

In the current Windows release build, removing WebAssembly name and producer metadata reduced the `wasm-bindgen` output from `79,592,544` to `39,233,988` bytes; gzip compresses the embedded module to `8,457,235` bytes. The web-enabled executable decreased from `147,503,104` to `76,361,216` bytes (about 48%). The server decompresses the module on its first request and keeps it in memory to preserve the normal `application/wasm` response. Further savings may be possible by reducing renderer dependencies/features or adding a dedicated WebAssembly optimizer such as `wasm-opt` to the build requirements.

```powershell
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
```

There is no separate renderer regeneration command: building the server or CLI with `--features web` invokes the build script automatically. These generated assets are not a Minecraft resource pack.

### Start the browser interface

```powershell
cargo run --features web -- --web
```

Open the local address printed by the program. To choose another port, set it in the same PowerShell window first:

```powershell
$env:WEB_PORT = '8081'
cargo run --features web -- --web
```

Enter a prompt to start an agent in a new build session automatically, or join an existing session by its ID on the Sessions tab. The browser remembers up to 32 recently visited session IDs in local storage and refreshes their agent lists from the server; session groups in the selector let you return to an agent or open a build to start another agent. You can still use the ID field to join a session from another browser or device. Sessions exist only in server memory and disappear on restart or after 30 minutes idle by default. A running agent, including one waiting for feedback, keeps its session alive. Creating or joining a session, user commands, successful world operations, and agent termination refresh activity; viewing and polling do not.

Manage agents from multiple sessions with the selector: choosing an agent in another session joins that build and loads its conversation, while agents in the background continue running. Start multiple agents in one session to work on its shared world; each has separate feedback, queued directions, usage, errors, and stop control, and switching sessions does not reset or stop them. Tool calls serialize within a session, but its selected active layer and undo history are shared: another agent may change the layer or undo an edit. Separate sessions have separate harnesses and worlds. Model and thinking settings apply to each new agent. Model suggestions may not be available from every provider, but you can enter a model ID manually or leave the field blank to use `MODEL` from your environment.

Session IDs identify builds, **not security boundaries**. The server binds
to loopback only; there is no authentication or persistence. Do not
expose it to untrusted networks. Defaults can be changed with
`WEB_SESSION_IDLE_SECS` (1800), `WEB_MAX_SESSIONS` (32), and
`WEB_MAX_AGENTS_PER_SESSION` (4); all must be positive integers.
Schematic uploads default to a 1 MiB cap; set `server.max_upload_bytes`
or `WEB_MAX_UPLOAD_BYTES` to another byte limit, or `0` to disable uploads
and hide the upload button.

Use the controls in the page to orbit (drag), pan (right-drag or Shift-drag), and zoom (scroll); focus the world view and use W/A/S/D to move, Shift to descend, and Space to ascend.

### Continue from a schematic or save a snapshot

To extend an existing build, upload a `.litematic` file (up to the
configured upload cap, 1 MiB by default) before starting an agent in a
new or empty session, and describe the changes. When the cap is `0`,
uploads are disabled and the upload button is hidden. An established or
active session cannot be replaced by an upload. The file must contain
blocks that fit within the harness's world bounds. The uploaded build is
used as a read-only base, and downloaded snapshots include that base and
the agents' additions. Continuing an uploaded build requires a model that
accepts image input and a working graphics adapter on the server for the
initial views.

**Download current schematic** saves a snapshot of the selected session's current composite world, including a partial build. It is available while an agent is building, after it yields, after a stop, or after an error; downloading does not stop or complete an agent run. Respond to a yielded agent in the prompt box to start another turn set, or start a separate agent in the same session. Web builds do not write model-managed schematic files; download the snapshot to keep a copy.

## Resource packs and rendering

The browser preview can use a Java Edition resource-pack `.zip` loaded with **Load resource pack**. You can also set a default pack before starting the server with `DEFAULT_RESOURCE_PACK`, or pass `--resource-pack <ZIP>`; the command-line option takes precedence over that environment setting. The harness does not provide resource packs. Packs are limited to 64 MiB.

Without a pack, the preview uses flat-colour blocks. Even with a pack, it is a visual approximation and may differ from Minecraft; missing assets fall back to flat colours.

Block states are stored without filling omitted properties; IDs and property order may be canonicalized. Block-mutation tool results and `validate` return advisory warnings when a block omits property names listed by the curated catalog. The catalog may be incomplete, and supplying every listed property does not guarantee preview rendering if the resource pack is missing a blockstate, model, or texture. Door `facing` follows Minecraft's convention; for an outward-facing entrance, set it toward the interior.

The optional native `render` tool is disabled in the default build. To enable it for a command-line run, use `cargo run --features render`; it requires a working graphics adapter and a model that accepts image input. Native render requests are limited to 960×540 pixels (540p); smaller dimensions are allowed. The browser interface enables native rendering, but requests may fail when a suitable server GPU is unavailable. The browser preview requires WebGPU; WebGL is not currently supported as a fallback.

## MCP server

The optional MCP server uses stateful Streamable HTTP at
`http://127.0.0.1:8081/mcp` when it runs alone. It is model-independent:
MCP-only startup does not construct an agent and does not require `MODEL`,
`OPENAI_BASE_URL`, or `OPENAI_API_KEY`.

Build and start MCP by itself:

```powershell
cargo run --features mcp -- --mcp
```

To run it alongside the browser server, build both features and pass both
flags, or enable both listeners in the server config. The browser remains
loopback-only, and MCP shares its `WEB_PORT` listener (default `8080`), so
the combined endpoint is `http://127.0.0.1:8080/mcp`:

```powershell
cargo run --features 'web,mcp' -- --web --mcp
```

MCP uses `mcp.listen_addr` (or `MCP_LISTEN_ADDR` / `--mcp-address`) only
when running without the browser server.

In VS Code, open **Chat: Open Customizations**, choose **MCP Servers**,
select **Add Server**, choose **HTTP**, and enter
`http://127.0.0.1:8080/mcp` for the combined server or
`http://127.0.0.1:8081/mcp` for standalone MCP, with a server name. The same
endpoint can be configured through the VS Code MCP Servers UI. After
connecting, call `create_build_session` to create a build or `join_session`
with a saved session ID. Browser-created sessions can be joined from MCP,
and MCP-created sessions can be opened in the browser in the same process.
A newly connected MCP transport must call either tool before using build
tools, and can call either tool again later to create a new session or
switch to another session.

Builds are in-memory and isolated per build ID. They expire after 30 minutes without explicit create/join or successful tool activity by default; MCP initialization and tool discovery do not refresh build activity. MCP transports independently expire after 30 minutes idle, with a default maximum of 128 concurrent transport sessions. Build limits remain 32 sessions and 4 browser agents per build by default. Override build limits with `WEB_SESSION_IDLE_SECS`, `WEB_MAX_SESSIONS`, and `WEB_MAX_AGENTS_PER_SESSION`; MCP transport limits can be changed with `MCP_SESSION_IDLE_SECS` and `MCP_MAX_TRANSPORT_SESSIONS`. The default MCP request-body limit is 1 MiB.

MCP access has **no authentication, authorization, TLS, or persistence**.
Session IDs identify builds but are not credentials. The default MCP
listener is loopback-only; do not bind MCP to an untrusted network. For
example, `--mcp-address 0.0.0.0:8081` exposes the unsecured standalone MCP
service to remote hosts and prints a prominent warning; it does not change
the browser listener. When both servers are enabled, MCP shares the
loopback browser listener and ignores the MCP listen address. Use MCP only
on trusted networks. Browser schematic upload/download remains available.
MCP `export_litematic` and `export_json` write to the configured export
directory (`mcp.export_dir` or `--export-dir`). MCP schematic import via
`paste` is intentionally deferred, and MCP does not expose
`request_feedback`.

The MCP `render` tool is omitted unless rendering is compiled. Enable it
with `cargo run --features 'mcp,render' -- --mcp`; it returns text and PNG
image content and requires a working server-side graphics adapter.
Rendering dimensions are limited to `16..=960` pixels wide and
`16..=540` pixels high (540p maximum); smaller dimensions are allowed. VS
Code connection steps are documented here, but a manual VS Code
connection smoke test has not been performed.

The `building_subagent` tool is available in MCP and to web-started agents
when not listed in `tools.disabled`. It accepts `prompt`, an inclusive
`region` with `from_pos` and `to_pos` corners, and optional
`allow_subagents` (default `false`). The spawned subagent shares the build
world and runs with its own model turns. Web-started agents wait for the
subagent's `agent_id`, status, and final message. In MCP,
`building_subagent` returns a `job_id` immediately; callers poll
`subagent_status` with that `job_id` to check progress, waiting with their
own method between polls because `subagent_status` never blocks. Subagents
cannot spawn further subagents unless `allow_subagents` is `true`. Like
browser runs, the first subagent call resolves `MODEL`, `OPENAI_BASE_URL`,
and `OPENAI_API_KEY` from the environment or `[env]`; MCP startup remains
model-independent.

Set `mcp.management_only = true` to make the MCP server a management-only
entry point. It then lists only `create_build_session`, `join_session`,
`building_subagent`, `subagent_status`, `export_litematic`, and
`export_json`, hiding direct world-building tools such as `cone` and the
`render` tool. Calling a hidden tool is rejected. `tools.disabled` still
applies to `building_subagent` and `subagent_status`; disabling
`building_subagent` also hides `subagent_status`.

## Troubleshooting

- **Missing model configuration:** check that `OPENAI_BASE_URL`,
  `OPENAI_API_KEY`, and `MODEL` are set in the inherited environment, or that
  `[env]` in the selected server config provides `model`, `openai_base_url`,
  and `openai_api_key`.
- **Provider or model errors:** verify the endpoint URL, API key, and model ID with your provider. Tool calling and, for schematic continuation or the `render` tool, image input must be supported by the selected model/provider.
- **Browser renderer build fails:** confirm the WebAssembly target and matching `wasm-bindgen-cli` are installed on the build machine, then retry the web-feature build.
- **Browser preview does not start:** use a browser and graphics driver that support WebGPU; WebGL fallback is unavailable.
- **No CLI output file:** check the terminal log for an error or round limit. Interactive CLI runs save after a blank response to a yield; headless prompt-file runs save at the first yield. Browser builds are saved with **Download current schematic**.

The `blocksmith-harness` library runs independently of the web server.
`blocksmith-cli` supplies the command-line launcher, and
`blocksmith-server` owns web hosting and in-memory sessions. Both the
server's `mcp` and `web` features compile `blocksmith-harness`; the `mcp`
feature uses it for `building_subagent` while keeping MCP startup
model-independent. The `blocksmith-cli` package still depends directly on
the harness for its standalone CLI mode, so building that binary with
`mcp` does not remove its harness dependency.

Model usage and cost information may be shown during a run. Cost figures are estimates and can differ from the amount billed by your provider.

## More information

For a detailed description of the build operations available to the model, see [`HarnessPrompt.md`](HarnessPrompt.md). This project is distributed under the [MIT License](LICENSE).
