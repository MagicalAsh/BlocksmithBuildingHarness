//! Validated, shared server policy loaded from `server.toml` and environment overrides.

use crate::registry::SessionRegistryConfig;
use blocksmith_world_manager::tools::world_tools;
use blocksmith_world_manager::world::{
    WorldPolicy, COORD_MAX, COORD_MIN, DEFAULT_BOUNDS_MAX, DEFAULT_BOUNDS_MIN, MAX_FILL, MAX_SHAPE,
};
use serde::Deserialize;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

const DEFAULT_CONFIG_FILE: &str = "server.toml";
const DEFAULT_MCP_MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;
const DEFAULT_SCHEMATICS_DIR: &str = "schematics";
pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MAX_TURNS: usize = 100;
pub const DEFAULT_MAX_ROUNDS: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPolicy {
    pub max_sessions: usize,
    pub max_agents_per_session: usize,
    pub idle_timeout: Duration,
    pub max_turns: usize,
    pub max_rounds: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpPolicy {
    pub listen_addr: SocketAddr,
    pub max_transport_sessions: usize,
    pub idle_timeout: Duration,
    pub max_request_body_bytes: usize,
    pub manage_enabled: bool,
    pub build_enabled: bool,
    pub export_dir: String,
}

/// Immutable server-wide settings shared by every transport and build session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerPolicy {
    pub disabled_tools: BTreeSet<String>,
    pub world_min: [i32; 3],
    pub world_max: [i32; 3],
    pub schematics_dir: String,
    pub max_fill_blocks: i64,
    pub max_shape_blocks: i64,
    pub tool_max_width: usize,
    pub tool_max_height: usize,
    pub web_max_pixels: usize,
    pub max_upload_bytes: usize,
    pub public_sessions: bool,
    pub sessions: SessionPolicy,
    pub mcp: McpPolicy,
}

/// Startup settings that accompany the shared, validated server policy.
/// Environment values are intentionally kept private so credentials are not
/// exposed by formatting this type.
pub struct ServerConfig {
    pub policy: ServerPolicy,
    pub web_enabled: bool,
    pub mcp_enabled: bool,
    environment: Vec<(String, String)>,
    max_rounds_explicit: bool,
}

impl ServerConfig {
    /// Loads the selected file and resolves its settings against the current environment.
    pub fn load(
        config_path: Option<&Path>,
        mcp_listen_addr_override: Option<SocketAddr>,
    ) -> Result<Self, String> {
        let contents = match config_path {
            Some(path) => Some(fs::read_to_string(path).map_err(|error| {
                format!("cannot read server config {}: {error}", path.display())
            })?),
            None => match fs::read_to_string(DEFAULT_CONFIG_FILE) {
                Ok(contents) => Some(contents),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(format!(
                        "cannot read server config {DEFAULT_CONFIG_FILE}: {error}"
                    ));
                }
            },
        };
        let file = match contents {
            Some(contents) => toml::from_str(&contents).map_err(|error| {
                let path = config_path
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| DEFAULT_CONFIG_FILE.to_string());
                format!("invalid server config {path}: {error}")
            })?,
            None => FileSettings::default(),
        };
        Self::resolve(
            file,
            |key| std::env::var(key).ok(),
            mcp_listen_addr_override,
        )
    }

    /// Whether the config file explicitly set `sessions.max_rounds`.
    pub fn max_rounds_explicit(&self) -> bool {
        self.max_rounds_explicit
    }

    /// Applies configured environment defaults without overwriting inherited values.
    pub fn apply_environment_defaults(&self) {
        for (key, value) in &self.environment {
            if std::env::var_os(key).is_none() {
                std::env::set_var(key, value);
            }
        }
    }

    fn resolve(
        mut file: FileSettings,
        environment: impl Fn(&str) -> Option<String>,
        mcp_listen_addr_override: Option<SocketAddr>,
    ) -> Result<Self, String> {
        let (web_enabled, mcp_enabled) = file
            .server
            .as_ref()
            .map(|listeners| {
                (
                    listeners.web_enabled.unwrap_or(false),
                    listeners.mcp_enabled.unwrap_or(false),
                )
            })
            .unwrap_or((false, false));
        let max_rounds_explicit = file
            .sessions
            .as_ref()
            .is_some_and(|sessions| sessions.max_rounds.is_some());
        let configured_environment = file
            .env
            .take()
            .unwrap_or_default()
            .into_values()
            .into_iter()
            .filter(|(key, _)| environment(key).is_none())
            .collect();
        let policy = ServerPolicy::resolve(file, &environment, mcp_listen_addr_override)?;
        Ok(Self {
            policy,
            web_enabled,
            mcp_enabled,
            environment: configured_environment,
            max_rounds_explicit,
        })
    }
}

