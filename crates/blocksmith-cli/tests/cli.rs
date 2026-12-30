use std::fs;
use std::path::PathBuf;
#[cfg(any(feature = "mcp", feature = "web"))]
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

#[cfg(any(feature = "mcp", feature = "web"))]
struct ChildCleanup(Child);

#[cfg(any(feature = "mcp", feature = "web"))]
impl Drop for ChildCleanup {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(feature = "mcp")]
fn assert_mcp_listener_starts(dir: &TestDir, args: &[&str]) {
    use std::io::{BufRead, BufReader, Read};
    use std::net::{SocketAddr, TcpStream};

    let mut child = ChildCleanup(
        Command::new(env!("CARGO_BIN_EXE_blocksmith-harness"))
            .args(args)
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
        .and_then(|line| line.split('/').next())
        .expect("MCP server should report its bound address")
        .parse::<SocketAddr>()
        .unwrap();
    TcpStream::connect(address).expect("MCP listener should accept a connection");
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn write_config_writes_the_documented_defaults() {
    let dir = TestDir::new();

    let output = dir.run(&["--write-config", "generated.toml"], &[]);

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
    let dir = TestDir::new();
    assert_mcp_listener_starts(&dir, &["--mcp", "--mcp-address", "127.0.0.1:0"]);
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_listener_can_be_enabled_by_server_config() {
    let dir = TestDir::new();
    dir.write(
        "server.toml",
        "[server]\nmcp_enabled = true\n[mcp]\nlisten_addr = '127.0.0.1:1'\n",
    );

    assert_mcp_listener_starts(
        &dir,
        &[
            "--server-config",
            "server.toml",
            "--mcp-address",
            "127.0.0.1:0",
        ],
    );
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

#[cfg(not(feature = "web"))]
#[test]
fn web_listener_enabled_by_config_requires_web_feature() {
    let dir = TestDir::new();
    dir.write("server.toml", "[server]\nweb_enabled = true\n");

    let output = dir.run(&["--server-config", "server.toml"], &[]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("web mode requires building with --features web"));
    assert!(!message.contains("MODEL environment variable is not set"));
}

#[cfg(feature = "web")]
#[test]
fn web_listener_can_be_enabled_by_server_config_and_use_its_environment() {
    use std::io::{BufRead, BufReader, Read};

    let dir = TestDir::new();
    dir.write(
        "server.toml",
        "[server]\nweb_enabled = true\n[env]\nmodel = 'config-model'\nopenai_base_url = 'http://127.0.0.1:9/v1'\nopenai_api_key = 'config-key'\nweb_port = '0'\n",
    );
    let mut child = ChildCleanup(
        Command::new(env!("CARGO_BIN_EXE_blocksmith-harness"))
            .args(["--server-config", "server.toml"])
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
        panic!("web process exited before readiness: {stderr}");
    }
    assert!(line.starts_with("Minecraft Build Harness UI: http://127.0.0.1:0/"));
}

#[cfg(all(feature = "web", feature = "mcp"))]
#[test]
fn both_listeners_can_be_enabled_by_server_config() {
    use std::io::{BufRead, BufReader, Read};

    let dir = TestDir::new();
    dir.write(
        "server.toml",
        "[server]\nweb_enabled = true\nmcp_enabled = true\n[mcp]\nlisten_addr = '192.0.2.1:1'\n[env]\nmodel = 'config-model'\nopenai_base_url = 'http://127.0.0.1:9/v1'\nopenai_api_key = 'config-key'\nweb_port = '0'\n",
    );
    let mut child = ChildCleanup(
        Command::new(env!("CARGO_BIN_EXE_blocksmith-harness"))
            .args(["--server-config", "server.toml"])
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
    let stdout = child.0.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 {
            let mut stderr = String::new();
            child
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("server process exited before both listeners were ready: {stderr}");
        }
        lines.push(line);
    }
    let ui_line = lines
        .iter()
        .find(|line| line.starts_with("Minecraft Build Harness UI:"))
        .expect("server should report the web UI address");
    let address = ui_line
        .trim()
        .strip_prefix("Minecraft Build Harness UI: http://")
        .and_then(|address| address.strip_suffix('/'))
        .expect("web UI line should contain its address");
    assert!(lines.iter().any(|line| {
        line.trim()
            == format!(
                "MCP listening at http://{address}/mcp/manage and http://{address}/mcp/build"
            )
    }));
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
fn server_config_environment_supplies_model_without_listener_flags() {
    let dir = TestDir::new();
    dir.write("settings.toml", "[env]\nmodel = 'config-model'\n");

    let output = dir.run(&["--server-config", "settings.toml", "test prompt"], &[]);

    assert_reached_openai_config(&output);
}

#[test]
fn missing_explicit_server_config_fails_without_listener_flags() {
    let output = TestDir::new().run(&["--server-config", "missing.toml"], &[]);

    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("cannot read server config missing.toml"));
    assert!(!message.contains("MODEL environment variable is not set"));
}

#[test]
fn inherited_environment_value_is_not_overridden_by_server_config_environment() {
    let dir = TestDir::new();
    dir.write("settings.toml", "[env]\nmodel = 'config-model'\n");

    let output = dir.run(
        &["--server-config", "settings.toml", "test prompt"],
        &[("MODEL", "")],
    );

    assert!(stderr(&output).contains("MODEL environment variable is not set"));
}

#[test]
fn dotenv_file_is_not_loaded() {
    let dir = TestDir::new();
    dir.write(".env", "MODEL=default-model\n");

    let output = dir.run(&["test prompt"], &[]);

    assert!(stderr(&output).contains("MODEL environment variable is not set"));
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
fn default_resource_pack_is_loaded_from_server_config_environment() {
    let dir = TestDir::new();
    dir.write(
        "settings.toml",
        "[env]\nmodel = 'config-model'\ndefault_resource_pack = 'config-pack.zip'\n",
    );

    let output = dir.run(&["--server-config", "settings.toml", "test prompt"], &[]);

    assert!(stderr(&output).contains("config-pack.zip"));
}

#[test]
fn inherited_resource_pack_environment_overrides_server_config_environment() {
    let dir = TestDir::new();
    dir.write(
        "settings.toml",
        "[env]\nmodel = 'config-model'\ndefault_resource_pack = 'config-pack.zip'\n",
    );

    let output = dir.run(
        &["--server-config", "settings.toml", "test prompt"],
        &[("DEFAULT_RESOURCE_PACK", "inherited-pack.zip")],
    );

    let message = stderr(&output);
    assert!(
        message.contains("inherited-pack.zip"),
        "unexpected error: {message}"
    );
    assert!(!message.contains("config-pack.zip"));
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
    let help = String::from_utf8_lossy(&output.stderr);
    assert!(!help.contains("--env-file"));
    assert!(help.contains("--resource-pack <ZIP>"));
}

#[test]
fn missing_model_without_configuration_is_reported() {
    let dir = TestDir::new();

    let output = dir.run(&["test prompt"], &[]);

    assert!(stderr(&output).contains("MODEL environment variable is not set"));
}
