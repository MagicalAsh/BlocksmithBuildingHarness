//! Loopback-only browser front end for the build harness.

use crate::coordinator::{
    BuildSession, CoordinatorError, DefaultResourcePack, InitializationReservation,
    RenderResources, ServerCoordinator,
};
#[cfg(test)]
use crate::registry::SessionRegistryConfig;
use crate::registry::{SessionError as RegistryError, SessionHandle};
use crate::runtime::{AgentRecord, AgentStatus, RunningAgent};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use blocksmith_harness::io::{HarnessIo, IoFuture, SessionCancellation};
use blocksmith_harness::litematic_io::{write_litematic_bytes, SnapshotLayout};
use blocksmith_harness::openrouter::OpenRouterCatalog;
#[cfg(test)]
use blocksmith_harness::session::{
    build_agent_for_session, build_agent_with_settings, fresh_world, fresh_world_with_policy,
};
use blocksmith_harness::session::{
    build_agent_for_session_with_tool_policy, run_session_with_completion, SessionConfig,
    ThinkingEffort,
};
#[cfg(test)]
use blocksmith_harness::session::{run_session, SessionError};
use blocksmith_harness::tools::{HarnessToolPolicy, SharedWorld};
use blocksmith_harness::world::{
    AffectedPosition, AffectedPositions, SavedSchematicSummary, World,
};
use blocksmith_render::{
    block_rgb, render_to_png_with_pack, CameraSpec, RenderScene, ResourcePack,
};
use blocksmith_world_manager::world::WorldPolicy;
use flate2::read::GzDecoder;
use rig::catalog::{Catalog, Sampling};
use rig::providers::openai::{OpenAI, OpenAIConfig};
use rig::providers::registry::ProviderId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::net::TcpListener;
#[cfg(test)]
use tokio::sync::RwLock;
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};

const MAX_PROMPT_BYTES: usize = 4_000;
const MAX_QUEUED_DIRECTIONS: usize = 16;
const MAX_EVENTS: usize = 300;
const MAX_EVENT_MESSAGE_CHARS: usize = 12_000;
const MAX_AFFECTED_PER_EVENT: usize = 16_384;
const MAX_AFFECTED_TOTAL: usize = 131_072;
#[cfg(test)]
const MAX_RENDER_PIXELS: u64 = 786_432;
const MAX_RESOURCE_PACK_BYTES: u64 = 64 * 1024 * 1024;
const COMPLETION_BODY_OVERHEAD_BYTES: usize = MAX_PROMPT_BYTES + 64 * 1024;
const COMPLETION_IMAGE_WIDTH: u32 = 1024;
const COMPLETION_IMAGE_HEIGHT: u32 = 768;
const CAMERA_VERTICAL_FOV_RADIANS: f64 = std::f64::consts::FRAC_PI_4;
const MAX_MODEL_ID_CHARS: usize = 256;
const MAX_MODEL_ENTRIES_TO_SCAN: usize = 10_000;
const MAX_MODEL_CHOICES: usize = 500;
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Default, Serialize)]
struct UsageTotals {
    requests: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    has_token_usage: bool,
    tokens_complete: bool,
    estimated_cost_usd: Option<f64>,
    cost_complete: bool,
    priced_requests: u64,
    unpriced_requests: u64,
    incomplete_cost_requests: u64,
    unreported_usage_requests: u64,
    #[serde(skip)]
    usage: rig::completion::Usage,
}

impl UsageTotals {
    fn record(&mut self, usage: rig::completion::Usage) {
        let first = self.requests == 0;
        let complete = usage.input_tokens.is_some()
            && usage.output_tokens.is_some()
            && usage.total_tokens.is_some();
        self.has_token_usage |= usage.input_tokens.is_some()
            || usage.output_tokens.is_some()
            || usage.total_tokens.is_some();
        self.tokens_complete = if first {
            complete
        } else {
            self.tokens_complete && complete
        };
        self.usage += usage;
        self.input_tokens = self.usage.input_tokens;
        self.output_tokens = self.usage.output_tokens;
        self.total_tokens = self.usage.total_tokens;
        let complete = usage
            .cost
            .is_some_and(|cost| cost.is_complete() && cost.total.is_finite());
        self.cost_complete = if first {
            complete
        } else {
            self.cost_complete && complete
        };
        match usage.cost {
            Some(cost) if cost.total.is_finite() => {
                self.priced_requests = self.priced_requests.saturating_add(1);
                self.estimated_cost_usd =
                    Some(self.estimated_cost_usd.unwrap_or_default() + cost.total);
                if !cost.is_complete() {
                    self.incomplete_cost_requests = self.incomplete_cost_requests.saturating_add(1);
                }
            }
            _ => self.unpriced_requests = self.unpriced_requests.saturating_add(1),
        }
        if !usage.is_reported() {
            self.unreported_usage_requests = self.unreported_usage_requests.saturating_add(1);
        }
        self.requests = self.requests.saturating_add(1);
    }
}

#[derive(Clone)]
struct WebState(Arc<WebInner>);

struct WebInner {
    coordinator: ServerCoordinator,
    sessions: Mutex<HashMap<String, Arc<WebSession>>>,
    #[cfg(test)]
    world: RwLock<SharedWorld>,
    io: Arc<WebIo>,
    #[cfg(test)]
    control: AsyncMutex<RunControl>,
    #[cfg(test)]
    output_path: PathBuf,
    #[cfg(test)]
    output_string: String,
    schematics_dir: String,
    model_name: String,
    openrouter_catalog: Option<OpenRouterCatalog>,
    max_turns: usize,
    max_rounds: usize,
}

struct WebSession {
    build: Arc<BuildSession>,
    agents: Mutex<HashMap<String, Arc<WebIo>>>,
}

#[cfg(test)]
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

pub(crate) struct WebIo {
    read_only: bool,
    lifecycle: Mutex<()>,
    data: Mutex<UiData>,
    directions: Mutex<VecDeque<String>>,
    feedback: Mutex<Option<PendingFeedback>>,
    yield_input: Mutex<Option<PendingYield>>,
    yield_signal: Mutex<Arc<Notify>>,
    next_feedback_id: AtomicU64,
    cancellation: SessionCancellation,
    agent_record: Mutex<Option<Weak<AgentRecord>>>,
    resource_pack: Arc<Mutex<Option<DefaultResourcePack>>>,
    pack_revision: Arc<AtomicU64>,
    render_lock: Arc<AsyncMutex<()>>,
}

struct PendingFeedback {
    id: u64,
    sender: oneshot::Sender<String>,
}

struct PendingYield {
    sender: Option<oneshot::Sender<String>>,
    receiver: Option<oneshot::Receiver<String>>,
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
    Yielded,
    Queued,
    Full,
}

impl WebIo {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_resources(Arc::new(RenderResources::new()))
    }

    fn with_resources(resources: Arc<RenderResources>) -> Self {
        Self::with_resources_mode(resources, false)
    }

    pub(crate) fn for_subagent(resources: Arc<RenderResources>) -> Self {
        Self::with_resources_mode(resources, true)
    }

    fn with_resources_mode(resources: Arc<RenderResources>, read_only: bool) -> Self {
        Self {
            read_only,
            lifecycle: Mutex::new(()),
            data: Mutex::new(UiData::default()),
            directions: Mutex::new(VecDeque::new()),
            feedback: Mutex::new(None),
            yield_input: Mutex::new(None),
            yield_signal: Mutex::new(Arc::new(Notify::new())),
            next_feedback_id: AtomicU64::new(1),
            cancellation: SessionCancellation::default(),
            agent_record: Mutex::new(None),
            resource_pack: resources.resource_pack.clone(),
            pack_revision: resources.pack_revision.clone(),
            render_lock: resources.render_lock.clone(),
        }
    }

    #[cfg(test)]
    fn reset(&self) {
        let mut feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
        feedback.take();
        self.yield_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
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
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) fn record(&self, kind: &str, message: impl AsRef<str>, changes_world: bool) {
        self.record_with_positions(kind, message, changes_world, None);
    }

    fn clear_pending_yield(&self) {
        self.yield_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    pub(crate) fn set_agent_record(&self, record: &Arc<AgentRecord>) {
        *self
            .agent_record
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(record));
    }

    fn pause_agent(&self) {
        if let Some(record) = self
            .agent_record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
        {
            record.pause();
        }
    }

    fn notify_yield(&self) {
        self.yield_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .notify_one();
    }

    fn clear_yield_signal(&self) {
        *self
            .yield_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(Notify::new());
    }

    fn expire(&self) {
        self.set_phase("expired", None);
        self.record("status", "Session expired; agent was cleaned up.", false);
        self.clear_pending_yield();
        self.cancel_session();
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

    pub(crate) fn set_phase(&self, phase: &str, error: Option<String>) {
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
        let mut yield_input = self
            .yield_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = yield_input.as_mut() {
            if pending
                .sender
                .take()
                .is_some_and(|sender| sender.send(prompt.clone()).is_ok())
            {
                let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
                data.phase = "running".to_string();
                data.error = None;
                drop(data);
                drop(yield_input);
                self.record("user", prompt, false);
                return PromptDisposition::Yielded;
            }
            yield_input.take();
        }
        drop(yield_input);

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
        drop(feedback);

        let mut directions = self
            .directions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if directions.len() >= MAX_QUEUED_DIRECTIONS {
            return PromptDisposition::Full;
        }
        directions.push_back(prompt.clone());
        drop(directions);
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

    fn begin_yield(&self, message: &str) -> bool {
        let (sender, receiver) = oneshot::channel();
        let mut pending = self
            .yield_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending.is_some() {
            return false;
        }
        *pending = Some(PendingYield {
            sender: Some(sender),
            receiver: Some(receiver),
        });
        drop(pending);
        self.set_phase("yielded", None);
        self.record("status", format!("Agent yielded: {message}"), false);
        self.pause_agent();
        self.notify_yield();
        true
    }

    fn begin_error_pause(&self, message: &str) -> bool {
        self.clear_yield_signal();
        let (sender, receiver) = oneshot::channel();
        let mut pending = self
            .yield_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending.is_some() {
            return false;
        }
        *pending = Some(PendingYield {
            sender: Some(sender),
            receiver: Some(receiver),
        });
        drop(pending);
        self.set_phase("yielded", Some(message.to_string()));
        self.record("error", message, false);
        self.record(
            "status",
            "Agent paused after a model failure; waiting for input.",
            false,
        );
        self.pause_agent();
        true
    }

    fn request_pause(&self) -> bool {
        let (sender, receiver) = oneshot::channel();
        let mut pending = self
            .yield_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending.is_some() {
            return false;
        }
        *pending = Some(PendingYield {
            sender: Some(sender),
            receiver: Some(receiver),
        });
        drop(pending);
        self.set_phase("yielded", None);
        self.record("status", "Agent paused by user.", false);
        self.pause_agent();
        self.notify_yield();
        true
    }

    fn wait_for_yield_response(&self) -> IoFuture<'_, Option<String>> {
        let receiver = self
            .yield_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|pending| pending.receiver.take());
        Box::pin(async move {
            let response = match receiver {
                Some(receiver) => receiver.await.ok(),
                None => None,
            };
            self.yield_input
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            response
        })
    }
}

impl HarnessIo for WebIo {
    fn render_lock(&self) -> Option<Arc<AsyncMutex<()>>> {
        Some(self.render_lock.clone())
    }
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

    fn begin_yield(&self, message: &str) -> bool {
        WebIo::begin_yield(self, message)
    }

    fn begin_error_pause(&self, message: &str) -> bool {
        WebIo::begin_error_pause(self, message)
    }

    fn yield_requested(&self) -> IoFuture<'_, ()> {
        let signal = self
            .yield_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Box::pin(async move { signal.notified().await })
    }

    fn wait_for_yield_response(&self) -> IoFuture<'_, Option<String>> {
        WebIo::wait_for_yield_response(self)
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
    #[serde(default)]
    max_turns: Option<Value>,
}

struct CompletionRequest {
    prompt: String,
    thinking_effort: ThinkingEffort,
    model: Option<String>,
    temperature: Option<f64>,
    max_turns: Option<Value>,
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

#[derive(Deserialize)]
struct SceneQuery {
    hidden_layers: Option<String>,
}

#[derive(Deserialize)]
struct SavedSceneQuery {
    name: String,
}

fn hidden_layer_names(query: Option<String>) -> HashSet<String> {
    query
        .unwrap_or_default()
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Deserialize)]
struct LayerEnabledRequest {
    enabled: bool,
}

