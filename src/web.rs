//! Loopback-only browser front end for the build harness.

use crate::io::HarnessIo;
use crate::session::{build_agent, fresh_world, run_session, SessionConfig, SessionError};
use crate::tools::SharedWorld;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use minecraft_render::{block_rgb, render_to_png, CameraSpec, RenderScene};
use rig::providers::openai::OpenAIConfig;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock};

const MAX_PROMPT_BYTES: usize = 4_000;
const MAX_QUEUED_DIRECTIONS: usize = 16;
const MAX_EVENTS: usize = 300;
const MAX_RENDER_PIXELS: u64 = 786_432;

#[derive(Clone)]
struct WebState(Arc<WebInner>);

struct WebInner {
    world: RwLock<SharedWorld>,
    io: Arc<WebIo>,
    control: AsyncMutex<RunControl>,
    render_lock: AsyncMutex<()>,
    output_path: PathBuf,
    output_string: String,
    schematics_dir: String,
    model_name: String,
    max_turns: usize,
    max_rounds: usize,
}

#[derive(Default)]
struct RunControl {
    active: bool,
}

#[derive(Clone, Serialize)]
struct UiEvent {
    id: u64,
    kind: String,
    message: String,
}

#[derive(Clone)]
struct UiData {
    phase: String,
    error: Option<String>,
    revision: u64,
    next_event_id: u64,
    events: VecDeque<UiEvent>,
}

impl Default for UiData {
    fn default() -> Self {
        Self {
            phase: "idle".to_string(),
            error: None,
            revision: 0,
            next_event_id: 1,
            events: VecDeque::new(),
        }
    }
}

struct WebIo {
    data: Mutex<UiData>,
    directions: Mutex<VecDeque<String>>,
    export_signal: Mutex<Option<Arc<Notify>>>,
}

impl WebIo {
    fn new() -> Self {
        Self {
            data: Mutex::new(UiData::default()),
            directions: Mutex::new(VecDeque::new()),
            export_signal: Mutex::new(None),
        }
    }

    fn reset(&self) {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let revision = data.revision.saturating_add(1);
        *data = UiData {
            revision,
            ..UiData::default()
        };
        drop(data);
        self.directions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        *self
            .export_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn begin_run(&self) -> Arc<Notify> {
        let signal = Arc::new(Notify::new());
        *self
            .export_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(signal.clone());
        signal
    }

    fn record(&self, kind: &str, message: impl AsRef<str>, changes_world: bool) {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let message: String = message.as_ref().chars().take(12_000).collect();
        let id = data.next_event_id;
        data.next_event_id += 1;
        data.events.push_back(UiEvent {
            id,
            kind: kind.to_string(),
            message,
        });
        while data.events.len() > MAX_EVENTS {
            data.events.pop_front();
        }
        if changes_world {
            data.revision = data.revision.saturating_add(1);
        }
    }

    fn set_phase(&self, phase: &str, error: Option<String>) {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        data.phase = phase.to_string();
        data.error = error;
    }

    fn snapshot(&self) -> UiData {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn enqueue_direction(&self, direction: String) -> bool {
        let mut directions = self
            .directions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if directions.len() >= MAX_QUEUED_DIRECTIONS {
            return false;
        }
        directions.push_back(direction);
        true
    }
}

fn is_successful_export(tool: &str, result: &serde_json::Value) -> bool {
    tool == "export_litematic"
        && result
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| !path.is_empty())
        && result.get("error").is_none()
}

impl HarnessIo for WebIo {
    fn on_tool_call(&self, tool: &str, args: &serde_json::Value) {
        self.record("tool", format!("{tool}({args})"), false);
    }

    fn on_tool_result(&self, tool: &str, result: &serde_json::Value) {
        self.record("result", format!("{tool}: {result}"), true);
        if is_successful_export(tool, result) {
            if let Some(signal) = self
                .export_signal
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
            {
                signal.notify_one();
            }
        }
    }

