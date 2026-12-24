//! Command-line entry point.
//!
//! ```text
//! blocksmith-harness [--env-file FILE] [--prompt FILE] [--output PATH]
//!                         [--schematics DIR] [--max-turns N] [--max-rounds N]
//!                         [--resource-pack ZIP] [--web]
//!                         [PROMPT TEXT...]
//! ```
//!
//! Without `--prompt`/positional text the initial build prompt is read
//! from stdin. With `--prompt FILE` the prompt is read from that file and
//! the session runs headlessly (auto-continuing until export). Model
//! configuration comes from the environment (see `.env`):
//! `OPENAI_BASE_URL`, `OPENAI_API_KEY`, and `MODEL`.

use blocksmith_harness::io::{CliIo, HarnessIo};
use blocksmith_harness::openrouter::OpenRouterCatalog;
use blocksmith_harness::session::{
    build_agent_with_settings_and_image_input, fresh_world, run_session, SessionConfig,
    ThinkingEffort,
};
use rig::providers::openai::OpenAIConfig;
use std::ffi::OsString;
#[cfg(feature = "render")]
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

#[derive(Debug)]
struct Cli {
    env_file: Option<PathBuf>,
    prompt_file: Option<PathBuf>,
    prompt_text: Option<String>,
    output: String,
    schematics: String,
    max_turns: usize,
    max_rounds: usize,
    resource_pack: Option<PathBuf>,
    web: bool,
}

const USAGE: &str = "\
Usage: blocksmith-harness [OPTIONS] [PROMPT...]

Options:
  --env-file <FILE>   Load environment variables from FILE instead of .env
  --prompt <FILE>     Read the initial build prompt from FILE (headless mode)
  --output <PATH>     Schematic path for export_litematic (default: build.litematic)
  --schematics <DIR>  Directory paste resolves .litematic names in (default: schematics)
  --resource-pack <ZIP> Default Java resource pack for rendering and the web UI
  --max-turns <N>     Model/tool turns per prompt round (default: 100)
  --max-rounds <N>    Prompt rounds before giving up (default: 20 interactive, 6 headless)
  --web               Start the localhost browser UI (build with --features web)
  -h, --help          Show this help

Environment: OPENAI_BASE_URL, OPENAI_API_KEY, MODEL, DEFAULT_RESOURCE_PACK
             (loaded from .env if present, or from --env-file FILE).
";

fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli {
        env_file: None,
        prompt_file: None,
        prompt_text: None,
        output: "build.litematic".to_string(),
        schematics: "schematics".to_string(),
        max_turns: 100,
        max_rounds: 0, // resolved below
        resource_pack: None,
        web: false,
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
            "--env-file" => cli.env_file = Some(PathBuf::from(take_value("--env-file", &mut i)?)),
            "--prompt" => cli.prompt_file = Some(PathBuf::from(take_value("--prompt", &mut i)?)),
            "--output" => cli.output = take_value("--output", &mut i)?,
            "--schematics" => cli.schematics = take_value("--schematics", &mut i)?,
            "--resource-pack" => {
                cli.resource_pack = Some(PathBuf::from(take_value("--resource-pack", &mut i)?))
            }
            "--web" => cli.web = true,
            "--max-turns" => {
                let v = take_value("--max-turns", &mut i)?;
                cli.max_turns = v.parse().map_err(|_| "--max-turns must be a number")?;
            }
            "--max-rounds" => {
                let v = take_value("--max-rounds", &mut i)?;
                cli.max_rounds = v.parse().map_err(|_| "--max-rounds must be a number")?;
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
    if cli.max_rounds == 0 {
        cli.max_rounds = if cli.prompt_file.is_some() { 6 } else { 20 };
    }
    Ok(cli)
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

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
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

    if let Some(path) = &cli.env_file {
        dotenvy::from_path(path)
            .map_err(|error| format!("cannot load environment file {}: {error}", path.display()))?;
    } else {
        let _ = dotenvy::dotenv();
    }

    let resource_pack_path = resolve_resource_pack_path(
        cli.resource_pack,
        std::env::var_os("DEFAULT_RESOURCE_PACK"),
        std::env::var_os("WEB_RESOURCE_PACK"),
    );

    if cli.web {
        #[cfg(feature = "web")]
        {
            return blocksmith_harness::web::serve_with_resource_pack(
                cli.output,
                cli.schematics,
                cli.max_turns,
                cli.max_rounds,
                resource_pack_path.clone(),
            )
            .await;
        }
        #[cfg(not(feature = "web"))]
        {
            return Err("web mode requires building with --features web".to_string());
        }
    }

    let cli_io = CliIo::new();
    #[cfg(feature = "render")]
    let cli_io = {
        let mut io = cli_io;
        if let Some(path) = resource_pack_path.as_deref() {
            io.set_resource_pack(load_resource_pack(path)?);
        }
        io
    };
    #[cfg(not(feature = "render"))]
    if let Some(path) = resource_pack_path.as_deref() {
        return Err(format!(
            "resource pack {} is configured but rendering requires building with --features render (or --features web)",
            path.display()
        ));
    }
    let io: Arc<dyn HarnessIo> = Arc::new(cli_io);
    let world = fresh_world(&cli.schematics);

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
            let line = io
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

    let model_name = std::env::var("MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .ok_or("MODEL environment variable is not set (see LOCAL_ENVIRONMENT.md / .env)")?;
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
        &cli.schematics,
        ThinkingEffort::Default,
        default_temperature(supports_temperature),
        image_input_override,
    );

    let config = SessionConfig {
        initial_prompt,
        initial_images: None,
        interactive,
        max_turns: cli.max_turns,
        max_rounds: cli.max_rounds,
        export_path: cli.output.clone(),
    };
    match run_session(&agent, &world, io.as_ref(), &config).await {
        Ok(path) => {
            println!("Wrote {}", path.display());
            Ok(())
        }
        Err(e) => Err(e.0),
    }
}

fn default_temperature(supports_temperature: Option<bool>) -> Option<f64> {
    (supports_temperature != Some(false)).then_some(0.2)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(cli.max_turns, 100);
        assert!(cli.web);
        assert!(USAGE.contains("(default: 100)"));
    }

    #[test]
    fn max_turns_override_is_used_in_web_mode() {
        let cli = parse_args(&args(&["--max-turns", "37", "--web"])).unwrap();
        assert_eq!(cli.max_turns, 37);
        assert!(cli.web);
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
