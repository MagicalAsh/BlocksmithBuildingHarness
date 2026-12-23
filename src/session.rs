//! The agentic session loop: prompt the model, let it drive the tools,
//! and keep going (with optional user input) until it exports a schematic.
//!
//! This loop is transport-agnostic: it talks to the model through rig's
//! [`Agent`] and to the human through the [`HarnessIo`] seam, so a web UI
//! can later reuse it verbatim with a socket-backed `HarnessIo`.

use crate::io::HarnessIo;
use crate::tools::SharedWorld;
use crate::world::{World, DEFAULT_BOUNDS_MAX, DEFAULT_BOUNDS_MIN, MAX_FILL, MAX_SHAPE};
use rig::completion::{Effort, GenerationOptions, Reasoning};
use rig::{Agent, AgentBuilder};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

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
    /// Whether a human may add direction between rounds (stdin).
    /// `false` when `--prompt` supplied the whole task: the loop then
    /// auto-continues until export or `max_rounds`.
    pub interactive: bool,
    /// Rig per-run turn budget (model/tool round trips per prompt).
    pub max_turns: usize,
    /// Prompt rounds before giving up without an export.
    pub max_rounds: usize,
    /// Path the model is told to pass to `export_litematic`.
    pub export_path: String,
}

/// The system prompt describing the world, the rules, and the finish line.
pub fn system_prompt(export_path: &str, schematics_dir: &str) -> String {
    let render_line = if cfg!(feature = "render") {
        "- If a render tool is available, use render(camera_pos, yaw, pitch) to visually check the build before finishing; yaw 0 faces -Z, positive pitch looks up.\n\
         "
    } else {
        ""
    };
    format!(
        "You build Minecraft structures by calling tools. The world bounds are \
         x[{mnx}..{mxx}], y[{mny}..{mxy}], z[{mnz}..{mxz}] (inclusive). Coordinates are [x,y,z] arrays. \
         Simple builds need only the default layer.\n\
         Rules:\n\
         - Do only the work the user requested and what is necessary to complete it; do not add unrelated features or extra work. Ask for clarification if the requested scope is unclear.\n\
         - Use request_feedback(question) only when a necessary ambiguity blocks correct completion; it pauses work until the user replies. Do not guess or continue before the answer, and do not ask optional questions.\n\
         - Block ids are plain Minecraft ids without namespace: stone, cobblestone, mossy_cobblestone, \
           oak_planks, oak_log, spruce_planks, glass, white_wool, bricks, dirt, sand, gravel, \
           smooth_stone, stone_bricks, quartz_block, obsidian, glowstone, lantern, tnt, barrier, and the \
           usual slab/stairs/door/fence/wool/concrete variants of those families. Unknown ids are rejected.\n\
         - fill/shell/hollow_shell/outline/slope/fill_weighted volumes are capped at {MAX_FILL} blocks per call; ball/cylinder/cone/torus place at most {MAX_SHAPE} blocks per call; split larger shapes.\n\
         - For domes, towers, roofs and rings prefer the shape tools: ball (inner/outer radius), cylinder and cone (center, axis direction vector like [0,1,0], radius, height), torus (axis out of the donut hole, major/minor radius).\n\
         - For builds with independent major parts (e.g. a building exterior and interior), use a separate layer for each part: create layers with layer_create using names l1..l8 (up to 8 besides default), then use layer_select before placing each part. Simple builds can stay on default.\n\
         - Build tools write to the active layer; queries read the composite of enabled layers.\n\
         - Weighted fills are deterministic per seed; use barrier as filler then replace_weighted to texture a shape.\n\
         - paste reads .litematic files from the '{schematics_dir}' directory.\n\
         {render_line}- Inspect your work with inspect/bounds/count/find, fix problems (undo reverts one mutation), and call validate before finishing.\n\
         Finish by calling validate, then export_litematic with path \"{export_path}\" as your final tool call. \
         Do not stop after text only: the run succeeds only when the schematic file is exported.",
        mnx = DEFAULT_BOUNDS_MIN[0],
        mxx = DEFAULT_BOUNDS_MAX[0],
        mny = DEFAULT_BOUNDS_MIN[1],
        mxy = DEFAULT_BOUNDS_MAX[1],
        mnz = DEFAULT_BOUNDS_MIN[2],
        mxz = DEFAULT_BOUNDS_MAX[2],
        MAX_FILL = MAX_FILL,
        MAX_SHAPE = MAX_SHAPE,
        render_line = render_line,
        schematics_dir = schematics_dir,
        export_path = export_path,
    )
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
    let builder = AgentBuilder::new(model)
        .name("minecraft-builder")
        .preamble(system_prompt(export_path, schematics_dir));
    let builder = match thinking_effort.options() {
        Some(options) => builder.options(options),
        None => builder.temperature(0.2),
    };
    builder
        .dynamic_tools(crate::tools::all_tools(world, io))
        .build()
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

fn exported(world: &SharedWorld) -> Option<PathBuf> {
    let guard = world
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.exported_path().map(PathBuf::from)
}

fn block_count(world: &SharedWorld) -> usize {
    let guard = world
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.composite().len()
}

fn continuation_prompt(world: &SharedWorld, export_path: &str) -> String {
    if block_count(world) == 0 {
        format!(
            "No blocks have been placed yet. Build the requested structure now using the tools, \
             call validate, and finish with export_litematic(\"{export_path}\") as your final tool call."
        )
    } else {
        format!(
            "Continue the build with tool calls (inspect your work if unsure). When it is finished and \
             validate() passes, call export_litematic(\"{export_path}\") as your final tool call."
        )
    }
}

/// Run prompt rounds until the model exports a schematic, the user ends
/// the session, or `max_rounds` is exhausted. Returns the exported path.
pub async fn run_session(
    agent: &Agent,
    world: &SharedWorld,
    io: &dyn HarnessIo,
    config: &SessionConfig,
) -> SessionResult<PathBuf> {
    let mut history: Vec<rig::message::Message> = Vec::new();
    let mut prompt = config.initial_prompt.clone();

    for round in 0..config.max_rounds {
        let response = tokio::select! {
            result = agent
                .prompt(prompt.clone())
                .history(history.iter().cloned())
                .max_turns(config.max_turns) => result
                    .map_err(|e| SessionError(format!("model run failed: {e}")))?,
            _ = io.session_cancelled() => {
                return Err(SessionError("user input closed while awaiting feedback".to_string()));
            }
        };
        history.extend(response.messages.iter().cloned());
        io.on_assistant_text(&response.output());

        if let Some(path) = exported(world) {
            return Ok(path);
        }
        if round + 1 >= config.max_rounds {
            break;
        }
        prompt = if config.interactive {
            match io
                .read_line("Additional direction for the model (empty = continue automatically): ")
            {
                None => {
                    return Err(SessionError(
                        "ended by user before export_litematic was called".to_string(),
                    ));
                }
                Some(line) if line.trim().is_empty() => {
                    continuation_prompt(world, &config.export_path)
                }
                Some(line) => line,
            }
        } else {
            continuation_prompt(world, &config.export_path)
        };
    }
    Err(SessionError(format!(
        "model stopped after {} round(s) without calling export_litematic",
        config.max_rounds
    )))
}

/// Convenience: a fresh shared world with the schematics dir configured.
pub fn fresh_world(schematics_dir: &str) -> SharedWorld {
    let mut world = World::new();
    world.set_schematics_dir(schematics_dir.to_string());
    crate::tools::shared_world(world)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_mentions_export_and_bounds() {
        let p = system_prompt("out.litematic", "schematics");
        assert!(p.contains("export_litematic"));
        assert!(p.contains("out.litematic"));
        assert!(p.contains("request_feedback(question)"));
        assert!(p.contains("-64"));
        #[cfg(feature = "render")]
        assert!(p.contains("render(camera_pos, yaw, pitch)"));
        #[cfg(not(feature = "render"))]
        assert!(!p.contains("render(camera_pos, yaw, pitch)"));
    }
}
