//! The agentic session loop: prompt the model, let it drive the tools,
//! and keep going (with optional user input) until it yields to the user.
//!
//! This loop is transport-agnostic: it talks to the model through rig's
//! [`Agent`] and to the human through the [`HarnessIo`] seam, so a web UI
//! can later reuse it verbatim with a socket-backed `HarnessIo`.

use crate::io::HarnessIo;
use crate::tools::{HarnessToolPolicy, SharedWorld, WorldObserver, BUILDING_SUBAGENT_TOOL};
use crate::world::{World, WorldPolicy};
use futures_util::StreamExt;
use rig::agent::MultiTurnStreamItem;
use rig::agent::{AgentHook, HookContext, OutcomeAction, OutcomeEvent};
use rig::completion::{Effort, GenerationOptions, Reasoning};
use rig::message::{ImageMediaType, Message, UserContent};
use rig::streaming::{Item as StreamItem, StreamEvent};
use rig::{Agent, AgentBuilder};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Session failure with a model/human-readable message.
#[derive(Debug, Clone)]
pub struct SessionError(pub String);

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SessionError {}

impl From<String> for SessionError {
    fn from(s: String) -> Self {
        SessionError(s)
    }
}

pub type SessionResult<T> = Result<T, SessionError>;

#[derive(Clone, Default)]
pub struct AgentCompletion {
    inner: Arc<AgentCompletionInner>,
}

#[derive(Default)]
struct AgentCompletionInner {
    path: Mutex<Option<PathBuf>>,
    notify: Notify,
}

impl AgentCompletion {
    pub fn complete(&self, path: PathBuf) {
        let mut completed = self
            .inner
            .path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if completed.is_none() {
            *completed = Some(path);
            drop(completed);
            self.inner.notify.notify_waiters();
        }
    }

