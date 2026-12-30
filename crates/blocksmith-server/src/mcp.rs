//! Optional stateful Streamable HTTP MCP adapter.

use crate::config::ServerPolicy;
use crate::coordinator::{BuildSession, ServerCoordinator};
use crate::export::DirectoryExporter;
use crate::subagent::{SubagentRuntime, DEFAULT_SUBAGENT_MAX_ROUNDS, DEFAULT_SUBAGENT_MAX_TURNS};
use axum::Router;
#[cfg(feature = "render")]
use base64::Engine as _;
use blocksmith_harness::litematic_io::SnapshotLayout;
use blocksmith_harness::tools::{
    building_subagent_schema, export_schema, export_tool_description,
    parse_building_subagent_request, parse_export_arguments, BuildExporter, BUILDING_SUBAGENT_TOOL,
    EXPORT_JSON_TOOL, EXPORT_LITEMATIC_TOOL,
};
#[cfg(feature = "render")]
use blocksmith_render::{render_to_png_with_pack, CameraSpec, RenderScene};
use blocksmith_world_manager::tools::{world_tools_with_limits, WorldTool};
#[cfg(test)]
use blocksmith_world_manager::World;
use futures::Stream;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
    ListToolsResult, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::session::{
    ServerSseMessage, SessionId, SessionManager,
};
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::ErrorData as McpError;
use rmcp::RoleServer;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

const DEFAULT_TRANSPORT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DEFAULT_MAX_TRANSPORT_SESSIONS: usize = 128;
const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;
const SUBAGENT_STATUS_TOOL: &str = "subagent_status";
const MCP_BUILDING_SUBAGENT_DESCRIPTION: &str =
    "Start a building subagent for an inclusive region of the shared world and return a job_id immediately. The subagent has its own model run and build tools and edits the shared world concurrently. Poll subagent_status with the returned job_id to check progress. subagent_status is non-blocking, so wait using your own method between polls instead of calling it in a tight loop. By default the subagent cannot spawn further subagents; set allow_subagents to true to allow it.";
const SUBAGENT_STATUS_DESCRIPTION: &str =
    "Check the status of a building subagent started by building_subagent. This tool never waits for the subagent; poll it only after waiting using your own method or doing other work. Returns job_id, status (starting, running, completed, failed, or stopped), done, and any message, error, or output_path.";
#[cfg(all(feature = "render", test))]
const DEFAULT_RENDER_WIDTH: i64 = 960;
#[cfg(all(feature = "render", test))]
const DEFAULT_RENDER_HEIGHT: i64 = 540;

#[derive(Clone, Debug)]
pub struct McpServerConfig {
    pub listen_addr: SocketAddr,
    pub transport_idle_timeout: Duration,
    pub max_transport_sessions: usize,
    pub max_request_body_bytes: usize,
    pub manage_enabled: bool,
    pub build_enabled: bool,
    pub schematics_dir: String,
    pub export_dir: String,
    pub max_turns: usize,
    pub max_rounds: usize,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            transport_idle_timeout: DEFAULT_TRANSPORT_IDLE_TIMEOUT,
            max_transport_sessions: DEFAULT_MAX_TRANSPORT_SESSIONS,
            max_request_body_bytes: DEFAULT_MAX_REQUEST_BODY_BYTES,
            manage_enabled: true,
            build_enabled: true,
            schematics_dir: "schematics".to_string(),
            export_dir: "exports".to_string(),
            max_turns: DEFAULT_SUBAGENT_MAX_TURNS,
            max_rounds: DEFAULT_SUBAGENT_MAX_ROUNDS,
        }
    }
}

impl McpServerConfig {
    pub fn from_policy(policy: &ServerPolicy) -> Result<Self, String> {
        let config = Self {
            listen_addr: policy.mcp.listen_addr,
            transport_idle_timeout: policy.mcp.idle_timeout,
            max_transport_sessions: policy.mcp.max_transport_sessions,
            max_request_body_bytes: policy.mcp.max_request_body_bytes,
            manage_enabled: policy.mcp.manage_enabled,
            build_enabled: policy.mcp.build_enabled,
            schematics_dir: policy.schematics_dir.clone(),
            export_dir: policy.mcp.export_dir.clone(),
            max_turns: policy.sessions.max_turns,
            max_rounds: policy.sessions.max_rounds,
            ..Self::default()
        };
        config.validate()?;
        Ok(config)
    }

    pub fn from_env() -> Result<Self, String> {
        let mut config = Self::default();
        if let Ok(value) = std::env::var("MCP_LISTEN_ADDR") {
            config.listen_addr = value
                .parse()
                .map_err(|_| "MCP_LISTEN_ADDR must be a socket address such as 127.0.0.1:8081")?;
        }
        if let Ok(value) = std::env::var("MCP_SESSION_IDLE_SECS") {
            let seconds = value
                .parse::<u64>()
                .map_err(|_| "MCP_SESSION_IDLE_SECS must be a positive number")?;
            if seconds == 0 {
                return Err("MCP_SESSION_IDLE_SECS must be a positive number".into());
            }
            config.transport_idle_timeout = Duration::from_secs(seconds);
        }
        if let Ok(value) = std::env::var("MCP_MAX_TRANSPORT_SESSIONS") {
            config.max_transport_sessions = value
                .parse()
                .map_err(|_| "MCP_MAX_TRANSPORT_SESSIONS must be a positive number")?;
        }
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        if self.transport_idle_timeout.is_zero() {
            return Err("MCP transport idle timeout must be greater than zero".into());
        }
        if self.max_transport_sessions == 0 {
            return Err("MCP transport session limit must be greater than zero".into());
        }
        if self.max_request_body_bytes == 0 {
            return Err("MCP request body limit must be greater than zero".into());
        }
        if self.max_request_body_bytes > DEFAULT_MAX_REQUEST_BODY_BYTES {
            return Err("MCP request body limit cannot exceed 1 MiB".into());
        }
        if !self.manage_enabled && !self.build_enabled {
            return Err("at least one MCP endpoint must be enabled".into());
        }
        if self.schematics_dir.trim().is_empty() {
            return Err("MCP schematics directory must not be empty".into());
        }
        if self.export_dir.trim().is_empty() {
            return Err("MCP export directory must not be empty".into());
        }
        if self.max_turns == 0 || self.max_rounds == 0 {
            return Err("MCP subagent turn and round limits must be greater than zero".into());
        }
        Ok(())
    }
}

/// Binds and serves only the MCP endpoint. Use the same coordinator as the web
/// listener to expose shared build sessions in one process.
pub async fn serve(coordinator: ServerCoordinator, config: McpServerConfig) -> Result<(), String> {
    serve_with_shutdown(coordinator, config, std::future::pending()).await
}

pub async fn serve_with_shutdown<F>(
    coordinator: ServerCoordinator,
    config: McpServerConfig,
    shutdown: F,
) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    config.validate()?;
    if !config.listen_addr.ip().is_loopback() {
        eprintln!(
            "WARNING: MCP is unauthenticated and session IDs are not credentials. The listener at {} is exposed to remote clients; do not bind it on an untrusted network.",
            config.listen_addr
        );
    }
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .map_err(|error| {
            format!(
                "failed to bind MCP listener at {}: {error}",
                config.listen_addr
            )
        })?;
    let address = listener.local_addr().unwrap();
    println!("{}", listening_message(address, &config));
    let _ = std::io::Write::flush(&mut std::io::stdout());
    axum::serve(listener, router(coordinator, config)?)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|error| format!("MCP server failed: {error}"))
}