    fn on_assistant_text(&self, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            self.record("assistant", text, false);
        }
    }

    fn read_line(&self, _prompt: &str) -> Option<String> {
        Some(
            self.directions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .unwrap_or_default(),
        )
    }
}

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

#[derive(Deserialize)]
struct PromptRequest {
    prompt: String,
}

#[derive(Serialize)]
struct PromptResponse {
    started: bool,
    queued: bool,
    message: &'static str,
}

#[derive(Clone, Copy, Deserialize)]
struct RenderQuery {
    x: i32,
    y: i32,
    z: i32,
    yaw: f64,
    pitch: f64,
    width: u32,
    height: u32,
}

#[derive(Serialize)]
struct StateResponse {
    phase: String,
    running: bool,
    completed: bool,
    download_ready: bool,
    error: Option<String>,
    block_count: usize,
    revision: u64,
    events: Vec<UiEvent>,
}

#[derive(Serialize)]
struct SceneVoxel {
    pos: [i32; 3],
    color: [u8; 3],
}

#[derive(Serialize)]
struct SceneResponse {
    revision: u64,
    voxels: Vec<SceneVoxel>,
}

/// Start the browser interface on `127.0.0.1:8080` (or `WEB_PORT`).
pub async fn serve(
    output_path: String,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
) -> Result<(), String> {
    let model_name = std::env::var("MODEL")
        .ok()
        .filter(|model| !model.trim().is_empty())
        .ok_or("MODEL environment variable is not set (see LOCAL_ENVIRONMENT.md / .env)")?;
    OpenAIConfig::from_env().map_err(|error| {
        format!("OpenAI configuration error ({error}); set OPENAI_BASE_URL and OPENAI_API_KEY")
    })?;

    let port = match std::env::var("WEB_PORT") {
        Ok(value) => value
            .parse::<u16>()
            .map_err(|_| "WEB_PORT must be a valid port number".to_string())?,
        Err(_) => 8080,
    };
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let io = Arc::new(WebIo::new());
    let state = WebState(Arc::new(WebInner {
        world: RwLock::new(fresh_world(&schematics_dir)),
        io,
        control: AsyncMutex::new(RunControl::default()),
        render_lock: AsyncMutex::new(()),
        output_path: PathBuf::from(&output_path),
        output_string: output_path,
        schematics_dir,
        model_name,
        max_turns,
        max_rounds,
    }));

    let app = Router::new()
        .route("/", get(index))
        .route("/app.css", get(stylesheet))
        .route("/app.js", get(script))
        .route("/api/state", get(state_handler))
        .route("/api/scene", get(scene_handler))
        .route("/api/prompt", post(prompt_handler))
        .route("/api/render.png", get(render_handler))
        .route("/api/download", get(download_handler))
        .with_state(state);

    let listener = TcpListener::bind(address)
        .await
        .map_err(|error| format!("cannot bind web UI to {address}: {error}"))?;
    println!("Minecraft Build Harness UI: http://{address}/");
    axum::serve(listener, app)
        .await
        .map_err(|error| format!("web server failed: {error}"))
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../web/app.css"),
    )
}

async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../web/app.js"),
    )
}

fn validate_prompt(prompt: &str) -> Result<String, String> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err("prompt must not be empty".to_string());
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(format!("prompt must be at most {MAX_PROMPT_BYTES} bytes"));
    }
    Ok(prompt.to_string())
}

fn validate_render_query(query: RenderQuery) -> Result<(CameraSpec, u32, u32), String> {
    if !(-2048..=2048).contains(&query.x)
        || !(-2048..=2048).contains(&query.y)
        || !(-2048..=2048).contains(&query.z)
    {
        return Err("camera coordinates must be within [-2048, 2048]".to_string());
    }
    if !(16..=1024).contains(&query.width) || !(16..=1024).contains(&query.height) {
        return Err("render width and height must each be within 16..=1024".to_string());
    }
    if u64::from(query.width) * u64::from(query.height) > MAX_RENDER_PIXELS {
        return Err(format!(
            "render size may not exceed {MAX_RENDER_PIXELS} pixels"
        ));
    }
    let camera = CameraSpec::new([query.x, query.y, query.z], query.yaw, query.pitch);
    camera.validate()?;
    Ok((camera, query.width, query.height))
}

