# Project guide

## Structure

- `crates/blocksmith-cli`: command-line application.
- `crates/blocksmith-harness`: model interaction and build tools.
- `crates/blocksmith-world-manager`: world data and schematic I/O.
- `crates/blocksmith-server`: shared sessions, web, and MCP services.
- `crates/blocksmith-render`: native and browser rendering.
- `crates/blocksmith-render-web`: WebAssembly renderer bindings.
- `README.md`: usage and configuration. `server.example.toml`: defaults.

## Style

- Follow the existing code style. Run `cargo fmt --all -- --check`.
- Keep Markdown lines under 80 characters, including in existing files.
- Use simple, direct language.
- Keep commits targeted to a single change.