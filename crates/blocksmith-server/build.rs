use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const WASM_TARGET: &str = "wasm32-unknown-unknown";
const WASM_PACKAGE: &str = "blocksmith-render-web";
const WASM_BINDGEN_VERSION: &str = "0.2.130";

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_WEB");
    if env::var_os("CARGO_FEATURE_WEB").is_none() {
        return;
    }

    if let Err(error) = build_renderer() {
        panic!("failed to build embedded browser renderer: {error}");
    }
}

fn build_renderer() -> Result<(), String> {
    let manifest_dir = manifest_dir()?;
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| "cannot determine workspace root from CARGO_MANIFEST_DIR".to_string())?;
    let out_dir = PathBuf::from(
        env::var_os("OUT_DIR").ok_or_else(|| "Cargo did not set OUT_DIR".to_string())?,
    );
    let target_root = cargo_target_root(&out_dir)?;
    let target_dir = target_root.join("renderer-wasm-build");
    let generated_dir = out_dir.join("renderer");

    watch_renderer_inputs(workspace_root);
    fs::create_dir_all(&generated_dir)
        .map_err(|error| format!("cannot create {}: {error}", generated_dir.display()))?;

    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let cargo_args = [
        OsString::from("build"),
        OsString::from("--manifest-path"),
        workspace_root.join("Cargo.toml").into_os_string(),
        OsString::from("--package"),
        OsString::from(WASM_PACKAGE),
        OsString::from("--target"),
        OsString::from(WASM_TARGET),
        OsString::from("--release"),
        OsString::from("--locked"),
        OsString::from("--target-dir"),
        target_dir.clone().into_os_string(),
    ];
    run_command(
        &cargo,
        &cargo_args,
        workspace_root,
        &format!("confirm the {WASM_TARGET} target is installed and review Cargo diagnostics"),
        true,
    )?;

    let wasm_file = target_dir
        .join(WASM_TARGET)
        .join("release")
        .join("blocksmith_render_web.wasm");
    let wasm_bindgen = OsString::from("wasm-bindgen");
    check_wasm_bindgen_version(&wasm_bindgen, workspace_root)?;
    let wasm_bindgen_args = [
        OsString::from("--target"),
        OsString::from("web"),
        OsString::from("--remove-name-section"),
        OsString::from("--remove-producers-section"),
        OsString::from("--out-name"),
        OsString::from("minecraft_render"),
        OsString::from("--out-dir"),
        generated_dir.clone().into_os_string(),
        wasm_file.into_os_string(),
    ];
    run_command(
        &wasm_bindgen,
        &wasm_bindgen_args,
        workspace_root,
        &format!("install wasm-bindgen-cli {WASM_BINDGEN_VERSION} to match Cargo.lock"),
        false,
    )?;

    compress_wasm(
        &generated_dir.join("minecraft_render_bg.wasm"),
        &generated_dir.join("minecraft_render_bg.wasm.gz"),
    )
}

fn compress_wasm(input_path: &Path, output_path: &Path) -> Result<(), String> {
    let input = fs::File::open(input_path)
        .map_err(|error| format!("cannot open {}: {error}", input_path.display()))?;
    let output = fs::File::create(output_path)
        .map_err(|error| format!("cannot create {}: {error}", output_path.display()))?;
    let mut encoder = flate2::write::GzEncoder::new(output, flate2::Compression::best());
    let mut input = input;
    std::io::copy(&mut input, &mut encoder)
        .map_err(|error| format!("cannot gzip {}: {error}", input_path.display()))?;
    encoder
        .finish()
        .map_err(|error| format!("cannot finish {}: {error}", output_path.display()))?;
    Ok(())
}

fn check_wasm_bindgen_version(program: &OsStr, working_directory: &Path) -> Result<(), String> {
    let output = Command::new(program)
        .arg("--version")
        .current_dir(working_directory)
        .output()
        .map_err(|error| {
            format!(
                "could not start {} (install wasm-bindgen-cli {WASM_BINDGEN_VERSION} to match Cargo.lock): {error}",
                program.to_string_lossy()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "{} --version exited with {}",
            program.to_string_lossy(),
            output.status
        ));
    }

    let actual_version = String::from_utf8_lossy(&output.stdout);
    let expected_version = format!("wasm-bindgen {WASM_BINDGEN_VERSION}");
    if actual_version.trim() != expected_version {
        return Err(format!(
            "found {}, expected {}; install the matching wasm-bindgen-cli version from Cargo.lock",
            actual_version.trim(),
            expected_version
        ));
    }
    Ok(())
}

fn manifest_dir() -> Result<PathBuf, String> {
    env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| "Cargo did not set CARGO_MANIFEST_DIR".to_string())
}

fn cargo_target_root(out_dir: &Path) -> Result<&Path, String> {
    let build_dir = out_dir
        .ancestors()
        .find(|path| path.file_name() == Some(OsStr::new("build")))
        .ok_or_else(|| "cannot locate Cargo's build directory from OUT_DIR".to_string())?;
    build_dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| "cannot determine Cargo target directory from OUT_DIR".to_string())
}

fn watch_renderer_inputs(workspace_root: &Path) {
    for variable in ["CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS"] {
        println!("cargo:rerun-if-env-changed={variable}");
    }

    for path in [
        workspace_root.join("Cargo.toml"),
        workspace_root.join("Cargo.lock"),
        workspace_root.join("crates").join("blocksmith-render-web"),
        workspace_root.join("crates").join("blocksmith-render"),
    ] {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    let cargo_config_dir = workspace_root.join(".cargo");
    if cargo_config_dir.is_dir() {
        println!("cargo:rerun-if-changed={}", cargo_config_dir.display());
    }
}

fn run_command(
    program: &OsStr,
    args: &[OsString],
    working_directory: &Path,
    hint: &str,
    clear_build_script_environment: bool,
) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args).current_dir(working_directory);
    if clear_build_script_environment {
        for (name, _) in env::vars_os() {
            if is_build_script_environment_variable(&name) {
                command.env_remove(name);
            }
        }
    }
    let status = command.status().map_err(|error| {
        format!(
            "could not start {} ({hint}): {error}",
            program.to_string_lossy()
        )
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "{} exited with {status} ({hint})",
            program.to_string_lossy()
        ))
    }
}

fn is_build_script_environment_variable(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with("CARGO_CFG_")
        || name.starts_with("CARGO_FEATURE_")
        || name.starts_with("CARGO_PKG_")
        || name.starts_with("DEP_")
        || matches!(
            name.as_ref(),
            "CARGO_BIN_NAME"
                | "CARGO_CRATE_NAME"
                | "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_TARGET_TMPDIR"
                | "DEBUG"
                | "HOST"
                | "NUM_JOBS"
                | "OPT_LEVEL"
                | "OUT_DIR"
                | "PROFILE"
                | "TARGET"
        )
}