    pub fn completed_path(&self) -> Option<PathBuf> {
        self.inner
            .path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn wait_for_export(&self) -> PathBuf {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(path) = self.completed_path() {
                return path;
            }
            notified.await;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingEffort {
    #[default]
    Default,
    Off,
    Low,
    Medium,
    High,
}

impl ThinkingEffort {
    fn options(self) -> Option<GenerationOptions> {
        let reasoning = match self {
            Self::Default => return None,
            Self::Off => Reasoning::Off,
            Self::Low => Reasoning::Effort(Effort::Low),
            Self::Medium => Reasoning::Effort(Effort::Medium),
            Self::High => Reasoning::Effort(Effort::High),
        };
        Some(GenerationOptions::default().reasoning(reasoning))
    }
}

/// Configuration for one interactive/headless run.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// First user prompt (from the terminal or `--prompt` file).
    pub initial_prompt: String,
    /// Optional PNG views attached to the first user message.
    pub initial_images: Option<[Vec<u8>; 2]>,
    /// Whether a human may add direction between rounds (stdin).
    /// `false` when `--prompt` supplied the whole task: the loop auto-continues
    /// until the first yield or `max_rounds`.
    pub interactive: bool,
    /// Rig per-run turn budget (model/tool round trips per user instruction).
    pub max_turns: usize,
    /// Prompt rounds before giving up without an agent yield.
    pub max_rounds: usize,
    /// Application-managed schematic output path, never exposed to the model.
    pub export_path: String,
}

fn initial_user_content(prompt: &str, images: Option<&[Vec<u8>; 2]>) -> Vec<UserContent> {
    let mut content = vec![UserContent::text(prompt)];
    if let Some(images) = images {
        content.extend(
            images
                .iter()
                .map(|png| UserContent::image_raw(png.clone(), Some(ImageMediaType::PNG), None)),
        );
    }
    content
}

fn initial_user_message(prompt: &str, images: Option<&[Vec<u8>; 2]>) -> Message {
    Message::User {
        content: initial_user_content(prompt, images),
    }
}

/// The system prompt describing the world, the rules, and the yield behavior.
pub fn system_prompt(schematics_dir: &str) -> String {
    system_prompt_with_policy(schematics_dir, false, WorldPolicy::default())
}

#[cfg(test)]
fn system_prompt_with_render(schematics_dir: &str, render_available: bool) -> String {
    system_prompt_with_policy(schematics_dir, render_available, WorldPolicy::default())
}

fn system_prompt_with_policy(
    schematics_dir: &str,
    render_available: bool,
    policy: WorldPolicy,
) -> String {
    system_prompt_with_tool_policy(
        schematics_dir,
        render_available,
        policy,
        HarnessToolPolicy::default(),
    )
}

fn system_prompt_with_tool_policy(
    schematics_dir: &str,
    render_available: bool,
    policy: WorldPolicy,
    tool_policy: HarnessToolPolicy,
) -> String {
    let enabled = |name: &str| !tool_policy.disabled_tools.contains(name);
    let tool_list = |names: &[&str]| {
        names
            .iter()
            .copied()
            .filter(|name| enabled(name))
            .collect::<Vec<_>>()
            .join("/")
    };
    let render_line = if render_available && enabled("render") {
        "- Before yielding, you MUST render the completed build with render(camera_pos, yaw, pitch) and inspect the returned image. Check the overall shape and directional block orientations, especially stairs; fix any issues and render again before yielding. Choose a view that makes the build easy to inspect; yaw 0 faces -Z, positive pitch looks up.\n\
         "
    } else {
        ""
    };
    let subagent_line = if tool_policy.building_subagent.is_some()
        && enabled(BUILDING_SUBAGENT_TOOL)
    {
        "- Use building_subagent(prompt, region) when delegating a well-scoped part of the work to a building subagent that shares this world; region is an inclusive box with from_pos and to_pos. Subagents cannot spawn further subagents unless allow_subagents is true.\n"
    } else {
        ""
    };
    let feedback_line = if enabled("request_feedback") {
        "- Use request_feedback(question) only when a necessary ambiguity blocks correct completion; it pauses work until the user replies. Do not guess or continue before the answer, and do not ask optional questions.\n"
    } else {
        ""
    };
    let fill_tools = tool_list(&[
        "fill",
        "shell",
        "hollow_shell",
        "outline",
        "slope",
        "fill_weighted",
    ]);
    let fill_line = if fill_tools.is_empty() {
        String::new()
    } else {
        format!(
            "- {fill_tools} volumes are capped at {} blocks per call; split larger operations.\n",
            policy.max_fill_blocks
        )
    };
    let shape_tools = tool_list(&["ball", "cylinder", "cone", "torus"]);
    let shape_line = if shape_tools.is_empty() {
        String::new()
    } else {
        format!("- For domes, towers, roofs and rings, prefer the available shape tools ({shape_tools}) with their position, axis and radius parameters; each call is capped at {} blocks.\n", policy.max_shape_blocks)
    };
    let mut layer_guidance = Vec::new();
    if enabled("layer_create") {
        layer_guidance.push("create layers with layer_create using names l1..l8 (up to 8 editable layers; default and user_provided do not count)");
    }
    if enabled("layer_select") {
        layer_guidance.push("use layer_select before placing each part");
    }
    let layer_line = if layer_guidance.is_empty() {
        String::new()
    } else {
        format!("- For builds with independent major parts (e.g. a building exterior and interior), use a separate layer for each part: {}. Simple builds can stay on default.\n", layer_guidance.join(", then "))
    };
    let mut schematic_guidance = Vec::new();
    if enabled("paste") {
        schematic_guidance.push(format!(
            "paste reads .litematic files from the '{schematics_dir}' directory"
        ));
    }
    if enabled("save") {
        schematic_guidance.push("save(name, from_pos, to_pos) snapshots an enabled-layer composite region into this session's private schematic pool".to_string());
    }
    if enabled("load") {
        schematic_guidance
            .push("load(name, dest_pos) places a saved entry into the active layer".to_string());
    }
    let schematic_line = if schematic_guidance.is_empty() {
        String::new()
    } else {
        format!(
            "- {}; saved entries can be reused and do not persist across sessions.\n",
            schematic_guidance.join("; ")
        )
    };
    let catalog_tools = tool_list(&["search_blocks", "describe_block", "find"]);
    let catalog_line = if catalog_tools.is_empty() {
        String::new()
    } else {
        format!("- Use available catalog/world search tools ({catalog_tools}) to discover block IDs and inspect matching blocks. Catalog variants are reference data, not exhaustive placement validation.\n")
    };
    let weighted_line = if enabled("fill_weighted") || enabled("replace_weighted") {
        let replace_guidance = if enabled("replace_weighted") {
            "; use replace_weighted to texture a shape"
        } else {
            ""
        };
        format!("- Weighted fills are deterministic per seed; use barrier as filler{replace_guidance}.\n")
    } else {
        String::new()
    };
    let mut inspection_guidance = Vec::new();
    let inspection_tools = tool_list(&["inspect", "bounds", "count", "find"]);
    if !inspection_tools.is_empty() {
        inspection_guidance.push(format!("inspect with {inspection_tools}"));
    }
    if enabled("undo") {
        inspection_guidance.push("undo reverts one mutation".to_string());
    }
    if enabled("validate") {
        inspection_guidance.push("call validate before finishing".to_string());
    }
    let inspection_line = if inspection_guidance.is_empty() {
        String::new()
    } else {
        format!(
            "- Inspect your work and fix problems ({}).\n",
            inspection_guidance.join("; ")
        )
    };
    let block_state_line = if enabled("validate") {
        "State properties are syntax-checked, but their allowed values are not validated. The harness never fills omitted properties; successful block-mutation results and validate warn when a state omits property names listed by the curated catalog."
    } else {
        "State properties are syntax-checked, but their allowed values are not validated. The harness never fills omitted properties; successful block-mutation results warn when a state omits property names listed by the curated catalog."
    };
    let reuse_line = match (enabled("save"), enabled("load")) {
        (true, true) => "Use save/load only for reusing sub-regions during this session; the user downloads the current composite schematic with the web interface's download button.",
        (true, false) => "Use save only to capture sub-regions during this session; the user downloads the current composite schematic with the web interface's download button.",
        (false, true) => "Use load only to place saved sub-regions during this session; the user downloads the current composite schematic with the web interface's download button.",
        (false, false) => "The user downloads the current composite schematic with the web interface's download button.",
    };
    format!(
        "You build Minecraft structures by calling tools. The world bounds are \
         x[{mnx}..{mxx}], y[{mny}..{mxy}], z[{mnz}..{mxz}] (inclusive). Coordinates are [x,y,z] arrays. \
         Simple builds need only the default layer.\n\
         Rules:\n\
         - Do only the work the user requested and what is necessary to complete it; do not add unrelated features or extra work. Ask for clarification if the requested scope is unclear.\n\
         {feedback_line}- Before making edits, review the current composite world and existing layers when available. This may be a shared session; continue from existing work and do not assume the world is empty unless the user explicitly requests a clean start.\n\
         - When multiple tool calls are independent and all arguments are known, call them together in one response to avoid unnecessary round trips. Wait for results before any call that depends on a prior result or world change; keep feedback, review/fix cycles, and validation in their required sequence.\n\
         - Block arguments accept Minecraft ids with or without the minecraft: namespace, such as stone or oak_stairs[facing=north,half=bottom]. \
           {block_state_line} \
           Warnings are advisory and catalog metadata may be incomplete; supply all listed properties when a block's state matters. For an outward-facing entrance, set a door's facing direction toward the interior. Complete properties do not guarantee preview rendering if resource-pack assets are missing. \
         {catalog_line}\
         - Block ids include stone, cobblestone, mossy_cobblestone, \
           oak_planks, oak_log, spruce_planks, glass, white_wool, bricks, dirt, sand, gravel, \
           smooth_stone, stone_bricks, quartz_block, obsidian, glowstone, lantern, tnt, barrier, and the \
           usual slab/stairs/door/fence/wool/concrete variants of those families. Unknown ids are rejected.\n\
         {fill_line}{shape_line}{layer_line}\
         - Build tools write to the active layer; queries read the composite of enabled layers.\n\
         - If the read-only user_provided layer is present, it is the user's original build at the bottom of the stack; never select, alter, disable, clear, or delete it. Make all changes in an editable layer.\n\
         - The first user message may include front and elevated views of the original build; inspect both as visual context before making changes.\n\
         {weighted_line}{schematic_line}{render_line}{subagent_line}{inspection_line}\
         When you have completed the requested changes for now, call yield as your final tool call with a brief message to the user. This ends the current agentic turn set and waits for the user's next instruction; after they respond, continue from the existing shared world. {reuse_line}",
        mnx = policy.bounds_min[0],
        mxx = policy.bounds_max[0],
        mny = policy.bounds_min[1],
        mxy = policy.bounds_max[1],
        mnz = policy.bounds_min[2],
        mxz = policy.bounds_max[2],
        block_state_line = block_state_line,
        catalog_line = catalog_line,
        fill_line = fill_line,
        shape_line = shape_line,
        layer_line = layer_line,
        weighted_line = weighted_line,
        schematic_line = schematic_line,
        render_line = render_line,
        subagent_line = subagent_line,
        feedback_line = feedback_line,
        inspection_line = inspection_line,
        reuse_line = reuse_line,
    )
}

fn model_supports_image_input(
    spec: Option<&rig::catalog::ModelSpec>,
    image_input_override: Option<bool>,
) -> bool {
    image_input_override.unwrap_or_else(|| spec.is_some_and(|spec| spec.input.image))
}

fn render_available(
    spec: Option<&rig::catalog::ModelSpec>,
    image_input_override: Option<bool>,
) -> bool {
    cfg!(feature = "render") && model_supports_image_input(spec, image_input_override)
}

/// Build the rig agent bound to the shared world and IO seam.
pub fn build_agent(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    export_path: &str,
    schematics_dir: &str,
) -> Agent {
    build_agent_with_thinking(
        model,
        world,
        io,
        export_path,
        schematics_dir,
        ThinkingEffort::Default,
    )
}

pub fn build_agent_with_thinking(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    export_path: &str,
    schematics_dir: &str,
    thinking_effort: ThinkingEffort,
) -> Agent {
    build_agent_with_settings(
        model,
        world,
        io,
        export_path,
        schematics_dir,
        thinking_effort,
        (thinking_effort == ThinkingEffort::Default).then_some(0.2),
    )
}

pub fn build_agent_with_settings(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    export_path: &str,
    schematics_dir: &str,
    thinking_effort: ThinkingEffort,
    temperature: Option<f64>,
) -> Agent {
    build_agent_with_settings_and_image_input(
        model,
        world,
        io,
        export_path,
        schematics_dir,
        thinking_effort,
        temperature,
        None,
    )
}

pub fn build_agent_with_settings_and_image_input(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    _export_path: &str,
    schematics_dir: &str,
    thinking_effort: ThinkingEffort,
    temperature: Option<f64>,
    image_input_override: Option<bool>,
) -> Agent {
    build_agent_with_settings_and_image_input_and_tool_policy(
        model,
        world,
        io,
        _export_path,
        schematics_dir,
        thinking_effort,
        temperature,
        image_input_override,
        HarnessToolPolicy::default(),
    )
}

pub fn build_agent_with_settings_and_image_input_and_tool_policy(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    _export_path: &str,
    schematics_dir: &str,
    thinking_effort: ThinkingEffort,
    temperature: Option<f64>,
    image_input_override: Option<bool>,
    tool_policy: HarnessToolPolicy,
) -> Agent {
    build_agent_inner(
        model,
        world,
        io,
        schematics_dir,
        thinking_effort,
        temperature,
        image_input_override,
        None,
        tool_policy,
    )
}

/// Build an agent for one collaborative run over the shared world.
pub fn build_agent_for_session(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    _export_path: PathBuf,
    schematics_dir: &str,
    thinking_effort: ThinkingEffort,
    temperature: Option<f64>,
    image_input_override: Option<bool>,
    _completion: AgentCompletion,
    observer: Option<Arc<dyn WorldObserver>>,
) -> Agent {
    build_agent_for_session_with_tool_policy(
        model,
        world,
        io,
        _export_path,
        schematics_dir,
        thinking_effort,
        temperature,
        image_input_override,
        _completion,
        observer,
        HarnessToolPolicy::default(),
    )
}

pub fn build_agent_for_session_with_tool_policy(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    _export_path: PathBuf,
    schematics_dir: &str,
    thinking_effort: ThinkingEffort,
    temperature: Option<f64>,
    image_input_override: Option<bool>,
    _completion: AgentCompletion,
    observer: Option<Arc<dyn WorldObserver>>,
    tool_policy: HarnessToolPolicy,
) -> Agent {
    build_agent_inner(
        model,
        world,
        io,
        schematics_dir,
        thinking_effort,
        temperature,
        image_input_override,
        observer,
        tool_policy,
    )
}

fn build_agent_inner(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    world: &SharedWorld,
    io: &Arc<dyn HarnessIo>,
    schematics_dir: &str,
    thinking_effort: ThinkingEffort,
    temperature: Option<f64>,
    image_input_override: Option<bool>,
    observer: Option<Arc<dyn WorldObserver>>,
    tool_policy: HarnessToolPolicy,
) -> Agent {
    let model = model.into();
    let render_available = render_available(model.spec(), image_input_override);
    let policy = world
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .policy();
    let mut preamble = system_prompt_with_tool_policy(
        schematics_dir,
        render_available,
        policy,
        tool_policy.clone(),
    );
    if observer.is_some() {
        preamble.push_str(
            "\nCollaborative web build: other agents share this same world, active layer, and undo history. Tool calls serialize, but another agent may change the selected layer or undo an edit; inspect the shared world before relying on prior state.\n",
        );
    }
    let builder = AgentBuilder::new(model)
        .name("minecraft-builder")
        .preamble(preamble);
    let builder = match thinking_effort.options() {
        Some(options) => builder.options(options),
        None => builder,
    };
    let builder = if let Some(temperature) = temperature {
        builder.temperature(temperature)
    } else {
        builder
    };
    let tools = match observer {
        Some(observer) => crate::tools::tools_for_session_agent(
            world,
            io,
            render_available,
            Some(observer),
            tool_policy,
        ),
        None => crate::tools::tools_for_model_with_policy(world, io, render_available, tool_policy),
    };
    builder
        .add_hook(UsageHook(Arc::clone(io)))
        .dynamic_tools(tools)
        .build()
}

struct UsageHook(Arc<dyn HarnessIo>);

impl AgentHook for UsageHook {
    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        if let Some(completion) = event.completion() {
            self.0.on_completion_usage(&completion.usage);
        }
        OutcomeAction::proceed()
    }
}

#[cfg(test)]
mod thinking_effort_tests {
    use super::*;

