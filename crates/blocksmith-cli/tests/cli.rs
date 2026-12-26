use std::fs;
use std::path::PathBuf;
#[cfg(feature = "mcp")]
use std::process::{Child, Stdio};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("mbh-cli-test-{}-{n}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.0.join(name), contents).unwrap();
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_blocksmith-harness"));
        command.args(args).current_dir(&self.0).env_clear();
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().unwrap()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg(feature = "mcp")]
struct ChildCleanup(Child);

#[cfg(feature = "mcp")]
impl Drop for ChildCleanup {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn write_config_writes_the_documented_defaults_without_loading_environment() {
    let dir = TestDir::new();

    let output = dir.run(
        &[
            "--write-config",
            "generated.toml",
            "--env-file",
            "missing.env",
        ],
        &[("MODEL", "invalid-unused-model")],
    );

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(dir.0.join("generated.toml")).unwrap(),
        include_str!("../../../server.example.toml")
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("generated.toml"));
}

#[test]
fn write_config_does_not_overwrite_an_existing_file() {
    let dir = TestDir::new();
    dir.write("existing.toml", "keep this configuration\n");

    let output = dir.run(&["--write-config", "existing.toml"], &[]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot create server config existing.toml"));
    assert_eq!(
        fs::read_to_string(dir.0.join("existing.toml")).unwrap(),
        "keep this configuration\n"
    );
}

#[test]
fn write_config_reports_a_missing_parent_directory() {
    let dir = TestDir::new();
    let destination = dir.0.join("missing").join("server.toml");
    let destination = destination.to_str().unwrap();

    let output = dir.run(&["--write-config", destination], &[]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot create server config"));
    assert!(!dir.0.join("missing").exists());
}

#[test]
fn write_config_requires_a_destination() {
    let output = TestDir::new().run(&["--write-config"], &[]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("--write-config requires a value"));
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_cli_starts_without_model_credentials() {
    use std::io::{BufRead, BufReader, Read};
    use std::net::{SocketAddr, TcpStream};

    let dir = TestDir::new();
    let mut child = ChildCleanup(
        Command::new(env!("CARGO_BIN_EXE_blocksmith-harness"))
            .args(["--mcp", "--mcp-address", "127.0.0.1:0"])
            .current_dir(&dir.0)
            .env_clear()
            .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
            .env("TEMP", &dir.0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    let bytes_read = BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    if bytes_read == 0 {
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        panic!("MCP process exited before readiness: {stderr}");
    }
    let address = line
        .trim()
        .strip_prefix("MCP listening at http://")
        .and_then(|address| address.strip_suffix("/mcp"))
        .expect("MCP server should report its bound address")
        .parse::<SocketAddr>()
        .unwrap();
    TcpStream::connect(address).expect("MCP listener should accept a connection");
}

#[cfg(not(feature = "mcp"))]
#[test]
fn mcp_flag_without_feature_fails_before_model_configuration() {
    let output = TestDir::new().run(&["--mcp"], &[]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("MCP mode requires building with --features mcp"));
    assert!(!message.contains("MODEL environment variable is not set"));
}

#[cfg(not(feature = "web"))]
#[test]
fn web_flag_without_feature_fails_before_model_configuration() {
    let output = TestDir::new().run(&["--web"], &[]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("web mode requires building with --features web"));
    assert!(!message.contains("MODEL environment variable is not set"));
}

fn assert_reached_openai_config(output: &Output) {
    let message = stderr(output);
    assert!(
        message.contains("OpenAI configuration error"),
        "expected configuration loading to reach OpenAI setup, got: {message}"
    );
    assert!(!message.contains("MODEL environment variable is not set"));
}

#[test]
fn env_file_is_loaded_instead_of_default_dotenv() {
    let dir = TestDir::new();
    dir.write(".env", "");
    dir.write("selected.env", "MODEL=selected-model\n");

    let output = dir.run(&["--env-file", "selected.env", "test prompt"], &[]);

    assert_reached_openai_config(&output);
}

#[test]
fn default_dotenv_is_loaded_when_no_env_file_is_selected() {
    let dir = TestDir::new();
    dir.write(".env", "MODEL=default-model\n");

    let output = dir.run(&["test prompt"], &[]);

    assert_reached_openai_config(&output);
}

#[test]
fn explicitly_selected_env_file_does_not_fall_back_to_dotenv() {
    let dir = TestDir::new();
    dir.write(".env", "MODEL=default-model\n");
    dir.write("selected.env", "");

    let output = dir.run(&["--env-file", "selected.env", "test prompt"], &[]);

    assert!(stderr(&output).contains("MODEL environment variable is not set"));
}

#[test]
fn inherited_environment_values_take_precedence_over_env_file() {
    let dir = TestDir::new();
    dir.write("selected.env", "MODEL=file-model\n");

    let output = dir.run(
        &["--env-file", "selected.env", "test prompt"],
        &[("MODEL", "")],
    );

    assert!(stderr(&output).contains("MODEL environment variable is not set"));
}

#[test]
fn explicit_missing_env_file_fails_instead_of_falling_back() {
    let dir = TestDir::new();
    dir.write(".env", "MODEL=default-model\n");

    let output = dir.run(&["--env-file", "missing.env", "test prompt"], &[]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot load environment file missing.env"));
}

#[test]
fn malformed_explicit_env_file_reports_an_error() {
    let dir = TestDir::new();
    dir.write("selected.env", "not an assignment\n");

    let output = dir.run(&["--env-file", "selected.env", "test prompt"], &[]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot load environment file selected.env"));
}

#[test]
fn missing_env_file_value_is_reported() {
    let dir = TestDir::new();

    let output = dir.run(&["--env-file"], &[]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("--env-file requires a value"));
}

#[test]
fn missing_resource_pack_value_is_reported() {
    let dir = TestDir::new();

    let output = dir.run(&["--resource-pack"], &[]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("--resource-pack requires a value"));
}

#[test]
fn resource_pack_cli_argument_overrides_both_environment_names() {
    let dir = TestDir::new();

    let output = dir.run(
        &["--resource-pack", "cli-pack.zip", "test prompt"],
        &[
            ("DEFAULT_RESOURCE_PACK", "default-pack.zip"),
            ("WEB_RESOURCE_PACK", "legacy-pack.zip"),
        ],
    );

    let message = stderr(&output);
    assert!(
        message.contains("cli-pack.zip"),
        "unexpected error: {message}"
    );
    assert!(!message.contains("default-pack.zip"));
    assert!(!message.contains("legacy-pack.zip"));
}

#[test]
fn default_resource_pack_is_loaded_from_the_selected_env_file() {
    let dir = TestDir::new();
    dir.write(
        "selected.env",
        "DEFAULT_RESOURCE_PACK=dotenv-pack.zip\nMODEL=selected-model\n",
    );

    let output = dir.run(&["--env-file", "selected.env", "test prompt"], &[]);

    assert!(stderr(&output).contains("dotenv-pack.zip"));
}

#[test]
fn inherited_resource_pack_environment_overrides_env_file() {
    let dir = TestDir::new();
    dir.write(
        "selected.env",
        "DEFAULT_RESOURCE_PACK=dotenv-pack.zip\nMODEL=selected-model\n",
    );

    let output = dir.run(
        &["--env-file", "selected.env", "test prompt"],
        &[("DEFAULT_RESOURCE_PACK", "inherited-pack.zip")],
    );

    let message = stderr(&output);
    assert!(
        message.contains("inherited-pack.zip"),
        "unexpected error: {message}"
    );
    assert!(!message.contains("dotenv-pack.zip"));
}

#[test]
fn legacy_web_resource_pack_is_used_when_default_is_unset() {
    let dir = TestDir::new();

    let output = dir.run(
        &["test prompt"],
        &[("WEB_RESOURCE_PACK", "legacy-pack.zip")],
    );

    assert!(stderr(&output).contains("legacy-pack.zip"));
}

#[test]
fn help_does_not_require_environment_configuration() {
    let dir = TestDir::new();

    let output = dir.run(&["--help"], &[]);

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--env-file <FILE>"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--resource-pack <ZIP>"));
}

#[test]
fn missing_model_without_an_env_file_is_reported() {
    let dir = TestDir::new();

    let output = dir.run(&["test prompt"], &[]);

    assert!(stderr(&output).contains("MODEL environment variable is not set"));
}