fn snapshot_scene(world: &SharedWorld) -> RenderScene {
    let world = world.lock().unwrap_or_else(PoisonError::into_inner);
    RenderScene::from_map(&world.composite())
}

fn snapshot_voxels(world: &SharedWorld, revision: u64) -> SceneResponse {
    let scene = snapshot_scene(world);
    SceneResponse {
        revision,
        voxels: scene
            .voxels
            .into_iter()
            .map(|voxel| SceneVoxel {
                pos: voxel.pos,
                color: block_rgb(&voxel.block),
            })
            .collect(),
    }
}

fn exported_path(world: &SharedWorld) -> Option<PathBuf> {
    world
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .exported_path()
        .map(Path::to_path_buf)
}

fn paths_match(exported: &Path, configured: &Path) -> bool {
    exported == configured
        || (exported.exists()
            && configured.exists()
            && std::fs::canonicalize(exported).ok() == std::fs::canonicalize(configured).ok())
}

fn download_ready(
    phase: &str,
    exported: Option<&Path>,
    configured: &Path,
    file_exists: bool,
) -> bool {
    phase == "completed"
        && file_exists
        && exported.is_some_and(|path| paths_match(path, configured))
}

async fn state_handler(State(state): State<WebState>) -> Json<StateResponse> {
    let data = state.0.io.snapshot();
    let world = state.0.world.read().await.clone();
    let (block_count, exported) = {
        let world = world.lock().unwrap_or_else(PoisonError::into_inner);
        (
            world.composite().len(),
            world.exported_path().map(Path::to_path_buf),
        )
    };
    let ready = download_ready(
        &data.phase,
        exported.as_deref(),
        &state.0.output_path,
        state.0.output_path.is_file(),
    );
    Json(StateResponse {
        running: data.phase == "running",
        completed: data.phase == "completed",
        phase: data.phase,
        download_ready: ready,
        error: data.error,
        block_count,
        revision: data.revision,
        events: data.events.into_iter().collect(),
    })
}

async fn scene_handler(State(state): State<WebState>) -> Json<SceneResponse> {
    let revision = state.0.io.snapshot().revision;
    let world = state.0.world.read().await.clone();
    Json(snapshot_voxels(&world, revision))
}