/// Builds the isolated MCP router for integration tests or custom listeners.
pub fn router(coordinator: ServerCoordinator, config: McpServerConfig) -> Result<Router, String> {
    config.validate()?;
    let manager = Arc::new(BoundedSessionManager::new(
        config.max_transport_sessions,
        config.transport_idle_timeout,
    ));
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let manager = Arc::downgrade(&manager);
        let cleanup_coordinator = coordinator.clone();
        let interval = config
            .transport_idle_timeout
            .min(Duration::from_secs(30))
            .max(Duration::from_millis(25));
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(manager) = manager.upgrade() else {
                    break;
                };
                manager.cleanup_idle().await;
                if let Ok(expired) = cleanup_coordinator.cleanup_expired() {
                    for build in expired {
                        let _ = tokio::fs::remove_dir_all(build.output_dir).await;
                    }
                }
            }
        });
    }
    let mut router = Router::new();
    if config.manage_enabled {
        let manage_coordinator = coordinator.clone();
        let manage_config = config.clone();
        let manage_service = StreamableHttpService::new(
            move || {
                Ok(McpHandler::new(
                    manage_coordinator.clone(),
                    &manage_config,
                    ToolSurface::Management,
                ))
            },
            manager.clone(),
            transport_config(&config),
        );
        router = router.route_service("/mcp/manage", manage_service);
    }
    if config.build_enabled {
        let build_config = config.clone();
        let build_service = StreamableHttpService::new(
            move || {
                Ok(McpHandler::new(
                    coordinator.clone(),
                    &build_config,
                    ToolSurface::Build,
                ))
            },
            manager,
            transport_config(&config),
        );
        router = router.route_service("/mcp/build", build_service);
    }
    Ok(router)
}

pub(crate) fn listening_message(address: SocketAddr, config: &McpServerConfig) -> String {
    let mut endpoints = Vec::new();
    if config.manage_enabled {
        endpoints.push(format!("http://{address}/mcp/manage"));
    }
    if config.build_enabled {
        endpoints.push(format!("http://{address}/mcp/build"));
    }
    format!("MCP listening at {}", endpoints.join(" and "))
}

fn transport_config(config: &McpServerConfig) -> StreamableHttpServerConfig {
    let mut transport = StreamableHttpServerConfig::default();
    transport.legacy_session_mode = true;
    transport.max_request_body_bytes = config.max_request_body_bytes;
    if !config.listen_addr.ip().is_loopback() {
        transport = transport.disable_allowed_hosts();
    }
    transport
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolSurface {
    Management,
    Build,
}

impl ToolSurface {
    fn includes_world_tools(self) -> bool {
        matches!(self, Self::Build)
    }
}

struct McpHandler {
    coordinator: ServerCoordinator,
    binding: Mutex<Option<String>>,
    bind_gate: AsyncMutex<()>,
    #[cfg(feature = "render")]
    surface: ToolSurface,
    tools: Vec<WorldTool>,
    schematics_dir: String,
    export_dir: String,
    max_turns: usize,
    max_rounds: usize,
}

impl McpHandler {
    fn new(coordinator: ServerCoordinator, config: &McpServerConfig, surface: ToolSurface) -> Self {
        let policy = coordinator.policy();
        let tools = if surface.includes_world_tools() {
            world_tools_with_limits(policy.max_fill_blocks, policy.max_shape_blocks)
                .into_iter()
                .filter(|tool| {
                    !is_prohibited_tool(tool.name()) && !policy.disabled_tools.contains(tool.name())
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            coordinator,
            binding: Mutex::new(None),
            bind_gate: AsyncMutex::new(()),
            #[cfg(feature = "render")]
            surface,
            tools,
            schematics_dir: config.schematics_dir.clone(),
            export_dir: config.export_dir.clone(),
            max_turns: config.max_turns,
            max_rounds: config.max_rounds,
        }
    }

    async fn create_build_session(&self, arguments: &Value) -> Result<Value, String> {
        if !arguments
            .as_object()
            .is_some_and(|object| object.is_empty())
        {
            return Err("create_build_session takes no arguments".into());
        }
        let _gate = self.bind_gate.lock().await;
        let world = self.coordinator.new_world()?;
        let build = self
            .coordinator
            .create(world)
            .map_err(|error| error.to_string())?;
        let id = build.id().to_owned();
        *self.binding.lock().unwrap_or_else(PoisonError::into_inner) = Some(id.clone());
        Ok(json!({"session_id": id}))
    }

    async fn join_session(&self, arguments: &Value) -> Result<Value, String> {
        let object = arguments
            .as_object()
            .ok_or_else(|| "join_session arguments must be a JSON object".to_string())?;
        if object.len() != 1 {
            return Err("join_session requires only the session_id argument".into());
        }
        let id = object
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| "session_id must be a non-empty string".to_string())?;

        let _gate = self.bind_gate.lock().await;
        let build = self
            .coordinator
            .join(id)
            .map_err(|error| error.to_string())?;
        *self.binding.lock().unwrap_or_else(PoisonError::into_inner) = Some(build.id().to_owned());
        Ok(json!({"session_id": build.id()}))
    }

    fn bound_build(&self) -> Result<Arc<BuildSession>, String> {
        let id = self
            .binding
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                "call create_build_session or join_session before using build tools".to_string()
            })?;
        self.coordinator
            .lookup(&id)
            .map_err(|error| error.to_string())
    }

    fn export_build(&self, arguments: &Value, litematic: bool) -> Result<Value, String> {
        let build = self.bound_build()?;
        let name = parse_export_arguments(arguments, litematic)?;
        let operation = build
            .handle()
            .begin_operation()
            .map_err(|error| error.to_string())?;
        let blocks = {
            let world = build.handle().shared_world();
            let world = world.lock().unwrap_or_else(PoisonError::into_inner);
            world.composite()
        };
        let (layout, _) = SnapshotLayout::try_from_blocks(blocks)?
            .ok_or_else(|| "cannot export an empty build".to_string())?;
        let exporter = DirectoryExporter::for_build(self.export_dir.clone(), build);
        let result = exporter.export(litematic, &name, &layout)?;
        drop(operation);
        Ok(result)
    }

    fn tool_definitions(&self) -> Vec<Tool> {
        let policy = self.coordinator.policy();
        let mut tools = vec![
            control_tool(
                "create_build_session",
                "Create a new isolated build session and use it for subsequent build tools.",
                json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            ),
            control_tool(
                "join_session",
                "Join an existing browser or MCP build session by its session ID and use it for subsequent build tools.",
                json!({
                    "type": "object",
                    "properties": {
                        "session_id": { "type": "string", "minLength": 1 }
                    },
                    "required": ["session_id"],
                    "additionalProperties": false
                }),
            ),
        ];
        if !policy.disabled_tools.contains(BUILDING_SUBAGENT_TOOL) {
            tools.push(control_tool(
                BUILDING_SUBAGENT_TOOL,
                MCP_BUILDING_SUBAGENT_DESCRIPTION,
                building_subagent_schema(),
            ));
            if !policy.disabled_tools.contains(SUBAGENT_STATUS_TOOL) {
                tools.push(control_tool(
                    SUBAGENT_STATUS_TOOL,
                    SUBAGENT_STATUS_DESCRIPTION,
                    subagent_status_schema(),
                ));
            }
        }
        #[cfg(feature = "render")]
        if self.surface.includes_world_tools() && !policy.disabled_tools.contains("render") {
            let width_min = 16.min(policy.tool_max_width);
            let height_min = 16.min(policy.tool_max_height);
            tools.push(control_tool(
                "render",
                format!(
                    "Render a PNG preview of the current shared build up to {}×{} pixels and return both scene details and image data.",
                    policy.tool_max_width, policy.tool_max_height
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "x": { "type": "integer", "minimum": -2048, "maximum": 2048 },
                        "y": { "type": "integer", "minimum": -2048, "maximum": 2048 },
                        "z": { "type": "integer", "minimum": -2048, "maximum": 2048 },
                        "yaw": { "type": "number" },
                        "pitch": { "type": "number", "minimum": -90, "maximum": 90 },
                        "width": { "type": "integer", "minimum": width_min, "maximum": policy.tool_max_width },
                        "height": { "type": "integer", "minimum": height_min, "maximum": policy.tool_max_height }
                    },
                    "additionalProperties": false
                }),
            ));
        }
        for (name, litematic) in [(EXPORT_LITEMATIC_TOOL, true), (EXPORT_JSON_TOOL, false)] {
            if policy.disabled_tools.contains(name) {
                continue;
            }
            tools.push(control_tool(
                name,
                export_tool_description(litematic),
                export_schema(),
            ));
        }
        tools.extend(self.tools.iter().map(|world_tool| {
            let schema = world_tool
                .schema()
                .as_object()
                .cloned()
                .unwrap_or_else(Map::new);
            Tool::new(
                world_tool.name().to_owned(),
                world_tool.description().to_owned(),
                schema,
            )
        }));
        tools
    }

    fn call_world_tool(
        &self,
        tool: &WorldTool,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let build = match self.bound_build() {
            Ok(build) => build,
            Err(error) => return Ok(tool_error(error)),
        };
        let read_only = matches!(
            tool.name(),
            "inspect"
                | "bounds"
                | "count"
                | "find"
                | "search_blocks"
                | "describe_block"
                | "layer_list"
                | "validate"
        );
        if read_only {
            let operation = match build.handle().begin_operation() {
                Ok(operation) => operation,
                Err(error) => return Ok(tool_error(error.to_string())),
            };
            let result = execute_world_tool(&build, tool, &arguments, false);
            if result.is_ok() {
                if let Err(error) = build.handle().record_activity() {
                    return Ok(tool_error(error.to_string()));
                }
            }
            drop(operation);
            return Ok(result_to_mcp(result));
        }

        let mut mutation = match build.reserve_mutation() {
            Ok(reservation) => reservation,
            Err(error) => return Ok(tool_error(error.to_string())),
        };
        let result = execute_world_tool(&build, tool, &arguments, true);
        if result.is_ok() {
            if let Err(error) = build.handle().record_activity() {
                return Ok(tool_error(error.to_string()));
            }
            mutation.establish();
        }
        Ok(result_to_mcp(result))
    }

    async fn spawn_building_subagent(&self, arguments: Value) -> Result<Value, String> {
        let request = parse_building_subagent_request(&arguments)?;
        let runtime = self.subagent_runtime()?;
        runtime.spawn_job(request).await
    }

    async fn subagent_status(&self, arguments: Value) -> Result<Value, String> {
        let job_id = parse_subagent_status_args(&arguments)?;
        let runtime = self.subagent_runtime()?;
        runtime.job_status(&job_id)
    }

    fn subagent_runtime(&self) -> Result<Arc<SubagentRuntime>, String> {
        let build = self.bound_build()?;
        Ok(SubagentRuntime::new(
            self.coordinator.clone(),
            build,
            self.schematics_dir.clone(),
            self.max_turns,
            self.max_rounds,
        ))
    }

    #[cfg(feature = "render")]
    async fn render_preview(&self, arguments: Value) -> CallToolResponse {
        let policy = self.coordinator.policy();
        let render_args = match parse_render_args(
            &arguments,
            policy.tool_max_width as i64,
            policy.tool_max_height as i64,
        ) {
            Ok(arguments) => arguments,
            Err(error) => return tool_error(error).into(),
        };
        let build = match self.bound_build() {
            Ok(build) => build,
            Err(error) => return tool_error(error).into(),
        };
        let operation = match build.handle().begin_operation() {
            Ok(operation) => operation,
            Err(error) => return tool_error(error.to_string()).into(),
        };
        let scene = {
            let world = match build.handle().lock_world() {
                Ok(world) => world,
                Err(error) => return tool_error(error.to_string()).into(),
            };
            RenderScene::from_map(&world.composite())
        };
        let resources = self.coordinator.render_resources();
        let pack = resources
            .resource_pack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|resource_pack| resource_pack.pack.clone());
        let render_lock = resources.render_lock.clone().lock_owned().await;
        let rendered = tokio::task::spawn_blocking(move || {
            let _render_lock = render_lock;
            render_to_png_with_pack(
                &scene,
                &render_args.camera,
                render_args.width,
                render_args.height,
                pack.as_deref(),
            )
        })
        .await;
        let png = match rendered {
            Ok(Ok(png)) => png,
            Ok(Err(error)) => return tool_error(error).into(),
            Err(error) => return tool_error(format!("renderer task failed: {error}")).into(),
        };
        if let Err(error) = build.handle().record_activity() {
            return tool_error(error.to_string()).into();
        }
        drop(operation);
        render_result(&render_args, png).into()
    }
}