    #[test]
    fn thinking_effort_builds_optional_rig_reasoning_options() {
        assert!(ThinkingEffort::Default.options().is_none());
        assert_eq!(
            ThinkingEffort::Off.options().unwrap().reasoning,
            Some(Reasoning::Off)
        );
        assert_eq!(
            ThinkingEffort::Low.options().unwrap().reasoning,
            Some(Reasoning::Effort(Effort::Low))
        );
        assert_eq!(
            ThinkingEffort::Medium.options().unwrap().reasoning,
            Some(Reasoning::Effort(Effort::Medium))
        );
        assert_eq!(
            ThinkingEffort::High.options().unwrap().reasoning,
            Some(Reasoning::Effort(Effort::High))
        );
    }
}

fn block_count(world: &SharedWorld) -> usize {
    let guard = world
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.composite().len()
}

fn continuation_prompt(world: &SharedWorld) -> String {
    if block_count(world) == 0 {
        "No blocks have been placed yet. Build the requested structure now using the available tools, verify the result where possible, and yield when your work is finished.".to_string()
    } else {
        "Continue the build with the available tools and check the existing work where possible. When it is finished, yield to the user.".to_string()
    }
}

#[derive(Default)]
struct ReasoningStream {
    next_turn: u64,
    current_turn: Option<u64>,
    attempts: Vec<u64>,
    reported_parts: HashSet<(u64, usize)>,
}

impl ReasoningStream {
    fn begin_run(&mut self) {
        self.current_turn = None;
        self.attempts.clear();
        self.reported_parts.clear();
    }

