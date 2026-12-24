//! Loopback-only browser front end for the build harness.

use crate::io::{HarnessIo, IoFuture, SessionCancellation, UsageTotals};
use crate::litematic_io::{SnapshotLayout, write_litematic_bytes};
use crate::openrouter::OpenRouterCatalog;
#[cfg(test)]
use crate::session::build_agent_with_settings;
use crate::session::{
    SessionConfig, SessionError, ThinkingEffort, build_agent_with_settings_and_image_input,
    fresh_world, run_session,
};
use crate::tools::SharedWorld;
use crate::world::{AffectedPosition, AffectedPositions, World};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use blocksmith_render::{
    CameraSpec, RenderScene, ResourcePack, block_rgb, render_to_png_with_pack,
};
use rig::catalog::{Catalog, Sampling};
use rig::providers::openai::{OpenAI, OpenAIConfig};
use rig::providers::registry::ProviderId;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock, oneshot};

const MAX_PROMPT_BYTES: usize = 4_000;
const MAX_QUEUED_DIRECTIONS: usize = 16;
const MAX_EVENTS: usize = 300;
const MAX_EVENT_MESSAGE_CHARS: usize = 12_000;
const MAX_AFFECTED_PER_EVENT: usize = 16_384;
const MAX_AFFECTED_TOTAL: usize = 131_072;
const MAX_RENDER_PIXELS: u64 = 786_432;
const MAX_RESOURCE_PACK_BYTES: u64 = 64 * 1024 * 1024;
const MAX_COMPLETION_SCHEMATIC_BYTES: usize = 16 * 1024 * 1024;
const MAX_COMPLETION_BODY_BYTES: usize =
    MAX_COMPLETION_SCHEMATIC_BYTES + MAX_PROMPT_BYTES + 64 * 1024;
const COMPLETION_IMAGE_WIDTH: u32 = 1024;
const COMPLETION_IMAGE_HEIGHT: u32 = 768;
const CAMERA_VERTICAL_FOV_RADIANS: f64 = std::f64::consts::FRAC_PI_4;
const MAX_MODEL_ID_CHARS: usize = 256;
const MAX_MODEL_ENTRIES_TO_SCAN: usize = 10_000;
const MAX_MODEL_CHOICES: usize = 500;
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(8);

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
    openrouter_catalog: Option<OpenRouterCatalog>,
    max_turns: usize,
    max_rounds: usize,
}

struct DefaultResourcePack {
    name: String,
    bytes: Arc<[u8]>,
    pack: Arc<ResourcePack>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    affected: Option<AffectedSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    part: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discarded: Option<bool>,
    #[serde(skip)]
    positions: Option<Arc<Vec<AffectedPosition>>>,
}

#[derive(Clone, Serialize)]
struct AffectedSummary {
    layer: String,
    total: usize,
    retained: usize,
    truncated: bool,
    available: bool,
}

#[derive(Clone)]
struct UiData {
    phase: String,
    error: Option<String>,
    feedback_question: Option<String>,
    revision: u64,
    usage: UsageTotals,
    next_event_id: u64,
    events: VecDeque<UiEvent>,
}

impl Default for UiData {
    fn default() -> Self {
        Self {
            phase: "idle".to_string(),
            error: None,
            feedback_question: None,
            revision: 0,
            usage: UsageTotals::default(),
            next_event_id: 1,
            events: VecDeque::new(),
        }
    }
}

struct WebIo {
    data: Mutex<UiData>,
    directions: Mutex<VecDeque<String>>,
    feedback: Mutex<Option<PendingFeedback>>,
    next_feedback_id: AtomicU64,
    cancellation: SessionCancellation,
    export_signal: Mutex<Option<Arc<Notify>>>,
    resource_pack: Mutex<Option<DefaultResourcePack>>,
    pack_revision: AtomicU64,
}

struct PendingFeedback {
    id: u64,
    sender: oneshot::Sender<String>,
}

struct FeedbackRegistration<'a> {
    io: &'a WebIo,
    id: u64,
}

impl Drop for FeedbackRegistration<'_> {
    fn drop(&mut self) {
        let mut feedback = self
            .io
            .feedback
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if feedback
            .as_ref()
            .is_some_and(|pending| pending.id == self.id)
        {
            feedback.take();
            self.io
                .data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .feedback_question = None;
        }
    }
}

enum PromptDisposition {
    Feedback,
    Queued,
    Full,
}

impl WebIo {
    fn new() -> Self {
        Self {
            data: Mutex::new(UiData::default()),
            directions: Mutex::new(VecDeque::new()),
            feedback: Mutex::new(None),
            next_feedback_id: AtomicU64::new(1),
            cancellation: SessionCancellation::default(),
            export_signal: Mutex::new(None),
            resource_pack: Mutex::new(None),
            pack_revision: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        let mut feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
        feedback.take();
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let revision = data.revision.saturating_add(1);
        let next_event_id = data.next_event_id;
        *data = UiData {
            revision,
            next_event_id,
            ..UiData::default()
        };
        drop(data);
        drop(feedback);
        self.cancellation.reset();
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
        self.record_with_positions(kind, message, changes_world, None);
    }

    fn record_with_positions(
        &self,
        kind: &str,
        message: impl AsRef<str>,
        changes_world: bool,
        affected: Option<AffectedPositions>,
    ) {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let message: String = message
            .as_ref()
            .chars()
            .take(MAX_EVENT_MESSAGE_CHARS)
            .collect();
        let id = data.next_event_id;
        data.next_event_id += 1;
        let (summary, positions) = match affected {
            Some(affected) => {
                let retained = affected.positions.len();
                (
                    Some(AffectedSummary {
                        layer: affected.layer,
                        total: affected.total,
                        retained,
                        truncated: retained < affected.total,
                        available: true,
                    }),
                    Some(Arc::new(affected.positions)),
                )
            }
            None => (None, None),
        };
        data.events.push_back(UiEvent {
            id,
            kind: kind.to_string(),
            message,
            affected: summary,
            turn: None,
            part: None,
            discarded: None,
            positions,
        });
        while data.events.len() > MAX_EVENTS {
            data.events.pop_front();
        }
        let mut retained: usize = data
            .events
            .iter()
            .filter_map(|event| event.positions.as_ref())
            .map(|positions| positions.len())
            .sum();
        for event in &mut data.events {
            if retained <= MAX_AFFECTED_TOTAL {
                break;
            }
            if let Some(positions) = event.positions.take() {
                retained -= positions.len();
                if let Some(summary) = &mut event.affected {
                    summary.available = false;
                }
            }
        }
        if changes_world {
            data.revision = data.revision.saturating_add(1);
        }
    }

    fn record_reasoning(&self, turn: u64, part: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(event) = data.events.iter_mut().find(|event| {
            event.kind == "thinking" && event.turn == Some(turn) && event.part == Some(part)
        }) {
            let remaining = MAX_EVENT_MESSAGE_CHARS.saturating_sub(event.message.chars().count());
            event.message.extend(text.chars().take(remaining));
            return;
        }

        let id = data.next_event_id;
        data.next_event_id += 1;
        data.events.push_back(UiEvent {
            id,
            kind: "thinking".to_string(),
            message: text.chars().take(MAX_EVENT_MESSAGE_CHARS).collect(),
            affected: None,
            turn: Some(turn),
            part: Some(part),
            discarded: Some(false),
            positions: None,
        });
        while data.events.len() > MAX_EVENTS {
            data.events.pop_front();
        }
    }

    fn discard_reasoning(&self, turn: u64) {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        for event in &mut data.events {
            if event.kind == "thinking" && event.turn == Some(turn) {
                event.discarded = Some(true);
            }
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

    fn submit_prompt(&self, prompt: String) -> PromptDisposition {
        let mut feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = feedback.take() {
            if pending.sender.send(prompt.clone()).is_ok() {
                self.data
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .feedback_question = None;
                drop(feedback);
                self.record("user", prompt, false);
                return PromptDisposition::Feedback;
            }
            self.data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .feedback_question = None;
        }

        let mut directions = self
            .directions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if directions.len() >= MAX_QUEUED_DIRECTIONS {
            return PromptDisposition::Full;
        }
        directions.push_back(prompt.clone());
        drop(directions);
        drop(feedback);
        self.record("user", prompt, false);
        PromptDisposition::Queued
    }

    fn request_feedback<'a>(&'a self, question: &str) -> IoFuture<'a, Option<String>> {
        let id = self.next_feedback_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        {
            let mut feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
            if feedback.is_some() {
                return Box::pin(async { None });
            }
            self.data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .feedback_question = Some(question.to_string());
            *feedback = Some(PendingFeedback { id, sender });
        }
        let registration = FeedbackRegistration { io: self, id };
        Box::pin(async move {
            let _registration = registration;
            receiver.await.ok()
        })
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
    fn resource_pack(&self) -> Option<Arc<ResourcePack>> {
        self.resource_pack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|pack| pack.pack.clone())
    }
    fn on_tool_call(&self, tool: &str, args: &serde_json::Value) {
        self.record("tool", format!("{tool}({args})"), false);
    }

    fn on_tool_result(&self, tool: &str, result: &serde_json::Value) {
        self.on_tool_result_with_positions(tool, result, None);
    }

    fn affected_positions_limit(&self) -> Option<usize> {
        Some(MAX_AFFECTED_PER_EVENT)
    }

    fn on_tool_result_with_positions(
        &self,
        tool: &str,
        result: &serde_json::Value,
        affected: Option<AffectedPositions>,
    ) {
        self.record_with_positions("result", format!("{tool}: {result}"), true, affected);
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

    fn on_reasoning_update(&self, turn: u64, part: usize, text: &str) {
        self.record_reasoning(turn, part, text);
    }

    fn on_reasoning_discard(&self, turn: u64) {
        self.discard_reasoning(turn);
    }

    fn on_completion_usage(&self, usage: &rig::completion::Usage) {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .usage
            .record(*usage);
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

    fn request_feedback(&self, question: &str) -> IoFuture<'_, Option<String>> {
        WebIo::request_feedback(self, question)
    }

    fn cancel_session(&self) {
        self.cancellation.cancel();
    }

    fn session_cancelled(&self) -> IoFuture<'_, ()> {
        self.cancellation.cancelled()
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
    #[serde(default)]
    thinking_effort: ThinkingEffort,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    temperature: Option<f64>,
}

struct CompletionRequest {
    prompt: String,
    thinking_effort: ThinkingEffort,
    model: Option<String>,
    temperature: Option<f64>,
    schematic: Vec<u8>,
}

#[derive(Serialize)]
struct PromptResponse {
    started: bool,
    queued: bool,
    message: &'static str,
}

#[derive(Serialize)]
struct ModelsResponse {
    configured_model: String,
    models: Vec<ModelChoice>,
    error: Option<String>,
}

#[derive(Serialize)]
struct ModelChoice {
    id: String,
    name: String,
}

#[derive(Default, Deserialize)]
struct ModelCapabilitiesQuery {
    model: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SamplingSupport {
    Any,
    ReasoningOff,
    Never,
    Unknown,
}

#[derive(Serialize)]
struct ModelCapabilitiesResponse {
    model: String,
    sampling: SamplingSupport,
    default_temperature: Option<f64>,
    image_input: Option<bool>,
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
    feedback_question: Option<String>,
    block_count: usize,
    revision: u64,
    pack_revision: u64,
    usage: UsageTotals,
    events: Vec<UiEvent>,
}

#[derive(Debug, Serialize)]
struct StopResponse {
    stopping: bool,
    message: &'static str,
}

#[derive(Serialize)]
struct SceneVoxel {
    pos: [i32; 3],
    block: String,
    color: [u8; 3],
}

#[derive(Serialize)]
struct SceneResponse {
    revision: u64,
    voxels: Vec<SceneVoxel>,
}

#[derive(Serialize)]
struct SchematicPreviewResponse {
    bounds: [[i32; 3]; 2],
    voxels: Vec<SceneVoxel>,
}

/// Start the browser interface on `127.0.0.1:8080` (or `WEB_PORT`).
pub async fn serve(
    output_path: String,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
) -> Result<(), String> {
    let resource_pack_path = std::env::var_os("DEFAULT_RESOURCE_PACK")
        .or_else(|| std::env::var_os("WEB_RESOURCE_PACK"))
        .map(PathBuf::from);
    serve_with_resource_pack(
        output_path,
        schematics_dir,
        max_turns,
        max_rounds,
        resource_pack_path,
    )
    .await
}

/// Start the browser interface with an optional configured resource pack.
pub async fn serve_with_resource_pack(
    output_path: String,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
    resource_pack_path: Option<PathBuf>,
) -> Result<(), String> {
    let model_name = std::env::var("MODEL")
        .ok()
        .filter(|model| !model.trim().is_empty())
        .ok_or("MODEL environment variable is not set (see LOCAL_ENVIRONMENT.md / .env)")?;
    OpenAIConfig::from_env().map_err(|error| {
        format!("OpenAI configuration error ({error}); set OPENAI_BASE_URL and OPENAI_API_KEY")
    })?;
    let base_url = std::env::var("OPENAI_BASE_URL").unwrap_or_default();
    let api_key = std::env::var("OPENAI_API_KEY").ok();
    let openrouter_catalog =
        OpenRouterCatalog::load_if_openrouter(&base_url, api_key.as_deref()).await;

    let port = match std::env::var("WEB_PORT") {
        Ok(value) => value
            .parse::<u16>()
            .map_err(|_| "WEB_PORT must be a valid port number".to_string())?,
        Err(_) => 8080,
    };
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let default_resource_pack = resource_pack_path
        .as_deref()
        .map(read_default_resource_pack)
        .transpose()?;
    let io = Arc::new(WebIo::new());
    *io.resource_pack
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = default_resource_pack;
    let state = WebState(Arc::new(WebInner {
        world: RwLock::new(fresh_world(&schematics_dir)),
        io,
        control: AsyncMutex::new(RunControl::default()),
        render_lock: AsyncMutex::new(()),
        output_path: PathBuf::from(&output_path),
        output_string: output_path,
        schematics_dir,
        model_name,
        openrouter_catalog,
        max_turns,
        max_rounds,
    }));

    let app = Router::new()
        .route("/", get(index))
        .route("/app.css", get(stylesheet))
        .route("/app.js", get(script))
        .route("/api/state", get(state_handler))
        .route("/api/models", get(models_handler))
        .route("/api/model-capabilities", get(model_capabilities_handler))
        .route("/api/events/{id}/affected", get(affected_handler))
        .route("/api/scene", get(scene_handler))
        .route(
            "/api/schematic-preview",
            post(schematic_preview_handler)
                .layer(DefaultBodyLimit::max(MAX_COMPLETION_SCHEMATIC_BYTES)),
        )
        .route(
            "/api/resource-pack",
            get(default_resource_pack_handler)
                .post(upload_resource_pack)
                .delete(clear_resource_pack)
                .layer(DefaultBodyLimit::max(MAX_RESOURCE_PACK_BYTES as usize)),
        )
        .route("/renderer/minecraft_render.js", get(renderer_script))
        .route("/renderer/minecraft_render_bg.wasm", get(renderer_wasm))
        .route("/api/prompt", post(prompt_handler))
        .route(
            "/api/completion",
            post(completion_handler).layer(DefaultBodyLimit::max(MAX_COMPLETION_BODY_BYTES)),
        )
        .route("/api/stop", post(stop_handler))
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

async fn default_resource_pack_handler(
    State(state): State<WebState>,
) -> Result<Response, ApiError> {
    let pack = state
        .0
        .io
        .resource_pack
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    default_resource_pack_response(pack.as_ref())
}

async fn upload_resource_pack(
    State(state): State<WebState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some("application/octet-stream")
    {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/octet-stream".to_string(),
        ));
    }
    let pack = tokio::task::spawn_blocking(move || {
        default_resource_pack_from_bytes("resource-pack.zip".to_string(), body.to_vec())
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e))?;
    *state
        .0
        .io
        .resource_pack
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(pack);
    state.0.io.pack_revision.fetch_add(1, Ordering::SeqCst);
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_resource_pack(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    require_web_request_header(&headers)?;
    *state
        .0
        .io
        .resource_pack
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    state.0.io.pack_revision.fetch_add(1, Ordering::SeqCst);
    Ok(StatusCode::NO_CONTENT)
}

fn require_web_request_header(headers: &HeaderMap) -> Result<(), ApiError> {
    if headers
        .get("x-requested-with")
        .and_then(|value| value.to_str().ok())
        != Some("MinecraftBuildHarness")
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "missing request header".to_string(),
        ));
    }
    Ok(())
}