#[cfg(feature = "render")]
struct RenderArgs {
    camera: CameraSpec,
    width: u32,
    height: u32,
}

#[cfg(feature = "render")]
fn render_result(arguments: &RenderArgs, png: Vec<u8>) -> CallToolResult {
    let preview = json!({
        "width": arguments.width,
        "height": arguments.height,
        "camera": {
            "position": arguments.camera.position,
            "yaw": arguments.camera.yaw_degrees,
            "pitch": arguments.camera.pitch_degrees
        }
    });
    CallToolResult::success(vec![
        ContentBlock::text(preview.to_string()),
        ContentBlock::image(
            base64::engine::general_purpose::STANDARD.encode(png),
            "image/png",
        ),
    ])
}

#[cfg(feature = "render")]
fn parse_render_args(value: &Value, max_width: i64, max_height: i64) -> Result<RenderArgs, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "render arguments must be a JSON object".to_string())?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "x" | "y" | "z" | "yaw" | "pitch" | "width" | "height"
        ) {
            return Err(format!("unknown render argument '{key}'"));
        }
    }
    let integer = |name: &str, default: i64| -> Result<i64, String> {
        object.get(name).map_or(Ok(default), |value| {
            value
                .as_i64()
                .ok_or_else(|| format!("{name} must be an integer"))
        })
    };
    let number = |name: &str, default: f64| -> Result<f64, String> {
        object.get(name).map_or(Ok(default), |value| {
            value
                .as_f64()
                .ok_or_else(|| format!("{name} must be a number"))
        })
    };
    let x = integer("x", 0)?;
    let y = integer("y", 0)?;
    let z = integer("z", 0)?;
    let width = integer("width", 256.min(max_width))?;
    let height = integer("height", 192.min(max_height))?;
    if !(-2048..=2048).contains(&x) || !(-2048..=2048).contains(&y) || !(-2048..=2048).contains(&z)
    {
        return Err("camera coordinates must be within [-2048, 2048]".into());
    }
    let width_min = 16.min(max_width);
    let height_min = 16.min(max_height);
    if !(width_min..=max_width).contains(&width) {
        return Err(format!(
            "render width must be within {width_min}..={max_width}"
        ));
    }
    if !(height_min..=max_height).contains(&height) {
        return Err(format!(
            "render height must be within {height_min}..={max_height}"
        ));
    }
    let camera = CameraSpec::new(
        [x as i32, y as i32, z as i32],
        number("yaw", 0.0)?,
        number("pitch", 0.0)?,
    );
    camera.validate()?;
    Ok(RenderArgs {
        camera,
        width: width as u32,
        height: height as u32,
    })
}

