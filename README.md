# Minecraft Build Harness

Minecraft Build Harness turns a written description into a Minecraft build. It asks an AI model to place blocks in a local 3D workspace, shows the work as it happens, and exports the result as a `.litematic` schematic.

The harness does **not** connect to or change a running Minecraft world. Open the exported schematic with a compatible Minecraft schematic tool or mod to use it in-game.

## What you need

- Rust and Cargo installed so you can build the application from this repository.
- Access to a chat model through an OpenAI-compatible API endpoint, plus the endpoint URL, API key, and model ID. The model service must support tool/function calls.
- For the optional browser preview: a browser with WebGPU enabled and a compatible graphics driver. The browser renderer also needs a one-time WebAssembly build described below.

The examples below use PowerShell on Windows.

## Configure the model

Create a `.env` file in the repository folder with the values supplied by your model provider:

```dotenv
OPENAI_BASE_URL=REPLACE_WITH_PROVIDER_BASE_URL
OPENAI_API_KEY=REPLACE_WITH_YOUR_API_KEY
MODEL=REPLACE_WITH_MODEL_ID
```

Replace the example values before running the program. Keep your API key private. The application loads `.env` automatically; you can use a different file with `--env-file`.

## Build with the command line

From the repository folder, start an interactive build:

```powershell
cargo run
```

Enter a description when prompted. The command-line view reports the model's building actions and results. If the agent asks for clarification or pauses for direction, respond in the terminal. The run completes when the agent successfully exports the schematic.

You can also provide the prompt directly:

```powershell
cargo run -- "A small stone cottage with a peaked roof and a garden path"
```

For a prompt-file run, create a text file containing the description and pass its path. This mode continues automatically until the run completes or reaches its round limit:

```powershell
cargo run -- --prompt .\cottage-prompt.txt --output .\cottage.litematic
```

The default output path is `build.litematic`. The output is written when the agent successfully completes its export; stopping early or reaching an error/limit may leave no completed output. See [Browser interface](#browser-interface) for how to download an in-progress snapshot instead.

### Command-line options

| Option | What it does |
| --- | --- |
| `--env-file <FILE>` | Load settings from this file instead of `.env`. |
| `--prompt <FILE>` | Read the initial prompt from a file and run without ordinary between-round prompts. |
| `--output <PATH>` | Choose the completed schematic's output path. Default: `build.litematic`. |
| `--schematics <DIR>` | Choose the directory used when the agent pastes a schematic by name. Default: `schematics`. |
| `--max-turns <N>` | Set the maximum model/tool turns per prompt round. Default: `100`. |
| `--max-rounds <N>` | Set the prompt-round limit. Default: `20` for interactive runs and `6` with `--prompt`. |
| `--resource-pack <ZIP>` | Select a Java resource-pack ZIP; requires `--features render` or `--features web`. |
| `--web` | Start the browser interface; requires building with `--features web`. |
| `--help` | Print all available options. |

For example, load a separate settings file and choose a different output:

```powershell
cargo run -- --env-file .\provider.env --output .\garden.litematic
```

## Browser interface

The browser interface includes a build log and a 3D preview. It is served on this computer only at `http://127.0.0.1:8080/` by default; set `WEB_PORT` before launching to use another local port.

### Build the browser renderer

Build the WebAssembly renderer once before starting the browser interface. Repeat the renderer build if the renderer code changes. The `wasm-bindgen-cli` version must match the version in the repository's `Cargo.lock`.

```powershell
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
cargo build -p blocksmith-render-web --target wasm32-unknown-unknown --release
wasm-bindgen --target web --out-name minecraft_render --out-dir crates\blocksmith-harness\web\renderer target\wasm32-unknown-unknown\release\blocksmith_render_web.wasm
```

These commands create local renderer files; they are not a Minecraft resource pack.

### Start the browser interface

```powershell
cargo run --features web -- --web
```

Open the local address printed by the program. To choose another port, set it in the same PowerShell window first:

```powershell
$env:WEB_PORT = '8081'
cargo run --features web -- --web
```

The agent waits until you submit a prompt. Use the controls in the page to orbit (drag), pan (right-drag or Shift-drag), and zoom (scroll); focus the world view and use W/A/S/D to move, Shift to descend, and Space to ascend.

While a build is running, a submitted prompt queues direction for the next round. If the agent asks a question, submit your answer in the prompt box. **Stop agent** cancels the active run; a later build starts with a fresh world. Model and thinking settings are selected for new builds. Model suggestions may not be available from every provider, but you can enter a model ID manually or leave the field blank to use `MODEL` from your environment.

### Continue from a schematic or save a snapshot

To extend an existing build, upload a `.litematic` file (up to 16 MiB) before starting and describe the changes. The file must contain blocks that fit within the harness's world bounds. The uploaded build is used as a read-only base, and the completed export contains that build and the agent's additions. Continuing an uploaded build requires a model that accepts image input and a working graphics adapter on the server for the initial views.

**Download current schematic** saves a snapshot of the current preview, including a partial build. It is available after a stop or agent error, but it is not the same as a completed agent export: it does not mark the run complete or write the configured `--output` file. The agent still needs to finish successfully for its configured output to be written.

## Resource packs and rendering

The browser preview can use a Java Edition resource-pack `.zip` loaded with **Load resource pack**. You can also set a default pack before starting the server with `DEFAULT_RESOURCE_PACK`, or pass `--resource-pack <ZIP>`; the command-line option takes precedence over that environment setting. The harness does not provide resource packs. Packs are limited to 64 MiB.

Without a pack, the preview uses flat-colour blocks. Even with a pack, it is a visual approximation and may differ from Minecraft; missing assets fall back to flat colours.

The optional native `render` tool is disabled in the default build. To enable it for a command-line run, use `cargo run --features render`; it requires a working graphics adapter and a model that accepts image input. The browser interface already enables rendering and requires a WebGPU-capable browser; WebGL is not currently supported as a fallback.

## Troubleshooting

- **Missing model configuration:** check that `OPENAI_BASE_URL`, `OPENAI_API_KEY`, and `MODEL` are set in `.env` or the file passed to `--env-file`.
- **Provider or model errors:** verify the endpoint URL, API key, and model ID with your provider. Tool calling and, for schematic continuation or the `render` tool, image input must be supported by the selected model/provider.
- **Browser renderer not found:** run the WebAssembly build steps above, then restart the browser interface.
- **Browser preview does not start:** use a browser and graphics driver that support WebGPU; WebGL fallback is unavailable.
- **No completed output file:** check the terminal or browser build log for an error or round limit. A browser snapshot can preserve the current partial build, but does not complete the run.

Model usage and cost information may be shown during a run. Cost figures are estimates and can differ from the amount billed by your provider.

## More information

For a detailed description of the build operations available to the model, see [`HarnessPrompt.md`](HarnessPrompt.md). This project is distributed under the [MIT License](LICENSE).
