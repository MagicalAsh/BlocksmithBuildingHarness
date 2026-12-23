//! Input/output seam between the harness and any front-end.
//!
//! The CLI ([`CliIo`]) prints tool calls/results and reads lines from
//! stdin. The web UI implements the same seam to push events and suspend
//! the agent until the user answers an explicit feedback request.

use crate::world::AffectedPositions;
use serde_json::Value;
use std::future::Future;
use std::io::{BufRead, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

pub type IoFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Cancellation signal used to stop an agent run when required user input
/// cannot be collected.
#[derive(Debug)]
pub struct SessionCancellation {
    sender: watch::Sender<bool>,
}

impl Default for SessionCancellation {
    fn default() -> Self {
        let (sender, _) = watch::channel(false);
        Self { sender }
    }
}

impl SessionCancellation {
    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }

    pub fn reset(&self) {
        self.sender.send_replace(false);
    }

    pub fn cancelled(&self) -> IoFuture<'_, ()> {
        let mut receiver = self.sender.subscribe();
        Box::pin(async move {
            while !*receiver.borrow() {
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        })
    }
}

/// Events and user input for one harness session.
pub trait HarnessIo: Send + Sync {
    /// Active renderer resource pack, shared with the user-facing preview.
    #[cfg(feature = "render")]
    fn resource_pack(&self) -> Option<std::sync::Arc<minecraft_render::ResourcePack>> {
        None
    }
    /// A tool call is about to execute.
    fn on_tool_call(&self, tool: &str, args: &Value);
    /// A tool call finished; `result` is its summary (or `{"error": ..}`).
    fn on_tool_result(&self, tool: &str, result: &Value);
    /// Maximum positions to retain for a single tool call, if requested.
    fn affected_positions_limit(&self) -> Option<usize> {
        None
    }
    /// Report optional placement metadata without changing the model-facing result.
    fn on_tool_result_with_positions(
        &self,
        tool: &str,
        result: &Value,
        _affected: Option<AffectedPositions>,
    ) {
        self.on_tool_result(tool, result);
    }
    /// Assistant text produced outside tool calls.
    fn on_assistant_text(&self, text: &str);
    /// Append reasoning explicitly surfaced by the configured model provider.
    fn on_reasoning_update(&self, _turn: u64, _part: usize, _text: &str) {}
    /// Mark reasoning from a model turn that was rejected and retried.
    fn on_reasoning_discard(&self, _turn: u64) {}
    /// Show `prompt`, read one line of user input. `None` means EOF.
    fn read_line(&self, prompt: &str) -> Option<String>;
    /// Ask a blocking question and asynchronously wait for user feedback.
    fn request_feedback(&self, question: &str) -> IoFuture<'_, Option<String>>;
    /// Stop the active agent run because required input is unavailable.
    fn cancel_session(&self);
    /// Resolves when the active agent run has been cancelled.
    fn session_cancelled(&self) -> IoFuture<'_, ()>;
}

/// Discards all events and reads EOF — for tests and headless runs.
#[derive(Debug, Default)]
pub struct NullIo {
    cancellation: SessionCancellation,
}

impl HarnessIo for NullIo {
    fn on_tool_call(&self, _tool: &str, _args: &Value) {}
    fn on_tool_result(&self, _tool: &str, _result: &Value) {}
    fn on_assistant_text(&self, _text: &str) {}
    fn read_line(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn request_feedback(&self, _question: &str) -> IoFuture<'_, Option<String>> {
        Box::pin(async { None })
    }

    fn cancel_session(&self) {
        self.cancellation.cancel();
    }

    fn session_cancelled(&self) -> IoFuture<'_, ()> {
        self.cancellation.cancelled()
    }
}

/// Terminal front-end: event lines on stdout, prompts on stderr/stdin.
pub struct CliIo {
    stdin: Arc<Mutex<std::io::Stdin>>,
    cancellation: SessionCancellation,
    #[cfg(feature = "render")]
    resource_pack: Option<std::sync::Arc<minecraft_render::ResourcePack>>,
}

impl CliIo {
    pub fn new() -> Self {
        CliIo {
            stdin: Arc::new(Mutex::new(std::io::stdin())),
            cancellation: SessionCancellation::default(),
            #[cfg(feature = "render")]
            resource_pack: None,
        }
    }

    #[cfg(feature = "render")]
    pub fn set_resource_pack(&mut self, pack: minecraft_render::ResourcePack) {
        self.resource_pack = Some(std::sync::Arc::new(pack));
    }
}

impl Default for CliIo {
    fn default() -> Self {
        Self::new()
    }
}

fn print_event(line: String) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn read_stdin_line(stdin: &Mutex<std::io::Stdin>) -> Option<String> {
    let stdin = stdin.lock().ok()?;
    let mut line = String::new();
    match stdin.lock().read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        Err(_) => None,
    }
}

impl HarnessIo for CliIo {
    #[cfg(feature = "render")]
    fn resource_pack(&self) -> Option<std::sync::Arc<minecraft_render::ResourcePack>> {
        self.resource_pack.clone()
    }
    fn on_tool_call(&self, tool: &str, args: &Value) {
        print_event(format!("[tool] {tool}({args})"));
    }

    fn on_tool_result(&self, tool: &str, result: &Value) {
        print_event(format!("[result] {tool}: {result}"));
    }

    fn on_assistant_text(&self, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            print_event(format!("[model] {text}"));
        }
    }

    fn read_line(&self, prompt: &str) -> Option<String> {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        read_stdin_line(&self.stdin)
    }

    fn request_feedback(&self, question: &str) -> IoFuture<'_, Option<String>> {
        eprintln!("Agent requests feedback:\n{question}");
        eprint!("> ");
        let _ = std::io::stderr().flush();
        let stdin = self.stdin.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || read_stdin_line(&stdin))
                .await
                .ok()
                .flatten()
        })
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
    use std::sync::Arc;

    #[test]
    fn null_io_reads_eof() {
        let io: Arc<dyn HarnessIo> = Arc::new(NullIo::default());
        assert!(io.read_line("?").is_none());
    }

    #[tokio::test]
    async fn cancellation_waiter_observes_input_closure() {
        let cancellation = SessionCancellation::default();
        let wait = cancellation.cancelled();
        cancellation.cancel();
        wait.await;
    }
}