fn execute_world_tool(
    build: &BuildSession,
    tool: &WorldTool,
    arguments: &Value,
    mutation: bool,
) -> Result<Value, String> {
    let mut world = build
        .handle()
        .lock_world()
        .map_err(|error| error.to_string())?;
    let execution = tool.execute(&mut world, arguments, None);
    match execution.result {
        Ok(value) => {
            if mutation {
                world.mark_changed();
            }
            Ok(value)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn subagent_status_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "job_id": {
                "type": "string",
                "minLength": 1,
                "description": "The job_id returned by building_subagent"
            }
        },
        "required": ["job_id"],
        "additionalProperties": false
    })
}

fn parse_subagent_status_args(arguments: &Value) -> Result<String, String> {
    let object = arguments
        .as_object()
        .ok_or_else(|| "subagent_status arguments must be a JSON object".to_string())?;
    if object.len() != 1 {
        return Err("subagent_status requires only the job_id argument".into());
    }
    object
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|job_id| !job_id.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| "job_id must be a non-empty string".to_string())
}

fn result_to_mcp(result: Result<Value, String>) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string(&value).unwrap_or_else(|_| "null".into()),
        )]),
        Err(error) => tool_error(error),
    }
}

fn tool_error(error: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error)])
}

fn control_tool(name: &'static str, description: impl Into<String>, schema: Value) -> Tool {
    Tool::new(
        name,
        description.into(),
        schema.as_object().cloned().unwrap_or_else(Map::new),
    )
}

fn is_prohibited_tool(name: &str) -> bool {
    matches!(name, "request_feedback" | "paste" | "export_litematic")
}

struct BoundedSessionManager {
    inner: LocalSessionManager,
    active: AsyncMutex<HashMap<SessionId, Instant>>,
    create_gate: AsyncMutex<()>,
    max_sessions: usize,
    idle_timeout: Duration,
}

impl BoundedSessionManager {
    fn new(max_sessions: usize, idle_timeout: Duration) -> Self {
        Self {
            inner: LocalSessionManager::default(),
            active: AsyncMutex::new(HashMap::new()),
            create_gate: AsyncMutex::new(()),
            max_sessions,
            idle_timeout,
        }
    }

    async fn cleanup_idle(&self) {
        let now = Instant::now();
        let expired = {
            let mut active = self.active.lock().await;
            let expired: Vec<_> = active
                .iter()
                .filter_map(|(id, last_activity)| {
                    (now.saturating_duration_since(*last_activity) >= self.idle_timeout)
                        .then(|| id.clone())
                })
                .collect();
            for id in &expired {
                active.remove(id);
            }
            expired
        };
        for id in expired {
            let _ = self.inner.close_session(&id).await;
        }
    }

    async fn touch(&self, id: &SessionId) {
        let now = Instant::now();
        let expired = {
            let mut active = self.active.lock().await;
            match active.get(id).copied() {
                Some(last_activity)
                    if now.saturating_duration_since(last_activity) >= self.idle_timeout =>
                {
                    active.remove(id);
                    true
                }
                Some(_) => {
                    active.insert(id.clone(), now);
                    false
                }
                None => false,
            }
        };
        if expired {
            let _ = self.inner.close_session(id).await;
        }
    }
}

impl SessionManager for BoundedSessionManager {
    type Error = std::io::Error;
    type Transport = <LocalSessionManager as SessionManager>::Transport;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        let _gate = self.create_gate.lock().await;
        self.cleanup_idle().await;
        if self.active.lock().await.len() >= self.max_sessions {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "MCP transport session capacity has been reached",
            ));
        }
        let (id, transport) = self
            .inner
            .create_session()
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        self.active.lock().await.insert(id.clone(), Instant::now());
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> Result<rmcp::model::ServerJsonRpcMessage, Self::Error> {
        self.touch(id).await;
        self.inner
            .initialize_session(id, message)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        self.touch(id).await;
        self.inner
            .has_session(id)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        let result = self
            .inner
            .close_session(id)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()));
        self.active.lock().await.remove(id);
        result
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.touch(id).await;
        self.inner
            .create_stream(id, message)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.touch(id).await;
        self.inner
            .accept_message(id, message)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.touch(id).await;
        self.inner
            .create_standalone_stream(id)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.touch(id).await;
        self.inner
            .resume(id, last_event_id)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))
    }
}