    fn start_turn(&mut self) -> u64 {
        self.next_turn = self.next_turn.saturating_add(1);
        let turn = self.next_turn;
        self.current_turn = Some(turn);
        self.attempts.push(turn);
        turn
    }

    fn current_turn(&mut self) -> u64 {
        self.current_turn.unwrap_or_else(|| self.start_turn())
    }

    fn on_event(&mut self, event: StreamEvent, io: &dyn HarnessIo) {
        match event {
            StreamEvent::Start { part, .. } if part.index() == 0 => {
                self.start_turn();
            }
            StreamEvent::Reasoning { part, text } if !text.is_empty() => {
                let turn = self.current_turn();
                let part = part.index();
                self.reported_parts.insert((turn, part));
                io.on_reasoning_update(turn, part, &text);
            }
            StreamEvent::End { part, content } => {
                if let rig::message::AssistantContent::Reasoning(reasoning) = content {
                    if !reasoning.text.is_empty() {
                        let turn = self.current_turn();
                        let part = part.index();
                        if self.reported_parts.insert((turn, part)) {
                            io.on_reasoning_update(turn, part, &reasoning.text);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn on_retry(&self, turn: usize, io: &dyn HarnessIo) {
        if let Some(turn_id) = turn
            .checked_sub(1)
            .and_then(|index| self.attempts.get(index))
        {
            io.on_reasoning_discard(*turn_id);
        }
    }

    fn on_final_content(&mut self, content: &[rig::message::AssistantContent], io: &dyn HarnessIo) {
        let turn = self.current_turn();
        for (part, item) in content.iter().enumerate() {
            if let rig::message::AssistantContent::Reasoning(reasoning) = item {
                if !reasoning.text.is_empty() && self.reported_parts.insert((turn, part)) {
                    io.on_reasoning_update(turn, part, &reasoning.text);
                }
            }
        }
    }
}

/// Run prompt rounds until the user ends the session or `max_rounds` is
/// exhausted. Returns the application-managed schematic output path.
pub async fn run_session(
    agent: &Agent,
    world: &SharedWorld,
    io: &dyn HarnessIo,
    config: &SessionConfig,
) -> SessionResult<PathBuf> {
    run_session_inner(agent, world, io, config, None).await
}

pub async fn run_session_with_completion(
    agent: &Agent,
    world: &SharedWorld,
    io: &dyn HarnessIo,
    config: &SessionConfig,
    completion: &AgentCompletion,
) -> SessionResult<PathBuf> {
    run_session_inner(agent, world, io, config, Some(completion)).await
}

async fn run_session_inner(
    agent: &Agent,
    world: &SharedWorld,
    io: &dyn HarnessIo,
    config: &SessionConfig,
    completion: Option<&AgentCompletion>,
) -> SessionResult<PathBuf> {
    let mut history: Vec<rig::message::Message> = Vec::new();
    let mut prompt = initial_user_message(&config.initial_prompt, config.initial_images.as_ref());
    let mut reasoning = ReasoningStream::default();
    let mut round = 0;

    loop {
        if let Some(path) = completion.and_then(AgentCompletion::completed_path) {
            return Ok(path);
        }
        reasoning.begin_run();
        let mut stream = agent
            .prompt(prompt.clone())
            .history(history.iter().cloned())
            .max_turns(config.max_turns)
            .stream();
        let mut saw_stream_item = false;
        let mut yielded = false;
        let mut stream_error = None;
        let streamed_response = loop {
            let next_item = tokio::select! {
                biased;
                _ = io.yield_requested() => {
                    yielded = true;
                    break None;
                }
                item = stream.next() => item,
                path = wait_for_export(completion) => return Ok(path),
                _ = io.session_cancelled() => {
                    return completed_or_error(completion, "user input closed while awaiting feedback".to_string());
                }
            };
            match next_item {
                Some(Ok(item)) => {
                    saw_stream_item = true;
                    match item {
                        MultiTurnStreamItem::StreamAssistantItem(StreamItem::Event(event)) => {
                            reasoning.on_event(event, io);
                        }
                        MultiTurnStreamItem::ModelTurnRetried { turn } => {
                            reasoning.on_retry(turn, io);
                        }
                        MultiTurnStreamItem::FinalResponse(response) => {
                            reasoning.on_final_content(&response.content, io);
                            break Some(response);
                        }
                        _ => {}
                    }
                }
                Some(Err(_)) | None if !saw_stream_item => {
                    break None;
                }
                Some(Err(error)) => {
                    stream_error = Some(format!("model run failed: {error}"));
                    break None;
                }
                None => {
                    stream_error = Some("model stream ended without a final response".to_string());
                    break None;
                }
            }
        };
        if yielded {
            drop(stream);
            history.push(prompt.clone());
            let response = tokio::select! {
                response = io.wait_for_yield_response() => response,
                _ = io.session_cancelled() => {
                    return completed_or_error(completion, "user input closed while awaiting a response to yield".to_string());
                }
            };
            match response {
                Some(response) if !response.trim().is_empty() => {
                    prompt = initial_user_message(
                        &format!(
                            "The user responded after your previous yield. Continue the existing build from its current state and follow this instruction:\n{response}"
                        ),
                        None,
                    );
                    round = 0;
                    continue;
                }
                Some(_) | None => return Ok(PathBuf::from(&config.export_path)),
            }
        }
        if let Some(error) = stream_error {
            drop(stream);
            match pause_after_model_error(io, completion, &mut history, &prompt, &error).await {
                ModelErrorPause::Continue(next_prompt) => {
                    prompt = next_prompt;
                    round = 0;
                    continue;
                }
                ModelErrorPause::Completed(path) => return Ok(path),
                ModelErrorPause::Failed => return completed_or_error(completion, error),
            }
        }
        let response = match streamed_response {
            Some(response) => response,
            None => {
                if let Some(path) = completion.and_then(AgentCompletion::completed_path) {
                    return Ok(path);
                }
                let result = tokio::select! {
                    biased;
                    result = agent
                        .prompt(prompt.clone())
                        .history(history.iter().cloned())
                        .max_turns(config.max_turns)
                        .run() => result,
                    path = wait_for_export(completion) => return Ok(path),
                    _ = io.yield_requested() => {
                        history.push(prompt.clone());
                        let response = tokio::select! {
                            response = io.wait_for_yield_response() => response,
                            _ = io.session_cancelled() => {
                                return completed_or_error(completion, "user input closed while awaiting a response to yield".to_string());
                            }
                        };
                        match response {
                            Some(response) if !response.trim().is_empty() => {
                                prompt = initial_user_message(
                                    &format!("The user responded after your previous yield. Continue the existing build from its current state and follow this instruction:\n{response}"),
                                    None,
                                );
                                round = 0;
                                continue;
                            }
                            Some(_) | None => return Ok(PathBuf::from(&config.export_path)),
                        }
                    }
                    _ = io.session_cancelled() => {
                        return completed_or_error(completion, "user input closed while awaiting feedback".to_string());
                    }
                };
                let response = match result {
                    Ok(response) => response,
                    Err(error) => {
                        let error = format!("model run failed: {error}");
                        match pause_after_model_error(io, completion, &mut history, &prompt, &error)
                            .await
                        {
                            ModelErrorPause::Continue(next_prompt) => {
                                prompt = next_prompt;
                                round = 0;
                                continue;
                            }
                            ModelErrorPause::Completed(path) => return Ok(path),
                            ModelErrorPause::Failed => {
                                return completed_or_error(completion, error)
                            }
                        }
                    }
                };
                reasoning.on_final_content(&response.content, io);
                response
            }
        };
        history.extend(response.messages.iter().cloned());
        io.on_assistant_text(&response.output());

        if let Some(path) = completion.and_then(AgentCompletion::completed_path) {
            return Ok(path);
        }
        if round + 1 >= config.max_rounds {
            break;
        }
        round += 1;
        let next_prompt = if config.interactive {
            match io
                .read_line("Additional direction for the model (empty = continue automatically): ")
            {
                None => {
                    return completed_or_error(
                        completion,
                        "user input ended before the agent yielded".to_string(),
                    );
                }
                Some(line) if line.trim().is_empty() => continuation_prompt(world),
                Some(line) => line,
            }
        } else {
            continuation_prompt(world)
        };
        prompt = initial_user_message(&next_prompt, None);
    }
    completed_or_error(
        completion,
        format!(
            "model stopped after {} round(s) without yielding",
            config.max_rounds
        ),
    )
}

fn completed_or_error(
    completion: Option<&AgentCompletion>,
    error: String,
) -> SessionResult<PathBuf> {
    completion
        .and_then(AgentCompletion::completed_path)
        .ok_or(SessionError(error))
}

async fn wait_for_export(completion: Option<&AgentCompletion>) -> PathBuf {
    match completion {
        Some(completion) => completion.wait_for_export().await,
        None => std::future::pending().await,
    }
}

enum ModelErrorPause {
    Continue(rig::message::Message),
    Completed(PathBuf),
    Failed,
}

async fn pause_after_model_error(
    io: &dyn HarnessIo,
    completion: Option<&AgentCompletion>,
    history: &mut Vec<rig::message::Message>,
    failed_prompt: &rig::message::Message,
    error: &str,
) -> ModelErrorPause {
    if !io.begin_error_pause(error) {
        return ModelErrorPause::Failed;
    }

    history.push(failed_prompt.clone());
    let response = tokio::select! {
        biased;
        path = wait_for_export(completion) => return ModelErrorPause::Completed(path),
        response = io.wait_for_yield_response() => response,
        _ = io.session_cancelled() => None,
    };
    match response {
        Some(response) if !response.trim().is_empty() => ModelErrorPause::Continue(
            initial_user_message(
                &format!(
                    "The previous model run failed: {error}\nThe user wants you to continue the existing build from its current state and follow this instruction:\n{response}"
                ),
                None,
            ),
        ),
        Some(_) | None => ModelErrorPause::Failed,
    }
}

/// Convenience: a fresh shared world with the schematics dir configured.
pub fn fresh_world(schematics_dir: &str) -> SharedWorld {
    fresh_world_with_policy(schematics_dir, WorldPolicy::default())
}

pub fn fresh_world_with_policy(schematics_dir: &str, policy: WorldPolicy) -> SharedWorld {
    let mut world = World::with_policy(policy).expect("session world policy must be validated");
    world.set_schematics_dir(schematics_dir.to_string());
    crate::tools::shared_world(world)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::IoFuture;
    use serde_json::Value;
    use std::sync::Mutex;

    #[tokio::test]
    async fn completion_wakes_all_waiters_and_remembers_the_first_path() {
        let completion = AgentCompletion::default();
        let a = completion.clone();
        let b = completion.clone();
        let first = tokio::spawn(async move { a.wait_for_export().await });
        let second = tokio::spawn(async move { b.wait_for_export().await });
        tokio::task::yield_now().await;
        completion.complete(PathBuf::from("first.litematic"));
        completion.complete(PathBuf::from("second.litematic"));
        let expected = PathBuf::from("first.litematic");
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), first)
                .await
                .unwrap()
                .unwrap(),
            expected
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), second)
                .await
                .unwrap()
                .unwrap(),
            expected
        );
        assert_eq!(completion.wait_for_export().await, expected);
    }

    #[tokio::test]
    async fn collaborative_session_keeps_shared_world_guidance_without_an_export_path() {
        let provider = rig::providers::openai::OpenAIConfig::new("test-key").client();
        let world = crate::tools::shared_world(World::new());
        world
            .lock()
            .unwrap()
            .record_exported_path("other.litematic");
        let io: Arc<dyn HarnessIo> = Arc::new(crate::io::NullIo::default());
        let completion = AgentCompletion::default();
        let agent = build_agent_for_session(
            provider.chat("test-model"),
            &world,
            &io,
            PathBuf::from("own.litematic"),
            "schematics",
            ThinkingEffort::Default,
            None,
            None,
            completion.clone(),
            Some(Arc::new(TestWorldObserver)),
        );
        let preamble = agent.run_spec().preamble.unwrap();
        assert!(preamble.contains("other agents share this same world"));
        assert!(!preamble.contains("own.litematic"));
        let config = SessionConfig {
            initial_prompt: "build".into(),
            initial_images: None,
            interactive: false,
            max_turns: 1,
            max_rounds: 0,
            export_path: "own.litematic".into(),
        };
        assert!(
            run_session_with_completion(&agent, &world, io.as_ref(), &config, &completion)
                .await
                .is_err()
        );
        completion.complete(PathBuf::from("own.litematic"));
        assert_eq!(
            run_session_with_completion(&agent, &world, io.as_ref(), &config, &completion)
                .await
                .unwrap(),
            PathBuf::from("own.litematic")
        );
    }

    struct TestWorldObserver;

    impl WorldObserver for TestWorldObserver {
        fn on_success(&self, _tool: &str, _world: &World) {}

        fn on_activity(&self, _tool: &str) {}
    }

    struct ModelErrorIo {
        resumable: bool,
        response: Option<String>,
        error: Mutex<Option<String>>,
    }

    impl HarnessIo for ModelErrorIo {
        fn on_tool_call(&self, _tool: &str, _args: &Value) {}

        fn on_tool_result(&self, _tool: &str, _result: &Value) {}

        fn on_assistant_text(&self, _text: &str) {}

        fn read_line(&self, _prompt: &str) -> Option<String> {
            None
        }

        fn request_feedback(&self, _question: &str) -> IoFuture<'_, Option<String>> {
            Box::pin(async { None })
        }

        fn begin_error_pause(&self, error: &str) -> bool {
            *self.error.lock().unwrap() = Some(error.to_string());
            self.resumable
        }

        fn wait_for_yield_response(&self) -> IoFuture<'_, Option<String>> {
            let response = self.response.clone();
            Box::pin(async move { response })
        }

