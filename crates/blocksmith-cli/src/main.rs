//! Command-line entry point.
//!
//! ```text
//! blocksmith-harness [--prompt FILE] [--output PATH]
//!                         [--schematics DIR] [--max-turns N] [--max-rounds N]
//!                         [--resource-pack ZIP] [--web] [--mcp]
//!                         [--mcp-address IP:PORT]
//!                         [--server-config FILE]
//!                         [--write-config FILE]
//!                         [--export-dir DIR]
//!                         [PROMPT TEXT...]
//! ```
//!
//! Without `--prompt`/positional text the initial build prompt is read
//! from stdin. With `--prompt FILE` the prompt is read from that file and
//! the session runs headlessly (automatically saving at the first yield). Model
//! configuration comes from the environment or `[env]` in server config:
//! `OPENAI_BASE_URL`, `OPENAI_API_KEY`, and `MODEL`.

use blocksmith_harness::io::{CliIo, HarnessIo};
use blocksmith_harness::litematic_io::{write_litematic_bytes, SnapshotLayout};
use blocksmith_harness::openrouter::OpenRouterCatalog;
use blocksmith_harness::session::{
    build_agent_with_settings_and_image_input, fresh_world, run_session, SessionConfig,
    ThinkingEffort,
};
use rig::providers::openai::OpenAIConfig;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

#[derive(Debug)]
struct Cli {
    prompt_file: Option<PathBuf>,
    prompt_text: Option<String>,
    output: String,
    schematics: Option<String>,
    export_dir: Option<String>,
    max_turns: Option<usize>,
    max_rounds: Option<usize>,
    resource_pack: Option<PathBuf>,
    web: bool,
    mcp: bool,
    mcp_address: Option<SocketAddr>,
    server_config: Option<PathBuf>,
    write_config: Option<PathBuf>,
}

const USAGE: &str = "\
Usage: blocksmith-harness [OPTIONS] [PROMPT...]

Options:
  --prompt <FILE>     Read the initial build prompt from FILE (headless mode)
  --output <PATH>     Where the CLI saves the schematic after yield (default: build.litematic)
  --schematics <DIR>  Directory paste resolves .litematic names in (default: schematics)
  --export-dir <DIR>  Directory for MCP export_litematic/export_json files (default: exports)
  --resource-pack <ZIP> Default Java resource pack for rendering and the web UI
  --max-turns <N>     Model/tool turns per prompt round (default: 100)
  --max-rounds <N>    Prompt rounds before giving up (default: 20 interactive, 6 headless)
  --web               Start the localhost browser UI (build with --features web)
  --mcp               Start the Streamable HTTP MCP server (build with --features mcp)
  --mcp-address <IP:PORT> Standalone MCP listen address (default: 127.0.0.1:8081; requires MCP enabled; ignored with --web)
  --server-config <FILE> Load settings from FILE; may enable web/MCP (default: optional ./server.toml)
  --write-config <FILE> Write documented default server settings to FILE, then exit
  -h, --help          Show this help

Environment: OPENAI_BASE_URL, OPENAI_API_KEY, MODEL, DEFAULT_RESOURCE_PACK, WEB_PORT
             (from inherited environment or [env] in server config).
";

fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli {
        prompt_file: None,
        prompt_text: None,
        output: "build.litematic".to_string(),
        schematics: None,
        export_dir: None,
        max_turns: None,
        max_rounds: None,
        resource_pack: None,
        web: false,
        mcp: false,
        mcp_address: None,
        server_config: None,
        write_config: None,
    };
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let take_value = |name: &str, i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Err(USAGE.to_string()),
            "--prompt" => cli.prompt_file = Some(PathBuf::from(take_value("--prompt", &mut i)?)),
            "--output" => cli.output = take_value("--output", &mut i)?,
            "--schematics" => cli.schematics = Some(take_value("--schematics", &mut i)?),
            "--export-dir" => cli.export_dir = Some(take_value("--export-dir", &mut i)?),
            "--resource-pack" => {
                cli.resource_pack = Some(PathBuf::from(take_value("--resource-pack", &mut i)?))
            }
            "--web" => cli.web = true,
            "--mcp" => cli.mcp = true,
            "--mcp-address" => {
                let value = take_value("--mcp-address", &mut i)?;
                cli.mcp_address = Some(value.parse().map_err(|_| {
                    "--mcp-address must be a socket address such as 127.0.0.1:8081"
                })?);
            }
            "--server-config" => {
                cli.server_config = Some(PathBuf::from(take_value("--server-config", &mut i)?));
            }
            "--write-config" => {
                cli.write_config = Some(PathBuf::from(take_value("--write-config", &mut i)?));
            }
            "--max-turns" => {
                let v = take_value("--max-turns", &mut i)?;
                cli.max_turns = Some(v.parse().map_err(|_| "--max-turns must be a number")?);
            }
            "--max-rounds" => {
                let v = take_value("--max-rounds", &mut i)?;
                cli.max_rounds = Some(v.parse().map_err(|_| "--max-rounds must be a number")?);
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option '{other}'\n{USAGE}"));
            }
            other => words.push(other.to_string()),
        }
        i += 1;
    }
    if !words.is_empty() {
        cli.prompt_text = Some(words.join(" "));
    }
    if cli.prompt_file.is_some() && cli.prompt_text.is_some() {
        return Err("pass either --prompt FILE or prompt text, not both".to_string());
    }
    if cli.max_turns == Some(0) {
        return Err("--max-turns must be greater than zero".to_string());
    }
    if cli.max_rounds == Some(0) {
        return Err("--max-rounds must be greater than zero".to_string());
    }
    Ok(cli)
}

fn apply_cli_settings(
    policy: &mut blocksmith_server::config::ServerPolicy,
    cli: &Cli,
    max_rounds_explicit: bool,
) -> Result<(), String> {
    if let Some(export_dir) = &cli.export_dir {
        if export_dir.trim().is_empty() {
            return Err("export directory must not be empty".to_string());
        }
        policy.mcp.export_dir = export_dir.clone();
    }
    if let Some(schematics) = &cli.schematics {
        if schematics.trim().is_empty() {
            return Err("schematics directory must not be empty".to_string());
        }
        policy.schematics_dir = schematics.clone();
    }
    if let Some(max_turns) = cli.max_turns {
        policy.sessions.max_turns = max_turns;
    }
    if let Some(max_rounds) = cli.max_rounds {
        policy.sessions.max_rounds = max_rounds;
    } else if !max_rounds_explicit && cli.prompt_file.is_some() {
        policy.sessions.max_rounds = 6;
    }
    policy.validate()
}

fn resolve_resource_pack_path(
    cli_path: Option<PathBuf>,
    default_env: Option<OsString>,
    legacy_env: Option<OsString>,
) -> Option<PathBuf> {
    cli_path
        .or_else(|| default_env.map(PathBuf::from))
        .or_else(|| legacy_env.map(PathBuf::from))
}

fn write_server_config(path: &Path) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("cannot create server config {}: {error}", path.display()))?;
    file.write_all(include_str!("../../../server.example.toml").as_bytes())
        .map_err(|error| format!("cannot write server config {}: {error}", path.display()))?;
    println!("Wrote default server config to {}", path.display());
    Ok(())
}