#[cfg(test)]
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

#[derive(Serialize)]
struct SavedSceneResponse {
    name: String,
    revision: u64,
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
    let coordinator = ServerCoordinator::from_env()?;
    let output_root = coordinator.output_root().to_path_buf();
    let result = serve_with_coordinator(
        coordinator,
        output_path,
        schematics_dir,
        max_turns,
        max_rounds,
        resource_pack_path,
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&output_root).await;
    result
}

/// Start the browser interface using a coordinator that can also be shared
/// with another server transport in this process.
pub async fn serve_with_coordinator(
    coordinator: ServerCoordinator,
    _output_path: String,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
    resource_pack_path: Option<PathBuf>,
) -> Result<(), String> {
    serve_with_coordinator_and_shutdown(
        coordinator,
        _output_path,
        schematics_dir,
        max_turns,
        max_rounds,
        resource_pack_path,
        std::future::pending(),
    )
    .await
}

pub async fn serve_with_coordinator_and_shutdown<F>(
    coordinator: ServerCoordinator,
    _output_path: String,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
    resource_pack_path: Option<PathBuf>,
    shutdown: F,
) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    serve_with_coordinator_and_routes(
        coordinator,
        _output_path,
        schematics_dir,
        max_turns,
        max_rounds,
        resource_pack_path,
        None,
        None,
        shutdown,
    )
    .await
}

/// Start the browser interface and mount the MCP endpoints on the same
/// listener and port.
#[cfg(feature = "mcp")]
pub async fn serve_with_coordinator_and_mcp_and_shutdown<F>(
    coordinator: ServerCoordinator,
    _output_path: String,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
    resource_pack_path: Option<PathBuf>,
    mut mcp_config: crate::mcp::McpServerConfig,
    shutdown: F,
) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let address = web_listen_address()?;
    mcp_config.listen_addr = address;
    let mcp_message = crate::mcp::listening_message(address, &mcp_config);
    let mcp_router = crate::mcp::router(coordinator.clone(), mcp_config)?;
    serve_with_coordinator_and_routes(
        coordinator,
        _output_path,
        schematics_dir,
        max_turns,
        max_rounds,
        resource_pack_path,
        Some(mcp_router),
        Some(mcp_message),
        shutdown,
    )
    .await
}

fn web_listen_address() -> Result<SocketAddr, String> {
    let port = match std::env::var("WEB_PORT") {
        Ok(value) => value
            .parse::<u16>()
            .map_err(|_| "WEB_PORT must be a valid port number".to_string())?,
        Err(_) => 8080,
    };
    Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
}

async fn serve_with_coordinator_and_routes<F>(
    coordinator: ServerCoordinator,
    _output_path: String,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
    resource_pack_path: Option<PathBuf>,
    extra_router: Option<Router>,
    mcp_message: Option<String>,
    shutdown: F,
) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let model_name = std::env::var("MODEL")
        .ok()
        .filter(|model| !model.trim().is_empty())
        .ok_or("MODEL environment variable is not set")?;
    OpenAIConfig::from_env().map_err(|error| {
        format!("OpenAI configuration error ({error}); set OPENAI_BASE_URL and OPENAI_API_KEY")
    })?;
    let base_url = std::env::var("OPENAI_BASE_URL").unwrap_or_default();
    let api_key = std::env::var("OPENAI_API_KEY").ok();
    let openrouter_catalog =
        OpenRouterCatalog::load_if_openrouter(&base_url, api_key.as_deref()).await;

    let address = web_listen_address()?;
    let default_resource_pack = resource_pack_path
        .as_deref()
        .map(read_default_resource_pack)
        .transpose()?;
    let resources = coordinator.render_resources();
    if let Some(default_resource_pack) = default_resource_pack {
        *resources
            .resource_pack
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(default_resource_pack);
    }
    let io = Arc::new(WebIo::with_resources(resources));
    let state = WebState(Arc::new(WebInner {
        coordinator,
        sessions: Mutex::new(HashMap::new()),
        #[cfg(test)]
        world: RwLock::new(fresh_world(&schematics_dir)),
        io,
        #[cfg(test)]
        control: AsyncMutex::new(RunControl::default()),
        #[cfg(test)]
        output_path: PathBuf::from(&_output_path),
        #[cfg(test)]
        output_string: _output_path,
        schematics_dir,
        model_name,
        openrouter_catalog,
        max_turns,
        max_rounds,
    }));

    let web_app = router(state.clone());
    let app = match extra_router {
        Some(extra_router) => web_app.merge(extra_router),
        None => web_app,
    };
    let listener = TcpListener::bind(address)
        .await
        .map_err(|error| format!("cannot bind web UI to {address}: {error}"))?;
    let cleanup_state = state.clone();
    let cleanup_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            cleanup_sessions(&cleanup_state).await;
        }
    });

    println!("Minecraft Build Harness UI: http://{address}/");
    if let Some(message) = mcp_message {
        println!("{message}");
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|error| format!("web server failed: {error}"));
    cleanup_task.abort();
    result
}

fn router(state: WebState) -> Router {
    let max_upload_bytes = state.0.coordinator.policy().max_upload_bytes;
    let upload_body_limit = if max_upload_bytes == 0 {
        crate::config::DEFAULT_MAX_UPLOAD_BYTES
    } else {
        max_upload_bytes
    };
    Router::new()
        .route("/", get(index))
        .route("/app.css", get(stylesheet))
        .route("/app.js", get(script))
        .route("/api/models", get(models_handler))
        .route("/api/model-capabilities", get(model_capabilities_handler))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/sessions/{session}/join", post(join_session))
        .route("/api/sessions/{session}/state", get(session_state))
        .route("/api/sessions/{session}/scene", get(session_scene))
        .route(
            "/api/sessions/{session}/saved-scene",
            get(session_saved_scene),
        )
        .route(
            "/api/sessions/{session}/layers/{layer}",
            put(set_layer_enabled),
        )
        .route("/api/sessions/{session}/render.png", get(session_render))
        .route("/api/sessions/{session}/download", get(session_download))
        .route("/api/sessions/{session}/agents", post(create_agent))
        .route(
            "/api/sessions/{session}/agents/{agent}/prompt",
            post(agent_prompt),
        )
        .route(
            "/api/sessions/{session}/agents/{agent}/stop",
            post(agent_stop),
        )
        .route(
            "/api/sessions/{session}/agents/{agent}/events",
            get(agent_events),
        )
        .route(
            "/api/sessions/{session}/agents/{agent}/events/{event}/affected",
            get(agent_affected),
        )
        .route(
            "/api/sessions/{session}/completion",
            post(session_completion).layer(DefaultBodyLimit::max(
                upload_body_limit.saturating_add(COMPLETION_BODY_OVERHEAD_BYTES),
            )),
        )
        .route(
            "/api/schematic-preview",
            post(schematic_preview_handler).layer(DefaultBodyLimit::max(upload_body_limit)),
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
        .with_state(state)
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

const RENDERER_SCRIPT: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/renderer/minecraft_render.js"));
const RENDERER_WASM_GZ: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/renderer/minecraft_render_bg.wasm.gz"
));
static RENDERER_WASM: OnceLock<Result<Bytes, String>> = OnceLock::new();

async fn renderer_script() -> Response {
    renderer_artifact_response(
        Bytes::from_static(RENDERER_SCRIPT),
        "text/javascript; charset=utf-8",
    )
}

async fn renderer_wasm() -> Result<Response, ApiError> {
    let bytes = RENDERER_WASM.get_or_init(|| {
        let mut decoder = GzDecoder::new(RENDERER_WASM_GZ);
        let mut bytes = Vec::new();
        decoder
            .read_to_end(&mut bytes)
            .map_err(|error| format!("failed to decompress embedded renderer: {error}"))?;
        if !bytes.starts_with(b"\0asm") {
            return Err("decompressed renderer is not a WebAssembly module".to_string());
        }
        Ok(Bytes::from(bytes))
    });
    let bytes = bytes
        .as_ref()
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(renderer_artifact_response(
        bytes.clone(),
        "application/wasm",
    ))
}

fn renderer_artifact_response(bytes: Bytes, content_type: &'static str) -> Response {
    let mut response = bytes.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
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

fn validate_max_turns(max_turns: Option<Value>) -> Result<Option<usize>, String> {
    let Some(value) = max_turns else {
        return Ok(None);
    };
    let turns = match value {
        Value::Number(number) => number
            .as_u64()
            .and_then(|turns| usize::try_from(turns).ok()),
        Value::String(value) if value.trim().eq_ignore_ascii_case("infinity") => {
            return Ok(Some(usize::MAX));
        }
        Value::String(value) => value.trim().parse::<usize>().ok(),
        _ => None,
    };
    match turns {
        Some(turns) if [32, 64, 128, 256, 512].contains(&turns) => Ok(Some(turns)),
        _ => Err("max_turns must be 32, 64, 128, 256, 512, or infinity".to_string()),
    }
}

fn resolve_max_turns(max_turns: Option<Value>, configured: usize) -> Result<usize, String> {
    Ok(validate_max_turns(max_turns)?.unwrap_or(configured))
}

async fn parse_completion_request(
    mut multipart: Multipart,
    max_upload_bytes: usize,
) -> Result<CompletionRequest, ApiError> {
    let mut prompt = None;
    let mut thinking_effort = None;
    let mut model = None;
    let mut temperature = None;
    let mut max_turns = None;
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
                    if bytes.len().saturating_add(chunk.len()) > max_upload_bytes {
                        return Err(schematic_upload_limit_error(max_upload_bytes));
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
            "max_turns" => {
                if max_turns.is_some() {
                    return Err(ApiError(
                        StatusCode::BAD_REQUEST,
                        "completion form contains duplicate max_turns fields".to_string(),
                    ));
                }
                let value = field.text().await.map_err(|error| {
                    ApiError(
                        StatusCode::BAD_REQUEST,
                        format!("invalid max_turns field: {error}"),
                    )
                })?;
                validate_max_turns(Some(Value::String(value.clone())))
                    .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
                max_turns = Some(Value::String(value));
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
        max_turns,
        schematic: schematic.ok_or_else(|| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "a .litematic schematic file is required".to_string(),
            )
        })?,
    })
}

fn schematic_upload_limit_error(max_upload_bytes: usize) -> ApiError {
    if max_upload_bytes == 0 {
        ApiError(
            StatusCode::FORBIDDEN,
            "schematic uploads are disabled".to_string(),
        )
    } else {
        ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("schematic upload must be at most {max_upload_bytes} bytes"),
        )
    }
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

