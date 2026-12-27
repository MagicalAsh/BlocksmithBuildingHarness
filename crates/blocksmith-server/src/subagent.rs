//! Shared building-subagent launcher for the web and MCP transports.

#[cfg(all(feature = "render", feature = "web"))]
use crate::coordinator::RenderResources;
use crate::coordinator::{BuildSession, ServerCoordinator};
use crate::runtime::{AgentRecord, AgentStatus, RunningAgent};
use blocksmith_harness::io::{HarnessIo, IoFuture, SessionCancellation};
use blocksmith_harness::session::{
    build_agent_for_session_with_tool_policy, run_session_with_completion, SessionConfig,
    ThinkingEffort,
};
use blocksmith_harness::tools::{
    validate_building_region, BuildingSubagentRequest, BuildingSubagentSpawner, HarnessToolPolicy,
    SharedWorld,
};
use blocksmith_world_manager::world::AffectedPositions;
use rig::providers::openai::OpenAIConfig;
use rig::Agent;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Notify;

pub const DEFAULT_SUBAGENT_MAX_TURNS: usize = 100;
pub const DEFAULT_SUBAGENT_MAX_ROUNDS: usize = 20;

/// Builds the shared harness tool policy for an agent running in the server.
pub fn harness_tool_policy(
    coordinator: &ServerCoordinator,
    spawner: Option<Arc<dyn BuildingSubagentSpawner>>,
) -> HarnessToolPolicy {
    let policy = coordinator.policy();
    HarnessToolPolicy {
        disabled_tools: policy.disabled_tools.clone(),
        render_max_width: u32::try_from(policy.tool_max_width)
            .expect("validated render width cap must fit in u32"),
        render_max_height: u32::try_from(policy.tool_max_height)
            .expect("validated render height cap must fit in u32"),
        building_subagent: spawner,
    }
}

pub struct SubagentRuntime {
    coordinator: ServerCoordinator,
    build: Arc<BuildSession>,
    schematics_dir: String,
    max_turns: usize,
    max_rounds: usize,
}

impl SubagentRuntime {
    pub fn new(
        coordinator: ServerCoordinator,
        build: Arc<BuildSession>,
        schematics_dir: impl Into<String>,
        max_turns: usize,
        max_rounds: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            coordinator,
            build,
            schematics_dir: schematics_dir.into(),
            max_turns,
            max_rounds,
        })
    }

    pub fn spawner(self: &Arc<Self>) -> Arc<dyn BuildingSubagentSpawner> {
        Arc::new(CoordinatorSubagentSpawner {
            runtime: self.clone(),
        })
    }

    pub async fn spawn(
        self: &Arc<Self>,
        request: BuildingSubagentRequest,
    ) -> Result<Value, String> {
        let started = self.start(request).await?;
        started.finish().await
    }

    /// Starts a subagent job and returns its job id without waiting for it to
    /// finish. Callers poll [`Self::job_status`] to observe progress.
    pub async fn spawn_job(
        self: &Arc<Self>,
        request: BuildingSubagentRequest,
    ) -> Result<Value, String> {
        let started = self.start(request).await?;
        let job_id = started.agent_id().to_owned();
        tokio::spawn(async move {
            let _ = started.finish().await;
        });
        Ok(json!({
            "job_id": job_id,
            "status": "running",
        }))
    }

    pub fn job_status(&self, job_id: &str) -> Result<Value, String> {
        self.build
            .handle()
            .record_activity()
            .map_err(|error| error.to_string())?;
        let record = self
            .build
            .runtime()
            .agent(job_id)
            .ok_or_else(|| format!("unknown subagent job id '{job_id}'"))?;
        Ok(job_status_payload(&record))
    }

    async fn start(
        self: &Arc<Self>,
        request: BuildingSubagentRequest,
    ) -> Result<StartedSubagent, String> {
        let world_policy = self.coordinator.policy().world_policy();
        validate_building_region(
            &request.region,
            world_policy.bounds_min,
            world_policy.bounds_max,
        )?;

        let model_name = std::env::var("MODEL")
            .ok()
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty())
            .ok_or_else(|| "MODEL environment variable is not set".to_string())?;
        let provider = OpenAIConfig::from_env()
            .map_err(|error| {
                format!(
                    "OpenAI configuration error ({error}); set OPENAI_BASE_URL and OPENAI_API_KEY"
                )
            })?
            .client();

        self.build
            .handle()
            .record_activity()
            .map_err(|error| error.to_string())?;

        #[cfg(all(feature = "render", feature = "web"))]
        let io = Arc::new(SubagentIo::new(self.coordinator.render_resources()));
        #[cfg(not(all(feature = "render", feature = "web")))]
        let io = Arc::new(SubagentIo::new());
        let trait_io: Arc<dyn HarnessIo> = io.clone();
        let run = self
            .build
            .runtime()
            .reserve_agent(trait_io.clone())
            .map_err(|error| error.to_string())?;
        let record = run.record().clone();
        #[cfg(all(feature = "render", feature = "web"))]
        {
            record.set_web_io(io.observer.clone());
            io.observer.set_agent_record(&record);
            io.observer.set_phase("running", None);
            io.observer.record("user", &request.prompt, false);
        }
        let path = record.output_path().to_path_buf();
        if let Some(parent) = path.parent() {
            if let Err(error) = tokio::fs::create_dir_all(parent).await {
                let error = format!("cannot create subagent output directory: {error}");
                #[cfg(all(feature = "render", feature = "web"))]
                {
                    io.observer.set_phase("error", Some(error.clone()));
                    io.observer.record("error", &error, false);
                }
                run.finish(AgentStatus::Failed(error.clone()));
                return Err(error);
            }
        }

        let tool_policy = self.subagent_tool_policy(request.allow_subagents);
        let world = self.build.handle().shared_world();
        let agent = build_agent_for_session_with_tool_policy(
            provider.chat(&model_name),
            &world,
            &trait_io,
            path.clone(),
            &self.schematics_dir,
            ThinkingEffort::Default,
            None,
            None,
            record.completion().clone(),
            Some(Arc::new(self.build.handle().clone())),
            tool_policy,
        );
        let config = SessionConfig {
            initial_prompt: subagent_prompt(&request),
            initial_images: None,
            interactive: false,
            max_turns: self.max_turns,
            max_rounds: self.max_rounds,
            export_path: path.to_string_lossy().into_owned(),
        };
        run.mark_running();
        Ok(StartedSubagent {
            run,
            record,
            io,
            agent,
            world,
            config,
        })
    }

    fn subagent_tool_policy(self: &Arc<Self>, allow_subagents: bool) -> HarnessToolPolicy {
        let spawner = allow_subagents.then(|| self.spawner());
        let mut tool_policy = harness_tool_policy(&self.coordinator, spawner);
        tool_policy
            .disabled_tools
            .insert("request_feedback".to_string());
        tool_policy
    }
}