        fn cancel_session(&self) {}

        fn session_cancelled(&self) -> IoFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn model_error_pause_preserves_prompt_and_accepts_a_continuation() {
        let io = ModelErrorIo {
            resumable: true,
            response: Some("add a roof".to_string()),
            error: Mutex::new(None),
        };
        let mut history = vec![initial_user_message("original task", None)];
        let failed_prompt = initial_user_message("current task", None);

        let result = pause_after_model_error(
            &io,
            None,
            &mut history,
            &failed_prompt,
            "model run failed: provider unavailable",
        )
        .await;

        assert_eq!(history.len(), 2);
        assert!(matches!(result, ModelErrorPause::Continue(_)));
        assert_eq!(
            io.error.lock().unwrap().as_deref(),
            Some("model run failed: provider unavailable")
        );
    }

    #[tokio::test]
    async fn model_error_pause_keeps_the_failure_for_non_resumable_io() {
        let io = ModelErrorIo {
            resumable: false,
            response: Some("retry".to_string()),
            error: Mutex::new(None),
        };
        let mut history = vec![initial_user_message("original task", None)];
        let failed_prompt = initial_user_message("current task", None);

        let result = pause_after_model_error(
            &io,
            None,
            &mut history,
            &failed_prompt,
            "model run failed: provider unavailable",
        )
        .await;

        assert!(matches!(result, ModelErrorPause::Failed));
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn initial_user_message_contains_prompt_then_two_png_images() {
        let images = [vec![1, 2, 3], vec![4, 5, 6, 7]];
        let content = initial_user_content("Finish this build", Some(&images));

        assert!(matches!(
            content.as_slice(),
            [
                UserContent::Text(_),
                UserContent::Image(_),
                UserContent::Image(_)
            ]
        ));
        assert!(matches!(
            initial_user_message("Finish this build", Some(&images)),
            Message::User { .. }
        ));
        assert_eq!(initial_user_content("Continue", None).len(), 1);
    }

    #[derive(Default)]
    struct ReasoningRecorder(Mutex<Vec<(u64, usize, String)>>);

    impl HarnessIo for ReasoningRecorder {
        fn on_tool_call(&self, _tool: &str, _args: &Value) {}
        fn on_tool_result(&self, _tool: &str, _result: &Value) {}
        fn on_assistant_text(&self, _text: &str) {}
        fn on_reasoning_update(&self, turn: u64, part: usize, text: &str) {
            self.0.lock().unwrap().push((turn, part, text.to_string()));
        }
        fn on_reasoning_discard(&self, turn: u64) {
            self.0
                .lock()
                .unwrap()
                .push((turn, usize::MAX, String::new()));
        }
        fn read_line(&self, _prompt: &str) -> Option<String> {
            None
        }
        fn request_feedback(&self, _question: &str) -> IoFuture<'_, Option<String>> {
            Box::pin(async { None })
        }
        fn cancel_session(&self) {}
        fn session_cancelled(&self) -> IoFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    #[test]
    fn system_prompt_mentions_yield_and_bounds_without_model_export() {
        let p = system_prompt("schematics");
        assert!(p.contains("call yield as your final tool call"));
        assert!(p.contains("web interface's download button"));
        assert!(!p.contains("export_litematic"));
        assert!(p.contains("request_feedback(question)"));
        assert!(p.contains("-64"));
        assert!(p.contains("read-only user_provided layer"));
        assert!(p.contains("review the current composite world and existing layers when available"));
        assert!(p.contains("do not assume the world is empty"));
        assert!(p.contains("front and elevated views"));
        assert!(p.contains("private schematic pool"));
        assert!(p.contains("do not persist across sessions"));
        assert!(!p.contains("render(camera_pos, yaw, pitch)"));
    }

    #[test]
    fn system_prompt_uses_custom_world_bounds_and_operation_caps() {
        let policy = WorldPolicy {
            bounds_min: [-8, 2, -10],
            bounds_max: [12, 24, 30],
            max_fill_blocks: 125,
            max_shape_blocks: 250,
        };
        let prompt = system_prompt_with_policy("schematics", false, policy);
        assert!(prompt.contains("x[-8..12], y[2..24], z[-10..30]"));
        assert!(prompt.contains("capped at 125 blocks per call"));
        assert!(prompt.contains("capped at 250 blocks"));
    }

    #[test]
    fn system_prompt_omits_disabled_tool_instructions() {
        let policy = HarnessToolPolicy {
            disabled_tools: [
                "fill",
                "validate",
                "render",
                "layer_select",
                "save",
                "load",
                "paste",
                "request_feedback",
                "building_subagent",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            ..HarnessToolPolicy::default()
        };
        let prompt =
            system_prompt_with_tool_policy("schematics", true, WorldPolicy::default(), policy);
        assert!(!prompt.contains("render(camera_pos, yaw, pitch)"));
        assert!(!prompt.contains("call validate before finishing"));
        assert!(!prompt.contains("layer_select"));
        assert!(!prompt.contains("save(name"));
        assert!(!prompt.contains("load(name"));
        assert!(!prompt.contains("paste reads"));
        assert!(!prompt.contains("request_feedback(question)"));
        assert!(!prompt.contains("building_subagent("));
        assert!(prompt.contains("call yield as your final tool call"));
    }

    #[test]
    fn system_prompt_encourages_batching_independent_tool_calls_with_or_without_render() {
        for render_available in [false, true] {
            let prompt = system_prompt_with_render("schematics", render_available);
            assert!(prompt.contains("call them together in one response"));
            assert!(prompt.contains("Wait for results before any call that depends"));
            assert_eq!(
                prompt.contains("render(camera_pos, yaw, pitch)"),
                render_available
            );
        }
    }

    #[test]
    fn model_image_capability_controls_prompt_and_render_tool_registration() {
        let provider = rig::providers::registry::ProviderId::catalog("openai").unwrap();
        let text_spec = rig::catalog::ModelSpec::new(provider, "text-model");
        let mut image_spec = rig::catalog::ModelSpec::new(provider, "image-model");
        image_spec.input.image = true;
        let world = crate::tools::shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(crate::io::NullIo::default());

        for (spec, image_input_fallback, supports_images) in [
            (Some(&image_spec), None, true),
            (Some(&text_spec), None, false),
            (None, None, false),
            (None, Some(true), true),
            (Some(&text_spec), Some(true), true),
            (Some(&image_spec), Some(false), false),
            (None, Some(false), false),
        ] {
            assert_eq!(
                model_supports_image_input(spec, image_input_fallback),
                supports_images
            );
            let render_available = render_available(spec, image_input_fallback);
            let should_register_render = cfg!(feature = "render") && supports_images;
            assert_eq!(render_available, should_register_render);
            let prompt = system_prompt_with_render("schematics", render_available);
            assert_eq!(
                prompt.contains("render(camera_pos, yaw, pitch)"),
                render_available
            );

            let tools = crate::tools::tools_for_model(&world, &io, render_available);
            let has_render = tools.iter().any(|tool| tool.name().as_str() == "render");
            assert_eq!(has_render, render_available);
        }
    }

    #[tokio::test]
    async fn openrouter_modalities_control_built_agent_registration() {
        let catalog = crate::openrouter::OpenRouterCatalog::from_json(
            r#"{"data":[
                {"id":"vendor/vision","architecture":{"input_modalities":["text","image"]}},
                {"id":"vendor/text","architecture":{"input_modalities":["text"]}},
                {"id":"vendor/unknown"}
            ]}"#,
        )
        .unwrap();
        let provider = rig::providers::openai::OpenAIConfig::new("test-key").client();
        let world = crate::tools::shared_world(World::new());
        let io: Arc<dyn HarnessIo> = Arc::new(crate::io::NullIo::default());

        for (model_id, supports_images) in [
            ("vendor/vision", true),
            ("vendor/text", false),
            ("vendor/unknown", false),
            ("vendor/missing", false),
        ] {
            let image_input = catalog
                .model(model_id)
                .and_then(|model| model.supports_image_input());
            let agent = build_agent_with_settings_and_image_input(
                provider.chat(model_id),
                &world,
                &io,
                "out.litematic",
                "schematics",
                ThinkingEffort::Default,
                None,
                image_input,
            );
            let tools = agent.tool_server_handle().tool_defs(None).await.unwrap();
            let expected = cfg!(feature = "render") && supports_images;
            assert_eq!(tools.iter().any(|tool| tool.name == "render"), expected);
            assert_eq!(
                agent
                    .run_spec()
                    .preamble
                    .unwrap()
                    .contains("render(camera_pos, yaw, pitch)"),
                expected
            );
        }
    }