fn completion_world_from_bytes(
    bytes: &[u8],
    schematics_dir: &str,
    policy: WorldPolicy,
) -> Result<SharedWorld, String> {
    let blocks = blocksmith_harness::litematic_io::read_blocks_from_bytes(
        bytes,
        &blocksmith_harness::litematic_io::RegionSelector::All,
    )
    .map_err(|error| format!("invalid uploaded schematic: {error}"))?;
    let mut world = World::with_policy(policy).map_err(|error| error.to_string())?;
    world.set_schematics_dir(schematics_dir.to_string());
    world
        .load_user_provided(blocks)
        .map_err(|error| error.to_string())?;
    Ok(blocksmith_harness::tools::shared_world(world))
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

#[cfg(test)]
fn validate_render_query(query: RenderQuery) -> Result<(CameraSpec, u32, u32), String> {
    validate_render_query_with_pixel_limit(query, MAX_RENDER_PIXELS)
}

#[cfg(test)]
fn harness_tool_policy(coordinator: &ServerCoordinator) -> HarnessToolPolicy {
    crate::subagent::harness_tool_policy(coordinator, None)
}

fn harness_tool_policy_with_spawner(
    coordinator: &ServerCoordinator,
    build: Arc<BuildSession>,
    schematics_dir: &str,
    max_turns: usize,
    max_rounds: usize,
) -> HarnessToolPolicy {
    let runtime = crate::subagent::SubagentRuntime::new(
        coordinator.clone(),
        build,
        schematics_dir,
        max_turns,
        max_rounds,
    );
    crate::subagent::harness_tool_policy(coordinator, Some(runtime.spawner()))
}

fn validate_render_query_with_pixel_limit(
    query: RenderQuery,
    max_pixels: u64,
) -> Result<(CameraSpec, u32, u32), String> {
    if !(-2048..=2048).contains(&query.x)
        || !(-2048..=2048).contains(&query.y)
        || !(-2048..=2048).contains(&query.z)
    {
        return Err("camera coordinates must be within [-2048, 2048]".to_string());
    }
    if !(16..=1024).contains(&query.width) || !(16..=1024).contains(&query.height) {
        return Err("render width and height must each be within 16..=1024".to_string());
    }
    if u64::from(query.width) * u64::from(query.height) > max_pixels {
        return Err(format!("render size may not exceed {max_pixels} pixels"));
    }
    let camera = CameraSpec::new([query.x, query.y, query.z], query.yaw, query.pitch);
    camera.validate()?;
    Ok((camera, query.width, query.height))
}

fn snapshot_scene(world: &SharedWorld) -> RenderScene {
    let world = world.lock().unwrap_or_else(PoisonError::into_inner);
    RenderScene::from_map(&world.composite())
}

#[cfg(test)]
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

fn download_ready(block_count: usize) -> bool {
    block_count > 0
}

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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
    let max_upload_bytes = state.0.coordinator.policy().max_upload_bytes;
    if max_upload_bytes == 0 {
        return Err(schematic_upload_limit_error(0));
    }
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
    if body.len() > max_upload_bytes {
        return Err(schematic_upload_limit_error(max_upload_bytes));
    }

    let schematics_dir = state.0.schematics_dir.clone();
    let world_policy = state.0.coordinator.policy().world_policy();
    let preview = tokio::task::spawn_blocking(move || {
        let world = completion_world_from_bytes(&body, &schematics_dir, world_policy)?;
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

#[cfg(test)]
async fn prompt_handler(
    State(state): State<WebState>,
    Json(request): Json<PromptRequest>,
) -> Result<Json<PromptResponse>, ApiError> {
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let max_turns = resolve_max_turns(request.max_turns.clone(), state.0.max_turns)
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
            PromptDisposition::Yielded => Ok(Json(PromptResponse {
                started: false,
                queued: false,
                message: "Response sent; continuing the yielded agent.",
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
    let world = fresh_world_with_policy(
        &state.0.schematics_dir,
        state.0.coordinator.policy().world_policy(),
    );
    let io: Arc<dyn HarnessIo> = state.0.io.clone();
    let image_input_override = state
        .0
        .openrouter_catalog
        .as_ref()
        .and_then(|catalog| catalog.model(&model_name))
        .and_then(|model| model.supports_image_input());
    let agent =
        blocksmith_harness::session::build_agent_with_settings_and_image_input_and_tool_policy(
            provider.chat(&model_name),
            &world,
            &io,
            &state.0.output_string,
            &state.0.schematics_dir,
            request.thinking_effort,
            temperature,
            image_input_override,
            harness_tool_policy(&state.0.coordinator),
        );
    let config = SessionConfig {
        initial_prompt: prompt.clone(),
        initial_images: None,
        interactive: true,
        max_turns,
        max_rounds: state.0.max_rounds,
        export_path: state.0.output_string.clone(),
    };

    *state.0.world.write().await = world.clone();
    state.0.io.reset();
    state.0.io.set_phase("running", None);
    state.0.io.record("user", prompt, false);
    control.active = true;
    let inner = state.0.clone();
    tokio::spawn(async move {
        let result = run_session(&agent, &world, io.as_ref(), &config).await;
        let (phase, error) = match result {
            Ok(_) => ("completed", None),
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

#[cfg(test)]
async fn completion_handler(
    State(state): State<WebState>,
    multipart: Multipart,
) -> Result<Json<PromptResponse>, ApiError> {
    let max_upload_bytes = state.0.coordinator.policy().max_upload_bytes;
    if max_upload_bytes == 0 {
        return Err(schematic_upload_limit_error(0));
    }
    let request = parse_completion_request(multipart, max_upload_bytes).await?;
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let max_turns = resolve_max_turns(request.max_turns.clone(), state.0.max_turns)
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
    let world_policy = state.0.coordinator.policy().world_policy();
    let world = tokio::task::spawn_blocking(move || {
        completion_world_from_bytes(&bytes, &schematics_dir, world_policy)
    })
    .await
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;

    let scene = snapshot_scene(&world);
    let render_guard = state.0.io.render_lock.clone().lock_owned().await;
    let pack = state.0.io.resource_pack();
    let images = tokio::task::spawn_blocking(move || {
        let _guard = render_guard;
        capture_completion_images(&scene, pack.as_deref())
    })
    .await
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not capture the schematic views: {error}"),
        )
    })?;

    let io: Arc<dyn HarnessIo> = state.0.io.clone();
    let agent =
        blocksmith_harness::session::build_agent_with_settings_and_image_input_and_tool_policy(
            provider.chat(&model_name),
            &world,
            &io,
            &state.0.output_string,
            &state.0.schematics_dir,
            request.thinking_effort,
            temperature,
            image_input_override,
            harness_tool_policy(&state.0.coordinator),
        );
    let config = SessionConfig {
        initial_prompt: prompt.clone(),
        initial_images: Some(images),
        interactive: true,
        max_turns,
        max_rounds: state.0.max_rounds,
        export_path: state.0.output_string.clone(),
    };

    *state.0.world.write().await = world.clone();
    state.0.io.reset();
    state.0.io.set_phase("running", None);
    state.0.io.record("user", prompt, false);
    control.active = true;
    let inner = state.0.clone();
    tokio::spawn(async move {
        let result = run_session(&agent, &world, io.as_ref(), &config).await;
        let (phase, error) = match result {
            Ok(_) => ("completed", None),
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
async fn render_handler(
    State(state): State<WebState>,
    Query(query): Query<RenderQuery>,
) -> Result<Response, ApiError> {
    let (camera, width, height) =
        validate_render_query(query).map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let render_guard = state.0.io.render_lock.clone().lock_owned().await;
    let world = state.0.world.read().await.clone();
    let scene = snapshot_scene(&world);
    let pack = state.0.io.resource_pack();
    let png = tokio::task::spawn_blocking(move || {
        let _guard = render_guard;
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

#[cfg(test)]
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
        let (layout, _) = SnapshotLayout::try_from_blocks(blocks)?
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

impl From<RegistryError> for ApiError {
    fn from(error: RegistryError) -> Self {
        let status = match error {
            RegistryError::SessionNotFound => StatusCode::NOT_FOUND,
            RegistryError::AgentLimitReached | RegistryError::SessionLimitReached => {
                StatusCode::TOO_MANY_REQUESTS
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, error.to_string())
    }
}

impl From<CoordinatorError> for ApiError {
    fn from(error: CoordinatorError) -> Self {
        match error {
            CoordinatorError::Session(error) => Self::from(error),
            other @ (CoordinatorError::InitializationInProgress
            | CoordinatorError::SessionEstablished) => {
                Self(StatusCode::CONFLICT, other.to_string())
            }
        }
    }
}

fn resolve_session(
    state: &WebState,
    id: &str,
) -> Result<(SessionHandle, Arc<WebSession>), ApiError> {
    let build = state.0.coordinator.lookup(id)?;
    let handle = build.handle().clone();
    let session = web_session_for_build(state, build);
    Ok((handle, session))
}

fn web_session_for_build(state: &WebState, build: Arc<BuildSession>) -> Arc<WebSession> {
    state
        .0
        .sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(build.id().to_owned())
        .or_insert_with(|| {
            Arc::new(WebSession {
                build,
                agents: Mutex::new(HashMap::new()),
            })
        })
        .clone()
}

fn resolve_agent(
    state: &WebState,
    session: &str,
    agent: &str,
) -> Result<(SessionHandle, Arc<WebSession>, Arc<WebIo>), ApiError> {
    let (handle, build) = resolve_session(state, session)?;
    let io = build
        .agents
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(agent)
        .cloned()
        .or_else(|| {
            build
                .build
                .runtime()
                .agent(agent)
                .and_then(|record| record.web_io())
        })
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "agent not found".into()))?;
    Ok((handle, build, io))
}

async fn cleanup_sessions(state: &WebState) {
    if let Ok(expired) = state.0.coordinator.cleanup_expired() {
        for build in expired {
            let session = state
                .0
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&build.id);
            if let Some(session) = session {
                for io in session
                    .agents
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .values()
                {
                    io.expire();
                }
            }
            let _ = tokio::fs::remove_dir_all(build.output_dir).await;
        }
    }
}

#[derive(Serialize)]
struct SessionIdResponse {
    session_id: String,
}

#[derive(Serialize)]
struct SessionListResponse {
    sessions: Vec<String>,
    public_sessions: bool,
}

async fn list_sessions(
    State(state): State<WebState>,
) -> Result<Json<SessionListResponse>, ApiError> {
    if !state.0.coordinator.policy().public_sessions {
        return Ok(Json(SessionListResponse {
            sessions: Vec::new(),
            public_sessions: false,
        }));
    }
    let sessions = state.0.coordinator.registry().active_ids()?;
    Ok(Json(SessionListResponse {
        sessions,
        public_sessions: true,
    }))
}

async fn create_session(
    State(state): State<WebState>,
) -> Result<Json<SessionIdResponse>, ApiError> {
    let mut world = state
        .0
        .coordinator
        .new_world()
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    world.set_schematics_dir(state.0.schematics_dir.clone());
    let build = state
        .0
        .coordinator
        .create_shared_world(blocksmith_harness::tools::shared_world(world))?;
    let id = build.id().to_owned();
    web_session_for_build(&state, build);
    Ok(Json(SessionIdResponse { session_id: id }))
}

async fn join_session(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<SessionIdResponse>, ApiError> {
    let build = state.0.coordinator.join(&id)?;
    web_session_for_build(&state, build);
    Ok(Json(SessionIdResponse { session_id: id }))
}

#[derive(Serialize)]
struct SessionStateResponse {
    session_id: String,
    max_upload_bytes: usize,
    revision: u64,
    block_count: usize,
    download_ready: bool,
    pack_revision: u64,
    layers: Value,
    saved_builds: Vec<SavedSchematicSummary>,
    agents: Vec<AgentSummary>,
}

#[derive(Serialize)]
struct AgentSummary {
    agent_id: String,
    phase: String,
    error: Option<String>,
    read_only: bool,
}

async fn session_state(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<SessionStateResponse>, ApiError> {
    let max_upload_bytes = state.0.coordinator.policy().max_upload_bytes;
    let (handle, build) = resolve_session(&state, &id)?;
    let (revision, block_count, layers, saved_builds) = {
        let world = handle.lock_world()?;
        (
            world.revision(),
            world.composite().len(),
            world.layer_list(),
            world.saved_schematic_summaries(),
        )
    };
    let mut agents: Vec<AgentSummary> = build
        .agents
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(id, io)| {
            let data = io.snapshot();
            AgentSummary {
                agent_id: id.clone(),
                phase: data.phase,
                error: data.error,
                read_only: io.is_read_only(),
            }
        })
        .collect();
    for record in build.build.runtime().agents() {
        let Some(io) = record.web_io() else {
            continue;
        };
        if agents.iter().any(|item| item.agent_id == record.id()) {
            continue;
        }
        let data = io.snapshot();
        agents.push(AgentSummary {
            agent_id: record.id().to_owned(),
            phase: data.phase,
            error: data.error,
            read_only: io.is_read_only(),
        });
    }
    Ok(Json(SessionStateResponse {
        session_id: id,
        max_upload_bytes,
        revision,
        block_count,
        download_ready: download_ready(block_count),
        pack_revision: state.0.io.pack_revision.load(Ordering::SeqCst),
        layers,
        saved_builds,
        agents,
    }))
}

async fn session_scene(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<SceneQuery>,
) -> Result<Json<SceneResponse>, ApiError> {
    let (handle, _) = resolve_session(&state, &id)?;
    let hidden_layers = hidden_layer_names(query.hidden_layers);
    let (revision, scene) = {
        let world = handle.lock_world()?;
        (
            world.revision(),
            RenderScene::from_map(&world.composite_excluding_layers(&hidden_layers)),
        )
    };
    Ok(Json(SceneResponse {
        revision,
        voxels: serialize_scene_voxels(scene),
    }))
}

async fn session_saved_scene(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<SavedSceneQuery>,
) -> Result<Json<SavedSceneResponse>, ApiError> {
    let (handle, _) = resolve_session(&state, &id)?;
    let (size, revision, scene) = {
        let world = handle.lock_world()?;
        let Some((size, revision, blocks)) = world.saved_schematic_snapshot(&query.name) else {
            return Err(ApiError(
                StatusCode::NOT_FOUND,
                format!(
                    "saved build '{}' was not found in this session",
                    query.name.trim()
                ),
            ));
        };
        (size, revision, RenderScene::from_map(blocks))
    };
    Ok(Json(SavedSceneResponse {
        name: query.name.trim().to_string(),
        revision,
        bounds: [[0, 0, 0], [size[0] - 1, size[1] - 1, size[2] - 1]],
        voxels: serialize_scene_voxels(scene),
    }))
}

async fn set_layer_enabled(
    State(state): State<WebState>,
    AxumPath((id, layer)): AxumPath<(String, String)>,
    Json(request): Json<LayerEnabledRequest>,
) -> Result<Json<Value>, ApiError> {
    let (handle, _) = resolve_session(&state, &id)?;
    let layers = {
        let mut world = handle.lock_world()?;
        let was_enabled = world.layer_list()["layers"]
            .as_array()
            .and_then(|layers| layers.iter().find(|entry| entry["name"] == layer))
            .and_then(|entry| entry["enabled"].as_bool());
        world
            .layer_set_enabled(&layer, request.enabled)
            .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
        if was_enabled != Some(request.enabled) {
            world.mark_changed();
        }
        world.layer_list()
    };
    let revision = handle.revision()?;
    Ok(Json(json!({ "revision": revision, "layers": layers })))
}

async fn session_render(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<RenderQuery>,
) -> Result<Response, ApiError> {
    let (handle, _) = resolve_session(&state, &id)?;
    let max_pixels = u64::try_from(state.0.coordinator.policy().web_max_pixels)
        .expect("validated web render pixel cap must fit in u64");
    let (camera, width, height) = validate_render_query_with_pixel_limit(query, max_pixels)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let _operation = handle.begin_operation()?;
    let scene = {
        let world = handle.lock_world()?;
        RenderScene::from_map(&world.composite())
    };
    let pack = state.0.io.resource_pack();
    let render_guard = state.0.io.render_lock.clone().lock_owned().await;
    let png = tokio::task::spawn_blocking(move || {
        let _guard = render_guard;
        render_to_png_with_pack(&scene, &camera, width, height, pack.as_deref())
    })
    .await
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| ApiError(StatusCode::SERVICE_UNAVAILABLE, error))?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        png,
    )
        .into_response())
}

async fn session_download(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    let (handle, _) = resolve_session(&state, &id)?;
    let _operation = handle.begin_operation()?;
    let blocks = {
        let world = handle.lock_world()?;
        world.composite()
    };
    if blocks.is_empty() {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "no blocks are available for download; place some blocks first".into(),
        ));
    }
    let bytes = tokio::task::spawn_blocking(move || {
        let (layout, _) = SnapshotLayout::try_from_blocks(blocks)?
            .ok_or_else(|| "cannot download an empty world".to_string())?;
        write_litematic_bytes("build", &layout)
    })
    .await
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"build.litematic\"",
            ),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Serialize)]
struct AgentEventsResponse {
    phase: String,
    error: Option<String>,
    feedback_question: Option<String>,
    directions: Vec<String>,
    usage: UsageTotals,
    events: Vec<UiEvent>,
    read_only: bool,
}

async fn agent_events(
    State(state): State<WebState>,
    AxumPath((session, agent)): AxumPath<(String, String)>,
) -> Result<Json<AgentEventsResponse>, ApiError> {
    let (_, _, io) = resolve_agent(&state, &session, &agent)?;
    let data = io.snapshot();
    let directions = io
        .directions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect();
    Ok(Json(AgentEventsResponse {
        phase: data.phase,
        error: data.error,
        feedback_question: data.feedback_question,
        directions,
        usage: data.usage,
        events: data.events.into_iter().collect(),
        read_only: io.is_read_only(),
    }))
}

async fn agent_affected(
    State(state): State<WebState>,
    AxumPath((session, agent, event)): AxumPath<(String, String, u64)>,
) -> Result<Json<Vec<AffectedPosition>>, ApiError> {
    let (_, _, io) = resolve_agent(&state, &session, &agent)?;
    let data = io.data.lock().unwrap_or_else(PoisonError::into_inner);
    let positions = data
        .events
        .iter()
        .find(|item| item.id == event)
        .and_then(|item| item.positions.as_ref())
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "affected positions unavailable".into(),
            )
        })?;
    Ok(Json(positions.as_ref().clone()))
}

async fn agent_prompt(
    State(state): State<WebState>,
    AxumPath((session, agent)): AxumPath<(String, String)>,
    Json(request): Json<PromptRequest>,
) -> Result<Json<PromptResponse>, ApiError> {
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    validate_max_turns(request.max_turns.clone())
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let (handle, build, io) = resolve_agent(&state, &session, &agent)?;
    if io.is_read_only() {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "subagents are view-only in the web UI".into(),
        ));
    }
    let _lifecycle = io.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
    let record = build
        .build
        .runtime()
        .agent(&agent)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "agent not found".into()))?;
    if !matches!(
        record.status(),
        AgentStatus::Starting | AgentStatus::Running
    ) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "agent is not running".into(),
        ));
    }
    handle.record_activity()?;
    let resumed_lease = record.resume()?;
    let (queued, message) = match io.submit_prompt(prompt) {
        PromptDisposition::Feedback => (false, "Feedback sent to the agent."),
        PromptDisposition::Yielded => (false, "Response sent; continuing the yielded agent."),
        PromptDisposition::Queued => (true, "Direction queued for the next agent round."),
        PromptDisposition::Full => {
            if resumed_lease {
                record.pause();
            }
            return Err(ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "the direction queue is full".into(),
            ));
        }
    };
    Ok(Json(PromptResponse {
        started: false,
        queued,
        message,
    }))
}