struct StartedSubagent {
    run: RunningAgent,
    record: Arc<AgentRecord>,
    io: Arc<SubagentIo>,
    agent: Agent,
    world: SharedWorld,
    config: SessionConfig,
}

impl StartedSubagent {
    fn agent_id(&self) -> &str {
        self.record.id()
    }

    async fn finish(self) -> Result<Value, String> {
        let StartedSubagent {
            run,
            record,
            io,
            agent,
            world,
            config,
        } = self;
        let id = record.id().to_owned();
        let trait_io: Arc<dyn HarnessIo> = io.clone();
        let result = run_session_with_completion(
            &agent,
            &world,
            trait_io.as_ref(),
            &config,
            record.completion(),
        )
        .await;
        match result {
            Ok(actual) => {
                let message = io
                    .finish_message()
                    .unwrap_or_else(|| "The building subagent finished.".to_string());
                record.set_message(message.clone());
                #[cfg(all(feature = "render", feature = "web"))]
                io.observer.set_phase("completed", None);
                run.finish(AgentStatus::Completed(actual));
                Ok(json!({
                    "agent_id": id,
                    "status": "completed",
                    "message": message,
                }))
            }
            Err(error) => {
                let error = error.to_string();
                #[cfg(all(feature = "render", feature = "web"))]
                {
                    io.observer.set_phase("error", Some(error.clone()));
                    io.observer.record("error", &error, false);
                }
                run.finish(AgentStatus::Failed(error.clone()));
                Err(error)
            }
        }
    }
}

fn job_status_payload(record: &AgentRecord) -> Value {
    let (status, done, output_path, error) = match record.status() {
        AgentStatus::Starting => ("starting", false, None, None),
        AgentStatus::Running => ("running", false, None, None),
        AgentStatus::Completed(path) => (
            "completed",
            true,
            Some(path.to_string_lossy().into_owned()),
            None,
        ),
        AgentStatus::Failed(error) => ("failed", true, None, Some(error)),
        AgentStatus::Stopped => ("stopped", true, None, None),
    };
    let mut payload = json!({
        "job_id": record.id(),
        "status": status,
        "done": done,
    });
    if let Some(path) = output_path {
        payload["output_path"] = json!(path);
    }
    if let Some(error) = error {
        payload["error"] = json!(error);
    }
    if let Some(message) = record.message() {
        payload["message"] = json!(message);
    }
    payload
}