#[cfg(feature = "render")]
fn load_resource_pack(path: &Path) -> Result<blocksmith_render::ResourcePack, String> {
    const MAX_RESOURCE_PACK_BYTES: u64 = 64 * 1024 * 1024;
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("cannot read resource pack {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "resource pack path must point to a ZIP file: {}",
            path.display()
        ));
    }
    if metadata.len() > MAX_RESOURCE_PACK_BYTES {
        return Err(format!(
            "resource pack exceeds the {MAX_RESOURCE_PACK_BYTES}-byte limit"
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| format!("cannot read resource pack {}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_RESOURCE_PACK_BYTES {
        return Err(format!(
            "resource pack exceeds the {MAX_RESOURCE_PACK_BYTES}-byte limit"
        ));
    }
    blocksmith_render::ResourcePack::from_zip(&bytes)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_args(&raw) {
        Ok(cli) => cli,
        Err(help) if help == USAGE => {
            eprint!("{help}");
            return Ok(());
        }
        Err(help) => {
            eprint!("{help}");
            return Err("invalid arguments".to_string());
        }
    };

    if let Some(path) = &cli.write_config {
        return write_server_config(path);
    }

    let server_config = blocksmith_server::config::ServerConfig::load(
        cli.server_config.as_deref(),
        cli.mcp_address,
    )?;
    server_config.apply_environment_defaults();
    let web_enabled = cli.web || server_config.web_enabled;
    let mcp_enabled = cli.mcp || server_config.mcp_enabled;
    if cli.mcp_address.is_some() && !mcp_enabled {
        return Err("--mcp-address requires --mcp or server.mcp_enabled".to_string());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start async runtime: {error}"))?;
    runtime.block_on(run_async(cli, server_config, web_enabled, mcp_enabled))
}

async fn run_async(
    cli: Cli,
    server_config: blocksmith_server::config::ServerConfig,
    web_enabled: bool,
    mcp_enabled: bool,
) -> Result<(), String> {
    let max_rounds_explicit = server_config.max_rounds_explicit();
    let mut policy = server_config.policy;
    apply_cli_settings(&mut policy, &cli, max_rounds_explicit)?;
    let resource_pack_path = resolve_resource_pack_path(
        cli.resource_pack.clone(),
        std::env::var_os("DEFAULT_RESOURCE_PACK"),
        std::env::var_os("WEB_RESOURCE_PACK"),
    );

    if web_enabled && mcp_enabled {
        #[cfg(all(feature = "web", feature = "mcp"))]
        {
            return run_web_and_mcp(&cli, resource_pack_path, policy).await;
        }
        #[cfg(not(all(feature = "web", feature = "mcp")))]
        {
            return Err(
                "running --web and --mcp together requires building with --features web,mcp".into(),
            );
        }
    }

    if web_enabled {
        #[cfg(feature = "web")]
        {
            return run_web_server(&cli, resource_pack_path, policy).await;
        }
        #[cfg(not(feature = "web"))]
        {
            return Err("web mode requires building with --features web".to_string());
        }
    }

    if mcp_enabled {
        #[cfg(feature = "mcp")]
        {
            return run_mcp_server(resource_pack_path, policy).await;
        }
        #[cfg(not(feature = "mcp"))]
        {
            return Err("MCP mode requires building with --features mcp".to_string());
        }
    }

    let mut cli_io = CliIo::new();
    #[cfg(feature = "render")]
    if let Some(path) = resource_pack_path.as_deref() {
        cli_io.set_resource_pack(load_resource_pack(path)?);
    }
    #[cfg(not(feature = "render"))]
    if let Some(path) = resource_pack_path.as_deref() {
        return Err(format!(
            "resource pack {} is configured but rendering requires building with --features render (or --features web)",
            path.display()
        ));
    }
    let world = fresh_world(&policy.schematics_dir);

    // Initial prompt: file, positional text, or stdin.
    let (initial_prompt, interactive) = if let Some(file) = &cli.prompt_file {
        let text = std::fs::read_to_string(file)
            .map_err(|e| format!("cannot read prompt file {}: {e}", file.display()))?;
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err(format!("prompt file {} is empty", file.display()));
        }
        (text, false)
    } else if let Some(text) = &cli.prompt_text {
        (text.clone(), true)
    } else {
        let mut text;
        loop {
            let line = cli_io
                .read_line("Describe the Minecraft build: ")
                .ok_or("no prompt provided (stdin closed)")?;
            text = line.trim().to_string();
            if !text.is_empty() {
                break;
            }
            eprintln!("Please enter a non-empty prompt.");
        }
        (text, true)
    };

    cli_io.set_resume_after_yield(interactive);
    let io: Arc<dyn HarnessIo> = Arc::new(cli_io);

    let model_name = std::env::var("MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .ok_or("MODEL environment variable is not set")?;
    let provider = match OpenAIConfig::from_env() {
        Ok(config) => config.client(),
        Err(e) => {
            return Err(format!(
                "OpenAI configuration error ({e}); set OPENAI_BASE_URL and OPENAI_API_KEY"
            ));
        }
    };
    let base_url = std::env::var("OPENAI_BASE_URL").unwrap_or_default();
    let api_key = std::env::var("OPENAI_API_KEY").ok();
    let openrouter_catalog =
        OpenRouterCatalog::load_if_openrouter(&base_url, api_key.as_deref()).await;
    let image_input_override = openrouter_catalog
        .as_ref()
        .and_then(|catalog| catalog.model(&model_name))
        .and_then(|model| model.supports_image_input());
    let supports_temperature = openrouter_catalog
        .as_ref()
        .and_then(|catalog| catalog.model(&model_name))
        .and_then(|model| model.supports_temperature());
    let model = provider.chat(&model_name);
    let agent = build_agent_with_settings_and_image_input(
        model,
        &world,
        &io,
        &cli.output,
        &policy.schematics_dir,
        ThinkingEffort::Default,
        default_temperature(supports_temperature),
        image_input_override,
    );

    let config = SessionConfig {
        initial_prompt,
        initial_images: None,
        interactive,
        max_turns: policy.sessions.max_turns,
        max_rounds: policy.sessions.max_rounds,
        export_path: cli.output.clone(),
    };
    match run_session(&agent, &world, io.as_ref(), &config).await {
        Ok(path) => {
            save_snapshot(&world, &path)?;
            println!("Wrote {}", path.display());
            Ok(())
        }
        Err(e) => Err(e.0),
    }
}

fn save_snapshot(
    world: &blocksmith_harness::tools::SharedWorld,
    path: &Path,
) -> Result<(), String> {
    let blocks = world
        .lock()
        .map_err(|error| format!("cannot lock the build world: {error}"))?
        .composite();
    let (layout, _) = SnapshotLayout::try_from_blocks(blocks)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "cannot save an empty world".to_string())?;
    let bytes = write_litematic_bytes("build", &layout)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create directory {}: {error}", parent.display()))?;
    }
    std::fs::write(path, bytes).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

#[cfg(feature = "mcp")]
async fn run_mcp_server(
    resource_pack_path: Option<PathBuf>,
    policy: blocksmith_server::config::ServerPolicy,
) -> Result<(), String> {
    let coordinator =
        blocksmith_server::coordinator::ServerCoordinator::from_policy(policy.clone())?;
    let output_root = coordinator.output_root().to_path_buf();
    #[cfg(any(feature = "render", feature = "web"))]
    if let Some(path) = resource_pack_path.as_deref() {
        coordinator.set_default_resource_pack_from_path(path)?;
    }
    #[cfg(not(any(feature = "render", feature = "web")))]
    if let Some(path) = resource_pack_path {
        return Err(format!(
            "resource pack {} is configured but MCP rendering requires --features render",
            path.display()
        ));
    }

    let config = blocksmith_server::mcp::McpServerConfig::from_policy(&policy)?;
    let result = blocksmith_server::mcp::serve_with_shutdown(coordinator, config, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await;
    let _ = tokio::fs::remove_dir_all(output_root).await;
    result
}

#[cfg(feature = "web")]
async fn run_web_server(
    cli: &Cli,
    resource_pack_path: Option<PathBuf>,
    policy: blocksmith_server::config::ServerPolicy,
) -> Result<(), String> {
    let schematics_dir = policy.schematics_dir.clone();
    let max_turns = policy.sessions.max_turns;
    let max_rounds = policy.sessions.max_rounds;
    let coordinator = blocksmith_server::coordinator::ServerCoordinator::from_policy(policy)?;
    let output_root = coordinator.output_root().to_path_buf();
    let result = blocksmith_server::web::serve_with_coordinator(
        coordinator,
        cli.output.clone(),
        schematics_dir,
        max_turns,
        max_rounds,
        resource_pack_path,
    )
    .await;
    let _ = tokio::fs::remove_dir_all(output_root).await;
    result
}

#[cfg(all(feature = "web", feature = "mcp"))]
async fn run_web_and_mcp(
    cli: &Cli,
    resource_pack_path: Option<PathBuf>,
    policy: blocksmith_server::config::ServerPolicy,
) -> Result<(), String> {
    let schematics_dir = policy.schematics_dir.clone();
    let max_turns = policy.sessions.max_turns;
    let max_rounds = policy.sessions.max_rounds;
    let coordinator =
        blocksmith_server::coordinator::ServerCoordinator::from_policy(policy.clone())?;
    let output_root = coordinator.output_root().to_path_buf();
    if let Some(path) = resource_pack_path.as_deref() {
        coordinator.set_default_resource_pack_from_path(path)?;
    }
    let mcp_config = blocksmith_server::mcp::McpServerConfig::from_policy(&policy)?;

    let result = blocksmith_server::web::serve_with_coordinator_and_mcp_and_shutdown(
        coordinator,
        cli.output.clone(),
        schematics_dir,
        max_turns,
        max_rounds,
        None,
        mcp_config,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await;
    let _ = tokio::fs::remove_dir_all(output_root).await;
    result
}

fn default_temperature(supports_temperature: Option<bool>) -> Option<f64> {
    (supports_temperature != Some(false)).then_some(0.2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_server::config::ServerPolicy;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_SNAPSHOT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn application_snapshot_writer_saves_the_current_world() {
        let world = blocksmith_harness::tools::shared_world(blocksmith_harness::World::new());
        world.lock().unwrap().place("stone", [1, 2, 3]).unwrap();
        let path = std::env::temp_dir().join(format!(
            "blocksmith-cli-snapshot-{}-{}.litematic",
            std::process::id(),
            NEXT_SNAPSHOT.fetch_add(1, Ordering::Relaxed)
        ));

        save_snapshot(&world, &path).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(&[0x1f, 0x8b]));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn default_temperature_respects_explicit_openrouter_support() {
        assert_eq!(default_temperature(Some(true)), Some(0.2));
        assert_eq!(default_temperature(Some(false)), None);
        assert_eq!(default_temperature(None), Some(0.2));
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn max_turns_defaults_to_100_and_is_used_in_web_mode() {
        let cli = parse_args(&args(&["--web"])).unwrap();
        assert_eq!(cli.max_turns, None);
        let mut policy = ServerPolicy::default();
        apply_cli_settings(&mut policy, &cli, false).unwrap();
        assert_eq!(policy.sessions.max_turns, 100);
        assert!(cli.web);
        assert!(USAGE.contains("(default: 100)"));
    }

    #[test]
    fn max_turns_override_is_used_in_web_mode() {
        let cli = parse_args(&args(&["--max-turns", "37", "--web"])).unwrap();
        assert_eq!(cli.max_turns, Some(37));
        let mut policy = ServerPolicy::default();
        apply_cli_settings(&mut policy, &cli, false).unwrap();
        assert_eq!(policy.sessions.max_turns, 37);
        assert!(cli.web);
    }

    #[test]
    fn cli_settings_override_config_values_and_preserve_headless_default() {
        let cli = parse_args(&args(&["--prompt", "prompt.txt"])).unwrap();
        let mut policy = ServerPolicy::default();
        policy.schematics_dir = "from-config".to_string();
        policy.sessions.max_turns = 80;
        policy.sessions.max_rounds = 11;
        apply_cli_settings(&mut policy, &cli, true).unwrap();
        assert_eq!(policy.schematics_dir, "from-config");
        assert_eq!(policy.sessions.max_turns, 80);
        assert_eq!(policy.sessions.max_rounds, 11);

        let mut policy = ServerPolicy::default();
        apply_cli_settings(&mut policy, &cli, false).unwrap();
        assert_eq!(policy.sessions.max_rounds, 6);

        let cli = parse_args(&args(&[
            "--schematics",
            "cli-schematics",
            "--max-turns",
            "42",
            "--max-rounds",
            "4",
        ]))
        .unwrap();
        let mut policy = ServerPolicy::default();
        policy.schematics_dir = "from-config".to_string();
        policy.sessions.max_turns = 80;
        policy.sessions.max_rounds = 11;
        apply_cli_settings(&mut policy, &cli, true).unwrap();
        assert_eq!(policy.schematics_dir, "cli-schematics");
        assert_eq!(policy.sessions.max_turns, 42);
        assert_eq!(policy.sessions.max_rounds, 4);
    }

    #[test]
    fn invalid_cli_turn_limits_and_schematics_directories_are_rejected() {
        assert_eq!(
            parse_args(&args(&["--max-turns", "0"])).unwrap_err(),
            "--max-turns must be greater than zero"
        );
        assert_eq!(
            parse_args(&args(&["--max-rounds", "0"])).unwrap_err(),
            "--max-rounds must be greater than zero"
        );
        let cli = parse_args(&args(&["--schematics", "  "])).unwrap();
        let mut policy = ServerPolicy::default();
        assert_eq!(
            apply_cli_settings(&mut policy, &cli, false).unwrap_err(),
            "schematics directory must not be empty"
        );
    }

    #[test]
    fn export_dir_is_optional_and_parsed_when_provided() {
        assert_eq!(parse_args(&args(&["--mcp"])).unwrap().export_dir, None);
        assert_eq!(
            parse_args(&args(&["--export-dir", "out/exports"]))
                .unwrap()
                .export_dir,
            Some("out/exports".to_string())
        );
        assert_eq!(
            parse_args(&args(&["--mcp", "--export-dir"])).unwrap_err(),
            "--export-dir requires a value"
        );
    }

    #[test]
    fn mcp_flag_and_independent_listen_address_are_parsed() {
        let cli = parse_args(&args(&["--mcp", "--mcp-address", "0.0.0.0:9090", "--web"])).unwrap();
        assert!(cli.mcp);
        assert!(cli.web);
        assert_eq!(cli.mcp_address, Some("0.0.0.0:9090".parse().unwrap()));
    }

    #[test]
    fn mcp_address_is_parsed_independently_and_validated_as_a_socket_address() {
        assert_eq!(
            parse_args(&args(&["--mcp-address", "127.0.0.1:8081"]))
                .unwrap()
                .mcp_address,
            Some("127.0.0.1:8081".parse().unwrap())
        );
        assert!(parse_args(&args(&["--mcp", "--mcp-address", "not-an-address"])).is_err());
    }

    #[test]
    fn server_config_path_is_parsed_without_a_listener_flag() {
        assert_eq!(
            parse_args(&args(&["--server-config", "server.toml"]))
                .unwrap()
                .server_config,
            Some(PathBuf::from("server.toml"))
        );
        assert_eq!(
            parse_args(&args(&["--web", "--server-config", "custom.toml"]))
                .unwrap()
                .server_config,
            Some(PathBuf::from("custom.toml"))
        );
        assert_eq!(
            parse_args(&args(&["--mcp", "--server-config"])).unwrap_err(),
            "--server-config requires a value"
        );
    }

    #[test]
    fn resource_pack_argument_is_parsed() {
        let cli = parse_args(&args(&["--resource-pack", "packs/vanilla.zip", "--web"])).unwrap();
        assert_eq!(cli.resource_pack, Some(PathBuf::from("packs/vanilla.zip")));
        assert!(cli.web);
    }

    #[test]
    fn resource_pack_argument_requires_a_value() {
        assert_eq!(
            parse_args(&args(&["--resource-pack"])).unwrap_err(),
            "--resource-pack requires a value"
        );
    }

    #[test]
    fn resource_pack_path_precedence_is_cli_then_default_then_legacy() {
        assert_eq!(
            resolve_resource_pack_path(
                Some(PathBuf::from("cli.zip")),
                Some(OsString::from("default.zip")),
                Some(OsString::from("legacy.zip")),
            ),
            Some(PathBuf::from("cli.zip"))
        );
        assert_eq!(
            resolve_resource_pack_path(
                None,
                Some(OsString::from("default.zip")),
                Some(OsString::from("legacy.zip")),
            ),
            Some(PathBuf::from("default.zip"))
        );
        assert_eq!(
            resolve_resource_pack_path(None, None, Some(OsString::from("legacy.zip"))),
            Some(PathBuf::from("legacy.zip"))
        );
        assert_eq!(resolve_resource_pack_path(None, None, None), None);
    }
}