async fn agent_stop(
    State(state): State<WebState>,
    AxumPath((session, agent)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<StopResponse>), ApiError> {
    require_web_request_header(&headers)?;
    let (handle, build, io) = resolve_agent(&state, &session, &agent)?;
    if io.is_read_only() {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "subagents are view-only in the web UI".into(),
        ));
    }
    let _lifecycle = io.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
    let record = build
        .build
        .runtime()
        .agent(&agent)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "agent not found".into()))?;
    if !matches!(
        record.status(),
        AgentStatus::Starting | AgentStatus::Running
    ) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "there is no active agent run to stop".into(),
        ));
    }
    handle.record_activity()?;
    let paused = io.request_pause();
    Ok((
        StatusCode::ACCEPTED,
        Json(StopResponse {
            stopping: false,
            message: if paused {
                "Agent paused and waiting for input."
            } else {
                "Agent is already waiting for input."
            },
        }),
    ))
}

#[derive(Serialize)]
struct AgentIdResponse {
    agent_id: String,
}

async fn create_agent(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<PromptRequest>,
) -> Result<Json<AgentIdResponse>, ApiError> {
    let (handle, build) = resolve_session(&state, &id)?;
    let permit = build.build.reserve_initialization(false)?;
    start_agent(&state, handle, build, permit, request, None, None).await
}

async fn session_completion(
    State(state): State<WebState>,
    AxumPath(id): AxumPath<String>,
    multipart: Multipart,
) -> Result<Json<AgentIdResponse>, ApiError> {
    let max_upload_bytes = state.0.coordinator.policy().max_upload_bytes;
    if max_upload_bytes == 0 {
        return Err(schematic_upload_limit_error(0));
    }
    let (handle, build) = resolve_session(&state, &id)?;
    let request = parse_completion_request(multipart, max_upload_bytes).await?;
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    validate_max_turns(request.max_turns.clone())
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let model = validate_model_id(request.model)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?
        .unwrap_or_else(|| state.0.model_name.clone());
    validate_temperature(request.temperature)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let support = image_input_support(&model, state.0.openrouter_catalog.as_ref());
    validate_completion_image_support(&model, support)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let permit = build.build.reserve_initialization(true)?;
    if !handle.lock_world()?.composite().is_empty() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "schematics may only be uploaded to a new empty session".into(),
        ));
    }
    OpenAIConfig::from_env()
        .map_err(|error| ApiError(StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?;
    let bytes = request.schematic;
    let dir = state.0.schematics_dir.clone();
    let world_policy = state.0.coordinator.policy().world_policy();
    let uploaded = tokio::task::spawn_blocking(move || {
        completion_world_from_bytes(&bytes, &dir, world_policy)
    })
    .await
    .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let scene = snapshot_scene(&uploaded);
    let pack = state.0.io.resource_pack();
    let images = {
        let render_guard = state.0.io.render_lock.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = render_guard;
            capture_completion_images(&scene, pack.as_deref())
        })
        .await
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map_err(|error| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("could not capture the schematic views: {error}"),
            )
        })?
    };
    let prompt_request = PromptRequest {
        prompt,
        thinking_effort: request.thinking_effort,
        model: Some(model),
        temperature: request.temperature,
        max_turns: request.max_turns,
    };
    start_agent(
        &state,
        handle,
        build,
        permit,
        prompt_request,
        Some(images),
        Some(uploaded),
    )
    .await
}

async fn start_agent(
    state: &WebState,
    handle: SessionHandle,
    build: Arc<WebSession>,
    permit: InitializationReservation,
    request: PromptRequest,
    images: Option<[Vec<u8>; 2]>,
    uploaded: Option<SharedWorld>,
) -> Result<Json<AgentIdResponse>, ApiError> {
    let prompt = validate_prompt(&request.prompt)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let temperature = validate_temperature(request.temperature)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let max_turns = resolve_max_turns(request.max_turns, state.0.max_turns)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let model = validate_model_id(request.model)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?
        .unwrap_or_else(|| state.0.model_name.clone());
    let provider = OpenAIConfig::from_env()
        .map_err(|error| ApiError(StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?
        .client();
    let resources = state.0.coordinator.render_resources();
    let web_io = Arc::new(WebIo::with_resources(resources));
    let io: Arc<dyn HarnessIo> = web_io.clone();
    let run = build.build.runtime().reserve_agent(io.clone())?;
    let record = run.record().clone();
    web_io.set_agent_record(&record);
    let path = record.output_path().to_path_buf();
    if let Err(error) =
        tokio::fs::create_dir_all(path.parent().expect("managed output has a parent")).await
    {
        run.finish(AgentStatus::Failed(error.to_string()));
        return Err(ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            error.to_string(),
        ));
    }
    let world = handle.shared_world();
    let support = image_input_support(&model, state.0.openrouter_catalog.as_ref());
    let agent = build_agent_for_session_with_tool_policy(
        provider.chat(&model),
        &world,
        &io,
        path.clone(),
        &state.0.schematics_dir,
        request.thinking_effort,
        temperature,
        support,
        record.completion().clone(),
        Some(Arc::new(handle.clone())),
        harness_tool_policy_with_spawner(
            &state.0.coordinator,
            build.build.clone(),
            &state.0.schematics_dir,
            state.0.max_turns,
            state.0.max_rounds,
        ),
    );
    let config = SessionConfig {
        initial_prompt: prompt.clone(),
        initial_images: images,
        interactive: true,
        max_turns,
        max_rounds: state.0.max_rounds,
        export_path: path.to_string_lossy().into_owned(),
    };
    if let Some(uploaded) = uploaded {
        let mut destination = handle.lock_world()?;
        if !destination.composite().is_empty() {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "session is no longer empty".into(),
            ));
        }
        let mut source = uploaded.lock().unwrap_or_else(PoisonError::into_inner);
        let replacement = state
            .0
            .coordinator
            .new_world()
            .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error))?;
        *destination = std::mem::replace(&mut *source, replacement);
        destination.mark_changed();
    }
    permit.establish();
    web_io.set_phase("running", None);
    web_io.record("user", prompt, false);
    let id = record.id().to_owned();
    build
        .agents
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id.clone(), web_io.clone());
    run.mark_running();
    tokio::spawn(run_managed_agent(run, agent, world, io, web_io, config));
    Ok(Json(AgentIdResponse { agent_id: id }))
}