struct CoordinatorSubagentSpawner {
    runtime: Arc<SubagentRuntime>,
}

impl BuildingSubagentSpawner for CoordinatorSubagentSpawner {
    fn spawn<'a>(
        &'a self,
        request: BuildingSubagentRequest,
    ) -> IoFuture<'a, Result<Value, String>> {
        let runtime = self.runtime.clone();
        Box::pin(async move { runtime.spawn(request).await })
    }
}

fn subagent_prompt(request: &BuildingSubagentRequest) -> String {
    let region = &request.region;
    format!(
        "You are a building subagent working in a shared build session. Work only within the inclusive \
         region from_pos {:?} to_pos {:?}: x[{}..={}], y[{}..={}], z[{}..={}]. Do not place, replace, fill, \
         clear, or otherwise modify blocks outside this region; inspecting the broader world for context \
         is allowed. Complete the following task, validate your work, and call yield with a brief summary:\n{}",
        region.min,
        region.max,
        region.min[0],
        region.max[0],
        region.min[1],
        region.max[1],
        region.min[2],
        region.max[2],
        request.prompt,
    )
}

struct SubagentIo {
    cancellation: SessionCancellation,
    yield_signal: Notify,
    yield_message: Mutex<Option<String>>,
    #[cfg(all(feature = "render", feature = "web"))]
    resources: Arc<RenderResources>,
    #[cfg(all(feature = "render", feature = "web"))]
    observer: Arc<crate::web::WebIo>,
}

impl SubagentIo {
    #[cfg(all(feature = "render", feature = "web"))]
    fn new(resources: Arc<RenderResources>) -> Self {
        let observer = Arc::new(crate::web::WebIo::for_subagent(resources.clone()));
        Self {
            cancellation: SessionCancellation::default(),
            yield_signal: Notify::new(),
            yield_message: Mutex::new(None),
            resources,
            observer,
        }
    }

    #[cfg(not(all(feature = "render", feature = "web")))]
    fn new() -> Self {
        Self {
            cancellation: SessionCancellation::default(),
            yield_signal: Notify::new(),
            yield_message: Mutex::new(None),
        }
    }

    fn finish_message(&self) -> Option<String> {
        self.yield_message
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl HarnessIo for SubagentIo {
    #[cfg(all(feature = "render", feature = "web"))]
    fn resource_pack(&self) -> Option<Arc<blocksmith_render::ResourcePack>> {
        self.resources
            .resource_pack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|pack| pack.pack.clone())
    }

    #[cfg(all(feature = "render", feature = "web"))]
    fn render_lock(&self) -> Option<Arc<tokio::sync::Mutex<()>>> {
        Some(self.resources.render_lock.clone())
    }

    #[cfg_attr(not(all(feature = "render", feature = "web")), allow(unused_variables))]
    fn on_tool_call(&self, tool: &str, args: &Value) {
        #[cfg(all(feature = "render", feature = "web"))]
        self.observer.on_tool_call(tool, args);
    }

    #[cfg_attr(not(all(feature = "render", feature = "web")), allow(unused_variables))]
    fn on_tool_result(&self, tool: &str, result: &Value) {
        #[cfg(all(feature = "render", feature = "web"))]
        self.observer.on_tool_result(tool, result);
    }

    fn affected_positions_limit(&self) -> Option<usize> {
        #[cfg(all(feature = "render", feature = "web"))]
        return self.observer.affected_positions_limit();
        #[cfg(not(all(feature = "render", feature = "web")))]
        None
    }

    #[cfg_attr(not(all(feature = "render", feature = "web")), allow(unused_variables))]
    fn on_tool_result_with_positions(
        &self,
        tool: &str,
        result: &Value,
        affected: Option<AffectedPositions>,
    ) {
        #[cfg(all(feature = "render", feature = "web"))]
        self.observer
            .on_tool_result_with_positions(tool, result, affected);
    }

    #[cfg_attr(not(all(feature = "render", feature = "web")), allow(unused_variables))]
    fn on_assistant_text(&self, text: &str) {
        #[cfg(all(feature = "render", feature = "web"))]
        self.observer.on_assistant_text(text);
    }

    #[cfg_attr(not(all(feature = "render", feature = "web")), allow(unused_variables))]
    fn on_reasoning_update(&self, turn: u64, part: usize, text: &str) {
        #[cfg(all(feature = "render", feature = "web"))]
        self.observer.on_reasoning_update(turn, part, text);
    }

    #[cfg_attr(not(all(feature = "render", feature = "web")), allow(unused_variables))]
    fn on_completion_usage(&self, usage: &rig::completion::Usage) {
        #[cfg(all(feature = "render", feature = "web"))]
        self.observer.on_completion_usage(usage);
    }

    #[cfg_attr(not(all(feature = "render", feature = "web")), allow(unused_variables))]
    fn on_reasoning_discard(&self, turn: u64) {
        #[cfg(all(feature = "render", feature = "web"))]
        self.observer.on_reasoning_discard(turn);
    }

    fn read_line(&self, _prompt: &str) -> Option<String> {
        Some(String::new())
    }

    fn request_feedback(&self, _question: &str) -> IoFuture<'_, Option<String>> {
        Box::pin(async { None })
    }

