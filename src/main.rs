//! Command-line entry point.
//!
//! ```text
//! minecraft-build-harness [--env-file FILE] [--prompt FILE] [--output PATH]
//!                         [--schematics DIR] [--max-turns N] [--max-rounds N]
//!                         [--web]
//!                         [PROMPT TEXT...]
//! ```
//!
//! Without `--prompt`/positional text the initial build prompt is read
//! from stdin. With `--prompt FILE` the prompt is read from that file and
//! the session runs headlessly (auto-continuing until export). Model
//! configuration comes from the environment (see `.env`):
//! `OPENAI_BASE_URL`, `OPENAI_API_KEY`, and `MODEL`.

use minecraft_build_harness::io::{CliIo, HarnessIo};
use minecraft_build_harness::session::{build_agent, fresh_world, run_session, SessionConfig};
use rig::providers::openai::OpenAIConfig;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

struct Cli {
    env_file: Option<PathBuf>,
    prompt_file: Option<PathBuf>,
    prompt_text: Option<String>,
    output: String,
    schematics: String,
    max_turns: usize,
    max_rounds: usize,
    web: bool,
}

const USAGE: &str = "\
Usage: minecraft-build-harness [OPTIONS] [PROMPT...]

Options:
  --env-file <FILE>   Load environment variables from FILE instead of .env
  --prompt <FILE>     Read the initial build prompt from FILE (headless mode)
  --output <PATH>     Schematic path for export_litematic (default: build.litematic)
  --schematics <DIR>  Directory paste resolves .litematic names in (default: schematics)
  --max-turns <N>     Model/tool turns per prompt round (default: 64)
  --max-rounds <N>    Prompt rounds before giving up (default: 20 interactive, 6 headless)
  --web               Start the localhost browser UI (build with --features web)
  -h, --help          Show this help

Environment: OPENAI_BASE_URL, OPENAI_API_KEY, MODEL (loaded from .env if present,
             or from --env-file FILE).
";

fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli {
        env_file: None,
        prompt_file: None,
        prompt_text: None,
        output: "build.litematic".to_string(),
        schematics: "schematics".to_string(),
        max_turns: 64,
        max_rounds: 0, // resolved below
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

    if cli.web {
        #[cfg(feature = "web")]
        {
            return minecraft_build_harness::web::serve(
                cli.output,
                cli.schematics,
                cli.max_turns,
                cli.max_rounds,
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
        if let Some(path) = std::env::var_os("WEB_RESOURCE_PACK") {
            let path = std::path::PathBuf::from(path);
            let metadata = std::fs::metadata(&path).map_err(|error| {
                format!("cannot read resource pack {}: {error}", path.display())
            })?;
            if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
                return Err("resource pack must be a ZIP file no larger than 64 MiB".to_string());
            }
            let bytes = std::fs::read(&path).map_err(|error| {
                format!("cannot read resource pack {}: {error}", path.display())
            })?;
            io.set_resource_pack(minecraft_render::ResourcePack::from_zip(&bytes)?);
        }
        io
    };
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
    let model = provider.chat(&model_name);
    let agent = build_agent(model, &world, &io, &cli.output, &cli.schematics);

    let config = SessionConfig {
        initial_prompt,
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