impl Default for ServerPolicy {
    fn default() -> Self {
        Self {
            disabled_tools: BTreeSet::new(),
            world_min: DEFAULT_BOUNDS_MIN,
            world_max: DEFAULT_BOUNDS_MAX,
            schematics_dir: DEFAULT_SCHEMATICS_DIR.to_string(),
            max_fill_blocks: MAX_FILL,
            max_shape_blocks: MAX_SHAPE,
            tool_max_width: 960,
            tool_max_height: 540,
            web_max_pixels: 786_432,
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            public_sessions: false,
            sessions: SessionPolicy {
                max_sessions: 32,
                max_agents_per_session: 4,
                idle_timeout: Duration::from_secs(30 * 60),
                max_turns: DEFAULT_MAX_TURNS,
                max_rounds: DEFAULT_MAX_ROUNDS,
            },
            mcp: McpPolicy {
                listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
                max_transport_sessions: 128,
                idle_timeout: Duration::from_secs(30 * 60),
                max_request_body_bytes: DEFAULT_MCP_MAX_REQUEST_BODY_BYTES,
                manage_enabled: true,
                build_enabled: true,
                export_dir: "exports".to_string(),
            },
        }
    }
}

impl ServerPolicy {
    /// Loads an explicit config file, or the optional `server.toml` in the current directory.
    /// Environment overrides are applied after file values; an explicit MCP address wins last.
    pub fn load(
        config_path: Option<&Path>,
        mcp_listen_addr_override: Option<SocketAddr>,
    ) -> Result<Self, String> {
        ServerConfig::load(config_path, mcp_listen_addr_override).map(|config| config.policy)
    }

    pub fn session_registry_config(&self) -> SessionRegistryConfig {
        SessionRegistryConfig {
            idle_timeout: self.sessions.idle_timeout,
            max_sessions: self.sessions.max_sessions,
            max_agents_per_session: self.sessions.max_agents_per_session,
        }
    }

    pub fn world_policy(&self) -> WorldPolicy {
        WorldPolicy {
            bounds_min: self.world_min,
            bounds_max: self.world_max,
            max_fill_blocks: self.max_fill_blocks,
            max_shape_blocks: self.max_shape_blocks,
        }
    }

    /// Inclusive world dimensions in `[x, y, z]` order.
    pub fn world_dimensions(&self) -> [usize; 3] {
        std::array::from_fn(|axis| {
            usize::try_from(i64::from(self.world_max[axis]) - i64::from(self.world_min[axis]) + 1)
                .expect("validated world dimension is positive")
        })
    }

    pub(crate) fn with_session_registry_config(mut self, config: &SessionRegistryConfig) -> Self {
        self.sessions.max_sessions = config.max_sessions;
        self.sessions.max_agents_per_session = config.max_agents_per_session;
        self.sessions.idle_timeout = config.idle_timeout;
        self
    }