    fn begin_yield(&self, message: &str) -> bool {
        let mut stored = self
            .yield_message
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if stored.is_some() {
            return false;
        }
        *stored = Some(message.to_string());
        drop(stored);
        self.yield_signal.notify_one();
        true
    }

    fn yield_requested(&self) -> IoFuture<'_, ()> {
        Box::pin(self.yield_signal.notified())
    }

    fn wait_for_yield_response(&self) -> IoFuture<'_, Option<String>> {
        Box::pin(async { Some(String::new()) })
    }

    fn cancel_session(&self) {
        self.cancellation.cancel();
    }

    fn session_cancelled(&self) -> IoFuture<'_, ()> {
        self.cancellation.cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_world_manager::World;

    #[test]
    fn subagent_spawning_is_only_enabled_when_requested() {
        let coordinator = ServerCoordinator::from_policy(Default::default()).unwrap();
        let build = coordinator.create(World::new()).unwrap();
        let runtime = SubagentRuntime::new(
            coordinator,
            build,
            "schematics",
            DEFAULT_SUBAGENT_MAX_TURNS,
            DEFAULT_SUBAGENT_MAX_ROUNDS,
        );

        let denied = runtime.subagent_tool_policy(false);
        assert!(denied.building_subagent.is_none());
        assert!(denied.disabled_tools.contains("request_feedback"));

        let allowed = runtime.subagent_tool_policy(true);
        assert!(allowed.building_subagent.is_some());
        assert!(allowed.disabled_tools.contains("request_feedback"));
    }

    #[test]
    fn subagent_prompt_includes_the_inclusive_region_contract() {
        let prompt = subagent_prompt(&BuildingSubagentRequest {
            prompt: "Build a watchtower.".to_string(),
            region: blocksmith_harness::tools::BuildingRegion {
                min: [-2, 0, 1],
                max: [4, 12, 8],
            },
            allow_subagents: false,
        });
        assert!(prompt.contains("Build a watchtower."));
        assert!(prompt.contains("from_pos [-2, 0, 1] to_pos [4, 12, 8]"));
        assert!(prompt.contains("x[-2..=4], y[0..=12], z[1..=8]"));
    }

    #[test]
    fn job_status_reports_agent_lifecycle_without_waiting() {
        let coordinator = ServerCoordinator::from_policy(Default::default()).unwrap();
        let build = coordinator.create(World::new()).unwrap();
        let runtime = SubagentRuntime::new(
            coordinator,
            build.clone(),
            "schematics",
            DEFAULT_SUBAGENT_MAX_TURNS,
            DEFAULT_SUBAGENT_MAX_ROUNDS,
        );
        assert!(runtime
            .job_status("missing")
            .unwrap_err()
            .contains("unknown subagent job id 'missing'"));

        let io: Arc<dyn HarnessIo> = Arc::new(blocksmith_harness::io::NullIo::default());
        let run = build.runtime().reserve_agent(io).unwrap();
        let record = run.record().clone();
        let starting = runtime.job_status(record.id()).unwrap();
        assert_eq!(starting["job_id"], record.id());
        assert_eq!(starting["status"], "starting");
        assert_eq!(starting["done"], false);

        run.mark_running();
        let running = runtime.job_status(record.id()).unwrap();
        assert_eq!(running["status"], "running");
        assert_eq!(running["done"], false);

        record.set_message("built the watchtower");
        let output = std::path::PathBuf::from("outputs/watchtower.litematic");
        run.finish(AgentStatus::Completed(output.clone()));
        let completed = runtime.job_status(record.id()).unwrap();
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["done"], true);
        assert_eq!(completed["message"], "built the watchtower");
        assert_eq!(completed["output_path"], output.to_string_lossy().as_ref());

        let io: Arc<dyn HarnessIo> = Arc::new(blocksmith_harness::io::NullIo::default());
        let run = build.runtime().reserve_agent(io).unwrap();
        let failed_record = run.record().clone();
        run.finish(AgentStatus::Failed("model error".into()));
        let failed = runtime.job_status(failed_record.id()).unwrap();
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["done"], true);
        assert_eq!(failed["error"], "model error");
        assert!(failed.get("output_path").is_none());
    }
}