async fn renderer_script() -> Result<Response, ApiError> {
    renderer_artifact("minecraft_render.js", "text/javascript; charset=utf-8").await
}

async fn renderer_wasm() -> Result<Response, ApiError> {
    renderer_artifact("minecraft_render_bg.wasm", "application/wasm").await
}

async fn renderer_artifact(name: &str, content_type: &'static str) -> Result<Response, ApiError> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("web")
        .join("renderer")
        .join(name);
    let bytes = tokio::fs::read(path).await.map_err(|_| {
        ApiError(
            StatusCode::NOT_FOUND,
            "browser renderer not built; see README for WASM build instructions".to_string(),
        )
    })?;
    Ok(([(header::CONTENT_TYPE, content_type)], bytes).into_response())
}

fn read_default_resource_pack(path: &Path) -> Result<DefaultResourcePack, String> {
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
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(safe_resource_pack_name)
        .unwrap_or_else(|| "resource-pack.zip".to_string());
    default_resource_pack_from_bytes(name, bytes)
}

fn default_resource_pack_from_bytes(
    name: String,
    bytes: Vec<u8>,
) -> Result<DefaultResourcePack, String> {
    if bytes.len() as u64 > MAX_RESOURCE_PACK_BYTES {
        return Err(format!(
            "resource pack exceeds the {MAX_RESOURCE_PACK_BYTES}-byte limit"
        ));
    }
    let pack = ResourcePack::from_zip(&bytes)?;
    Ok(DefaultResourcePack {
        name: safe_resource_pack_name(&name),
        bytes: Arc::from(bytes),
        pack: Arc::new(pack),
    })
}

fn safe_resource_pack_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || ".-_".contains(*character))
        .take(100)
        .collect();
    if safe.is_empty() {
        "resource-pack.zip".to_string()
    } else {
        safe
    }
}

fn default_resource_pack_response(
    pack: Option<&DefaultResourcePack>,
) -> Result<Response, ApiError> {
    let pack = pack.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "no server-default resource pack is configured".to_string(),
        )
    })?;
    let mut response = pack.bytes.to_vec().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"resource-pack.zip\""),
    );
    response.headers_mut().insert(
        "x-resource-pack-name",
        HeaderValue::from_str(&pack.name)
            .unwrap_or_else(|_| HeaderValue::from_static("resource-pack.zip")),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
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

fn validate_model_id(model: Option<String>) -> Result<Option<String>, String> {
    let Some(model) = model else {
        return Ok(None);
    };
    let model = model.trim();
    if model.is_empty() {
        return Ok(None);
    }
    if model.chars().count() > MAX_MODEL_ID_CHARS {
        return Err(format!(
            "model ID must be at most {MAX_MODEL_ID_CHARS} characters"
        ));
    }
    if model.chars().any(char::is_control) {
        return Err("model ID must not contain control characters".to_string());
    }
    Ok(Some(model.to_string()))
}

fn validate_temperature(temperature: Option<f64>) -> Result<Option<f64>, String> {
    let Some(temperature) = temperature else {
        return Ok(None);
    };
    if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
        return Err("temperature must be between 0 and 2".to_string());
    }
    Ok(Some(temperature))
}

async fn parse_completion_request(mut multipart: Multipart) -> Result<CompletionRequest, ApiError> {
    let mut prompt = None;
    let mut thinking_effort = None;
    let mut model = None;
    let mut temperature = None;
    let mut schematic = None;

    while let Some(field) = multipart.next_field().await.map_err(|error| {
        ApiError(
            StatusCode::BAD_REQUEST,
            format!("invalid completion form: {error}"),
        )
    })? {
        let name = field
            .name()
            .ok_or_else(|| {
                ApiError(
                    StatusCode::BAD_REQUEST,
                    "form field has no name".to_string(),
                )
            })?
            .to_string();
        match name.as_str() {
            "schematic" => {
                if schematic.is_some() {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "upload exactly one schematic file".to_string(),
                    ));
                }
                let filename = field.file_name().unwrap_or_default().to_string();
                if !filename.to_ascii_lowercase().ends_with(".litematic") {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "schematic file must use the .litematic extension".to_string(),
                    ));
                }
                let mut bytes = Vec::new();
                let mut field = field;
                while let Some(chunk) = field.chunk().await.map_err(|error| {
                    ApiError(
                        StatusCode::BAD_REQUEST,
                        format!("could not read schematic upload: {error}"),
                    )
                })? {
                    if bytes.len().saturating_add(chunk.len()) > MAX_COMPLETION_SCHEMATIC_BYTES {
                        return Err(ApiError(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!(
                                "schematic upload must be at most {MAX_COMPLETION_SCHEMATIC_BYTES} bytes"
                            ),
                        ));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if bytes.is_empty() {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "schematic upload is empty".to_string(),
                    ));
                }
                schematic = Some(bytes);
            }
            "prompt" => {
                if prompt.is_some() {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "completion form contains duplicate prompt fields".to_string(),
                    ));
                }
                prompt = Some(field.text().await.map_err(|error| {
                    ApiError(
                        StatusCode::BAD_REQUEST,
                        format!("invalid prompt field: {error}"),
                    )
                })?);
            }
            "thinking_effort" => {
                if thinking_effort.is_some() {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "completion form contains duplicate thinking_effort fields".to_string(),
                    ));
                }
                let value = field.text().await.map_err(|error| {
                    ApiError(
                        StatusCode::BAD_REQUEST,
                        format!("invalid thinking_effort field: {error}"),
                    )
                })?;
                thinking_effort = Some(match value.trim().to_ascii_lowercase().as_str() {
                    "" | "default" => ThinkingEffort::Default,
                    "off" => ThinkingEffort::Off,
                    "low" => ThinkingEffort::Low,
                    "medium" => ThinkingEffort::Medium,
                    "high" => ThinkingEffort::High,
                    _ => {
                        return Err(ApiError(
                            StatusCode::BAD_REQUEST,
                            "thinking_effort must be default, off, low, medium, or high"
                                .to_string(),
                        ));
                    }
                });
            }
            "model" => {
                if model.is_some() {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "completion form contains duplicate model fields".to_string(),
                    ));
                }
                model = Some(field.text().await.map_err(|error| {
                    ApiError(
                        StatusCode::BAD_REQUEST,
                        format!("invalid model field: {error}"),
                    )
                })?);
            }
            "temperature" => {
                if temperature.is_some() {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "completion form contains duplicate temperature fields".to_string(),
                    ));
                }
                let value = field.text().await.map_err(|error| {
                    ApiError(
                        StatusCode::BAD_REQUEST,
                        format!("invalid temperature field: {error}"),
                    )
                })?;
                temperature = Some(if value.trim().is_empty() {
                    None
                } else {
                    Some(value.trim().parse::<f64>().map_err(|_| {
                        ApiError(
                            StatusCode::BAD_REQUEST,
                            "temperature must be a number".to_string(),
                        )
                    })?)
                });
            }
            _ => {
                return Err(ApiError(
                    StatusCode::BAD_REQUEST,
                    format!("unexpected completion form field '{name}'"),
                ));
            }
        }
    }

    Ok(CompletionRequest {
        prompt: prompt.ok_or_else(|| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "completion prompt is required".to_string(),
            )
        })?,
        thinking_effort: thinking_effort.unwrap_or_default(),
        model,
        temperature: temperature.flatten(),
        schematic: schematic.ok_or_else(|| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "a .litematic schematic file is required".to_string(),
            )
        })?,
    })
}