impl ServerHandler for McpHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.as_ref();
        let arguments = request
            .arguments
            .map(Value::Object)
            .unwrap_or_else(|| json!({}));
        let result = match name {
            "create_build_session" => self.create_build_session(&arguments).await,
            "join_session" => self.join_session(&arguments).await,
            BUILDING_SUBAGENT_TOOL => {
                if self
                    .coordinator
                    .policy()
                    .disabled_tools
                    .contains(BUILDING_SUBAGENT_TOOL)
                {
                    return Err(McpError::new(
                        ErrorCode::METHOD_NOT_FOUND,
                        format!("unknown tool '{BUILDING_SUBAGENT_TOOL}'"),
                        None,
                    ));
                }
                return Ok(result_to_mcp(self.spawn_building_subagent(arguments).await).into());
            }
            SUBAGENT_STATUS_TOOL => {
                let policy = self.coordinator.policy();
                if policy.disabled_tools.contains(BUILDING_SUBAGENT_TOOL)
                    || policy.disabled_tools.contains(SUBAGENT_STATUS_TOOL)
                {
                    return Err(McpError::new(
                        ErrorCode::METHOD_NOT_FOUND,
                        format!("unknown tool '{SUBAGENT_STATUS_TOOL}'"),
                        None,
                    ));
                }
                return Ok(result_to_mcp(self.subagent_status(arguments).await).into());
            }
            EXPORT_LITEMATIC_TOOL | EXPORT_JSON_TOOL => {
                let policy = self.coordinator.policy();
                if policy.disabled_tools.contains(name) {
                    return Err(McpError::new(
                        ErrorCode::METHOD_NOT_FOUND,
                        format!("unknown tool '{name}'"),
                        None,
                    ));
                }
                return Ok(result_to_mcp(
                    self.export_build(&arguments, name == EXPORT_LITEMATIC_TOOL),
                )
                .into());
            }
            #[cfg(feature = "render")]
            "render" => {
                let policy = self.coordinator.policy();
                if !self.surface.includes_world_tools() || policy.disabled_tools.contains("render")
                {
                    return Err(McpError::new(
                        ErrorCode::METHOD_NOT_FOUND,
                        "unknown tool 'render'",
                        None,
                    ));
                }
                return Ok(self.render_preview(arguments).await);
            }
            _ => {
                let Some(tool) = self.tools.iter().find(|tool| tool.name() == name) else {
                    return Err(McpError::new(
                        ErrorCode::METHOD_NOT_FOUND,
                        format!("unknown tool '{name}'"),
                        None,
                    ));
                };
                return self.call_world_tool(tool, arguments).map(Into::into);
            }
        };
        Ok(result_to_mcp(result).into())
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tool_definitions()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_definitions()
            .into_iter()
            .find(|tool| tool.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::SessionRegistryConfig;
    use blocksmith_world_manager::tools::world_tools;
    use serde_json::Value;
    use tokio::task::JoinHandle;

    const PROTOCOL_VERSION: &str = "2025-03-26";

    #[test]
    fn mcp_server_config_maps_shared_policy_values() {
        let mut policy = ServerPolicy::default();
        policy.mcp.listen_addr = "127.0.0.1:9090".parse().unwrap();
        policy.mcp.max_transport_sessions = 17;
        policy.mcp.idle_timeout = Duration::from_secs(90);
        policy.mcp.max_request_body_bytes = 512 * 1024;
        policy.schematics_dir = "custom-schematics".to_string();
        policy.sessions.max_turns = 64;
        policy.sessions.max_rounds = 9;

        let config = McpServerConfig::from_policy(&policy).unwrap();
        assert_eq!(config.listen_addr, policy.mcp.listen_addr);
        assert_eq!(config.max_transport_sessions, 17);
        assert_eq!(config.transport_idle_timeout, Duration::from_secs(90));
        assert_eq!(config.max_request_body_bytes, 512 * 1024);
        assert_eq!(config.schematics_dir, "custom-schematics");
        assert_eq!(config.max_turns, 64);
        assert_eq!(config.max_rounds, 9);
    }

    #[tokio::test]
    async fn mcp_created_session_uses_coordinator_world_policy() {
        let mut policy = ServerPolicy::default();
        policy.world_min = [0, 0, 0];
        policy.world_max = [3, 4, 5];
        policy.max_fill_blocks = 23;
        policy.max_shape_blocks = 19;
        let coordinator = ServerCoordinator::from_policy(policy).unwrap();
        let handler = McpHandler::new(
            coordinator.clone(),
            &McpServerConfig::default(),
            ToolSurface::Build,
        );
        handler.create_build_session(&json!({})).await.unwrap();

        let build = handler.bound_build().unwrap();
        let world = build.handle().lock_world().unwrap();
        assert_eq!(world.world_bounds(), [0, 0, 0, 3, 4, 5]);
        assert_eq!(world.max_fill_blocks(), 23);
        assert_eq!(world.max_shape_blocks(), 19);
    }

    #[tokio::test]
    async fn export_tools_write_files_to_the_configured_directory() {
        let export_dir =
            std::env::temp_dir().join(format!("blocksmith-mcp-export-{}", uuid::Uuid::new_v4()));
        let coordinator = test_coordinator();
        let mut config = McpServerConfig::default();
        config.export_dir = export_dir.display().to_string();
        let handler = McpHandler::new(coordinator, &config, ToolSurface::Build);
        let names: Vec<_> = handler
            .tool_definitions()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(names.contains(&"export_litematic".to_string()));
        assert!(names.contains(&"export_json".to_string()));
        handler.create_build_session(&json!({})).await.unwrap();
        let place = handler
            .tools
            .iter()
            .find(|tool| tool.name() == "place")
            .unwrap();
        let placed = handler
            .call_world_tool(
                place,
                json!({"block": "oak_stairs[facing=east]", "pos": [1, 2, 3]}),
            )
            .unwrap();
        assert!(!placed.is_error.unwrap_or(false));

        let litematic = handler
            .export_build(&json!({"name": "house"}), true)
            .unwrap();
        let litematic_path = std::path::PathBuf::from(litematic["path"].as_str().unwrap());
        assert_eq!(litematic_path, export_dir.join("house.litematic"));
        let blocks = blocksmith_harness::litematic_io::read_blocks(
            &litematic_path,
            &blocksmith_harness::litematic_io::RegionSelector::All,
        )
        .unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].1, "minecraft:oak_stairs[facing=east]");

        let json_result = handler.export_build(&json!({}), false).unwrap();
        let json_path = std::path::PathBuf::from(json_result["path"].as_str().unwrap());
        assert_eq!(json_path, export_dir.join("build.json"));
        let document: Value = serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
        assert_eq!(document["blocks"][0]["pos"], json!([0, 0, 0]));
        assert_eq!(document["blocks"][0]["block"], "minecraft:oak_stairs");
        assert_eq!(document["blocks"][0]["properties"]["facing"], "east");
        assert_eq!(document["origin"], json!([1, 2, 3]));

        assert!(handler
            .export_build(&json!({"name": "../escape"}), true)
            .is_err());
        let _ = std::fs::remove_dir_all(export_dir);
    }

    #[test]
    fn subagent_status_arguments_require_only_job_id() {
        assert_eq!(
            parse_subagent_status_args(&json!({"job_id": "abc"})).unwrap(),
            "abc"
        );
        assert_eq!(
            parse_subagent_status_args(&json!({"job_id": " abc "})).unwrap(),
            "abc"
        );
        assert!(parse_subagent_status_args(&json!({})).is_err());
        assert!(parse_subagent_status_args(&json!({"job_id": ""})).is_err());
        assert!(parse_subagent_status_args(&json!({"job_id": 4})).is_err());
        assert!(parse_subagent_status_args(&json!({
            "job_id": "abc",
            "wait": true
        }))
        .is_err());
    }

    #[test]
    fn subagent_status_tool_respects_disabled_tools() {
        let mut policy = ServerPolicy::default();
        policy
            .disabled_tools
            .insert(SUBAGENT_STATUS_TOOL.to_string());
        let coordinator = ServerCoordinator::from_policy(policy).unwrap();
        let handler = McpHandler::new(coordinator, &McpServerConfig::default(), ToolSurface::Build);
        let names: Vec<_> = handler
            .tool_definitions()
            .into_iter()
            .map(|tool| tool.name.as_ref().to_owned())
            .collect();
        assert!(names.contains(&BUILDING_SUBAGENT_TOOL.to_string()));
        assert!(!names.contains(&SUBAGENT_STATUS_TOOL.to_string()));
    }

    #[tokio::test]
    async fn subagent_status_reports_unknown_job_without_waiting() {
        let coordinator = ServerCoordinator::from_policy(ServerPolicy::default()).unwrap();
        let handler = McpHandler::new(coordinator, &McpServerConfig::default(), ToolSurface::Build);
        handler.create_build_session(&json!({})).await.unwrap();
        let error = handler
            .subagent_status(json!({"job_id": "missing"}))
            .await
            .unwrap_err();
        assert!(error.contains("unknown subagent job id 'missing'"));
    }

    #[tokio::test]
    async fn mcp_endpoints_expose_management_and_build_tool_surfaces() {
        let coordinator = ServerCoordinator::from_policy(ServerPolicy::default()).unwrap();
        let (build_url, server) = start_server(coordinator, McpServerConfig::default()).await;
        let base_url = build_url.strip_suffix("/mcp/build").unwrap().to_owned();
        let manage_url = format!("{base_url}/mcp/manage");
        let client = reqwest::Client::new();
        let manage_session = initialize(&client, &manage_url).await;
        let (status, listed) = post_rpc(
            &client,
            &manage_url,
            Some(&manage_session),
            2,
            "tools/list",
            json!({}),
        )
        .await;
        assert!(status.is_success());
        let managed_tools = listed["result"]["tools"].as_array().unwrap();
        assert!(managed_tools
            .iter()
            .any(|tool| tool["name"] == BUILDING_SUBAGENT_TOOL));
        assert!(managed_tools
            .iter()
            .any(|tool| tool["name"] == SUBAGENT_STATUS_TOOL));
        assert!(managed_tools
            .iter()
            .any(|tool| tool["name"] == "create_build_session"));
        assert!(managed_tools
            .iter()
            .any(|tool| tool["name"] == "join_session"));
        assert!(managed_tools
            .iter()
            .any(|tool| tool["name"] == EXPORT_LITEMATIC_TOOL));
        assert!(managed_tools
            .iter()
            .any(|tool| tool["name"] == EXPORT_JSON_TOOL));
        for hidden in ["cone", "fill", "inspect", "render"] {
            assert!(!managed_tools.iter().any(|tool| tool["name"] == hidden));
        }

        let build_session = initialize(&client, &build_url).await;
        let (status, listed) = post_rpc(
            &client,
            &build_url,
            Some(&build_session),
            2,
            "tools/list",
            json!({}),
        )
        .await;
        assert!(status.is_success());
        let build_tools = listed["result"]["tools"].as_array().unwrap();
        for exposed in ["cone", "fill", "inspect", BUILDING_SUBAGENT_TOOL] {
            assert!(build_tools.iter().any(|tool| tool["name"] == exposed));
        }
        #[cfg(feature = "render")]
        assert!(build_tools.iter().any(|tool| tool["name"] == "render"));

        let direct_call = call_tool(
            &client,
            &manage_url,
            &manage_session,
            3,
            "cone",
            json!({"block": "stone", "base": [0, 0, 0], "height": 2, "radius": 2}),
        )
        .await;
        assert!(direct_call.get("error").is_some());
        #[cfg(feature = "render")]
        {
            let render_call = call_tool(
                &client,
                &manage_url,
                &manage_session,
                4,
                "render",
                json!({}),
            )
            .await;
            assert!(render_call.get("error").is_some());
        }
        let created = call_tool(
            &client,
            &manage_url,
            &manage_session,
            5,
            "create_build_session",
            json!({}),
        )
        .await;
        assert!(created.get("error").is_none());
        let export_call = call_tool(
            &client,
            &manage_url,
            &manage_session,
            6,
            EXPORT_JSON_TOOL,
            json!({}),
        )
        .await;
        assert!(export_call.get("error").is_none());
        assert!(tool_error(&export_call));
        assert!(result_content(&export_call).contains("cannot export an empty build"));

        let legacy = client.post(format!("{base_url}/mcp")).send().await.unwrap();
        assert_eq!(legacy.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn disabled_mcp_endpoints_are_not_mounted() {
        let client = reqwest::Client::new();

        let coordinator = ServerCoordinator::from_policy(ServerPolicy::default()).unwrap();
        let mut config = McpServerConfig::default();
        config.manage_enabled = false;
        let (build_url, server) = start_server(coordinator, config).await;
        let base_url = build_url.strip_suffix("/mcp/build").unwrap().to_owned();
        let manage_url = format!("{base_url}/mcp/manage");
        assert_eq!(
            client.post(&manage_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_ne!(
            client.post(&build_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        server.abort();

        let coordinator = ServerCoordinator::from_policy(ServerPolicy::default()).unwrap();
        let mut config = McpServerConfig::default();
        config.build_enabled = false;
        let (build_url, server) = start_server(coordinator, config).await;
        let base_url = build_url.strip_suffix("/mcp/build").unwrap().to_owned();
        let manage_url = format!("{base_url}/mcp/manage");
        assert_eq!(
            client.post(&build_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_ne!(
            client.post(&manage_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        server.abort();
    }

    #[tokio::test]
    async fn disabled_tools_are_hidden_and_direct_mcp_calls_are_rejected() {
        let mut policy = ServerPolicy::default();
        policy.disabled_tools.extend([
            "place".to_string(),
            "render".to_string(),
            BUILDING_SUBAGENT_TOOL.to_string(),
        ]);
        let coordinator = ServerCoordinator::from_policy(policy).unwrap();
        let (url, server) = start_server(coordinator, McpServerConfig::default()).await;
        let client = reqwest::Client::new();
        let transport_session = initialize(&client, &url).await;
        let (status, listed) = post_rpc(
            &client,
            &url,
            Some(&transport_session),
            2,
            "tools/list",
            json!({}),
        )
        .await;
        assert!(status.is_success());
        let listed_tools = listed["result"]["tools"].as_array().unwrap();
        assert!(!listed_tools.iter().any(|tool| tool["name"] == "place"));
        assert!(!listed_tools.iter().any(|tool| tool["name"] == "render"));
        assert!(!listed_tools
            .iter()
            .any(|tool| tool["name"] == BUILDING_SUBAGENT_TOOL));
        assert!(!listed_tools
            .iter()
            .any(|tool| tool["name"] == SUBAGENT_STATUS_TOOL));
        assert!(listed_tools
            .iter()
            .any(|tool| tool["name"] == "create_build_session"));
        assert!(listed_tools
            .iter()
            .any(|tool| tool["name"] == "join_session"));

        let disabled_call = call_tool(
            &client,
            &url,
            &transport_session,
            3,
            "place",
            json!({"block": "stone", "pos": [0, 0, 0]}),
        )
        .await;
        assert!(disabled_call.get("error").is_some());
        let disabled_subagent = call_tool(
            &client,
            &url,
            &transport_session,
            20,
            BUILDING_SUBAGENT_TOOL,
            json!({
                "prompt": "Build",
                "region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1]}
            }),
        )
        .await;
        assert!(disabled_subagent.get("error").is_some());
        #[cfg(feature = "render")]
        {
            let disabled_render =
                call_tool(&client, &url, &transport_session, 4, "render", json!({})).await;
            assert!(disabled_render.get("error").is_some());
        }
        server.abort();
    }

    async fn start_server(
        coordinator: ServerCoordinator,
        config: McpServerConfig,
    ) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(coordinator, config).unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}/mcp/build"), task)
    }

    async fn post_rpc(
        client: &reqwest::Client,
        url: &str,
        session_id: Option<&str>,
        id: u64,
        method: &str,
        params: Value,
    ) -> (reqwest::StatusCode, Value) {
        let mut request = client
            .post(url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            }));
        if let Some(session_id) = session_id {
            request = request.header("Mcp-Session-Id", session_id);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        (status, decode_sse(&body))
    }

    fn decode_sse(body: &str) -> Value {
        let data = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim))
            .find(|data| !data.is_empty())
            .unwrap_or(body);
        serde_json::from_str(data).unwrap_or_else(|_| json!({"raw": body}))
    }

    async fn initialize(client: &reqwest::Client, url: &str) -> String {
        let response = client
            .post(url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "blocksmith-mcp-test", "version": "0.1.0"}
                }
            }))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let transport_session = response
            .headers()
            .get("Mcp-Session-Id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let body = response.text().await.unwrap();
        let message = decode_sse(&body);
        assert!(message.get("result").is_some(), "{message}");
        transport_session
    }

    async fn call_tool(
        client: &reqwest::Client,
        url: &str,
        transport_session: &str,
        id: u64,
        name: &str,
        arguments: Value,
    ) -> Value {
        let (status, response) = post_rpc(
            client,
            url,
            Some(transport_session),
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
        .await;
        assert!(status.is_success(), "{status}: {response}");
        response
    }

    fn result_content(response: &Value) -> &str {
        response["result"]["content"][0]["text"].as_str().unwrap()
    }

    fn tool_error(response: &Value) -> bool {
        response["result"]["isError"].as_bool() == Some(true)
    }

    fn test_coordinator() -> ServerCoordinator {
        let output_root =
            std::env::temp_dir().join(format!("blocksmith-mcp-test-{}", uuid::Uuid::new_v4()));
        ServerCoordinator::new(SessionRegistryConfig::default(), output_root).unwrap()
    }

    #[tokio::test]
    async fn real_streamable_http_client_lists_tools_and_shares_sessions() {
        let coordinator = test_coordinator();
        let browser_build = coordinator.create(World::new()).unwrap();
        let (url, server) = start_server(coordinator.clone(), McpServerConfig::default()).await;
        let client = reqwest::Client::new();
        let transport_session = initialize(&client, &url).await;

        let (status, listed) = post_rpc(
            &client,
            &url,
            Some(&transport_session),
            2,
            "tools/list",
            json!({}),
        )
        .await;
        assert!(status.is_success());
        let listed_tools = listed["result"]["tools"].as_array().unwrap();
        assert!(listed_tools
            .iter()
            .any(|tool| tool["name"] == "create_build_session"));
        assert!(listed_tools
            .iter()
            .any(|tool| tool["name"] == "join_session"));
        let listed_subagent = listed_tools
            .iter()
            .find(|tool| tool["name"] == BUILDING_SUBAGENT_TOOL)
            .unwrap();
        assert_eq!(
            listed_subagent["inputSchema"]["required"],
            json!(["prompt", "region"])
        );
        assert_eq!(
            listed_subagent["inputSchema"]["properties"]["region"]["required"],
            json!(["from_pos", "to_pos"])
        );
        assert_eq!(
            listed_subagent["inputSchema"]["properties"]["allow_subagents"]["default"],
            false
        );
        #[cfg(feature = "render")]
        {
            let render = listed_tools
                .iter()
                .find(|tool| tool["name"] == "render")
                .unwrap();
            assert_eq!(render["inputSchema"]["properties"]["width"]["maximum"], 960);
            assert_eq!(
                render["inputSchema"]["properties"]["height"]["maximum"],
                540
            );
        }
        #[cfg(not(feature = "render"))]
        assert!(!listed_tools.iter().any(|tool| tool["name"] == "render"));
        for expected in ["export_litematic", "export_json"] {
            assert!(listed_tools.iter().any(|tool| tool["name"] == expected));
        }
        for prohibited in ["request_feedback", "paste"] {
            assert!(!listed_tools.iter().any(|tool| tool["name"] == prohibited));
        }
        let advertised: HashMap<_, _> = listed_tools
            .iter()
            .filter_map(|tool| {
                let name = tool["name"].as_str()?;
                Some((name.to_owned(), tool["inputSchema"].clone()))
            })
            .collect();
        for expected in world_tools()
            .into_iter()
            .filter(|tool| !is_prohibited_tool(tool.name()))
        {
            assert_eq!(&advertised[expected.name()], expected.schema());
        }

        let unbound = call_tool(
            &client,
            &url,
            &transport_session,
            3,
            "place",
            json!({"block": "stone", "pos": [1, 2, 3]}),
        )
        .await;
        assert!(tool_error(&unbound));
        let unbound_subagent = call_tool(
            &client,
            &url,
            &transport_session,
            21,
            BUILDING_SUBAGENT_TOOL,
            json!({
                "prompt": "Build",
                "region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1]}
            }),
        )
        .await;
        assert!(tool_error(&unbound_subagent));
        assert!(result_content(&unbound_subagent).contains("create_build_session"));

        let created = call_tool(
            &client,
            &url,
            &transport_session,
            4,
            "create_build_session",
            json!({}),
        )
        .await;
        assert!(!tool_error(&created));
        let session_reply: Value = serde_json::from_str(result_content(&created)).unwrap();
        let mcp_build_id = session_reply["session_id"].as_str().unwrap().to_owned();
        assert_ne!(mcp_build_id, transport_session);
        #[cfg(feature = "render")]
        {
            let invalid_render = call_tool(
                &client,
                &url,
                &transport_session,
                19,
                "render",
                json!({"width": 10}),
            )
            .await;
            assert!(tool_error(&invalid_render));
        }

        let second_create = call_tool(
            &client,
            &url,
            &transport_session,
            5,
            "create_build_session",
            json!({}),
        )
        .await;
        assert!(!tool_error(&second_create));
        let second_reply: Value = serde_json::from_str(result_content(&second_create)).unwrap();
        assert_ne!(second_reply["session_id"], mcp_build_id.as_str());
        let switched_back = call_tool(
            &client,
            &url,
            &transport_session,
            24,
            "join_session",
            json!({"session_id": mcp_build_id}),
        )
        .await;
        assert!(!tool_error(&switched_back));

        let mcp_build = coordinator.lookup(&mcp_build_id).unwrap();
        let invalid_subagent_args = call_tool(
            &client,
            &url,
            &transport_session,
            22,
            BUILDING_SUBAGENT_TOOL,
            json!({
                "prompt": "Build",
                "region": {"from_pos": [0, 0, 0], "to_pos": [1, 1, 1]},
                "extra": true
            }),
        )
        .await;
        assert!(tool_error(&invalid_subagent_args));
        let out_of_bounds_subagent = call_tool(
            &client,
            &url,
            &transport_session,
            23,
            BUILDING_SUBAGENT_TOOL,
            json!({
                "prompt": "Build",
                "region": {"from_pos": [100, 0, 0], "to_pos": [101, 1, 1]}
            }),
        )
        .await;
        assert!(tool_error(&out_of_bounds_subagent));
        assert!(result_content(&out_of_bounds_subagent).contains("world bounds"));
        let invalid_place = call_tool(
            &client,
            &url,
            &transport_session,
            11,
            "place",
            json!({"block": "stone"}),
        )
        .await;
        assert!(tool_error(&invalid_place) || invalid_place["error"].is_object());
        let failed_edit_continuation = mcp_build.reserve_initialization(true).unwrap();
        drop(failed_edit_continuation);
        assert_eq!(mcp_build.handle().revision().unwrap(), 0);

        let place = call_tool(
            &client,
            &url,
            &transport_session,
            6,
            "place",
            json!({"block": "stone", "pos": [1, 2, 3]}),
        )
        .await;
        assert!(!tool_error(&place));
        assert_eq!(mcp_build.handle().revision().unwrap(), 1);
        assert_eq!(
            mcp_build
                .handle()
                .lock_world()
                .unwrap()
                .composite_at([1, 2, 3]),
            Some("minecraft:stone")
        );

        let reconnected_transport = initialize(&client, &url).await;
        let unknown_session = call_tool(
            &client,
            &url,
            &reconnected_transport,
            12,
            "join_session",
            json!({"session_id": "unknown-build-id"}),
        )
        .await;
        assert!(tool_error(&unknown_session));
        let joined = call_tool(
            &client,
            &url,
            &reconnected_transport,
            7,
            "join_session",
            json!({"session_id": mcp_build_id}),
        )
        .await;
        assert!(!tool_error(&joined));
        let joined_id: Value = serde_json::from_str(result_content(&joined)).unwrap();
        assert_eq!(joined_id["session_id"], mcp_build_id);
        let repeated_join = call_tool(
            &client,
            &url,
            &reconnected_transport,
            13,
            "join_session",
            json!({"session_id": mcp_build_id}),
        )
        .await;
        assert!(!tool_error(&repeated_join));
        let layer_create = call_tool(
            &client,
            &url,
            &transport_session,
            14,
            "layer_create",
            json!({"name": "l1"}),
        )
        .await;
        assert!(!tool_error(&layer_create));
        let layer_select = call_tool(
            &client,
            &url,
            &transport_session,
            15,
            "layer_select",
            json!({"name": "l1"}),
        )
        .await;
        assert!(!tool_error(&layer_select));
        let shared_layers = call_tool(
            &client,
            &url,
            &reconnected_transport,
            16,
            "layer_list",
            json!({}),
        )
        .await;
        let shared_layers: Value = serde_json::from_str(result_content(&shared_layers)).unwrap();
        assert_eq!(shared_layers["active_layer"], "l1");
        let second_client_edit = call_tool(
            &client,
            &url,
            &reconnected_transport,
            17,
            "place",
            json!({"block": "dirt", "pos": [7, 8, 9]}),
        )
        .await;
        assert!(!tool_error(&second_client_edit));
        let shared_undo = call_tool(&client, &url, &transport_session, 18, "undo", json!({})).await;
        assert!(!tool_error(&shared_undo));
        assert_eq!(
            mcp_build
                .handle()
                .lock_world()
                .unwrap()
                .composite_at([7, 8, 9]),
            None
        );

        let another = call_tool(
            &client,
            &url,
            &reconnected_transport,
            8,
            "join_session",
            json!({"session_id": browser_build.id()}),
        )
        .await;
        assert!(!tool_error(&another));
        let another_reply: Value = serde_json::from_str(result_content(&another)).unwrap();
        assert_eq!(another_reply["session_id"], browser_build.id());

        let browser_join_transport = initialize(&client, &url).await;
        let browser_join = call_tool(
            &client,
            &url,
            &browser_join_transport,
            9,
            "join_session",
            json!({"session_id": browser_build.id()}),
        )
        .await;
        assert!(!tool_error(&browser_join));
        let browser_edit = call_tool(
            &client,
            &url,
            &browser_join_transport,
            10,
            "place",
            json!({"block": "dirt", "pos": [4, 5, 6]}),
        )
        .await;
        assert!(!tool_error(&browser_edit));
        assert_eq!(
            browser_build
                .handle()
                .lock_world()
                .unwrap()
                .composite_at([4, 5, 6]),
            Some("minecraft:dirt")
        );
        assert_eq!(
            browser_build
                .handle()
                .lock_world()
                .unwrap()
                .composite_at([1, 2, 3]),
            None
        );

        server.abort();
    }

    #[tokio::test]
    async fn streamable_http_request_limit_is_enforced() {
        let mut config = McpServerConfig::default();
        config.max_request_body_bytes = 128;
        let (url, server) = start_server(test_coordinator(), config).await;
        let response = reqwest::Client::new()
            .post(url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body("x".repeat(129))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
        server.abort();
    }

    #[tokio::test]
    async fn transport_session_capacity_and_idle_reclamation_are_bounded() {
        let manager = BoundedSessionManager::new(1, Duration::from_millis(20));
        let (first_id, first_transport) = manager.create_session().await.unwrap();
        assert!(manager.create_session().await.is_err());
        drop(first_transport);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (second_id, second_transport) = manager.create_session().await.unwrap();
        assert_ne!(first_id, second_id);
        drop(second_transport);
    }

    #[tokio::test]
    async fn concurrent_create_and_join_both_create_or_switch_builds() {
        let coordinator = test_coordinator();
        let target = coordinator.create(World::new()).unwrap();
        let (url, server) = start_server(coordinator.clone(), McpServerConfig::default()).await;
        let client = reqwest::Client::new();
        let transport_session = initialize(&client, &url).await;

        let (created, joined) = tokio::join!(
            call_tool(
                &client,
                &url,
                &transport_session,
                2,
                "create_build_session",
                json!({})
            ),
            call_tool(
                &client,
                &url,
                &transport_session,
                3,
                "join_session",
                json!({"session_id": target.id()})
            )
        );
        assert!(!tool_error(&created));
        assert!(!tool_error(&joined));
        assert_eq!(coordinator.registry().len().unwrap(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn expired_bound_build_returns_a_tool_error() {
        let registry = crate::registry::SessionRegistry::new(SessionRegistryConfig {
            idle_timeout: Duration::from_millis(25),
            max_sessions: 2,
            max_agents_per_session: 1,
        })
        .unwrap();
        let coordinator = ServerCoordinator::with_registry(
            registry,
            std::env::temp_dir().join(format!("blocksmith-mcp-test-{}", uuid::Uuid::new_v4())),
        );
        let (url, server) = start_server(coordinator, McpServerConfig::default()).await;
        let client = reqwest::Client::new();
        let transport_session = initialize(&client, &url).await;
        let created = call_tool(
            &client,
            &url,
            &transport_session,
            2,
            "create_build_session",
            json!({}),
        )
        .await;
        assert!(!tool_error(&created));
        tokio::time::sleep(Duration::from_millis(35)).await;
        let expired_call = call_tool(
            &client,
            &url,
            &transport_session,
            3,
            "place",
            json!({"block": "stone", "pos": [0, 0, 0]}),
        )
        .await;
        assert!(tool_error(&expired_call));
        server.abort();
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_arguments_preserve_defaults_and_enforce_540p_camera_and_schema_bounds() {
        let defaults =
            parse_render_args(&json!({}), DEFAULT_RENDER_WIDTH, DEFAULT_RENDER_HEIGHT).unwrap();
        assert_eq!((defaults.width, defaults.height), (256, 192));
        let maximum = parse_render_args(
            &json!({"width": 960, "height": 540}),
            DEFAULT_RENDER_WIDTH,
            DEFAULT_RENDER_HEIGHT,
        )
        .unwrap();
        assert_eq!((maximum.width, maximum.height), (960, 540));
        assert!(parse_render_args(&json!({"width": 15}), 960, 540).is_err());
        assert!(parse_render_args(&json!({"width": 961, "height": 16}), 960, 540).is_err());
        assert!(parse_render_args(&json!({"width": 16, "height": 541}), 960, 540).is_err());
        assert!(parse_render_args(&json!({"pitch": 90.1}), 960, 540).is_err());
        assert!(parse_render_args(&json!({"x": 2049}), 960, 540).is_err());
        assert!(parse_render_args(&json!({"unknown": true}), 960, 540).is_err());

        let configured =
            parse_render_args(&json!({"width": 320, "height": 200}), 320, 200).unwrap();
        assert_eq!((configured.width, configured.height), (320, 200));
        assert!(parse_render_args(&json!({"width": 321}), 320, 200).is_err());
        assert!(parse_render_args(&json!({"height": 201}), 320, 200).is_err());
    }

    #[cfg(feature = "render")]
    #[test]
    fn configured_render_caps_are_published_in_mcp_tool_schema() {
        let mut policy = ServerPolicy::default();
        policy.tool_max_width = 320;
        policy.tool_max_height = 200;
        let handler = McpHandler::new(
            ServerCoordinator::from_policy(policy).unwrap(),
            &McpServerConfig::default(),
            ToolSurface::Build,
        );
        let render = handler
            .tool_definitions()
            .into_iter()
            .find(|tool| tool.name == "render")
            .unwrap();
        let render = serde_json::to_value(render).unwrap();
        assert!(render["description"].as_str().unwrap().contains("320×200"));
        assert_eq!(render["inputSchema"]["properties"]["width"]["maximum"], 320);
        assert_eq!(
            render["inputSchema"]["properties"]["height"]["maximum"],
            200
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_result_contains_text_and_png_image_content() {
        let arguments = parse_render_args(
            &json!({"width": 16, "height": 16}),
            DEFAULT_RENDER_WIDTH,
            DEFAULT_RENDER_HEIGHT,
        )
        .unwrap();
        let response = render_result(&arguments, vec![1, 2, 3]);
        let response = serde_json::to_value(response).unwrap();
        assert_eq!(response["content"][0]["type"], "text");
        assert_eq!(response["content"][1]["type"], "image");
        assert_eq!(response["content"][1]["mimeType"], "image/png");
        assert_eq!(
            response["content"][1]["data"],
            base64::engine::general_purpose::STANDARD.encode([1, 2, 3])
        );
    }
}