    #[test]
    fn reasoning_fragments_are_forwarded_as_one_part_and_final_content_is_not_duplicated() {
        let io = ReasoningRecorder::default();
        let mut reasoning = ReasoningStream::default();
        reasoning.begin_run();
        reasoning.on_event(
            StreamEvent::Start {
                part: rig::streaming::Part::new(0),
                kind: rig::streaming::PartKind::Reasoning,
                name: None,
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::Reasoning {
                part: rig::streaming::Part::new(0),
                text: "first ".to_string(),
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::Reasoning {
                part: rig::streaming::Part::new(0),
                text: "fragment".to_string(),
            },
            &io,
        );

        let content: rig::message::AssistantContent = serde_json::from_value(serde_json::json!({
            "type": "reasoning",
            "text": "first fragment"
        }))
        .unwrap();
        reasoning.on_event(
            StreamEvent::End {
                part: rig::streaming::Part::new(0),
                content: content.clone(),
            },
            &io,
        );
        reasoning.on_final_content(&[content], &io);

        assert_eq!(
            *io.0.lock().unwrap(),
            vec![(1, 0, "first ".to_string()), (1, 0, "fragment".to_string())]
        );
    }

    #[test]
    fn reasoning_summary_is_forwarded_when_no_stream_fragment_arrives() {
        let io = ReasoningRecorder::default();
        let mut reasoning = ReasoningStream::default();
        reasoning.begin_run();
        let content: rig::message::AssistantContent = serde_json::from_value(serde_json::json!({
            "type": "reasoning",
            "text": "provider summary"
        }))
        .unwrap();

        reasoning.on_final_content(&[content], &io);

        assert_eq!(
            *io.0.lock().unwrap(),
            vec![(1, 0, "provider summary".to_string())]
        );
    }

    #[test]
    fn reasoning_parts_keep_their_turn_and_part_identity() {
        let io = ReasoningRecorder::default();
        let mut reasoning = ReasoningStream::default();
        reasoning.begin_run();
        reasoning.on_event(
            StreamEvent::Start {
                part: rig::streaming::Part::new(0),
                kind: rig::streaming::PartKind::Reasoning,
                name: None,
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::Reasoning {
                part: rig::streaming::Part::new(0),
                text: "turn one, part zero".to_string(),
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::Reasoning {
                part: rig::streaming::Part::new(1),
                text: "turn one, part one".to_string(),
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::Start {
                part: rig::streaming::Part::new(0),
                kind: rig::streaming::PartKind::Text,
                name: None,
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::Reasoning {
                part: rig::streaming::Part::new(0),
                text: "turn two".to_string(),
            },
            &io,
        );

        assert_eq!(
            *io.0.lock().unwrap(),
            vec![
                (1, 0, "turn one, part zero".to_string()),
                (1, 1, "turn one, part one".to_string()),
                (2, 0, "turn two".to_string())
            ]
        );
    }

    #[test]
    fn no_provider_reasoning_creates_no_thinking_updates() {
        let io = ReasoningRecorder::default();
        let mut reasoning = ReasoningStream::default();
        reasoning.begin_run();
        reasoning.on_event(
            StreamEvent::Start {
                part: rig::streaming::Part::new(0),
                kind: rig::streaming::PartKind::Text,
                name: None,
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::End {
                part: rig::streaming::Part::new(0),
                content: rig::message::AssistantContent::text("answer"),
            },
            &io,
        );
        reasoning.on_final_content(&[rig::message::AssistantContent::text("answer")], &io);

        assert!(io.0.lock().unwrap().is_empty());
    }

    #[test]
    fn reasoning_from_retried_turn_is_marked_discarded() {
        let io = ReasoningRecorder::default();
        let mut reasoning = ReasoningStream::default();
        reasoning.begin_run();
        reasoning.on_event(
            StreamEvent::Start {
                part: rig::streaming::Part::new(0),
                kind: rig::streaming::PartKind::Reasoning,
                name: None,
            },
            &io,
        );
        reasoning.on_event(
            StreamEvent::Reasoning {
                part: rig::streaming::Part::new(0),
                text: "rejected attempt".to_string(),
            },
            &io,
        );
        reasoning.on_retry(1, &io);

        assert_eq!(
            *io.0.lock().unwrap(),
            vec![
                (1, 0, "rejected attempt".to_string()),
                (1, usize::MAX, String::new())
            ]
        );
    }
}