async fn prompt_handler(
    State(state): State<WebState>,
    Json(request): Json<PromptRequest>,
) -> Result<Json<PromptResponse>, ApiError> {
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let mut control = state.0.control.lock().await;
    if control.active {
        if !state.0.io.enqueue_direction(prompt.clone()) {
            return Err(ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "the direction queue is full; wait for another agent round".to_string(),
            ));
        }
        state.0.io.record("user", prompt, false);
        return Ok(Json(PromptResponse {
            started: false,
            queued: true,
            message: "Direction queued for the next agent round.",
        }));
    }

    let provider = OpenAIConfig::from_env()
        .map_err(|error| ApiError(StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?
        .client();
    let world = fresh_world(&state.0.schematics_dir);
    let io: Arc<dyn HarnessIo> = state.0.io.clone();
    let agent = build_agent(
        provider.chat(&state.0.model_name),
        &world,
        &io,
        &state.0.output_string,
        &state.0.schematics_dir,
    );
    let config = SessionConfig {
        initial_prompt: prompt.clone(),
        interactive: true,
        max_turns: state.0.max_turns,
        max_rounds: state.0.max_rounds,
        export_path: state.0.output_string.clone(),
    };

    *state.0.world.write().await = world.clone();
    state.0.io.reset();
    let export_signal = state.0.io.begin_run();
    state.0.io.set_phase("running", None);
    state.0.io.record("user", prompt, false);
    control.active = true;
    let inner = state.0.clone();
    tokio::spawn(async move {
        let result = tokio::select! {
            result = run_session(&agent, &world, io.as_ref(), &config) => result,
            _ = export_signal.notified() => exported_path(&world).ok_or_else(|| {
                SessionError("export_litematic succeeded without recording its path".to_string())
            }),
        };
        let exported = exported_path(&world);
        let (phase, error) = match result {
            Ok(path)
                if path.is_file()
                    && paths_match(&path, &inner.output_path)
                    && exported
                        .as_deref()
                        .is_some_and(|recorded| paths_match(recorded, &inner.output_path)) =>
            {
                ("completed", None)
            }
            Ok(path) => (
                "error",
                Some(format!(
                    "The agent exported {} instead of the configured output {}; download is disabled.",
                    path.display(),
                    inner.output_path.display()
                )),
            ),
            Err(error) => ("error", Some(error.to_string())),
        };
        let mut control = inner.control.lock().await;
        inner.io.set_phase(phase, error.clone());
        if let Some(message) = error {
            inner.io.record("error", message, false);
        }
        control.active = false;
    });

    Ok(Json(PromptResponse {
        started: true,
        queued: false,
        message: "Build started.",
    }))
}

async fn render_handler(
    State(state): State<WebState>,
    Query(query): Query<RenderQuery>,
) -> Result<Response, ApiError> {
    let (camera, width, height) =
        validate_render_query(query).map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let _render_guard = state.0.render_lock.lock().await;
    let world = state.0.world.read().await.clone();
    let scene = snapshot_scene(&world);
    let png = tokio::task::spawn_blocking(move || render_to_png(&scene, &camera, width, height))
        .await
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map_err(|error| ApiError(StatusCode::SERVICE_UNAVAILABLE, error))?;
    let mut response = png.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn download_handler(State(state): State<WebState>) -> Result<Response, ApiError> {
    let data = state.0.io.snapshot();
    let world = state.0.world.read().await.clone();
    let exported = exported_path(&world);
    if !download_ready(
        &data.phase,
        exported.as_deref(),
        &state.0.output_path,
        state.0.output_path.is_file(),
    ) {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "no completed schematic is available for download".to_string(),
        ));
    }
    let bytes = tokio::fs::read(&state.0.output_path)
        .await
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let mut response = bytes.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"build.litematic\""),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::World;

    #[test]
    fn prompt_validation_trims_and_rejects_empty_or_oversized_input() {
        assert_eq!(
            validate_prompt("  build a tower  ").unwrap(),
            "build a tower"
        );
        assert!(validate_prompt(" \n ").is_err());
        assert!(validate_prompt(&"x".repeat(MAX_PROMPT_BYTES + 1)).is_err());
    }

    #[test]
    fn camera_validation_checks_orientation_bounds_and_pixel_budget() {
        let valid = RenderQuery {
            x: 1,
            y: 2,
            z: 3,
            yaw: 40.0,
            pitch: -30.0,
            width: 512,
            height: 512,
        };
        assert!(validate_render_query(valid).is_ok());
        assert!(validate_render_query(RenderQuery {
            pitch: 91.0,
            ..valid
        })
        .is_err());
        assert!(validate_render_query(RenderQuery { x: 2049, ..valid }).is_err());
        assert!(validate_render_query(RenderQuery {
            width: 1024,
            height: 768,
            ..valid
        })
        .is_ok());
        assert!(validate_render_query(RenderQuery {
            width: 1024,
            height: 769,
            ..valid
        })
        .is_err());
        assert!(validate_render_query(RenderQuery {
            width: 1024,
            height: 1024,
            ..valid
        })
        .is_err());
    }

    #[test]
    fn queued_directions_are_consumed_once_then_auto_continue() {
        let io = WebIo::new();
        assert!(io.enqueue_direction("add a doorway".to_string()));
        assert_eq!(io.read_line(""), Some("add a doorway".to_string()));
        assert_eq!(io.read_line(""), Some(String::new()));
    }

    #[test]
    fn direction_queue_is_bounded_and_preserves_order() {
        let io = WebIo::new();
        for index in 0..MAX_QUEUED_DIRECTIONS {
            assert!(io.enqueue_direction(index.to_string()));
        }
        assert!(!io.enqueue_direction("overflow".to_string()));
        for index in 0..MAX_QUEUED_DIRECTIONS {
            assert_eq!(io.read_line(""), Some(index.to_string()));
        }
    }

    #[test]
    fn reset_discards_previous_run_but_keeps_revision_monotonic() {
        let io = WebIo::new();
        io.set_phase("error", Some("previous failure".to_string()));
        io.record("user", "previous prompt", true);
        io.enqueue_direction("stale direction".to_string());
        io.begin_run();

        io.reset();

        let data = io.snapshot();
        assert_eq!(data.phase, "idle");
        assert!(data.error.is_none());
        assert_eq!(data.revision, 2);
        io.record("result", "next run", true);
        assert_eq!(io.snapshot().revision, 3);
        assert!(data.events.is_empty());
        assert_eq!(io.read_line(""), Some(String::new()));
        assert!(io
            .export_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none());
    }

    #[test]
    fn world_snapshot_contains_composite_blocks() {
        let mut world = World::new();
        world.place("stone", [3, 4, 5]).unwrap();
        let world = crate::tools::shared_world(world);
        let scene = snapshot_scene(&world);
        assert_eq!(scene.len(), 1);
        assert_eq!(scene.bounds(), Some([[3, 4, 5], [3, 4, 5]]));
        let response = snapshot_voxels(&world, 8);
        assert_eq!(response.revision, 8);
        assert_eq!(response.voxels.len(), 1);
        assert_eq!(response.voxels[0].pos, [3, 4, 5]);
        assert_eq!(response.voxels[0].color, [125, 125, 125]);
    }

    #[test]
    fn download_is_available_only_for_completed_configured_export() {
        let configured = Path::new("build.litematic");
        assert!(download_ready(
            "completed",
            Some(configured),
            configured,
            true
        ));
        assert!(!download_ready(
            "running",
            Some(configured),
            configured,
            true
        ));
        assert!(!download_ready(
            "completed",
            Some(Path::new("other.litematic")),
            configured,
            true
        ));
        assert!(!download_ready(
            "completed",
            Some(configured),
            configured,
            false
        ));
    }

    #[test]
    fn only_a_successful_schematic_export_signals_completion() {
        assert!(is_successful_export(
            "export_litematic",
            &json!({"path": "build.litematic"})
        ));
        assert!(!is_successful_export(
            "export_litematic",
            &json!({"error": "invalid path"})
        ));
        assert!(!is_successful_export(
            "place",
            &json!({"path": "build.litematic"})
        ));
        assert!(!is_successful_export("export_litematic", &json!({})));
    }

    #[tokio::test]
    async fn successful_export_notifies_the_run_completion_waiter() {
        let io = WebIo::new();
        let signal = io.begin_run();
        io.on_tool_result("export_litematic", &json!({"path": "build.litematic"}));
        signal.notified().await;
    }

    #[test]
    fn ui_phase_and_event_revision_track_run_progress() {
        let io = WebIo::new();
        io.set_phase("running", None);
        io.on_tool_result("place", &json!({"blocks_added": 1}));
        let data = io.snapshot();
        assert_eq!(data.phase, "running");
        assert_eq!(data.revision, 1);
        assert_eq!(data.events.len(), 1);
        io.set_phase("completed", None);
        assert_eq!(io.snapshot().phase, "completed");
    }
}