fn validate_completion_image_support(model: &str, support: Option<bool>) -> Result<(), String> {
    if support == Some(false) {
        Err(format!(
            "model '{model}' does not support image input; choose a vision-capable model for completion mode"
        ))
    } else {
        Ok(())
    }
}

fn completion_world_from_bytes(bytes: &[u8], schematics_dir: &str) -> Result<SharedWorld, String> {
    let blocks = crate::litematic_io::read_blocks_from_bytes(
        bytes,
        &crate::litematic_io::RegionSelector::All,
    )
    .map_err(|error| format!("invalid uploaded schematic: {error}"))?;
    let mut world = World::new();
    world.set_schematics_dir(schematics_dir.to_string());
    world
        .load_user_provided(blocks)
        .map_err(|error| error.to_string())?;
    Ok(crate::tools::shared_world(world))
}

fn completion_cameras(bounds: [[i32; 3]; 2]) -> [CameraSpec; 2] {
    [
        framed_camera(bounds, 0.0, 0.0),
        framed_camera(bounds, 45.0, -30.0),
    ]
}

fn framed_camera(bounds: [[i32; 3]; 2], yaw: f64, pitch: f64) -> CameraSpec {
    let center = std::array::from_fn::<_, 3, _>(|axis| {
        (bounds[0][axis] as f64 + bounds[1][axis] as f64) / 2.0
    });
    let half_sizes =
        std::array::from_fn::<_, 3, _>(|axis| (bounds[1][axis] - bounds[0][axis] + 1) as f64 / 2.0);
    let direction = CameraSpec::new([0, 0, 0], yaw, pitch).forward();
    let yaw_radians = yaw.to_radians();
    let right = [yaw_radians.cos(), 0.0, -yaw_radians.sin()];
    let up = [
        right[1] * direction[2] - right[2] * direction[1],
        right[2] * direction[0] - right[0] * direction[2],
        right[0] * direction[1] - right[1] * direction[0],
    ];
    let tan_vertical = (CAMERA_VERTICAL_FOV_RADIANS / 2.0).tan();
    let aspect = COMPLETION_IMAGE_WIDTH as f64 / COMPLETION_IMAGE_HEIGHT as f64;
    let tan_horizontal = tan_vertical * aspect;
    let mut distance: f64 = 1.0;
    for sx in [-1.0, 1.0] {
        for sy in [-1.0, 1.0] {
            for sz in [-1.0, 1.0] {
                let corner = [sx * half_sizes[0], sy * half_sizes[1], sz * half_sizes[2]];
                let depth = dot3(corner, direction);
                distance = distance
                    .max(dot3(corner, right).abs() / tan_horizontal - depth)
                    .max(dot3(corner, up).abs() / tan_vertical - depth);
            }
        }
    }
    distance = distance * 1.08 + 1.0;
    let position =
        std::array::from_fn(|axis| (center[axis] - direction[axis] * distance).round() as i32);
    CameraSpec::new(position, yaw, pitch)
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn capture_completion_images(
    scene: &RenderScene,
    pack: Option<&ResourcePack>,
) -> Result<[Vec<u8>; 2], String> {
    let bounds = scene
        .bounds()
        .ok_or_else(|| "uploaded schematic contains no renderable blocks".to_string())?;
    let [front, elevated] = completion_cameras(bounds);
    let front_png = render_to_png_with_pack(
        scene,
        &front,
        COMPLETION_IMAGE_WIDTH,
        COMPLETION_IMAGE_HEIGHT,
        pack,
    )?;
    let elevated_png = render_to_png_with_pack(
        scene,
        &elevated,
        COMPLETION_IMAGE_WIDTH,
        COMPLETION_IMAGE_HEIGHT,
        pack,
    )?;
    Ok([front_png, elevated_png])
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
        voxels: serialize_scene_voxels(scene),
    }
}

fn serialize_scene_voxels(scene: RenderScene) -> Vec<SceneVoxel> {
    scene
        .voxels
        .into_iter()
        .map(|voxel| {
            let color = block_rgb(&voxel.block);
            SceneVoxel {
                pos: voxel.pos,
                block: voxel.block,
                color,
            }
        })
        .collect()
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

fn download_ready(block_count: usize) -> bool {
    block_count > 0
}

async fn state_handler(State(state): State<WebState>) -> Json<StateResponse> {
    let data = state.0.io.snapshot();
    let world = state.0.world.read().await.clone();
    let block_count = {
        let world = world.lock().unwrap_or_else(PoisonError::into_inner);
        world.composite().len()
    };
    Json(StateResponse {
        running: matches!(data.phase.as_str(), "running" | "stopping"),
        completed: data.phase == "completed",
        phase: data.phase,
        download_ready: download_ready(block_count),
        error: data.error,
        feedback_question: data.feedback_question,
        block_count,
        revision: data.revision,
        pack_revision: state.0.io.pack_revision.load(Ordering::SeqCst),
        usage: data.usage,
        events: data.events.into_iter().collect(),
    })
}

async fn models_handler(State(state): State<WebState>) -> Json<ModelsResponse> {
    let configured_model = state.0.model_name.clone();
    let provider = match OpenAIConfig::from_env() {
        Ok(config) => config.client(),
        Err(_) => {
            return Json(ModelsResponse {
                configured_model,
                models: Vec::new(),
                error: Some("Model listing is unavailable; enter a model ID manually.".to_string()),
            });
        }
    };

    match list_model_choices(provider).await {
        Ok(models) => Json(ModelsResponse {
            configured_model,
            models,
            error: None,
        }),
        Err(error) => Json(ModelsResponse {
            configured_model,
            models: Vec::new(),
            error: Some(error.to_string()),
        }),
    }
}

fn sampling_support(
    model: &str,
    openrouter_catalog: Option<&OpenRouterCatalog>,
) -> SamplingSupport {
    let openrouter_temperature = openrouter_catalog
        .and_then(|catalog| catalog.model(model))
        .and_then(|model| model.supports_temperature());
    match openrouter_temperature {
        Some(true) => return SamplingSupport::Any,
        Some(false) => return SamplingSupport::Never,
        None => {}
    }
    let sampling = ProviderId::catalog("openai")
        .and_then(|provider| Catalog::builtin().get(provider, model))
        .and_then(|resolved| resolved.spec.sampling);
    classify_sampling(sampling)
}

fn image_input_support(
    model: &str,
    openrouter_catalog: Option<&OpenRouterCatalog>,
) -> Option<bool> {
    let openrouter_image_input = openrouter_catalog
        .and_then(|catalog| catalog.model(model))
        .and_then(|model| model.supports_image_input());
    match openrouter_image_input {
        Some(support) => Some(support),
        None => ProviderId::catalog("openai")
            .and_then(|provider| Catalog::builtin().get(provider, model))
            .map(|resolved| resolved.spec.input.image),
    }
}

fn classify_sampling(sampling: Option<Sampling>) -> SamplingSupport {
    match sampling {
        Some(Sampling::Any) => SamplingSupport::Any,
        Some(Sampling::ReasoningOff) => SamplingSupport::ReasoningOff,
        Some(Sampling::Never) => SamplingSupport::Never,
        _ => SamplingSupport::Unknown,
    }
}

async fn model_capabilities_handler(
    State(state): State<WebState>,
    Query(query): Query<ModelCapabilitiesQuery>,
) -> Result<Json<ModelCapabilitiesResponse>, ApiError> {
    let model = validate_model_id(query.model)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?
        .unwrap_or_else(|| state.0.model_name.clone());
    let sampling = sampling_support(&model, state.0.openrouter_catalog.as_ref());
    let default_temperature = state
        .0
        .openrouter_catalog
        .as_ref()
        .and_then(|catalog| catalog.model(&model))
        .and_then(|model| model.default_temperature());
    let image_input = image_input_support(&model, state.0.openrouter_catalog.as_ref());
    Ok(Json(ModelCapabilitiesResponse {
        model,
        sampling,
        default_temperature,
        image_input,
    }))
}

async fn list_model_choices(provider: OpenAI) -> Result<Vec<ModelChoice>, &'static str> {
    let models = tokio::time::timeout(MODEL_LIST_TIMEOUT, provider.list_models())
        .await
        .map_err(|_| "Model listing timed out; enter a model ID manually.")?
        .map_err(|_| "Model listing failed; enter a model ID manually.")?;
    Ok(model_choices(models.data))
}

fn model_choices(models: Vec<rig::model::ModelInfo>) -> Vec<ModelChoice> {
    let mut ids = HashSet::new();
    models
        .into_iter()
        .take(MAX_MODEL_ENTRIES_TO_SCAN)
        .filter(|model| {
            !model.id.trim().is_empty()
                && model.id.chars().count() <= MAX_MODEL_ID_CHARS
                && !model.id.chars().any(char::is_control)
                && model.supports_tool_calls != Some(false)
                && !model.r#type.as_deref().is_some_and(|model_type| {
                    [
                        "completion",
                        "embedding",
                        "image",
                        "audio",
                        "rerank",
                        "transcription",
                        "speech",
                        "video",
                        "moderation",
                    ]
                    .iter()
                    .any(|kind| model_type.eq_ignore_ascii_case(kind))
                })
                && ids.insert(model.id.clone())
        })
        .take(MAX_MODEL_CHOICES)
        .map(|model| ModelChoice {
            name: model
                .name
                .filter(|name| {
                    !name.trim().is_empty()
                        && name.chars().count() <= MAX_MODEL_ID_CHARS
                        && !name.chars().any(char::is_control)
                })
                .unwrap_or_else(|| model.id.clone()),
            id: model.id,
        })
        .collect()
}

