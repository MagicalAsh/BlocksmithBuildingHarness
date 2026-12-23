use std::fs;
use std::path::PathBuf;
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
        let mut command = Command::new(env!("CARGO_BIN_EXE_minecraft-build-harness"));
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

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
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
fn help_does_not_require_environment_configuration() {
    let dir = TestDir::new();

    let output = dir.run(&["--help"], &[]);

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--env-file <FILE>"));
}

#[test]
fn missing_model_without_an_env_file_is_reported() {
    let dir = TestDir::new();

    let output = dir.run(&["test prompt"], &[]);

    assert!(stderr(&output).contains("MODEL environment variable is not set"));
}