async fn run_managed_agent(
    run: RunningAgent,
    agent: rig::Agent,
    world: SharedWorld,
    io: Arc<dyn HarnessIo>,
    web_io: Arc<WebIo>,
    config: SessionConfig,
) {
    let result = run_session_with_completion(
        &agent,
        &world,
        io.as_ref(),
        &config,
        run.record().completion(),
    )
    .await;
    web_io.clear_pending_yield();
    let _lifecycle = web_io
        .lifecycle
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if web_io.snapshot().phase == "expired" {
        run.finish(AgentStatus::Stopped);
    } else {
        match result {
            Ok(actual) => {
                web_io.set_phase("completed", None);
                run.finish(AgentStatus::Completed(actual));
            }
            Err(error) => {
                let error = error.to_string();
                web_io.set_phase("error", Some(error.clone()));
                web_io.record("error", &error, false);
                run.finish(AgentStatus::Failed(error));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::FromRequest;
    use blocksmith_harness::world::World;
    use blocksmith_harness::world::USER_PROVIDED_LAYER;
    use std::ffi::OsString;
    use std::sync::atomic::AtomicU64;

    static NEXT_TEST_FILE: AtomicU64 = AtomicU64::new(0);
    static OPENAI_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn embedded_renderer_artifacts_are_served_with_correct_headers_and_bytes() {
        let script_response = renderer_script().await;
        assert_eq!(script_response.status(), StatusCode::OK);
        assert_eq!(
            script_response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            script_response
                .headers()
                .get(header::CACHE_CONTROL)
                .unwrap(),
            "no-store"
        );
        let script_bytes = axum::body::to_bytes(script_response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(script_bytes.as_ref(), RENDERER_SCRIPT);

        let wasm_response = renderer_wasm().await.unwrap();
        assert_eq!(wasm_response.status(), StatusCode::OK);
        assert_eq!(
            wasm_response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/wasm"
        );
        assert_eq!(
            wasm_response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let wasm_bytes = axum::body::to_bytes(wasm_response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(wasm_bytes.starts_with(b"\0asm"));
        assert!(RENDERER_WASM_GZ.len() < wasm_bytes.len() / 2);
        let expected_wasm = std::fs::read(concat!(
            env!("OUT_DIR"),
            "/renderer/minecraft_render_bg.wasm"
        ))
        .unwrap();
        assert_eq!(wasm_bytes.as_ref(), expected_wasm.as_slice());
    }

    struct MockOpenAiEnv {
        _lock: std::sync::MutexGuard<'static, ()>,
        original_base_url: Option<OsString>,
        original_api_key: Option<OsString>,
    }

    impl MockOpenAiEnv {
        fn set(base_url: &str) -> Self {
            let lock = OPENAI_ENV_LOCK.lock().unwrap();
            let original_base_url = std::env::var_os("OPENAI_BASE_URL");
            let original_api_key = std::env::var_os("OPENAI_API_KEY");
            std::env::set_var("OPENAI_BASE_URL", base_url);
            std::env::set_var("OPENAI_API_KEY", "test-key");
            Self {
                _lock: lock,
                original_base_url,
                original_api_key,
            }
        }
    }

    impl Drop for MockOpenAiEnv {
        fn drop(&mut self) {
            if let Some(value) = self.original_base_url.take() {
                std::env::set_var("OPENAI_BASE_URL", value);
            } else {
                std::env::remove_var("OPENAI_BASE_URL");
            }
            if let Some(value) = self.original_api_key.take() {
                std::env::set_var("OPENAI_API_KEY", value);
            } else {
                std::env::remove_var("OPENAI_API_KEY");
            }
        }
    }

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

    async fn parse_completion_form(max_turns: Option<&str>) -> Result<CompletionRequest, ApiError> {
        const BOUNDARY: &str = "turn-limit-boundary";
        let mut body = format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nBuild a tower\r\n"
        );
        if let Some(max_turns) = max_turns {
            body.push_str(&format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"max_turns\"\r\n\r\n{max_turns}\r\n"
            ));
        }
        body.push_str(&format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"schematic\"; filename=\"test.litematic\"\r\nContent-Type: application/octet-stream\r\n\r\nx\r\n--{BOUNDARY}--\r\n"
        ));
        let request = axum::http::Request::builder()
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(axum::body::Body::from(body))
            .unwrap();
        let multipart = Multipart::from_request(request, &()).await.unwrap();
        parse_completion_request(multipart, crate::config::DEFAULT_MAX_UPLOAD_BYTES).await
    }

    fn read_downloaded_blocks(bytes: &[u8]) -> Vec<([i32; 3], String)> {
        let path = test_file_path("downloaded");
        std::fs::write(&path, bytes).unwrap();
        let blocks = blocksmith_harness::litematic_io::read_blocks(
            &path,
            &blocksmith_harness::litematic_io::RegionSelector::All,
        )
        .unwrap();
        std::fs::remove_file(path).unwrap();
        blocks
    }

    fn test_state() -> WebState {
        test_state_with_openrouter_catalog(None)
    }

    #[tokio::test]
    async fn web_agent_tool_policy_enables_building_subagent_spawning() {
        let state = test_state();
        let build = state.0.coordinator.create(World::new()).unwrap();
        let policy = harness_tool_policy_with_spawner(
            &state.0.coordinator,
            build,
            &state.0.schematics_dir,
            state.0.max_turns,
            state.0.max_rounds,
        );
        assert!(policy.building_subagent.is_some());
        assert_eq!(
            policy.disabled_tools,
            state.0.coordinator.policy().disabled_tools
        );
    }

    #[tokio::test]
    async fn session_render_rejects_requests_above_coordinator_pixel_cap() {
        let mut policy = crate::config::ServerPolicy::default();
        policy.web_max_pixels = 256;
        policy.tool_max_width = 32;
        policy.disabled_tools.insert("place".to_string());
        let coordinator = ServerCoordinator::from_policy(policy).unwrap();
        let state = test_state_with_coordinator(None, coordinator);
        let tool_policy = harness_tool_policy(&state.0.coordinator);
        assert!(tool_policy.disabled_tools.contains("place"));
        assert_eq!(tool_policy.render_max_width, 32);
        let Json(session) = create_session(State(state.clone())).await.unwrap();
        let error = session_render(
            State(state),
            AxumPath(session.session_id),
            Query(RenderQuery {
                x: 0,
                y: 0,
                z: 0,
                yaw: 0.0,
                pitch: 0.0,
                width: 17,
                height: 16,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert!(error.1.contains("256 pixels"));
    }

    #[tokio::test]
    async fn session_worlds_and_agent_events_are_isolated() {
        let state = test_state();
        let Json(first) = create_session(State(state.clone())).await.unwrap();
        let Json(second) = create_session(State(state.clone())).await.unwrap();
        assert_ne!(first.session_id, second.session_id);
        let _ = join_session(State(state.clone()), AxumPath(first.session_id.clone()))
            .await
            .unwrap();
        let (handle, build) = resolve_session(&state, &first.session_id).unwrap();
        {
            let mut world = handle.lock_world().unwrap();
            world.place("stone", [1, 2, 3]).unwrap();
            world.mark_changed();
        }
        let Json(first_state) =
            session_state(State(state.clone()), AxumPath(first.session_id.clone()))
                .await
                .unwrap();
        let Json(second_state) =
            session_state(State(state.clone()), AxumPath(second.session_id.clone()))
                .await
                .unwrap();
        assert_eq!((first_state.block_count, first_state.revision), (1, 1));
        assert_eq!((second_state.block_count, second_state.revision), (0, 0));
        let Json(scene) = session_scene(
            State(state.clone()),
            AxumPath(first.session_id.clone()),
            Query(SceneQuery {
                hidden_layers: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(scene.voxels.len(), 1);
        assert!(
            session_download(State(state.clone()), AxumPath(first.session_id.clone()))
                .await
                .is_ok()
        );
        assert_eq!(
            session_download(State(state.clone()), AxumPath(second.session_id.clone()))
                .await
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND
        );

        let io = Arc::new(WebIo::new());
        let run = build.build.runtime().reserve_agent(io.clone()).unwrap();
        let record = run.record().clone();
        let id = record.id().to_owned();
        io.set_agent_record(&record);
        run.mark_running();
        io.set_phase("running", None);
        io.record("user", "first agent only", false);
        build.agents.lock().unwrap().insert(id.clone(), io.clone());
        let Json(events) = agent_events(
            State(state.clone()),
            AxumPath((first.session_id.clone(), id.clone())),
        )
        .await
        .unwrap();
        assert_eq!(events.events[0].message, "first agent only");
        assert_eq!(
            agent_events(
                State(state.clone()),
                AxumPath((second.session_id.clone(), id.clone()))
            )
            .await
            .err()
            .unwrap()
            .0,
            StatusCode::NOT_FOUND
        );
        let request = PromptRequest {
            prompt: "continue".into(),
            thinking_effort: ThinkingEffort::Default,
            model: None,
            temperature: None,
            max_turns: None,
        };
        assert!(
            agent_prompt(
                State(state.clone()),
                AxumPath((first.session_id.clone(), id.clone())),
                Json(request)
            )
            .await
            .unwrap()
            .0
            .queued
        );
        assert_eq!(io.read_line(""), Some("continue".into()));
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("MinecraftBuildHarness"),
        );
        let stop = agent_stop(
            State(state.clone()),
            AxumPath((first.session_id.clone(), id.clone())),
            headers,
        )
        .await
        .unwrap()
        .1
         .0;
        assert!(!stop.stopping);
        assert_eq!(io.snapshot().phase, "yielded");
        let Json(resumed) = agent_prompt(
            State(state),
            AxumPath((first.session_id, id)),
            Json(PromptRequest {
                prompt: "continue after stopping".into(),
                thinking_effort: ThinkingEffort::Default,
                model: None,
                temperature: None,
                max_turns: None,
            }),
        )
        .await
        .unwrap();
        assert!(!resumed.queued);
        run.finish(AgentStatus::Stopped);
    }

    #[tokio::test]
    async fn saved_builds_are_listed_and_previewed_without_mutating_the_session_world() {
        let state = test_state();
        let Json(first) = create_session(State(state.clone())).await.unwrap();
        let Json(second) = create_session(State(state.clone())).await.unwrap();
        let (handle, _) = resolve_session(&state, &first.session_id).unwrap();
        {
            let mut world = handle.lock_world().unwrap();
            world.place("stone", [1, 2, 3]).unwrap();
            world.place("glass", [2, 2, 3]).unwrap();
            world.place("dirt", [10, 0, 10]).unwrap();
            world
                .save_region("roof & tower", [1, 2, 3], [2, 2, 3])
                .unwrap();
        }

        let Json(first_state) =
            session_state(State(state.clone()), AxumPath(first.session_id.clone()))
                .await
                .unwrap();
        assert_eq!(first_state.saved_builds.len(), 1);
        assert_eq!(first_state.saved_builds[0].name, "roof & tower");
        assert_eq!(first_state.saved_builds[0].size, [2, 1, 1]);
        assert_eq!(first_state.saved_builds[0].block_count, 2);
        assert_eq!(first_state.saved_builds[0].revision, 1);

        let Json(preview) = session_saved_scene(
            State(state.clone()),
            AxumPath(first.session_id.clone()),
            Query(SavedSceneQuery {
                name: "roof & tower".to_string(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(preview.name, "roof & tower");
        assert_eq!(preview.revision, 1);
        assert_eq!(preview.bounds, [[0, 0, 0], [1, 0, 0]]);
        let mut positions = preview
            .voxels
            .iter()
            .map(|voxel| voxel.pos)
            .collect::<Vec<_>>();
        positions.sort_unstable();
        assert_eq!(positions, [[0, 0, 0], [1, 0, 0]]);

        let Json(live_scene) = session_scene(
            State(state.clone()),
            AxumPath(first.session_id.clone()),
            Query(SceneQuery {
                hidden_layers: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(live_scene.voxels.len(), 3);

        let Json(second_state) =
            session_state(State(state.clone()), AxumPath(second.session_id.clone()))
                .await
                .unwrap();
        assert!(second_state.saved_builds.is_empty());
        assert_eq!(
            session_saved_scene(
                State(state),
                AxumPath(second.session_id),
                Query(SavedSceneQuery {
                    name: "roof & tower".to_string(),
                }),
            )
            .await
            .err()
            .unwrap()
            .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn session_layer_visibility_is_view_only_but_disabling_changes_build() {
        let state = test_state();
        let Json(session) = create_session(State(state.clone())).await.unwrap();
        let (handle, _) = resolve_session(&state, &session.session_id).unwrap();
        {
            let mut world = handle.lock_world().unwrap();
            world.place("dirt", [0, 0, 0]).unwrap();
            world.layer_create("l1").unwrap();
            world.layer_select("l1").unwrap();
            world.place("stone", [1, 0, 0]).unwrap();
            world.mark_changed();
        }

        let Json(hidden_scene) = session_scene(
            State(state.clone()),
            AxumPath(session.session_id.clone()),
            Query(SceneQuery {
                hidden_layers: Some("l1".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(hidden_scene.voxels.len(), 1);
        let Json(hidden_state) =
            session_state(State(state.clone()), AxumPath(session.session_id.clone()))
                .await
                .unwrap();
        assert_eq!(hidden_state.block_count, 2);
        assert_eq!(hidden_state.layers["layers"][1]["enabled"], true);

        let Json(updated) = set_layer_enabled(
            State(state.clone()),
            AxumPath((session.session_id.clone(), "l1".into())),
            Json(LayerEnabledRequest { enabled: false }),
        )
        .await
        .unwrap();
        assert_eq!(updated["revision"], 2);
        let Json(disabled_state) =
            session_state(State(state.clone()), AxumPath(session.session_id.clone()))
                .await
                .unwrap();
        assert_eq!(disabled_state.block_count, 1);
        assert_eq!(disabled_state.layers["layers"][1]["enabled"], false);
        assert!(session_download(State(state), AxumPath(session.session_id))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn polling_does_not_keep_sessions_alive_and_expiry_cleans_outputs() {
        let mut state = test_state();
        let output_root = state.0.coordinator.output_root().to_path_buf();
        Arc::get_mut(&mut state.0).unwrap().coordinator = ServerCoordinator::new(
            SessionRegistryConfig {
                idle_timeout: Duration::from_millis(100),
                max_sessions: 2,
                max_agents_per_session: 1,
            },
            output_root.clone(),
        )
        .unwrap();
        let Json(created) = create_session(State(state.clone())).await.unwrap();
        let dir = output_root.join(&created.session_id);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("output"), b"test").await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = session_state(State(state.clone()), AxumPath(created.session_id.clone()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert_eq!(
            session_state(State(state.clone()), AxumPath(created.session_id.clone()))
                .await
                .err()
                .unwrap()
                .0,
            StatusCode::NOT_FOUND
        );
        cleanup_sessions(&state).await;
        assert!(!dir.exists());
        assert!(state.0.sessions.lock().unwrap().is_empty());
        tokio::fs::remove_dir(&output_root).await.unwrap();
    }

    #[tokio::test]
    async fn expiry_cleans_paused_agent_and_wakes_its_waiter() {
        let mut state = test_state();
        let output_root = state.0.coordinator.output_root().to_path_buf();
        Arc::get_mut(&mut state.0).unwrap().coordinator = ServerCoordinator::new(
            SessionRegistryConfig {
                idle_timeout: Duration::from_millis(40),
                max_sessions: 2,
                max_agents_per_session: 1,
            },
            output_root.clone(),
        )
        .unwrap();
        let Json(created) = create_session(State(state.clone())).await.unwrap();
        let (_, build) = resolve_session(&state, &created.session_id).unwrap();
        let web_io = Arc::new(WebIo::new());
        let io: Arc<dyn HarnessIo> = web_io.clone();
        let run = build.build.runtime().reserve_agent(io).unwrap();
        let record = run.record().clone();
        web_io.set_agent_record(&record);
        run.mark_running();
        let agent_dir = record.output_path().parent().unwrap().to_path_buf();
        tokio::fs::create_dir_all(&agent_dir).await.unwrap();
        tokio::fs::write(record.output_path(), b"temporary output")
            .await
            .unwrap();
        build
            .agents
            .lock()
            .unwrap()
            .insert(record.id().to_owned(), web_io.clone());
        web_io.begin_yield("Waiting for input");

        let waiter_io = web_io.clone();
        let waiter = tokio::spawn(async move {
            tokio::select! {
                _ = waiter_io.session_cancelled() => None,
                response = waiter_io.wait_for_yield_response() => response,
            }
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        cleanup_sessions(&state).await;

        assert_eq!(web_io.snapshot().phase, "expired");
        assert_eq!(waiter.await.unwrap(), None);
        assert!(!agent_dir.exists());
        assert!(matches!(
            record.resume(),
            Err(RegistryError::SessionNotFound)
        ));
        run.finish(AgentStatus::Stopped);
        tokio::fs::remove_dir(&output_root).await.unwrap();
    }

    #[tokio::test]
    async fn subagent_observers_are_listed_read_only_and_reject_interaction() {
        let state = test_state();
        let Json(created) = create_session(State(state.clone())).await.unwrap();
        let (_, build) = resolve_session(&state, &created.session_id).unwrap();
        let web_io = Arc::new(WebIo::for_subagent(Arc::new(RenderResources::new())));
        let io: Arc<dyn HarnessIo> = web_io.clone();
        let run = build.build.runtime().reserve_agent(io).unwrap();
        let record = run.record().clone();
        web_io.set_agent_record(&record);
        record.set_web_io(web_io.clone());
        web_io.set_phase("running", None);
        web_io.record("user", "build a cabin", false);
        run.mark_running();

        let Json(summary) =
            session_state(State(state.clone()), AxumPath(created.session_id.clone()))
                .await
                .unwrap();
        assert_eq!(summary.agents.len(), 1);
        assert_eq!(summary.agents[0].agent_id, record.id());
        assert_eq!(summary.agents[0].phase, "running");
        assert!(summary.agents[0].read_only);

        let Json(events) = agent_events(
            State(state.clone()),
            AxumPath((created.session_id.clone(), record.id().to_owned())),
        )
        .await
        .unwrap();
        assert!(events.read_only);
        assert_eq!(events.phase, "running");

        let Err(prompt_error) = agent_prompt(
            State(state.clone()),
            AxumPath((created.session_id.clone(), record.id().to_owned())),
            Json(PromptRequest {
                prompt: "change it".into(),
                thinking_effort: ThinkingEffort::default(),
                model: None,
                temperature: None,
                max_turns: None,
            }),
        )
        .await
        else {
            panic!("prompt should be rejected for a read-only subagent");
        };
        assert_eq!(prompt_error.0, StatusCode::FORBIDDEN);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("MinecraftBuildHarness"),
        );
        let stop_error = agent_stop(
            State(state),
            AxumPath((created.session_id, record.id().to_owned())),
            headers,
        )
        .await
        .unwrap_err();
        assert_eq!(stop_error.0, StatusCode::FORBIDDEN);
        run.finish(AgentStatus::Stopped);
    }

    #[tokio::test]
    async fn continuation_reservation_prevents_replacement_and_concurrent_startup() {
        let state = test_state();
        let Json(created) = create_session(State(state.clone())).await.unwrap();
        let (_, build) = resolve_session(&state, &created.session_id).unwrap();
        let permit = build.build.reserve_initialization(true).unwrap();
        assert!(matches!(
            build.build.reserve_initialization(false),
            Err(CoordinatorError::InitializationInProgress)
        ));
        drop(permit);
        let permit = build.build.reserve_initialization(false).unwrap();
        permit.establish();
        drop(permit);
        assert!(matches!(
            build.build.reserve_initialization(true),
            Err(CoordinatorError::SessionEstablished)
        ));
        assert!(build.build.reserve_initialization(false).is_ok());
    }

    #[tokio::test]
    async fn session_routes_respond_over_http() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server =
            tokio::spawn(async move { axum::serve(listener, router(test_state())).await.unwrap() });
        async fn request(address: SocketAddr, method: &'static str, path: String) -> String {
            tokio::task::spawn_blocking(move || {
                let mut stream = std::net::TcpStream::connect(address).unwrap();
                write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                response
            }).await.unwrap()
        }
        let response = request(address, "POST", "/api/sessions".into()).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        let id = serde_json::from_str::<serde_json::Value>(body).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(request(address, "POST", format!("/api/sessions/{id}/join"))
            .await
            .starts_with("HTTP/1.1 200"));
        assert!(request(address, "GET", format!("/api/sessions/{id}/state"))
            .await
            .starts_with("HTTP/1.1 200"));
        let scene_response = request(
            address,
            "GET",
            format!("/api/sessions/{id}/scene?hidden_layers=l1"),
        )
        .await;
        assert!(
            scene_response.starts_with("HTTP/1.1 200"),
            "{scene_response}"
        );
        assert!(
            request(address, "GET", "/api/sessions/missing/state".into())
                .await
                .starts_with("HTTP/1.1 404")
        );
        assert!(request(
            address,
            "GET",
            format!("/api/sessions/{id}/agents/missing/events")
        )
        .await
        .starts_with("HTTP/1.1 404"));
        server.abort();
    }

    #[tokio::test]
    async fn public_sessions_listing_is_gated_by_config() {
        use std::io::{Read, Write};
        async fn request(address: SocketAddr, path: &'static str) -> String {
            tokio::task::spawn_blocking(move || {
                let mut stream = std::net::TcpStream::connect(address).unwrap();
                write!(
                    stream,
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                response
            })
            .await
            .unwrap()
        }
        async fn listed(address: SocketAddr) -> serde_json::Value {
            let response = request(address, "/api/sessions").await;
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            let body = response.split("\r\n\r\n").nth(1).unwrap();
            serde_json::from_str(body).unwrap()
        }

        let state = test_state();
        let hidden = state.0.coordinator.create(World::new()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        let body = listed(address).await;
        assert_eq!(body["public_sessions"], false);
        assert_eq!(body["sessions"], json!([]));
        assert_ne!(hidden.id(), "");
        server.abort();

        let mut policy = crate::config::ServerPolicy::default();
        policy.public_sessions = true;
        let coordinator = ServerCoordinator::from_policy(policy).unwrap();
        let first = coordinator.create(World::new()).unwrap();
        let second = coordinator.create(World::new()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(test_state_with_coordinator(None, coordinator)),
            )
            .await
            .unwrap();
        });
        let body = listed(address).await;
        assert_eq!(body["public_sessions"], true);
        let sessions = body["sessions"].as_array().unwrap();
        assert!(sessions.iter().any(|id| id == first.id()));
        assert!(sessions.iter().any(|id| id == second.id()));
        server.abort();
    }

    fn test_state_with_openrouter_catalog(
        openrouter_catalog: Option<OpenRouterCatalog>,
    ) -> WebState {
        let output_root =
            std::env::temp_dir().join(format!("blocksmith-test-{}", uuid::Uuid::new_v4()));
        let coordinator =
            ServerCoordinator::new(SessionRegistryConfig::default(), output_root).unwrap();
        test_state_with_coordinator(openrouter_catalog, coordinator)
    }

    fn test_state_with_coordinator(
        openrouter_catalog: Option<OpenRouterCatalog>,
        coordinator: ServerCoordinator,
    ) -> WebState {
        let output_path = test_file_path("configured-output");
        let io = Arc::new(WebIo::with_resources(coordinator.render_resources()));
        WebState(Arc::new(WebInner {
            coordinator,
            sessions: Mutex::new(HashMap::new()),
            world: RwLock::new(blocksmith_harness::tools::shared_world(World::new())),
            io,
            control: AsyncMutex::new(RunControl::default()),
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
        responses: Vec<MockToolResponse>,
    }

    #[derive(Clone)]
    struct MockErrorRecoveryConfig {
        requests: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    #[derive(Clone)]
    struct MockToolResponse {
        name: String,
        arguments: String,
    }

    async fn mock_chat_completion(
        State(config): State<Arc<MockCompletionConfig>>,
        Json(request): Json<serde_json::Value>,
    ) -> Response {
        let response_index = {
            let mut requests = config.requests.lock().unwrap();
            requests.push(request.clone());
            requests.len().saturating_sub(1)
        };
        let tool_response = config
            .responses
            .get(response_index)
            .or_else(|| config.responses.last())
            .expect("mock completion server requires at least one tool response");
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
                            "id": format!("call_{response_index}"),
                            "type": "function",
                            "function": {
                                "name": tool_response.name,
                                "arguments": tool_response.arguments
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
                        "id": format!("call_{response_index}"),
                        "type": "function",
                        "function": {
                            "name": tool_response.name,
                            "arguments": tool_response.arguments
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": config.usage
        }))
        .into_response()
    }

    async fn mock_error_recovery_completion(
        State(config): State<Arc<MockErrorRecoveryConfig>>,
        Json(request): Json<serde_json::Value>,
    ) -> Response {
        let request_index = {
            let mut requests = config.requests.lock().unwrap();
            requests.push(request.clone());
            requests.len() - 1
        };
        if request_index < 2 {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }

        let partial_response = json!({
            "id": "chatcmpl-recovered",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": request["model"],
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "Recovered." },
                "finish_reason": null
            }]
        });
        let final_response = json!({
            "id": "chatcmpl-recovered",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": request["model"],
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        });
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(axum::body::Body::from(format!(
                "data: {partial_response}\n\ndata: {final_response}\n\ndata: [DONE]\n\n"
            )))
            .unwrap()
    }

    async fn start_mock_error_recovery_server() -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<Mutex<Vec<serde_json::Value>>>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let config = Arc::new(MockErrorRecoveryConfig {
            requests: Arc::clone(&requests),
        });
        let app = Router::new()
            .route("/v1/chat/completions", post(mock_error_recovery_completion))
            .with_state(config);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/v1/"), server, requests)
    }

    async fn start_mock_completion_server(
        reject_streaming: bool,
        usage: serde_json::Value,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<Mutex<Vec<serde_json::Value>>>,
    ) {
        start_mock_server_with_responses(
            reject_streaming,
            usage,
            vec![MockToolResponse {
                name: "request_feedback".to_string(),
                arguments: "{\"question\":\"Which color should the roof be?\"}".to_string(),
            }],
        )
        .await
    }

    async fn start_mock_server_with_responses(
        reject_streaming: bool,
        usage: serde_json::Value,
        responses: Vec<MockToolResponse>,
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
            responses,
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

    #[tokio::test]
    async fn managed_agents_share_a_session_but_stop_independently() {
        let (base_url, server, _) = start_mock_completion_server(false, json!({})).await;
        let state = test_state();
        let Json(created) = create_session(State(state.clone())).await.unwrap();
        let (handle, build) = resolve_session(&state, &created.session_id).unwrap();
        let mut agents = Vec::new();
        for _ in 0..2 {
            let web_io = Arc::new(WebIo::new());
            let io: Arc<dyn HarnessIo> = web_io.clone();
            let run = build.build.runtime().reserve_agent(io.clone()).unwrap();
            let record = run.record().clone();
            web_io.set_agent_record(&record);
            let world = handle.shared_world();
            let path = record.output_path().to_path_buf();
            let provider = OpenAIConfig::new("test-key")
                .with_base_url(base_url.clone())
                .client();
            let agent = build_agent_for_session(
                provider.chat("test-model"),
                &world,
                &io,
                path.clone(),
                "schematics",
                ThinkingEffort::Default,
                None,
                None,
                record.completion().clone(),
                Some(Arc::new(handle.clone())),
            );
            let config = SessionConfig {
                initial_prompt: "Build a house".into(),
                initial_images: None,
                interactive: true,
                max_turns: 1,
                max_rounds: 1,
                export_path: path.to_string_lossy().into_owned(),
            };
            web_io.set_phase("running", None);
            build
                .agents
                .lock()
                .unwrap()
                .insert(record.id().to_owned(), web_io.clone());
            run.mark_running();
            let task = tokio::spawn(run_managed_agent(
                run,
                agent,
                world,
                io,
                web_io.clone(),
                config,
            ));
            agents.push((record, web_io, task));
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while agents
                .iter()
                .any(|(_, io, _)| io.snapshot().feedback_question.is_none())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("MinecraftBuildHarness"),
        );
        let _ = agent_stop(
            State(state.clone()),
            AxumPath((created.session_id.clone(), agents[0].0.id().to_owned())),
            headers.clone(),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while agents[0].1.snapshot().phase != "yielded" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(agents[0].0.status(), AgentStatus::Running));
        let Json(resumed) = agent_prompt(
            State(state.clone()),
            AxumPath((created.session_id.clone(), agents[0].0.id().to_owned())),
            Json(PromptRequest {
                prompt: "Continue after the pause".into(),
                thinking_effort: ThinkingEffort::Default,
                model: None,
                temperature: None,
                max_turns: None,
            }),
        )
        .await
        .unwrap();
        assert!(!resumed.queued);
        assert!(resumed.message.contains("continuing the yielded agent"));
        assert!(matches!(agents[0].0.status(), AgentStatus::Running));
        assert!(matches!(agents[1].0.status(), AgentStatus::Running));
        assert!(agents[1].1.snapshot().feedback_question.is_some());
        let _ = agent_stop(
            State(state.clone()),
            AxumPath((created.session_id, agents[1].0.id().to_owned())),
            headers,
        )
        .await
        .unwrap();
        for (_, _, task) in &agents {
            task.abort();
        }
        for (_, _, task) in agents {
            let _ = task.await;
        }
        server.abort();
    }

    #[tokio::test]
    async fn starting_agent_after_join_uses_the_existing_session_world() {
        let (base_url, server, _) = start_mock_completion_server(false, json!({})).await;
        let _model_env = MockOpenAiEnv::set(&base_url);
        let state = test_state();
        let output_root = state.0.coordinator.output_root().to_path_buf();
        let Json(joined) = create_session(State(state.clone())).await.unwrap();
        let Json(isolated) = create_session(State(state.clone())).await.unwrap();

        let Json(rejoined) =
            join_session(State(state.clone()), AxumPath(joined.session_id.clone()))
                .await
                .unwrap();
        assert_eq!(rejoined.session_id, joined.session_id);
        let (handle, _) = resolve_session(&state, &rejoined.session_id).unwrap();
        let joined_world = handle.shared_world();
        {
            let mut world = handle.lock_world().unwrap();
            world.place("stone", [3, 4, 5]).unwrap();
            world.mark_changed();
        }

        let Json(started) = create_agent(
            State(state.clone()),
            AxumPath(rejoined.session_id.clone()),
            Json(PromptRequest {
                prompt: "Continue the existing build".into(),
                thinking_effort: ThinkingEffort::Default,
                model: Some("mock-model".into()),
                temperature: None,
                max_turns: None,
            }),
        )
        .await
        .unwrap();

        let (agent_handle, build, agent_io) =
            resolve_agent(&state, &rejoined.session_id, &started.agent_id).unwrap();
        assert!(Arc::ptr_eq(&joined_world, &agent_handle.shared_world()));
        tokio::time::timeout(Duration::from_secs(10), async {
            while agent_io.snapshot().feedback_question.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let Json(joined_state) =
            session_state(State(state.clone()), AxumPath(rejoined.session_id.clone()))
                .await
                .unwrap();
        let Json(isolated_state) =
            session_state(State(state.clone()), AxumPath(isolated.session_id.clone()))
                .await
                .unwrap();
        assert_eq!(joined_state.block_count, 1);
        assert_eq!(joined_state.agents.len(), 1);
        assert_eq!(joined_state.agents[0].agent_id, started.agent_id);
        assert_eq!(isolated_state.block_count, 0);
        assert!(isolated_state.agents.is_empty());

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("MinecraftBuildHarness"),
        );
        let (_, Json(stop)) = agent_stop(
            State(state.clone()),
            AxumPath((rejoined.session_id, started.agent_id.clone())),
            headers,
        )
        .await
        .unwrap();
        assert!(!stop.stopping);
        assert_eq!(agent_io.snapshot().phase, "yielded");
        agent_io.expire();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                build
                    .build
                    .runtime()
                    .agent(&started.agent_id)
                    .unwrap()
                    .status(),
                AgentStatus::Stopped
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server.abort();
        let _ = tokio::fs::remove_dir_all(output_root).await;
    }

    #[tokio::test]
    async fn model_yield_waits_for_user_response_then_starts_a_new_turn_set() {
        let (base_url, server, requests) = start_mock_server_with_responses(
            false,
            json!({}),
            vec![
                MockToolResponse {
                    name: "yield".to_string(),
                    arguments: "{\"message\":\"The first pass is ready.\"}".to_string(),
                },
                MockToolResponse {
                    name: "yield".to_string(),
                    arguments: "{\"message\":\"The requested update is complete.\"}".to_string(),
                },
            ],
        )
        .await;
        let _model_env = MockOpenAiEnv::set(&base_url);
        let state = test_state();
        let output_root = state.0.coordinator.output_root().to_path_buf();
        let Json(session) = create_session(State(state.clone())).await.unwrap();
        let Json(started) = create_agent(
            State(state.clone()),
            AxumPath(session.session_id.clone()),
            Json(PromptRequest {
                prompt: "Build a small house".to_string(),
                thinking_effort: ThinkingEffort::Default,
                model: Some("mock-model".to_string()),
                temperature: None,
                max_turns: None,
            }),
        )
        .await
        .unwrap();
        let (_, build, agent_io) =
            resolve_agent(&state, &session.session_id, &started.agent_id).unwrap();

        tokio::time::timeout(Duration::from_secs(10), async {
            while agent_io.snapshot().phase != "yielded" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(requests.lock().unwrap().len(), 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(requests.lock().unwrap().len(), 1);

        let Json(reply) = agent_prompt(
            State(state.clone()),
            AxumPath((session.session_id.clone(), started.agent_id.clone())),
            Json(PromptRequest {
                prompt: "Make the house taller".to_string(),
                thinking_effort: ThinkingEffort::Default,
                model: None,
                temperature: None,
                max_turns: None,
            }),
        )
        .await
        .unwrap();
        assert!(!reply.queued);
        assert!(reply.message.contains("continuing the yielded agent"));

        tokio::time::timeout(Duration::from_secs(10), async {
            while agent_io.snapshot().phase != "yielded" || requests.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(requests.lock().unwrap()[1]["messages"]
            .to_string()
            .contains("Make the house taller"));
        assert_eq!(agent_io.snapshot().phase, "yielded");

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("MinecraftBuildHarness"),
        );
        let Json(stop) = agent_stop(
            State(state.clone()),
            AxumPath((session.session_id.clone(), started.agent_id.clone())),
            headers,
        )
        .await
        .unwrap()
        .1;
        assert!(!stop.stopping);
        assert_eq!(agent_io.snapshot().phase, "yielded");
        assert!(matches!(
            build
                .build
                .runtime()
                .agent(&started.agent_id)
                .unwrap()
                .status(),
            AgentStatus::Running
        ));

        agent_io.expire();
        tokio::time::timeout(Duration::from_secs(10), async {
            while agent_io.snapshot().phase != "expired"
                || !matches!(
                    build
                        .build
                        .runtime()
                        .agent(&started.agent_id)
                        .unwrap()
                        .status(),
                    AgentStatus::Stopped
                )
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            build
                .build
                .runtime()
                .agent(&started.agent_id)
                .unwrap()
                .status(),
            AgentStatus::Stopped
        ));
        server.abort();
        let _ = tokio::fs::remove_dir_all(output_root).await;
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
        let tools = blocksmith_harness::tools::all_tools(&world, &io);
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
        assert!(place
            .run(json!({"block": "invalid_block", "pos": [0, 0, 0]}))
            .await
            .is_err());
        assert!(state
            .0
            .io
            .snapshot()
            .events
            .back()
            .unwrap()
            .affected
            .is_none());
        state.0.io.reset();
        assert!(affected_handler(State(state.clone()), AxumPath(id))
            .await
            .is_err());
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
        assert!(affected_handler(State(state.clone()), AxumPath(id))
            .await
            .is_err());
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
        assert!(state
            .0
            .io
            .snapshot()
            .events
            .iter()
            .all(|event| event.affected.is_none()));
        assert!(affected_handler(State(state), AxumPath(last.id))
            .await
            .is_err());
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

        assert!(serde_json::from_str::<PromptRequest>(
            r#"{"prompt":"build a tower","thinking_effort":"maximum"}"#
        )
        .is_err());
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
        let shared_world =
            completion_world_from_bytes(&bytes, "unused-schematics", WorldPolicy::default())
                .unwrap();
        let world = shared_world.lock().unwrap();
        let layers = world.layer_list();

        assert_eq!(layers["layers"][0]["name"], USER_PROVIDED_LAYER);
        assert_eq!(layers["layers"][0]["read_only"], true);
        assert_eq!(layers["layers"][0]["enabled"], true);
        assert_eq!(layers["layers"][1]["name"], "default");
        assert_eq!(world.composite().len(), 2);
        assert!(
            completion_world_from_bytes(b"not a litematic", "unused", WorldPolicy::default())
                .is_err()
        );

        let restricted = WorldPolicy {
            bounds_min: [1, 0, 0],
            bounds_max: [2, 0, 0],
            ..WorldPolicy::default()
        };
        let error = completion_world_from_bytes(&bytes, "unused", restricted)
            .err()
            .unwrap();
        assert!(error.contains("outside world bounds"));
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
        let current_world =
            completion_world_from_bytes(&current_bytes, "unused", WorldPolicy::default()).unwrap();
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
        let Json(preview) =
            schematic_preview_handler(State(state.clone()), headers, Bytes::from(preview_bytes))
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
        let current_world =
            completion_world_from_bytes(&current_bytes, "unused", WorldPolicy::default()).unwrap();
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
    async fn schematic_uploads_can_be_disabled_or_capped() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );

        let mut policy = crate::config::ServerPolicy::default();
        policy.max_upload_bytes = 0;
        let coordinator = ServerCoordinator::from_policy(policy).unwrap();
        let state = test_state_with_coordinator(None, coordinator);
        let Json(created) = create_session(State(state.clone())).await.unwrap();
        let Json(summary) =
            session_state(State(state.clone()), AxumPath(created.session_id.clone()))
                .await
                .unwrap();
        assert_eq!(summary.max_upload_bytes, 0);
        let error = match schematic_preview_handler(
            State(state.clone()),
            headers.clone(),
            Bytes::from_static(&[0]),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("disabled uploads must be rejected"),
        };
        assert_eq!(error.0, StatusCode::FORBIDDEN);
        assert!(error.1.contains("disabled"));

        let mut policy = crate::config::ServerPolicy::default();
        policy.max_upload_bytes = 4;
        let coordinator = ServerCoordinator::from_policy(policy).unwrap();
        let state = test_state_with_coordinator(None, coordinator);
        let error = match schematic_preview_handler(
            State(state.clone()),
            headers.clone(),
            Bytes::from_static(&[0; 5]),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("uploads above the cap must be rejected"),
        };
        assert_eq!(error.0, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(error.1.contains("4 bytes"));
        let error =
            match schematic_preview_handler(State(state), headers, Bytes::from_static(&[0; 4]))
                .await
            {
                Err(error) => error,
                Ok(_) => panic!("malformed uploads must be rejected"),
            };
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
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
            Bytes::from(vec![0; crate::config::DEFAULT_MAX_UPLOAD_BYTES + 1]),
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

    #[test]
    fn max_turns_validation_accepts_choices_and_preserves_the_configured_fallback() {
        let omitted =
            serde_json::from_str::<PromptRequest>(r#"{"prompt":"build a tower"}"#).unwrap();
        assert_eq!(resolve_max_turns(omitted.max_turns, 96).unwrap(), 96);

        for turns in [32, 64, 128, 256, 512] {
            let request = serde_json::from_value::<PromptRequest>(json!({
                "prompt": "build a tower",
                "max_turns": turns,
            }))
            .unwrap();
            assert_eq!(resolve_max_turns(request.max_turns, 96).unwrap(), turns);
        }

        for infinity in ["infinity", "Infinity"] {
            let request = serde_json::from_value::<PromptRequest>(json!({
                "prompt": "build a tower",
                "max_turns": infinity,
            }))
            .unwrap();
            assert_eq!(
                resolve_max_turns(request.max_turns, 96).unwrap(),
                usize::MAX
            );
        }

        for invalid in [
            json!(0),
            json!(33),
            json!(-1),
            json!(32.5),
            json!(usize::MAX),
            json!("unlimited"),
            json!(usize::MAX.to_string()),
            json!(true),
            json!({}),
        ] {
            let request = serde_json::from_value::<PromptRequest>(json!({
                "prompt": "build a tower",
                "max_turns": invalid,
            }))
            .unwrap();
            assert!(resolve_max_turns(request.max_turns, 96).is_err());
        }
    }

    #[tokio::test]
    async fn completion_multipart_validates_max_turns_and_keeps_omission_optional() {
        let selected = parse_completion_form(Some("512")).await.unwrap();
        assert_eq!(resolve_max_turns(selected.max_turns, 96).unwrap(), 512);

        let infinity = parse_completion_form(Some("infinity")).await.unwrap();
        assert_eq!(
            resolve_max_turns(infinity.max_turns, 96).unwrap(),
            usize::MAX
        );

        let omitted = parse_completion_form(None).await.unwrap();
        assert_eq!(resolve_max_turns(omitted.max_turns, 96).unwrap(), 96);

        let error = match parse_completion_form(Some("33")).await {
            Err(error) => error,
            Ok(_) => panic!("unsupported max_turns should be rejected"),
        };
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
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
                max_turns: None,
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

        assert!(validate_render_query_with_pixel_limit(valid, 512 * 512).is_ok());
        assert!(validate_render_query_with_pixel_limit(valid, 512 * 512 - 1).is_err());
        let configured_boundary = RenderQuery {
            width: 256,
            height: 128,
            ..valid
        };
        assert!(validate_render_query_with_pixel_limit(configured_boundary, 256 * 128).is_ok());
        assert!(
            validate_render_query_with_pixel_limit(configured_boundary, 256 * 128 - 1).is_err()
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
                max_turns: None,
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
                max_turns: None,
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

    #[tokio::test]
    async fn agent_feedback_directions_and_cancellation_are_independent() {
        let resources = Arc::new(RenderResources::new());
        let first = WebIo::with_resources(resources.clone());
        let second = WebIo::with_resources(resources);
        let first_feedback = first.request_feedback("First question?");
        let second_feedback = second.request_feedback("Second question?");
        assert!(matches!(
            first.submit_prompt("first answer".into()),
            PromptDisposition::Feedback
        ));
        assert_eq!(first_feedback.await.as_deref(), Some("first answer"));
        assert_eq!(
            second.snapshot().feedback_question.as_deref(),
            Some("Second question?")
        );
        first.cancel_session();
        tokio::time::timeout(Duration::from_secs(1), first.session_cancelled())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), second.session_cancelled())
                .await
                .is_err()
        );
        assert!(matches!(
            second.submit_prompt("second answer".into()),
            PromptDisposition::Feedback
        ));
        assert_eq!(second_feedback.await.as_deref(), Some("second answer"));
        assert!(matches!(
            first.submit_prompt("first direction".into()),
            PromptDisposition::Queued
        ));
        assert_eq!(second.read_line(""), Some(String::new()));
    }

    #[tokio::test]
    async fn agents_share_server_render_coordination() {
        let resources = Arc::new(RenderResources::new());
        let first = WebIo::with_resources(resources.clone());
        let second = WebIo::with_resources(resources.clone());
        let first_lock = first.render_lock().unwrap();
        let second_lock = second.render_lock().unwrap();
        assert!(Arc::ptr_eq(&first_lock, &resources.render_lock));
        assert!(Arc::ptr_eq(&first_lock, &second_lock));
        let guard = first_lock.lock_owned().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), second_lock.lock())
                .await
                .is_err()
        );
        drop(guard);
        assert!(second_lock.try_lock().is_ok());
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
        io.reset();

        let data = io.snapshot();
        assert_eq!(data.phase, "idle");
        assert!(data.error.is_none());
        assert_eq!(data.revision, 2);
        io.record("result", "next run", true);
        assert_eq!(io.snapshot().revision, 3);
        assert!(data.events.is_empty());
        assert_eq!(io.read_line(""), Some(String::new()));
    }

    #[tokio::test]
    async fn yielded_agent_waits_for_a_response_and_can_yield_again() {
        let io = Arc::new(WebIo::new());
        assert!(io.begin_yield("Build is ready."));
        assert_eq!(io.snapshot().phase, "yielded");

        let waiting_io = io.clone();
        let waiting = tokio::spawn(async move { waiting_io.wait_for_yield_response().await });
        tokio::task::yield_now().await;
        assert!(matches!(
            io.submit_prompt("Add a roof.".to_string()),
            PromptDisposition::Yielded
        ));
        assert_eq!(waiting.await.unwrap(), Some("Add a roof.".to_string()));
        assert_eq!(io.snapshot().phase, "running");

        assert!(io.begin_yield("The roof is complete."));
        let waiting_io = io.clone();
        let waiting = tokio::spawn(async move { waiting_io.wait_for_yield_response().await });
        tokio::task::yield_now().await;
        assert!(matches!(
            io.submit_prompt("Make the roof blue.".to_string()),
            PromptDisposition::Yielded
        ));
        assert_eq!(
            waiting.await.unwrap(),
            Some("Make the roof blue.".to_string())
        );
    }

    #[tokio::test]
    async fn model_error_pause_shows_error_and_waits_without_signaling_yield() {
        let io = Arc::new(WebIo::new());
        let error = "model run failed: provider unavailable";
        io.notify_yield();
        assert!(io.begin_error_pause(error));
        let snapshot = io.snapshot();
        assert_eq!(snapshot.phase, "yielded");
        assert_eq!(snapshot.error.as_deref(), Some(error));

        let waiting_io = io.clone();
        let waiting = tokio::spawn(async move { waiting_io.wait_for_yield_response().await });
        tokio::task::yield_now().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(5), io.yield_requested())
                .await
                .is_err()
        );
        assert!(matches!(
            io.submit_prompt("retry with a smaller build".to_string()),
            PromptDisposition::Yielded
        ));
        assert_eq!(
            waiting.await.unwrap(),
            Some("retry with a smaller build".to_string())
        );
        let snapshot = io.snapshot();
        assert_eq!(snapshot.phase, "running");
        assert!(snapshot.error.is_none());
        assert!(snapshot
            .events
            .iter()
            .any(|event| event.kind == "error" && event.message == error));
    }

    #[tokio::test]
    async fn failed_stream_and_fallback_can_resume_with_a_new_prompt() {
        let (base_url, server, requests) = start_mock_error_recovery_server().await;
        let state = test_state();
        let mut run = start_agent_until_feedback(&state, &base_url, "test-model").await;

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = state.0.io.snapshot();
                if snapshot.phase == "yielded" && snapshot.error.is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            state
                .0
                .io
                .submit_prompt("continue after the provider error".to_string()),
            PromptDisposition::Yielded
        ));

        let result = tokio::time::timeout(Duration::from_secs(10), &mut run)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(SessionError(message)) if message.contains("model stopped after 1 round(s) without yielding")
        ));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let resumed_request = requests[2]["messages"].to_string();
        assert!(resumed_request.contains("Build a small house."));
        assert!(resumed_request.contains("The previous model run failed"));
        assert!(resumed_request.contains("continue after the provider error"));
        server.abort();
    }

    #[test]
    fn world_snapshot_contains_composite_blocks() {
        let mut world = World::new();
        world.place("stone", [3, 4, 5]).unwrap();
        let world = blocksmith_harness::tools::shared_world(world);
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
        let world = blocksmith_harness::tools::shared_world(world);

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
        let output_root =
            std::env::temp_dir().join(format!("blocksmith-test-{}", uuid::Uuid::new_v4()));
        let coordinator =
            ServerCoordinator::new(SessionRegistryConfig::default(), output_root).unwrap();
        let io = Arc::new(WebIo::with_resources(coordinator.render_resources()));
        let state = WebState(Arc::new(WebInner {
            coordinator,
            sessions: Mutex::new(HashMap::new()),
            world: RwLock::new(fresh_world("schematics")),
            io: io.clone(),
            control: AsyncMutex::new(RunControl::default()),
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
        assert!(clear_resource_pack(State(state.clone()), HeaderMap::new())
            .await
            .is_err());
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
        assert!(default_resource_pack_from_bytes(
            "large.zip".to_string(),
            vec![0; MAX_RESOURCE_PACK_BYTES as usize + 1],
        )
        .is_err());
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

        *state.0.world.write().await = blocksmith_harness::tools::shared_world(World::new());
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
        assert!(world
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .exported_path()
            .is_none());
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

        assert!(requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.get("temperature").is_none()));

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