async fn affected_handler(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<u64>,
) -> Result<Json<Vec<AffectedPosition>>, ApiError> {
    let data = state
        .0
        .io
        .data
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let positions = data
        .events
        .iter()
        .find(|event| event.id == id)
        .and_then(|event| event.positions.as_ref())
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "affected positions unavailable".to_string(),
            )
        })?;
    Ok(Json(positions.as_ref().clone()))
}

async fn scene_handler(State(state): State<WebState>) -> Json<SceneResponse> {
    let revision = state.0.io.snapshot().revision;
    let world = state.0.world.read().await.clone();
    Json(snapshot_voxels(&world, revision))
}

async fn schematic_preview_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<SchematicPreviewResponse>, ApiError> {
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some("application/octet-stream")
    {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/octet-stream".to_string(),
        ));
    }
    if body.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "schematic upload is empty".to_string(),
        ));
    }
    if body.len() > MAX_COMPLETION_SCHEMATIC_BYTES {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "schematic upload must be at most {MAX_COMPLETION_SCHEMATIC_BYTES} bytes"
            ),
        ));
    }

    let schematics_dir = state.0.schematics_dir.clone();
    let preview = tokio::task::spawn_blocking(move || {
        let world = completion_world_from_bytes(&body, &schematics_dir)?;
        let scene = snapshot_scene(&world);
        let bounds = scene
            .bounds()
            .ok_or_else(|| "uploaded schematic contains no renderable blocks".to_string())?;
        Ok::<_, String>(SchematicPreviewResponse {
            bounds,
            voxels: serialize_scene_voxels(scene),
        })
    })
    .await
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;

    Ok(Json(preview))
}

async fn prompt_handler(
    State(state): State<WebState>,
    Json(request): Json<PromptRequest>,
) -> Result<Json<PromptResponse>, ApiError> {
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let mut control = state.0.control.lock().await;
    if control.active {
        if state.0.io.snapshot().phase == "stopping" {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "the agent is stopping; wait for it to finish before sending another prompt"
                    .to_string(),
            ));
        }
        return match state.0.io.submit_prompt(prompt) {
            PromptDisposition::Feedback => Ok(Json(PromptResponse {
                started: false,
                queued: false,
                message: "Feedback sent to the agent.",
            })),
            PromptDisposition::Queued => Ok(Json(PromptResponse {
                started: false,
                queued: true,
                message: "Direction queued for the next agent round.",
            })),
            PromptDisposition::Full => Err(ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "the direction queue is full; wait for another agent round".to_string(),
            )),
        };
    }

    let temperature = validate_temperature(request.temperature)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let model_name = validate_model_id(request.model)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?
        .unwrap_or_else(|| state.0.model_name.clone());
    let provider = OpenAIConfig::from_env()
        .map_err(|error| ApiError(StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?
        .client();
    let world = fresh_world(&state.0.schematics_dir);
    let io: Arc<dyn HarnessIo> = state.0.io.clone();
    let image_input_override = state
        .0
        .openrouter_catalog
        .as_ref()
        .and_then(|catalog| catalog.model(&model_name))
        .and_then(|model| model.supports_image_input());
    let agent = build_agent_with_settings_and_image_input(
        provider.chat(&model_name),
        &world,
        &io,
        &state.0.output_string,
        &state.0.schematics_dir,
        request.thinking_effort,
        temperature,
        image_input_override,
    );
    let config = SessionConfig {
        initial_prompt: prompt.clone(),
        initial_images: None,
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
        finish_run(&inner, phase, error).await;
    });

    Ok(Json(PromptResponse {
        started: true,
        queued: false,
        message: "Build started.",
    }))
}

async fn completion_handler(
    State(state): State<WebState>,
    multipart: Multipart,
) -> Result<Json<PromptResponse>, ApiError> {
    let request = parse_completion_request(multipart).await?;
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let temperature = validate_temperature(request.temperature)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let model_name = validate_model_id(request.model)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?
        .unwrap_or_else(|| state.0.model_name.clone());

    let mut control = state.0.control.lock().await;
    if control.active {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "an agent run is active; use the prompt box to send additional direction".to_string(),
        ));
    }

    let image_input_override =
        image_input_support(&model_name, state.0.openrouter_catalog.as_ref());
    validate_completion_image_support(&model_name, image_input_override)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let provider = OpenAIConfig::from_env()
        .map_err(|error| ApiError(StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?
        .client();

    let bytes = request.schematic;
    let schematics_dir = state.0.schematics_dir.clone();
    let world =
        tokio::task::spawn_blocking(move || completion_world_from_bytes(&bytes, &schematics_dir))
            .await
            .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
            .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;

    let scene = snapshot_scene(&world);
    let _render_guard = state.0.render_lock.lock().await;
    let pack = state.0.io.resource_pack();
    let images =
        tokio::task::spawn_blocking(move || capture_completion_images(&scene, pack.as_deref()))
            .await
            .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
            .map_err(|error| {
                ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("could not capture the schematic views: {error}"),
                )
            })?;
    drop(_render_guard);

    let io: Arc<dyn HarnessIo> = state.0.io.clone();
    let agent = build_agent_with_settings_and_image_input(
        provider.chat(&model_name),
        &world,
        &io,
        &state.0.output_string,
        &state.0.schematics_dir,
        request.thinking_effort,
        temperature,
        image_input_override,
    );
    let config = SessionConfig {
        initial_prompt: prompt.clone(),
        initial_images: Some(images),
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
        finish_run(&inner, phase, error).await;
    });

    Ok(Json(PromptResponse {
        started: true,
        queued: false,
        message: "Completion started.",
    }))
}

async fn finish_run(inner: &WebInner, phase: &'static str, error: Option<String>) {
    let mut control = inner.control.lock().await;
    if inner.io.snapshot().phase == "stopping" {
        inner.io.set_phase("stopped", None);
        inner.io.record("status", "Agent stopped by user.", false);
    } else {
        inner.io.set_phase(phase, error.clone());
        if let Some(message) = error {
            inner.io.record("error", message, false);
        }
    }
    control.active = false;
}