    fn resolve(
        file: FileSettings,
        environment: impl Fn(&str) -> Option<String>,
        mcp_listen_addr_override: Option<SocketAddr>,
    ) -> Result<Self, String> {
        let mut policy = Self::default();
        if let Some(server) = file.server.as_ref() {
            if let Some(public_sessions) = server.public_sessions {
                policy.public_sessions = public_sessions;
            }
            if let Some(max_upload_bytes) = server.max_upload_bytes {
                policy.max_upload_bytes = max_upload_bytes;
            }
        }
        if let Some(tools) = file.tools {
            if let Some(disabled) = tools.disabled {
                policy.disabled_tools = disabled.into_iter().collect();
            }
        }
        if let Some(world) = file.world {
            if let Some(value) = world.min {
                policy.world_min = value;
            }
            if let Some(value) = world.max {
                policy.world_max = value;
            }
            if let Some(value) = world.schematics_dir {
                policy.schematics_dir = value;
            }
            if let Some(value) = world.max_fill_blocks {
                policy.max_fill_blocks = value;
            }
            if let Some(value) = world.max_shape_blocks {
                policy.max_shape_blocks = value;
            }
        }
        if let Some(render) = file.render {
            if let Some(value) = render.tool_max_width {
                policy.tool_max_width = value;
            }
            if let Some(value) = render.tool_max_height {
                policy.tool_max_height = value;
            }
            if let Some(value) = render.web_max_pixels {
                policy.web_max_pixels = value;
            }
        }
        if let Some(sessions) = file.sessions {
            if let Some(value) = sessions.max_sessions {
                policy.sessions.max_sessions = value;
            }
            if let Some(value) = sessions.max_agents_per_session {
                policy.sessions.max_agents_per_session = value;
            }
            if let Some(value) = sessions.idle_timeout_secs {
                policy.sessions.idle_timeout = Duration::from_secs(value);
            }
            if let Some(value) = sessions.max_turns {
                policy.sessions.max_turns = value;
            }
            if let Some(value) = sessions.max_rounds {
                policy.sessions.max_rounds = value;
            }
        }
        if let Some(mcp) = file.mcp {
            if let Some(value) = mcp.listen_addr {
                policy.mcp.listen_addr = value.parse().map_err(|_| {
                    "mcp.listen_addr must be a socket address such as 127.0.0.1:8081".to_string()
                })?;
            }
            if let Some(value) = mcp.max_transport_sessions {
                policy.mcp.max_transport_sessions = value;
            }
            if let Some(value) = mcp.idle_timeout_secs {
                policy.mcp.idle_timeout = Duration::from_secs(value);
            }
            if let Some(value) = mcp.max_request_body_bytes {
                policy.mcp.max_request_body_bytes = value;
            }
            if let Some(value) = mcp.manage_enabled {
                policy.mcp.manage_enabled = value;
            }
            if let Some(value) = mcp.build_enabled {
                policy.mcp.build_enabled = value;
            }
            if let Some(value) = mcp.export_dir {
                policy.mcp.export_dir = value;
            }
        }

        apply_env_usize(
            &mut policy.sessions.max_sessions,
            "WEB_MAX_SESSIONS",
            &environment,
        )?;
        apply_env_nonnegative_usize(
            &mut policy.max_upload_bytes,
            "WEB_MAX_UPLOAD_BYTES",
            &environment,
        )?;
        apply_env_usize(
            &mut policy.sessions.max_agents_per_session,
            "WEB_MAX_AGENTS_PER_SESSION",
            &environment,
        )?;
        apply_env_duration(
            &mut policy.sessions.idle_timeout,
            "WEB_SESSION_IDLE_SECS",
            &environment,
        )?;
        apply_env_usize(
            &mut policy.mcp.max_transport_sessions,
            "MCP_MAX_TRANSPORT_SESSIONS",
            &environment,
        )?;
        apply_env_duration(
            &mut policy.mcp.idle_timeout,
            "MCP_SESSION_IDLE_SECS",
            &environment,
        )?;
        if let Some(value) = environment("MCP_LISTEN_ADDR") {
            policy.mcp.listen_addr = value.parse().map_err(|_| {
                "MCP_LISTEN_ADDR must be a socket address such as 127.0.0.1:8081".to_string()
            })?;
        }
        if let Some(address) = mcp_listen_addr_override {
            policy.mcp.listen_addr = address;
        }
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<(), String> {
        for (axis, (min, max)) in self.world_min.iter().zip(self.world_max).enumerate() {
            if axis == 1
                && (!(COORD_MIN..=COORD_MAX).contains(min)
                    || !(COORD_MIN..=COORD_MAX).contains(&max))
            {
                return Err(format!(
                    "world bounds on the y axis must be within {COORD_MIN}..={COORD_MAX}"
                ));
            }
            let dimension = i64::from(max)
                .checked_sub(i64::from(*min))
                .and_then(|difference| difference.checked_add(1))
                .ok_or_else(|| format!("world dimension on axis {axis} overflows"))?;
            if dimension <= 0 {
                return Err(format!(
                    "world.min must not exceed world.max on axis {axis}"
                ));
            }
            usize::try_from(dimension)
                .map_err(|_| format!("world dimension on axis {axis} exceeds this platform"))?;
        }
        if self.max_fill_blocks <= 0 {
            return Err("world.max_fill_blocks must be greater than zero".into());
        }
        if self.max_shape_blocks <= 0 {
            return Err("world.max_shape_blocks must be greater than zero".into());
        }
        if self.schematics_dir.trim().is_empty() {
            return Err("world.schematics_dir must not be empty".into());
        }
        if self.tool_max_width == 0 || self.tool_max_height == 0 {
            return Err("render tool width and height caps must be greater than zero".into());
        }
        self.tool_max_width
            .checked_mul(self.tool_max_height)
            .ok_or_else(|| "render tool pixel limit overflows this platform".to_string())?;
        u32::try_from(self.tool_max_width)
            .and_then(|_| u32::try_from(self.tool_max_height))
            .map_err(|_| {
                "render tool width and height caps must fit in an unsigned 32-bit integer"
            })?;
        if self.web_max_pixels == 0 {
            return Err("render.web_max_pixels must be greater than zero".into());
        }
        u64::try_from(self.web_max_pixels)
            .map_err(|_| "render.web_max_pixels must fit in an unsigned 64-bit integer")?;
        if self.sessions.max_sessions == 0 {
            return Err("sessions.max_sessions must be greater than zero".into());
        }
        if self.sessions.max_agents_per_session == 0 {
            return Err("sessions.max_agents_per_session must be greater than zero".into());
        }
        if self.sessions.idle_timeout.is_zero() {
            return Err("sessions.idle_timeout_secs must be greater than zero".into());
        }
        if self.sessions.max_turns == 0 {
            return Err("sessions.max_turns must be greater than zero".into());
        }
        if self.sessions.max_rounds == 0 {
            return Err("sessions.max_rounds must be greater than zero".into());
        }
        if self.mcp.max_transport_sessions == 0 {
            return Err("mcp.max_transport_sessions must be greater than zero".into());
        }
        if self.mcp.idle_timeout.is_zero() {
            return Err("mcp.idle_timeout_secs must be greater than zero".into());
        }
        if self.mcp.max_request_body_bytes == 0
            || self.mcp.max_request_body_bytes > DEFAULT_MCP_MAX_REQUEST_BODY_BYTES
        {
            return Err("mcp.max_request_body_bytes must be within 1..=1048576 (1 MiB)".into());
        }
        if !self.mcp.manage_enabled && !self.mcp.build_enabled {
            return Err(
                "at least one of mcp.manage_enabled or mcp.build_enabled must be true".into(),
            );
        }
        if self.mcp.export_dir.trim().is_empty() {
            return Err("mcp.export_dir must not be empty".into());
        }

        let known_tools: HashSet<&str> = world_tools()
            .into_iter()
            .map(|tool| tool.name())
            .chain(std::iter::once("render"))
            .chain(std::iter::once("building_subagent"))
            .chain(std::iter::once("subagent_status"))
            .chain(std::iter::once("export_litematic"))
            .chain(std::iter::once("export_json"))
            .collect();
        if let Some(unknown) = self
            .disabled_tools
            .iter()
            .find(|tool| !known_tools.contains(tool.as_str()))
        {
            return Err(format!("tools.disabled contains unknown tool '{unknown}'"));
        }
        Ok(())
    }
}

fn apply_env_usize(
    value: &mut usize,
    key: &str,
    environment: &impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    if let Some(raw) = environment(key) {
        let parsed = raw
            .parse::<usize>()
            .map_err(|_| format!("{key} must be a positive number"))?;
        if parsed == 0 {
            return Err(format!("{key} must be a positive number"));
        }
        *value = parsed;
    }
    Ok(())
}

fn apply_env_nonnegative_usize(
    value: &mut usize,
    key: &str,
    environment: &impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    if let Some(raw) = environment(key) {
        *value = raw
            .parse::<usize>()
            .map_err(|_| format!("{key} must be zero or a positive number"))?;
    }
    Ok(())
}

fn apply_env_duration(
    value: &mut Duration,
    key: &str,
    environment: &impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    if let Some(raw) = environment(key) {
        let seconds = raw
            .parse::<u64>()
            .map_err(|_| format!("{key} must be a positive number"))?;
        if seconds == 0 {
            return Err(format!("{key} must be a positive number"));
        }
        *value = Duration::from_secs(seconds);
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileSettings {
    server: Option<ListenerSettings>,
    env: Option<EnvironmentSettings>,
    tools: Option<ToolsSettings>,
    world: Option<WorldSettings>,
    render: Option<RenderSettings>,
    sessions: Option<SessionSettings>,
    mcp: Option<McpSettings>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ListenerSettings {
    web_enabled: Option<bool>,
    mcp_enabled: Option<bool>,
    max_upload_bytes: Option<usize>,
    #[serde(alias = "publicSessions")]
    public_sessions: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct EnvironmentSettings {
    openai_base_url: Option<String>,
    openai_api_key: Option<String>,
    model: Option<String>,
    default_resource_pack: Option<String>,
    web_port: Option<String>,
}

impl EnvironmentSettings {
    fn into_values(self) -> Vec<(String, String)> {
        [
            ("OPENAI_BASE_URL", self.openai_base_url),
            ("OPENAI_API_KEY", self.openai_api_key),
            ("MODEL", self.model),
            ("DEFAULT_RESOURCE_PACK", self.default_resource_pack),
            ("WEB_PORT", self.web_port),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key.to_string(), value)))
        .collect()
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ToolsSettings {
    disabled: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WorldSettings {
    min: Option<[i32; 3]>,
    max: Option<[i32; 3]>,
    schematics_dir: Option<String>,
    max_fill_blocks: Option<i64>,
    max_shape_blocks: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RenderSettings {
    tool_max_width: Option<usize>,
    tool_max_height: Option<usize>,
    web_max_pixels: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SessionSettings {
    max_sessions: Option<usize>,
    max_agents_per_session: Option<usize>,
    idle_timeout_secs: Option<u64>,
    max_turns: Option<usize>,
    max_rounds: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct McpSettings {
    listen_addr: Option<String>,
    max_transport_sessions: Option<usize>,
    idle_timeout_secs: Option<u64>,
    max_request_body_bytes: Option<usize>,
    manage_enabled: Option<bool>,
    build_enabled: Option<bool>,
    export_dir: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn resolve_toml(
        contents: &str,
        environment: HashMap<&str, &str>,
        cli_address: Option<SocketAddr>,
    ) -> Result<ServerPolicy, String> {
        let file: FileSettings = toml::from_str(contents).map_err(|error| error.to_string())?;
        ServerPolicy::resolve(
            file,
            |key| environment.get(key).map(|value| (*value).to_string()),
            cli_address,
        )
    }

    fn resolve_config_toml(
        contents: &str,
        environment: HashMap<&str, &str>,
        cli_address: Option<SocketAddr>,
    ) -> Result<ServerConfig, String> {
        let file: FileSettings = toml::from_str(contents).map_err(|error| error.to_string())?;
        ServerConfig::resolve(
            file,
            |key| environment.get(key).map(|value| (*value).to_string()),
            cli_address,
        )
    }

    #[test]
    fn defaults_match_current_server_behavior() {
        let policy = resolve_toml("", HashMap::new(), None).unwrap();
        assert_eq!(policy.world_min, [-64, 0, -64]);
        assert_eq!(policy.world_max, [64, 32, 64]);
        assert_eq!(policy.schematics_dir, "schematics");
        assert_eq!(policy.world_dimensions(), [129, 33, 129]);
        assert_eq!(policy.max_fill_blocks, 4096);
        assert_eq!(policy.max_shape_blocks, 4096);
        assert_eq!((policy.tool_max_width, policy.tool_max_height), (960, 540));
        assert_eq!(policy.web_max_pixels, 786_432);
        assert!(!policy.public_sessions);
        assert_eq!(policy.sessions.max_sessions, 32);
        assert_eq!(policy.sessions.max_agents_per_session, 4);
        assert_eq!(policy.sessions.idle_timeout, Duration::from_secs(1800));
        assert_eq!(policy.sessions.max_turns, 100);
        assert_eq!(policy.sessions.max_rounds, 20);
        let registry_config = policy.session_registry_config();
        assert_eq!(registry_config.max_sessions, 32);
        assert_eq!(registry_config.max_agents_per_session, 4);
        assert_eq!(registry_config.idle_timeout, Duration::from_secs(1800));
        assert_eq!(policy.mcp.listen_addr, "127.0.0.1:8081".parse().unwrap());
        assert_eq!(policy.mcp.max_transport_sessions, 128);
        assert_eq!(policy.mcp.idle_timeout, Duration::from_secs(1800));
        assert_eq!(policy.mcp.max_request_body_bytes, 1024 * 1024);
        assert!(policy.mcp.manage_enabled);
        assert!(policy.mcp.build_enabled);
    }

    #[test]
    fn documented_example_parses_to_compatibility_defaults() {
        let file: FileSettings =
            toml::from_str(include_str!("../../../server.example.toml")).unwrap();
        let config = ServerConfig::resolve(file, |_| None, None).unwrap();
        assert_eq!(config.policy, ServerPolicy::default());
        assert!(!config.web_enabled);
        assert!(!config.mcp_enabled);
        assert!(config.environment.is_empty());
    }

    #[test]
    fn listeners_default_to_disabled_and_environment_values_are_optional() {
        let config = resolve_config_toml("", HashMap::new(), None).unwrap();

        assert!(!config.web_enabled);
        assert!(!config.mcp_enabled);
        assert!(config.environment.is_empty());
    }

    #[test]
    fn listener_toggles_and_environment_values_are_loaded_with_environment_precedence() {
        let environment = HashMap::from([("MODEL", "inherited-model")]);
        let config = resolve_config_toml(
            "[server]\nweb_enabled = true\nmcp_enabled = true\n[env]\nmodel = 'file-model'\nopenai_api_key = 'file-secret'\nweb_port = '9090'\n",
            environment,
            None,
        )
        .unwrap();

        assert!(config.web_enabled);
        assert!(config.mcp_enabled);
        assert_eq!(
            config.environment,
            vec![
                ("OPENAI_API_KEY".to_string(), "file-secret".to_string()),
                ("WEB_PORT".to_string(), "9090".to_string())
            ]
        );
    }

    #[test]
    fn unknown_environment_parameters_are_rejected() {
        let error =
            resolve_config_toml("[env]\nunsupported_value = 'value'\n", HashMap::new(), None)
                .err()
                .unwrap();
        assert!(error.contains("unknown field"));
    }

    #[test]
    fn explicit_cli_and_environment_values_override_file_values_in_order() {
        let environment = HashMap::from([
            ("WEB_MAX_SESSIONS", "16"),
            ("WEB_MAX_UPLOAD_BYTES", "0"),
            ("MCP_LISTEN_ADDR", "127.0.0.1:9090"),
            ("MCP_SESSION_IDLE_SECS", "60"),
        ]);
        let policy = resolve_toml(
            "[server]\nmax_upload_bytes = 4096\n[sessions]\nmax_sessions = 8\nmax_agents_per_session = 2\n[mcp]\nlisten_addr = '127.0.0.1:8082'\nmax_transport_sessions = 10\nidle_timeout_secs = 120\n",
            environment,
            Some("0.0.0.0:1234".parse().unwrap()),
        )
        .unwrap();
        assert_eq!(policy.sessions.max_sessions, 16);
        assert_eq!(policy.max_upload_bytes, 0);
        assert_eq!(policy.sessions.max_agents_per_session, 2);
        assert_eq!(policy.mcp.listen_addr, "0.0.0.0:1234".parse().unwrap());
        assert_eq!(policy.mcp.max_transport_sessions, 10);
        assert_eq!(policy.mcp.idle_timeout, Duration::from_secs(60));
    }

    #[test]
    fn schematics_max_turns_and_max_rounds_are_parsed() {
        let policy = resolve_toml(
            "[world]\nschematics_dir = 'custom-schematics'\n[sessions]\nmax_turns = 50\nmax_rounds = 7\n",
            HashMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(policy.schematics_dir, "custom-schematics");
        assert_eq!(policy.sessions.max_turns, 50);
        assert_eq!(policy.sessions.max_rounds, 7);

        let config =
            resolve_config_toml("[sessions]\nmax_rounds = 7\n", HashMap::new(), None).unwrap();
        assert!(config.max_rounds_explicit());
        let config = resolve_config_toml("", HashMap::new(), None).unwrap();
        assert!(!config.max_rounds_explicit());
    }

    #[test]
    fn empty_schematics_and_non_positive_turn_limits_are_rejected() {
        assert!(
            resolve_toml("[world]\nschematics_dir = '  '\n", HashMap::new(), None)
                .unwrap_err()
                .contains("world.schematics_dir")
        );
        assert!(
            resolve_toml("[sessions]\nmax_turns = 0\n", HashMap::new(), None)
                .unwrap_err()
                .contains("sessions.max_turns")
        );
        assert!(
            resolve_toml("[sessions]\nmax_rounds = 0\n", HashMap::new(), None)
                .unwrap_err()
                .contains("sessions.max_rounds")
        );
    }

    #[test]
    fn malformed_and_unknown_properties_are_rejected() {
        assert!(toml::from_str::<FileSettings>("[world\nmin = [0, 0, 0]").is_err());
        let error = toml::from_str::<FileSettings>("[world]\nunknown = 3\n")
            .err()
            .unwrap();
        assert!(error.to_string().contains("unknown field"));
        assert!(toml::from_str::<FileSettings>("unknown = 3\n").is_err());
    }

    #[test]
    fn mcp_endpoint_enabled_flags_are_parsed() {
        let policy = resolve_toml("[mcp]\nmanage_enabled = false\n", HashMap::new(), None).unwrap();
        assert!(!policy.mcp.manage_enabled);
        assert!(policy.mcp.build_enabled);

        let policy = resolve_toml("[mcp]\nbuild_enabled = false\n", HashMap::new(), None).unwrap();
        assert!(policy.mcp.manage_enabled);
        assert!(!policy.mcp.build_enabled);

        let error = resolve_toml(
            "[mcp]\nmanage_enabled = false\nbuild_enabled = false\n",
            HashMap::new(),
            None,
        )
        .unwrap_err();
        assert!(error.contains("mcp.manage_enabled or mcp.build_enabled"));
    }

    #[test]
    fn server_max_upload_bytes_is_parsed() {
        let policy =
            resolve_toml("[server]\nmax_upload_bytes = 0\n", HashMap::new(), None).unwrap();
        assert_eq!(policy.max_upload_bytes, 0);
        let policy =
            resolve_toml("[server]\nmax_upload_bytes = 1234\n", HashMap::new(), None).unwrap();
        assert_eq!(policy.max_upload_bytes, 1234);
        let policy = resolve_toml("", HashMap::new(), None).unwrap();
        assert_eq!(policy.max_upload_bytes, DEFAULT_MAX_UPLOAD_BYTES);
        let environment = HashMap::from([("WEB_MAX_UPLOAD_BYTES", "not-a-number")]);
        assert!(resolve_toml("", environment, None)
            .unwrap_err()
            .contains("WEB_MAX_UPLOAD_BYTES"));
    }

    #[test]
    fn server_public_sessions_is_parsed() {
        let policy =
            resolve_toml("[server]\npublic_sessions = true\n", HashMap::new(), None).unwrap();
        assert!(policy.public_sessions);
        let policy =
            resolve_toml("[server]\npublicSessions = true\n", HashMap::new(), None).unwrap();
        assert!(policy.public_sessions);
    }

    #[test]
    fn explicit_missing_config_file_is_an_error() {
        let path = std::env::temp_dir().join(format!(
            "blocksmith-missing-server-config-{}-{}.toml",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let error = ServerPolicy::load(Some(&path), None).unwrap_err();
        assert!(error.contains("cannot read server config"));
        assert!(error.contains(&path.display().to_string()));
    }

    #[test]
    fn invalid_tools_bounds_caps_and_mcp_body_sizes_are_rejected() {
        assert!(resolve_toml(
            "[tools]\ndisabled = ['fill', 'render']\n",
            HashMap::new(),
            None
        )
        .is_ok());
        assert!(resolve_toml(
            "[tools]\ndisabled = ['unknown_tool']\n",
            HashMap::new(),
            None
        )
        .unwrap_err()
        .contains("unknown tool"));
        assert!(resolve_toml(
            "[world]\nmin = [1, 0, 0]\nmax = [0, 10, 10]\n",
            HashMap::new(),
            None
        )
        .unwrap_err()
        .contains("must not exceed"));
        assert!(
            resolve_toml("[world]\nmin = [0, -65, 0]\n", HashMap::new(), None)
                .unwrap_err()
                .contains("y axis")
        );
        assert!(
            resolve_toml("[world]\nmax_fill_blocks = 0\n", HashMap::new(), None)
                .unwrap_err()
                .contains("max_fill_blocks")
        );
        assert!(resolve_toml(
            "[mcp]\nmax_request_body_bytes = 1048577\n",
            HashMap::new(),
            None
        )
        .unwrap_err()
        .contains("1 MiB"));
    }

    #[test]
    fn horizontal_world_bounds_accept_i32_extremes() {
        let policy = resolve_toml(
            "[world]\nmin = [-2147483648, 0, -2147483648]\nmax = [2147483647, 32, 2147483647]\n",
            HashMap::new(),
            None,
        )
        .unwrap();

        assert_eq!(policy.world_min, [i32::MIN, 0, i32::MIN]);
        assert_eq!(policy.world_max, [i32::MAX, 32, i32::MAX]);
        assert_eq!(
            policy.world_dimensions(),
            [4_294_967_296, 33, 4_294_967_296]
        );
    }

    #[test]
    fn environment_overrides_keep_their_positive_value_validation() {
        let environment = HashMap::from([("WEB_SESSION_IDLE_SECS", "0")]);
        assert!(resolve_toml("", environment, None)
            .unwrap_err()
            .contains("WEB_SESSION_IDLE_SECS"));
        let environment = HashMap::from([("MCP_MAX_TRANSPORT_SESSIONS", "not-a-number")]);
        assert!(resolve_toml("", environment, None)
            .unwrap_err()
            .contains("MCP_MAX_TRANSPORT_SESSIONS"));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn render_pixel_product_overflow_is_rejected() {
        assert!(resolve_toml(
            "[render]\ntool_max_width = 9223372036854775807\ntool_max_height = 3\n",
            HashMap::new(),
            None
        )
        .unwrap_err()
        .contains("overflows"));
    }
}