async fn stop_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<StopResponse>), ApiError> {
    require_web_request_header(&headers)?;
    let control = state.0.control.lock().await;
    if !control.active {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "there is no active agent run to stop".to_string(),
        ));
    }

    if state.0.io.snapshot().phase == "stopping" {
        return Ok((
            StatusCode::ACCEPTED,
            Json(StopResponse {
                stopping: true,
                message: "The agent is already stopping.",
            }),
        ));
    }

    state.0.io.set_phase("stopping", None);
    state.0.io.cancel_session();
    Ok((
        StatusCode::ACCEPTED,
        Json(StopResponse {
            stopping: true,
            message: "Stopping the agent.",
        }),
    ))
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
    let pack = state.0.io.resource_pack();
    let png = tokio::task::spawn_blocking(move || {
        render_to_png_with_pack(&scene, &camera, width, height, pack.as_deref())
    })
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
    let world = state.0.world.read().await.clone();
    let blocks = world
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .composite();
    if !download_ready(blocks.len()) {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "no blocks are available for download; place some blocks first".to_string(),
        ));
    }
    let bytes = tokio::task::spawn_blocking(move || {
        let (layout, _) = SnapshotLayout::from_blocks(blocks)
            .ok_or_else(|| "cannot download an empty world".to_string())?;
        write_litematic_bytes("build", &layout)
    })
    .await
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error))?;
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
    use crate::world::USER_PROVIDED_LAYER;
    use crate::world::World;
    use std::sync::atomic::AtomicU64;

    static NEXT_TEST_FILE: AtomicU64 = AtomicU64::new(0);

    fn test_file_path(prefix: &str) -> PathBuf {
        loop {
            let id = NEXT_TEST_FILE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "blocksmith-harness-{prefix}-{}-{id}.litematic",
                std::process::id()
            ));
            if !path.exists() {
                return path;
            }
        }
    }

    fn read_downloaded_blocks(bytes: &[u8]) -> Vec<([i32; 3], String)> {
        let path = test_file_path("downloaded");
        std::fs::write(&path, bytes).unwrap();
        let blocks =
            crate::litematic_io::read_blocks(&path, &crate::litematic_io::RegionSelector::All)
                .unwrap();
        std::fs::remove_file(path).unwrap();
        blocks
    }

    fn test_state() -> WebState {
        test_state_with_openrouter_catalog(None)
    }

    fn test_state_with_openrouter_catalog(
        openrouter_catalog: Option<OpenRouterCatalog>,
    ) -> WebState {
        let output_path = test_file_path("configured-output");
        WebState(Arc::new(WebInner {
            world: RwLock::new(crate::tools::shared_world(World::new())),
            io: Arc::new(WebIo::new()),
            control: AsyncMutex::new(RunControl::default()),
            render_lock: AsyncMutex::new(()),
            output_string: output_path.to_string_lossy().into_owned(),
            output_path,
            schematics_dir: "schematics".to_string(),
            model_name: "test-model".to_string(),
            openrouter_catalog,
            max_turns: 1,
            max_rounds: 1,
        }))
    }

    #[derive(Clone)]
    struct MockCompletionConfig {
        reject_streaming: bool,
        usage: serde_json::Value,
        requests: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    async fn mock_chat_completion(
        State(config): State<Arc<MockCompletionConfig>>,
        Json(request): Json<serde_json::Value>,
    ) -> Response {
        config.requests.lock().unwrap().push(request.clone());
        if request["stream"].as_bool().unwrap_or(false) {
            if config.reject_streaming {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let first_chunk = json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": request["model"],
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_feedback",
                            "type": "function",
                            "function": {
                                "name": "request_feedback",
                                "arguments": "{\"question\":\"Which color should the roof be?\"}"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            let final_chunk = json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": request["model"],
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                "usage": config.usage
            });
            return Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(axum::body::Body::from(format!(
                    "data: {first_chunk}\n\ndata: {final_chunk}\n\ndata: [DONE]\n\n"
                )))
                .unwrap();
        }

        Json(json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 1,
            "model": request["model"],
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_feedback",
                        "type": "function",
                        "function": {
                            "name": "request_feedback",
                            "arguments": "{\"question\":\"Which color should the roof be?\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": config.usage
        }))
        .into_response()
    }

    async fn start_mock_completion_server(
        reject_streaming: bool,
        usage: serde_json::Value,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<Mutex<Vec<serde_json::Value>>>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let config = Arc::new(MockCompletionConfig {
            reject_streaming,
            usage,
            requests: Arc::clone(&requests),
        });
        let app = Router::new()
            .route("/v1/chat/completions", post(mock_chat_completion))
            .with_state(config);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/v1/"), server, requests)
    }

    async fn start_agent_until_feedback(
        state: &WebState,
        base_url: &str,
        model_name: &str,
    ) -> tokio::task::JoinHandle<Result<PathBuf, SessionError>> {
        start_agent_with_settings_until_feedback(
            state,
            base_url,
            model_name,
            ThinkingEffort::Default,
            None,
        )
        .await
    }

    async fn start_agent_with_settings_until_feedback(
        state: &WebState,
        base_url: &str,
        model_name: &str,
        thinking_effort: ThinkingEffort,
        temperature: Option<f64>,
    ) -> tokio::task::JoinHandle<Result<PathBuf, SessionError>> {
        let world = state.0.world.read().await.clone();
        let io: Arc<dyn HarnessIo> = state.0.io.clone();
        let provider = OpenAIConfig::new("test-key")
            .with_base_url(base_url.to_string())
            .client();
        let agent = build_agent_with_settings(
            provider.chat(model_name),
            &world,
            &io,
            &state.0.output_string,
            &state.0.schematics_dir,
            thinking_effort,
            temperature,
        );
        let config = SessionConfig {
            initial_prompt: "Build a small house.".to_string(),
            initial_images: None,
            interactive: false,
            max_turns: 1,
            max_rounds: 1,
            export_path: state.0.output_string.clone(),
        };
        state.0.io.set_phase("running", None);
        let run_io = state.0.io.clone();
        tokio::spawn(async move { run_session(&agent, &world, run_io.as_ref(), &config).await })
    }

    async fn wait_for_feedback(
        run: &mut tokio::task::JoinHandle<Result<PathBuf, SessionError>>,
        state: &WebState,
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if state.0.io.snapshot().feedback_question.is_some() {
                    return;
                }
                tokio::select! {
                    result = &mut *run => panic!("run finished before feedback was requested: {result:?}"),
                    _ = tokio::task::yield_now() => {}
                }
            }
        })
        .await
        .expect("agent should reach the feedback wait");
    }

    #[tokio::test]
    async fn placement_events_expose_bounded_positions_without_changing_results() {
        let state = test_state();
        let world = state.0.world.read().await.clone();
        let io: Arc<dyn HarnessIo> = state.0.io.clone();
        let tools = crate::tools::all_tools(&world, &io);
        let place = tools
            .iter()
            .find(|tool| tool.name().as_str() == "place")
            .unwrap();
        let result = place
            .run(json!({"block": "stone", "pos": [0, 0, 0]}))
            .await
            .unwrap();
        let content = format!("{:?}", result.as_content());
        assert!(content.contains("blocks_added"));
        assert!(!content.contains("affected"));
        let snapshot = state.0.io.snapshot();
        assert_eq!(snapshot.events.len(), 2);
        let event = snapshot.events.back().unwrap();
        let id = event.id;
        let summary = event.affected.as_ref().unwrap();
        assert_eq!(summary.total, 1);
        assert_eq!(summary.retained, 1);
        assert!(summary.available && !summary.truncated);
        let serialized = serde_json::to_value(event).unwrap();
        assert!(serialized.get("positions").is_none());
        let Json(positions) = affected_handler(State(state.clone()), AxumPath(id))
            .await
            .unwrap();
        assert_eq!(
            positions,
            vec![AffectedPosition {
                pos: [0, 0, 0],
                composite_changed: true
            }]
        );

        place
            .run(json!({"block": "stone", "pos": [0, 0, 0]}))
            .await
            .unwrap();
        let snapshot = state.0.io.snapshot();
        assert_eq!(
            snapshot
                .events
                .back()
                .unwrap()
                .affected
                .as_ref()
                .unwrap()
                .total,
            0
        );
        assert!(
            place
                .run(json!({"block": "invalid_block", "pos": [0, 0, 0]}))
                .await
                .is_err()
        );
        assert!(
            state
                .0
                .io
                .snapshot()
                .events
                .back()
                .unwrap()
                .affected
                .is_none()
        );
        state.0.io.reset();
        assert!(
            affected_handler(State(state.clone()), AxumPath(id))
                .await
                .is_err()
        );
        place
            .run(json!({"block": "glass", "pos": [0, 0, 0]}))
            .await
            .unwrap();
        assert!(state.0.io.snapshot().events.back().unwrap().id > id);
    }

    #[test]
    fn reasoning_fragments_update_one_bounded_event_and_retries_are_marked() {
        let io = WebIo::new();
        io.on_reasoning_update(3, 1, "A short ");
        io.on_reasoning_update(3, 1, "reasoning part");

        let snapshot = io.snapshot();
        assert_eq!(snapshot.events.len(), 1);
        let event = snapshot.events.front().unwrap();
        assert_eq!(event.kind, "thinking");
        assert_eq!(event.message, "A short reasoning part");
        assert_eq!(event.turn, Some(3));
        assert_eq!(event.part, Some(1));
        assert_eq!(event.discarded, Some(false));

        io.on_reasoning_discard(3);
        assert_eq!(io.snapshot().events.front().unwrap().discarded, Some(true));
        let serialized = serde_json::to_value(io.snapshot().events.front().unwrap()).unwrap();
        assert_eq!(serialized["turn"], 3);
        assert_eq!(serialized["part"], 1);
        assert_eq!(serialized["discarded"], true);
    }

    #[test]
    fn reasoning_event_text_is_capped_and_non_reasoning_events_stay_unchanged() {
        let io = WebIo::new();
        io.on_reasoning_update(1, 0, &"x".repeat(MAX_EVENT_MESSAGE_CHARS + 10));
        io.on_reasoning_update(1, 0, "additional text");
        io.record("assistant", "visible response", false);

        let events = io.snapshot().events;
        assert_eq!(events.len(), 2);
        assert_eq!(
            events.front().unwrap().message.chars().count(),
            MAX_EVENT_MESSAGE_CHARS
        );
        assert_eq!(events.back().unwrap().kind, "assistant");
        assert_eq!(events.back().unwrap().message, "visible response");
    }

    #[tokio::test]
    async fn affected_positions_are_evicted_with_budget_and_event_log() {
        let state = test_state();
        for _ in 0..=MAX_AFFECTED_TOTAL / MAX_AFFECTED_PER_EVENT {
            state.0.io.on_tool_result_with_positions(
                "fill",
                &json!({}),
                Some(AffectedPositions {
                    layer: "default".into(),
                    total: MAX_AFFECTED_PER_EVENT + 1,
                    positions: vec![
                        AffectedPosition {
                            pos: [0, 0, 0],
                            composite_changed: true
                        };
                        MAX_AFFECTED_PER_EVENT
                    ],
                }),
            );
        }
        let snapshot = state.0.io.snapshot();
        let first = snapshot.events.front().unwrap();
        let id = first.id;
        let summary = first.affected.as_ref().unwrap();
        assert!(summary.truncated && !summary.available);
        assert!(
            affected_handler(State(state.clone()), AxumPath(id))
                .await
                .is_err()
        );
        let last = snapshot.events.back().unwrap();
        assert!(last.affected.as_ref().unwrap().available);
        assert_eq!(
            affected_handler(State(state.clone()), AxumPath(last.id))
                .await
                .unwrap()
                .0
                .len(),
            MAX_AFFECTED_PER_EVENT
        );
        for _ in 0..MAX_EVENTS {
            state.0.io.record("user", "x", false);
        }
        assert!(
            state
                .0
                .io
                .snapshot()
                .events
                .iter()
                .all(|event| event.affected.is_none())
        );
        assert!(
            affected_handler(State(state), AxumPath(last.id))
                .await
                .is_err()
        );
    }

    fn stop_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("MinecraftBuildHarness"),
        );
        headers
    }

    async fn mark_run_active(state: &WebState) {
        state.0.io.set_phase("running", None);
        state.0.control.lock().await.active = true;
    }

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
    fn prompt_request_defaults_effort_and_rejects_unknown_levels() {
        let default =
            serde_json::from_str::<PromptRequest>(r#"{"prompt":"build a tower"}"#).unwrap();
        assert_eq!(default.thinking_effort, ThinkingEffort::Default);
        assert!(default.model.is_none());
        assert!(default.temperature.is_none());

        let selected = serde_json::from_str::<PromptRequest>(
            r#"{"prompt":"build a tower","model":"vendor/model:latest"}"#,
        )
        .unwrap();
        assert_eq!(selected.model.as_deref(), Some("vendor/model:latest"));

        for (level, expected) in [
            ("off", ThinkingEffort::Off),
            ("low", ThinkingEffort::Low),
            ("medium", ThinkingEffort::Medium),
            ("high", ThinkingEffort::High),
        ] {
            let request = serde_json::from_str::<PromptRequest>(&format!(
                r#"{{"prompt":"build a tower","thinking_effort":"{level}"}}"#
            ))
            .unwrap();
            assert_eq!(request.thinking_effort, expected);
        }

        assert!(
            serde_json::from_str::<PromptRequest>(
                r#"{"prompt":"build a tower","thinking_effort":"maximum"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn sampling_capabilities_map_catalog_facts_without_guessing() {
        assert_eq!(classify_sampling(Some(Sampling::Any)), SamplingSupport::Any);
        assert_eq!(
            classify_sampling(Some(Sampling::ReasoningOff)),
            SamplingSupport::ReasoningOff
        );
        assert_eq!(
            classify_sampling(Some(Sampling::Never)),
            SamplingSupport::Never
        );
        assert_eq!(classify_sampling(None), SamplingSupport::Unknown);
        assert_eq!(
            sampling_support("unlisted-test-model", None),
            SamplingSupport::Unknown
        );
        let provider = ProviderId::catalog("openai").unwrap();
        let expected = Catalog::builtin()
            .get(provider, "gpt-4o-mini")
            .unwrap()
            .spec
            .sampling;
        assert_eq!(
            sampling_support("gpt-4o-mini", None),
            classify_sampling(expected)
        );
        assert_eq!(sampling_support("gpt-4o-mini", None), SamplingSupport::Any);
    }

    #[test]
    fn openrouter_temperature_support_prefers_reported_endpoint_facts() {
        let openrouter = OpenRouterCatalog::from_json(
            r#"{"data":[
                {"id":"vendor/temperature","supported_parameters":["temperature"]},
                {"id":"vendor/no-temperature","supported_parameters":[]},
                {"id":"vendor/unknown"},
                {"id":"gpt-4o-mini","supported_parameters":[]}
            ]}"#,
        )
        .unwrap();

        assert_eq!(
            sampling_support("vendor/temperature", Some(&openrouter)),
            SamplingSupport::Any
        );
        assert_eq!(
            sampling_support("vendor/no-temperature", Some(&openrouter)),
            SamplingSupport::Never
        );
        assert_eq!(
            sampling_support("vendor/unknown", Some(&openrouter)),
            SamplingSupport::Unknown
        );
        assert_eq!(
            sampling_support("gpt-4o-mini", Some(&openrouter)),
            SamplingSupport::Never
        );
    }

    #[tokio::test]
    async fn model_capabilities_use_default_or_selected_model() {
        let state = test_state();
        let Json(default) = model_capabilities_handler(
            State(state.clone()),
            Query(ModelCapabilitiesQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(default.model, "test-model");
        assert_eq!(default.sampling, SamplingSupport::Unknown);
        assert_eq!(default.default_temperature, None);
        assert_eq!(default.image_input, None);
        let Json(selected) = model_capabilities_handler(
            State(state),
            Query(ModelCapabilitiesQuery {
                model: Some("gpt-4o-mini".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(selected.model, "gpt-4o-mini");
        assert_eq!(selected.sampling, sampling_support("gpt-4o-mini", None));
        assert_eq!(selected.default_temperature, None);
        assert_eq!(selected.image_input, Some(true));
        let json = serde_json::to_value(selected).unwrap();
        assert!(json["sampling"].is_string());
        assert_eq!(json["image_input"], true);
    }

    #[test]
    fn image_input_support_uses_rig_fallback_and_openrouter_overrides() {
        assert_eq!(image_input_support("gpt-4o-mini", None), Some(true));
        assert_eq!(image_input_support("gpt-3.5-turbo", None), Some(false));
        assert_eq!(image_input_support("unlisted-test-model", None), None);

        let openrouter = OpenRouterCatalog::from_json(
            r#"{"data":[
                {"id":"gpt-4o-mini","architecture":{"input_modalities":["text"]}},
                {"id":"gpt-3.5-turbo"},
                {"id":"vendor/vision","architecture":{"input_modalities":["text","image"]}},
                {"id":"vendor/unknown"}
            ]}"#,
        )
        .unwrap();

        assert_eq!(
            image_input_support("gpt-4o-mini", Some(&openrouter)),
            Some(false)
        );
        assert_eq!(
            image_input_support("gpt-3.5-turbo", Some(&openrouter)),
            Some(false)
        );
        assert_eq!(
            image_input_support("vendor/vision", Some(&openrouter)),
            Some(true)
        );
        assert_eq!(
            image_input_support("vendor/unknown", Some(&openrouter)),
            None
        );
        assert_eq!(image_input_support("unknown", Some(&openrouter)), None);
    }

    #[test]
    fn completion_import_loads_bytes_as_an_enabled_read_only_bottom_layer() {
        let layout = SnapshotLayout::new(
            [0, 0, 0],
            [2, 1, 1],
            std::collections::HashMap::from([
                ([0, 0, 0], "minecraft:stone".to_string()),
                ([1, 0, 0], "minecraft:oak_planks".to_string()),
            ]),
        );
        let bytes = write_litematic_bytes("completion-test", &layout).unwrap();
        let shared_world = completion_world_from_bytes(&bytes, "unused-schematics").unwrap();
        let world = shared_world.lock().unwrap();
        let layers = world.layer_list();

        assert_eq!(layers["layers"][0]["name"], USER_PROVIDED_LAYER);
        assert_eq!(layers["layers"][0]["read_only"], true);
        assert_eq!(layers["layers"][0]["enabled"], true);
        assert_eq!(layers["layers"][1]["name"], "default");
        assert_eq!(world.composite().len(), 2);
        assert!(completion_world_from_bytes(b"not a litematic", "unused").is_err());
    }

    #[tokio::test]
    async fn schematic_preview_serializes_uploaded_blocks_without_replacing_the_live_world() {
        let state = test_state();
        let current_layout = SnapshotLayout::new(
            [8, 0, 2],
            [1, 1, 1],
            std::collections::HashMap::from([([8, 0, 2], "minecraft:gold_block".to_string())]),
        );
        let current_bytes = write_litematic_bytes("current-world", &current_layout).unwrap();
        let current_world = completion_world_from_bytes(&current_bytes, "unused").unwrap();
        let before = snapshot_scene(&current_world);
        *state.0.world.write().await = current_world.clone();

        let preview_layout = SnapshotLayout::new(
            [0, 0, 0],
            [2, 1, 1],
            std::collections::HashMap::from([
                ([0, 0, 0], "minecraft:stone".to_string()),
                ([1, 0, 0], "minecraft:oak_planks".to_string()),
            ]),
        );
        let preview_bytes = write_litematic_bytes("preview", &preview_layout).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        let Json(preview) = schematic_preview_handler(
            State(state.clone()),
            headers,
            Bytes::from(preview_bytes),
        )
        .await
        .unwrap();

        assert_eq!(preview.bounds, [[0, 0, 0], [1, 0, 0]]);
        assert_eq!(preview.voxels.len(), 2);
        assert_eq!(preview.voxels[0].block, "minecraft:stone");
        assert_eq!(preview.voxels[1].block, "minecraft:oak_planks");
        assert_eq!(snapshot_scene(&state.0.world.read().await.clone()), before);
    }

    #[tokio::test]
    async fn schematic_preview_rejects_malformed_upload_without_changing_the_live_world() {
        let state = test_state();
        let layout = SnapshotLayout::new(
            [0, 0, 0],
            [1, 1, 1],
            std::collections::HashMap::from([([0, 0, 0], "minecraft:stone".to_string())]),
        );
        let current_bytes = write_litematic_bytes("current-world", &layout).unwrap();
        let current_world = completion_world_from_bytes(&current_bytes, "unused").unwrap();
        let before = snapshot_scene(&current_world);
        *state.0.world.write().await = current_world;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );

        let error = match schematic_preview_handler(
            State(state.clone()),
            headers,
            Bytes::from_static(b"not a litematic"),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("malformed schematic must be rejected"),
        };

        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert_eq!(snapshot_scene(&state.0.world.read().await.clone()), before);
    }

    #[tokio::test]
    async fn schematic_preview_enforces_the_upload_size_limit() {
        let state = test_state();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );

        let error = match schematic_preview_handler(
            State(state),
            headers,
            Bytes::from(vec![0; MAX_COMPLETION_SCHEMATIC_BYTES + 1]),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("oversized schematic must be rejected"),
        };

        assert_eq!(error.0, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn completion_camera_views_frame_all_bounds_and_use_front_and_elevated_angles() {
        let bounds = [[-14, 0, -6], [10, 12, 20]];
        let cameras = completion_cameras(bounds);
        assert_eq!(cameras[0].yaw_degrees, 0.0);
        assert_eq!(cameras[0].pitch_degrees, 0.0);
        assert_eq!(cameras[1].yaw_degrees, 45.0);
        assert_eq!(cameras[1].pitch_degrees, -30.0);

        let tan_vertical = (CAMERA_VERTICAL_FOV_RADIANS / 2.0).tan();
        let tan_horizontal =
            tan_vertical * COMPLETION_IMAGE_WIDTH as f64 / COMPLETION_IMAGE_HEIGHT as f64;
        for camera in cameras {
            let forward = camera.forward();
            let yaw = camera.yaw_degrees.to_radians();
            let right = [yaw.cos(), 0.0, -yaw.sin()];
            let up = [
                right[1] * forward[2] - right[2] * forward[1],
                right[2] * forward[0] - right[0] * forward[2],
                right[0] * forward[1] - right[1] * forward[0],
            ];
            for x in [bounds[0][0] as f64 - 0.5, bounds[1][0] as f64 + 0.5] {
                for y in [bounds[0][1] as f64 - 0.5, bounds[1][1] as f64 + 0.5] {
                    for z in [bounds[0][2] as f64 - 0.5, bounds[1][2] as f64 + 0.5] {
                        let relative = [
                            x - camera.position[0] as f64,
                            y - camera.position[1] as f64,
                            z - camera.position[2] as f64,
                        ];
                        let depth = dot3(relative, forward);
                        assert!(depth > 0.0);
                        assert!(dot3(relative, right).abs() <= depth * tan_horizontal);
                        assert!(dot3(relative, up).abs() <= depth * tan_vertical);
                    }
                }
            }
        }
    }

    #[test]
    fn completion_mode_rejects_known_models_without_image_input() {
        assert!(validate_completion_image_support("text-only", Some(false)).is_err());
        assert!(validate_completion_image_support("vision", Some(true)).is_ok());
        assert!(validate_completion_image_support("unlisted", None).is_ok());
    }

    #[tokio::test]
    async fn model_capabilities_report_image_input_with_openrouter_precedence_and_fallback() {
        let catalog = OpenRouterCatalog::from_json(
            r#"{"data":[
                {"id":"gpt-4o-mini","architecture":{"input_modalities":["text"]}},
                {"id":"gpt-3.5-turbo"},
                {"id":"vendor/vision","architecture":{"input_modalities":["text","image"]}},
                {"id":"vendor/unknown"}
            ]}"#,
        )
        .unwrap();
        let state = test_state_with_openrouter_catalog(Some(catalog));

        for (model, expected) in [
            ("gpt-4o-mini", Some(false)),
            ("gpt-3.5-turbo", Some(false)),
            ("vendor/vision", Some(true)),
            ("vendor/unknown", None),
            ("unlisted-test-model", None),
        ] {
            let Json(capabilities) = model_capabilities_handler(
                State(state.clone()),
                Query(ModelCapabilitiesQuery {
                    model: Some(model.to_string()),
                }),
            )
            .await
            .unwrap();
            assert_eq!(capabilities.image_input, expected, "{model}");
        }
    }

    #[tokio::test]
    async fn model_capabilities_handler_uses_openrouter_temperature_fallback() {
        let catalog = OpenRouterCatalog::from_json(
            r#"{"data":[
                {"id":"vendor/temperature","supported_parameters":["temperature"],"default_parameters":{"temperature":0.73}},
                {"id":"vendor/zero","supported_parameters":["temperature"],"default_parameters":{"temperature":0}},
                {"id":"vendor/null","supported_parameters":["temperature"],"default_parameters":{"temperature":null}},
                {"id":"vendor/no-temperature","supported_parameters":[]}
            ]}"#,
        )
        .unwrap();
        let state = test_state_with_openrouter_catalog(Some(catalog));

        let Json(supports_temperature) = model_capabilities_handler(
            State(state.clone()),
            Query(ModelCapabilitiesQuery {
                model: Some("vendor/temperature".to_string()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(supports_temperature.sampling, SamplingSupport::Any);
        assert_eq!(supports_temperature.default_temperature, Some(0.73));

        let Json(zero_default) = model_capabilities_handler(
            State(state.clone()),
            Query(ModelCapabilitiesQuery {
                model: Some("vendor/zero".to_string()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(zero_default.default_temperature, Some(0.0));

        let Json(null_default) = model_capabilities_handler(
            State(state.clone()),
            Query(ModelCapabilitiesQuery {
                model: Some("vendor/null".to_string()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(null_default.default_temperature, None);

        let Json(no_temperature) = model_capabilities_handler(
            State(state),
            Query(ModelCapabilitiesQuery {
                model: Some("vendor/no-temperature".to_string()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(no_temperature.sampling, SamplingSupport::Never);
        assert_eq!(no_temperature.default_temperature, None);
    }

    #[test]
    fn temperature_validation_accepts_range_and_rejects_invalid_values() {
        assert_eq!(validate_temperature(None).unwrap(), None);
        assert_eq!(validate_temperature(Some(0.0)).unwrap(), Some(0.0));
        assert_eq!(validate_temperature(Some(1.6)).unwrap(), Some(1.6));
        assert_eq!(validate_temperature(Some(2.0)).unwrap(), Some(2.0));
        assert_eq!(validate_temperature(Some(0.7)).unwrap(), Some(0.7));
        assert!(validate_temperature(Some(-0.1)).is_err());
        assert!(validate_temperature(Some(2.1)).is_err());
        assert!(validate_temperature(Some(f64::NAN)).is_err());
        assert!(validate_temperature(Some(f64::INFINITY)).is_err());

        let selected = serde_json::from_str::<PromptRequest>(
            r#"{"prompt":"build a tower","temperature":1.2}"#,
        )
        .unwrap();
        assert_eq!(selected.temperature, Some(1.2));
    }

    #[tokio::test]
    async fn invalid_temperature_is_rejected_before_starting_a_build() {
        let state = test_state();
        let error = match prompt_handler(
            State(state.clone()),
            Json(PromptRequest {
                prompt: "build a tower".to_string(),
                thinking_effort: ThinkingEffort::Default,
                model: None,
                temperature: Some(2.1),
            }),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("out-of-range temperature should be rejected"),
        };
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert_eq!(state.0.io.snapshot().phase, "idle");
    }

    #[test]
    fn model_id_validation_allows_provider_ids_and_rejects_invalid_values() {
        assert_eq!(validate_model_id(None).unwrap(), None);
        assert_eq!(validate_model_id(Some("  \t ".to_string())).unwrap(), None);
        assert_eq!(
            validate_model_id(Some(" vendor/model:latest ".to_string())).unwrap(),
            Some("vendor/model:latest".to_string())
        );
        assert!(validate_model_id(Some("x".repeat(MAX_MODEL_ID_CHARS + 1))).is_err());
        assert!(validate_model_id(Some("bad\nmodel".to_string())).is_err());
    }

    #[test]
    fn model_choices_filter_reported_non_chat_and_non_tool_models() {
        let chat = rig::model::ModelInfo {
            name: Some("Chat Model".to_string()),
            r#type: Some("chat".to_string()),
            supports_tool_calls: Some(true),
            ..rig::model::ModelInfo::from_id("chat-model")
        };
        let embedding = rig::model::ModelInfo {
            r#type: Some("embedding".to_string()),
            ..rig::model::ModelInfo::from_id("embedding-model")
        };
        let no_tools = rig::model::ModelInfo {
            r#type: Some("chat".to_string()),
            supports_tool_calls: Some(false),
            ..rig::model::ModelInfo::from_id("no-tools-model")
        };
        let completion = rig::model::ModelInfo {
            r#type: Some("completion".to_string()),
            ..rig::model::ModelInfo::from_id("completion-model")
        };
        let provider_default_metadata = rig::model::ModelInfo::from_id("provider-model");

        let choices = model_choices(vec![
            chat,
            embedding,
            no_tools,
            completion,
            provider_default_metadata,
        ]);
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].id, "chat-model");
        assert_eq!(choices[0].name, "Chat Model");
        assert_eq!(choices[1].id, "provider-model");
    }

    #[tokio::test]
    async fn model_discovery_uses_provider_listing() {
        let app = Router::new().fallback(axum::routing::any(|| async {
            Json(json!({
                "data": [
                    {"id":"chat-model", "name":"Chat Model"}
                ]
            }))
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = OpenAIConfig::new("test-key")
            .with_base_url(format!("http://{address}/v1/"))
            .client();

        let models = list_model_choices(provider).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "chat-model");
        assert_eq!(models[0].name, "Chat Model");
        server.abort();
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
        assert!(
            validate_render_query(RenderQuery {
                pitch: 91.0,
                ..valid
            })
            .is_err()
        );
        assert!(validate_render_query(RenderQuery { x: 2049, ..valid }).is_err());
        assert!(
            validate_render_query(RenderQuery {
                width: 1024,
                height: 768,
                ..valid
            })
            .is_ok()
        );
        assert!(
            validate_render_query(RenderQuery {
                width: 1024,
                height: 769,
                ..valid
            })
            .is_err()
        );
        assert!(
            validate_render_query(RenderQuery {
                width: 1024,
                height: 1024,
                ..valid
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn stop_requires_header_and_an_active_run() {
        let state = test_state();
        let missing_header = match stop_handler(State(state.clone()), HeaderMap::new()).await {
            Err(error) => error,
            Ok(_) => panic!("stop without the required header should be rejected"),
        };
        assert_eq!(missing_header.0, StatusCode::BAD_REQUEST);

        let inactive = match stop_handler(State(state), stop_headers()).await {
            Err(error) => error,
            Ok(_) => panic!("stopping an inactive run should be rejected"),
        };
        assert_eq!(inactive.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn stop_cancels_feedback_wait_and_preserves_a_stopped_phase() {
        let state = test_state();
        mark_run_active(&state).await;
        let inner = state.0.clone();
        let worker = tokio::spawn(async move {
            tokio::select! {
                _ = inner.io.session_cancelled() => {}
                _ = inner.io.request_feedback("Which side should the entrance face?") => {
                    panic!("feedback unexpectedly received an answer")
                }
            }
            finish_run(&inner, "error", Some("cancelled".to_string())).await;
        });

        while state.0.io.snapshot().feedback_question.is_none() {
            tokio::task::yield_now().await;
        }
        let (status, Json(response)) = stop_handler(State(state.clone()), stop_headers())
            .await
            .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(response.stopping);
        assert_eq!(state.0.io.snapshot().phase, "stopping");
        assert!(state.0.control.lock().await.active);

        worker.await.unwrap();
        let data = state.0.io.snapshot();
        assert_eq!(data.phase, "stopped");
        assert!(data.error.is_none());
        assert!(data.feedback_question.is_none());
        assert!(!state.0.control.lock().await.active);

        state.0.io.reset();
        assert_eq!(state.0.io.snapshot().phase, "idle");
        let cancellation = state.0.io.session_cancelled();
        tokio::pin!(cancellation);
        tokio::select! {
            biased;
            _ = &mut cancellation => panic!("a new run inherited the old cancellation"),
            _ = tokio::task::yield_now() => {}
        }
    }

    #[tokio::test]
    async fn repeated_stop_is_safe_and_prompts_are_rejected_while_stopping() {
        let state = test_state();
        mark_run_active(&state).await;

        for expected in ["Stopping the agent.", "The agent is already stopping."] {
            let (status, Json(response)) = stop_handler(State(state.clone()), stop_headers())
                .await
                .unwrap();
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(response.message, expected);
        }

        let prompt_error = match prompt_handler(
            State(state.clone()),
            Json(PromptRequest {
                prompt: "add a doorway".to_string(),
                thinking_effort: ThinkingEffort::High,
                model: Some("ignored-model".to_string()),
                temperature: Some(1.3),
            }),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("directions should be rejected while the run is stopping"),
        };
        assert_eq!(prompt_error.0, StatusCode::CONFLICT);
        assert!(state.0.io.directions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn model_settings_on_active_prompt_remain_a_direction() {
        let state = test_state();
        mark_run_active(&state).await;

        let Json(response) = prompt_handler(
            State(state.clone()),
            Json(PromptRequest {
                prompt: "add a porch".to_string(),
                thinking_effort: ThinkingEffort::High,
                model: Some("ignored-model".to_string()),
                temperature: Some(1.6),
            }),
        )
        .await
        .unwrap();

        assert!(!response.started);
        assert!(response.queued);
        assert_eq!(state.0.io.snapshot().phase, "running");
        assert_eq!(
            state
                .0
                .io
                .directions
                .lock()
                .unwrap()
                .front()
                .map(String::as_str),
            Some("add a porch")
        );
    }

    #[tokio::test]
    async fn stop_and_completion_race_has_one_serialized_outcome() {
        let state = test_state();
        mark_run_active(&state).await;
        let stop = stop_handler(State(state.clone()), stop_headers());
        let finish = finish_run(&state.0, "completed", None);
        let (stop_result, ()) = tokio::join!(stop, finish);

        assert!(!state.0.control.lock().await.active);
        match (stop_result, state.0.io.snapshot().phase.as_str()) {
            (Ok((StatusCode::ACCEPTED, _)), "stopped") => {}
            (Err(ApiError(StatusCode::CONFLICT, _)), "completed") => {}
            (result, phase) => panic!("unexpected stop/completion outcome: {result:?}, {phase}"),
        }
    }

    #[test]
    fn queued_directions_are_consumed_once_then_auto_continue() {
        let io = WebIo::new();
        assert!(matches!(
            io.submit_prompt("add a doorway".to_string()),
            PromptDisposition::Queued
        ));
        assert_eq!(io.read_line(""), Some("add a doorway".to_string()));
        assert_eq!(io.read_line(""), Some(String::new()));
    }

    #[tokio::test]
    async fn feedback_wait_wakes_on_submission_and_preserves_queued_directions() {
        let io = WebIo::new();
        assert!(matches!(
            io.submit_prompt("add a doorway".to_string()),
            PromptDisposition::Queued
        ));
        let waiting = io.request_feedback("Which side should the entrance face?");
        tokio::pin!(waiting);
        assert_eq!(
            io.snapshot().feedback_question.as_deref(),
            Some("Which side should the entrance face?")
        );

        tokio::select! {
            biased;
            response = &mut waiting => panic!("feedback unexpectedly completed: {response:?}"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(matches!(
            io.submit_prompt("Face the path.".to_string()),
            PromptDisposition::Feedback
        ));
        assert_eq!(waiting.await, Some("Face the path.".to_string()));
        assert_eq!(io.snapshot().feedback_question, None);

        assert!(matches!(
            io.submit_prompt("Add a porch too.".to_string()),
            PromptDisposition::Queued
        ));
        assert_eq!(io.read_line(""), Some("add a doorway".to_string()));
        assert_eq!(io.read_line(""), Some("Add a porch too.".to_string()));
    }

    #[tokio::test]
    async fn feedback_submission_is_not_lost_before_wait_is_polled() {
        let io = WebIo::new();
        let waiting = io.request_feedback("What color should the roof be?");
        assert!(matches!(
            io.submit_prompt("Dark oak.".to_string()),
            PromptDisposition::Feedback
        ));
        assert_eq!(waiting.await, Some("Dark oak.".to_string()));
    }

    #[test]
    fn direction_queue_is_bounded_and_preserves_order() {
        let io = WebIo::new();
        for index in 0..MAX_QUEUED_DIRECTIONS {
            assert!(matches!(
                io.submit_prompt(index.to_string()),
                PromptDisposition::Queued
            ));
        }
        assert!(matches!(
            io.submit_prompt("overflow".to_string()),
            PromptDisposition::Full
        ));
        for index in 0..MAX_QUEUED_DIRECTIONS {
            assert_eq!(io.read_line(""), Some(index.to_string()));
        }
    }

    #[test]
    fn reset_discards_previous_run_but_keeps_revision_monotonic() {
        let io = WebIo::new();
        io.set_phase("error", Some("previous failure".to_string()));
        io.record("user", "previous prompt", true);
        assert!(matches!(
            io.submit_prompt("stale direction".to_string()),
            PromptDisposition::Queued
        ));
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
        assert!(
            io.export_signal
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        );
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
        assert_eq!(response.voxels[0].block, "minecraft:stone");
        assert_eq!(response.voxels[0].color, [125, 125, 125]);
    }

    #[test]
    fn world_snapshot_preserves_block_state_properties() {
        let mut world = World::new();
        world
            .place("oak_stairs[facing=north,half=bottom]", [3, 4, 5])
            .unwrap();
        let world = crate::tools::shared_world(world);

        let response = snapshot_voxels(&world, 9);

        assert_eq!(response.voxels.len(), 1);
        assert_eq!(
            response.voxels[0].block,
            "minecraft:oak_stairs[facing=north,half=bottom]"
        );
    }

    #[test]
    fn configured_server_resource_pack_is_served_as_a_zip() {
        let pack = default_resource_pack_from_bytes(
            "test-pack.zip".to_string(),
            b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0".to_vec(),
        )
        .unwrap();
        let response = default_resource_pack_response(Some(&pack)).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
        assert_eq!(response.headers()["x-resource-pack-name"], "test-pack.zip");
    }

    #[test]
    fn configured_resource_pack_path_loads_and_validates_the_zip() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "mbh-resource-pack-test-{}-{}.zip",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::write(&path, b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").unwrap();

        let pack = read_default_resource_pack(&path).unwrap();

        assert_eq!(pack.name, path.file_name().unwrap().to_string_lossy());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn configured_resource_pack_path_rejects_directories() {
        let error = read_default_resource_pack(&std::env::temp_dir())
            .err()
            .expect("a directory is not a resource-pack ZIP");
        assert!(error.contains("resource pack path must point to a ZIP file"));
    }

    #[tokio::test]
    async fn pack_upload_and_clear_are_shared_with_harness_io() {
        let io = Arc::new(WebIo::new());
        let state = WebState(Arc::new(WebInner {
            world: RwLock::new(fresh_world("schematics")),
            io: io.clone(),
            control: AsyncMutex::new(RunControl::default()),
            render_lock: AsyncMutex::new(()),
            output_path: PathBuf::from("build.litematic"),
            output_string: "build.litematic".to_string(),
            schematics_dir: "schematics".to_string(),
            model_name: "test".to_string(),
            openrouter_catalog: None,
            max_turns: 1,
            max_rounds: 1,
        }));
        let bytes = Bytes::from_static(b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        assert!(
            upload_resource_pack(State(state.clone()), HeaderMap::new(), bytes.clone())
                .await
                .is_err()
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        upload_resource_pack(State(state.clone()), headers.clone(), bytes)
            .await
            .unwrap();
        assert!(io.resource_pack().is_some());
        assert_eq!(io.pack_revision.load(Ordering::SeqCst), 1);
        assert!(
            upload_resource_pack(State(state.clone()), headers, Bytes::from_static(b"bad"))
                .await
                .is_err()
        );
        assert!(io.resource_pack().is_some());
        assert!(
            clear_resource_pack(State(state.clone()), HeaderMap::new())
                .await
                .is_err()
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("MinecraftBuildHarness"),
        );
        clear_resource_pack(State(state), headers).await.unwrap();
        assert!(io.resource_pack().is_none());
        assert_eq!(io.pack_revision.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn default_resource_pack_is_optional_and_validated() {
        assert_eq!(
            default_resource_pack_response(None).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        assert!(
            default_resource_pack_from_bytes("bad.zip".to_string(), b"not zip".to_vec()).is_err()
        );
        assert!(
            default_resource_pack_from_bytes(
                "large.zip".to_string(),
                vec![0; MAX_RESOURCE_PACK_BYTES as usize + 1],
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn download_tracks_the_current_world_across_run_phases_and_resets() {
        let state = test_state();
        let world = state.0.world.read().await.clone();
        world
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .place("stone", [-2, 1, 3])
            .unwrap();

        for phase in ["running", "error", "stopped", "completed"] {
            state.0.io.set_phase(phase, None);
            let Json(response) = state_handler(State(state.clone())).await;
            assert!(response.download_ready, "download unavailable in {phase}");
            assert_eq!(response.block_count, 1);
        }

        *state.0.world.write().await = crate::tools::shared_world(World::new());
        state.0.io.reset();
        let Json(response) = state_handler(State(state)).await;
        assert!(!response.download_ready);
        assert_eq!(response.block_count, 0);
    }

    #[tokio::test]
    async fn download_serializes_a_fresh_snapshot_without_exporting_or_changing_output() {
        let state = test_state();
        let configured_path = state.0.output_path.clone();
        let stale_output = b"stale configured schematic";
        std::fs::write(&configured_path, stale_output).unwrap();
        let world = state.0.world.read().await.clone();
        {
            let mut world = world.lock().unwrap_or_else(PoisonError::into_inner);
            world.place("stone", [-2, 1, 3]).unwrap();
            world.place("glass", [1, 2, 5]).unwrap();
        }
        state
            .0
            .io
            .set_phase("error", Some("model failed".to_string()));

        let response = download_handler(State(state.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"build.litematic\""
        );
        let first = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut first_blocks = read_downloaded_blocks(&first);
        first_blocks.sort();
        assert_eq!(
            first_blocks,
            vec![
                ([0, 0, 0], "minecraft:stone".to_string()),
                ([3, 1, 2], "minecraft:glass".to_string())
            ]
        );

        world
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .place("dirt", [2, 1, 3])
            .unwrap();
        let response = download_handler(State(state.clone())).await.unwrap();
        let second = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_ne!(first, second);
        let mut second_blocks = read_downloaded_blocks(&second);
        second_blocks.sort();
        assert_eq!(
            second_blocks,
            vec![
                ([0, 0, 0], "minecraft:stone".to_string()),
                ([3, 1, 2], "minecraft:glass".to_string()),
                ([4, 0, 0], "minecraft:dirt".to_string()),
            ]
        );

        assert_eq!(std::fs::read(&configured_path).unwrap(), stale_output);
        assert!(
            world
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .exported_path()
                .is_none()
        );
        assert_eq!(state.0.io.snapshot().phase, "error");
        std::fs::remove_file(configured_path).unwrap();
    }

    #[tokio::test]
    async fn download_rejects_empty_world_even_when_a_stale_output_exists() {
        let state = test_state();
        std::fs::write(&state.0.output_path, b"stale output").unwrap();
        let error = match download_handler(State(state.clone())).await {
            Err(error) => error,
            Ok(_) => panic!("empty world must not return a stale schematic"),
        };
        assert_eq!(error.0, StatusCode::NOT_FOUND);
        assert_eq!(
            std::fs::read(&state.0.output_path).unwrap(),
            b"stale output"
        );
        std::fs::remove_file(&state.0.output_path).unwrap();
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

    #[tokio::test]
    async fn selected_temperature_reaches_the_model_request() {
        let (base_url, server, requests) = start_mock_completion_server(
            false,
            json!({"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}),
        )
        .await;
        let state = test_state();
        let mut run = start_agent_with_settings_until_feedback(
            &state,
            &base_url,
            "gpt-4o-mini",
            ThinkingEffort::Default,
            Some(0.9),
        )
        .await;
        wait_for_feedback(&mut run, &state).await;

        let request = requests.lock().unwrap()[0].clone();
        assert_eq!(request["temperature"], 0.9);

        run.abort();
        let _ = run.await;
        server.abort();
    }

    #[tokio::test]
    async fn selected_thinking_effort_reaches_a_reasoning_model_request() {
        let (base_url, server, requests) = start_mock_completion_server(
            false,
            json!({"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}),
        )
        .await;
        let state = test_state();
        let mut run = start_agent_with_settings_until_feedback(
            &state,
            &base_url,
            "o3-mini",
            ThinkingEffort::High,
            None,
        )
        .await;
        wait_for_feedback(&mut run, &state).await;

        let request = requests.lock().unwrap()[0].clone();
        assert_eq!(request["reasoning_effort"], "high");
        assert!(request.get("temperature").is_none());

        run.abort();
        let _ = run.await;
        server.abort();
    }

    #[tokio::test]
    async fn streamed_completion_updates_web_cost_while_feedback_tool_is_waiting() {
        let (base_url, server, requests) = start_mock_completion_server(
            false,
            json!({"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}),
        )
        .await;
        let state = test_state();
        let mut run = start_agent_until_feedback(&state, &base_url, "gpt-4o-mini").await;
        wait_for_feedback(&mut run, &state).await;

        assert!(requests.lock().unwrap()[0].get("temperature").is_none());

        let Json(response) = state_handler(State(state.clone())).await;
        assert!(response.running);
        assert_eq!(
            response.feedback_question.as_deref(),
            Some("Which color should the roof be?")
        );
        let usage = serde_json::to_value(response.usage).unwrap();
        assert_eq!(usage["requests"], 1);
        assert_eq!(usage["input_tokens"], 10);
        assert_eq!(usage["output_tokens"], 4);
        assert!(usage["estimated_cost_usd"].as_f64().unwrap() > 0.0);
        assert_eq!(usage["cost_complete"], true);

        run.abort();
        let _ = run.await;
        server.abort();
    }

    #[tokio::test]
    async fn unary_fallback_updates_web_tokens_and_keeps_missing_cost_unavailable() {
        let (base_url, server, requests) = start_mock_completion_server(
            true,
            json!({"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}),
        )
        .await;
        let state = test_state();
        let mut run = start_agent_until_feedback(&state, &base_url, "unlisted-test-model").await;
        wait_for_feedback(&mut run, &state).await;

        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| request.get("temperature").is_none())
        );

        let Json(response) = state_handler(State(state.clone())).await;
        assert!(response.running);
        assert!(response.feedback_question.is_some());
        let usage = serde_json::to_value(response.usage).unwrap();
        assert_eq!(usage["requests"], 1);
        assert_eq!(usage["input_tokens"], 10);
        assert_eq!(usage["output_tokens"], 4);
        assert!(usage["estimated_cost_usd"].is_null());
        assert_eq!(usage["unpriced_requests"], 1);
        assert_eq!(usage["cost_complete"], false);

        run.abort();
        let _ = run.await;
        server.abort();
    }

    #[tokio::test]
    async fn state_serializes_usage_subtotals_and_a_new_run_resets_them() {
        let state = test_state();
        state.0.io.on_completion_usage(
            &rig::completion::Usage::new()
                .input_tokens(10)
                .output_tokens(4)
                .total_tokens(14)
                .cost(rig::completion::Cost::from_total(0.002)),
        );
        state.0.io.on_completion_usage(
            &rig::completion::Usage::new()
                .input_tokens(2)
                .output_tokens(1)
                .total_tokens(3),
        );

        let Json(response) = state_handler(State(state.clone())).await;
        let usage = serde_json::to_value(response.usage).unwrap();
        assert_eq!(usage["requests"], 2);
        assert_eq!(usage["input_tokens"], 12);
        assert_eq!(usage["output_tokens"], 5);
        assert_eq!(usage["estimated_cost_usd"], 0.002);
        assert_eq!(usage["unpriced_requests"], 1);
        assert_eq!(usage["cost_complete"], false);

        state.0.io.reset();
        let Json(response) = state_handler(State(state)).await;
        let usage = serde_json::to_value(response.usage).unwrap();
        assert_eq!(usage["requests"], 0);
        assert!(usage["estimated_cost_usd"].is_null());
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
