//! Input/output seam between the harness and any front-end.
//!
//! The CLI ([`CliIo`]) prints tool calls/results and reads lines from
//! stdin. The web UI implements the same seam to push events and suspend
//! the agent until the user answers an explicit feedback request.

use crate::world::AffectedPositions;
use serde::Serialize;
use serde_json::Value;
use std::future::Future;
use std::io::{BufRead, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

pub type IoFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct UsageTotals {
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
    pub(crate) fn record(&mut self, usage: rig::completion::Usage) {
        let first = self.requests == 0;
        let has_token_usage = usage.input_tokens.is_some()
            || usage.output_tokens.is_some()
            || usage.total_tokens.is_some();
        let call_tokens_complete = usage.input_tokens.is_some()
            && usage.output_tokens.is_some()
            && usage.total_tokens.is_some();
        self.has_token_usage |= has_token_usage;
        self.tokens_complete = if first {
            call_tokens_complete
        } else {
            self.tokens_complete && call_tokens_complete
        };

        self.usage += usage;
        self.input_tokens = self.usage.input_tokens;
        self.output_tokens = self.usage.output_tokens;
        self.total_tokens = self.usage.total_tokens;

        let call_cost_complete = usage
            .cost
            .is_some_and(|cost| cost.is_complete() && cost.total.is_finite());
        self.cost_complete = if first {
            call_cost_complete
        } else {
            self.cost_complete && call_cost_complete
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

    fn summary_line(&self) -> String {
        let tokens = if self.has_token_usage {
            format!(
                "{} input / {} output tokens{}",
                self.input_tokens
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                self.output_tokens
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                if self.tokens_complete {
                    ""
                } else {
                    " (partial)"
                }
            )
        } else {
            "token usage unavailable".to_string()
        };
        let cost = match self.estimated_cost_usd {
            Some(cost) if self.cost_complete => format!("estimated ${cost:.6}"),
            Some(cost) => format!("at least ${cost:.6}"),
            None => "cost unavailable".to_string(),
        };
        format!(
            "Model usage: {} request(s); {tokens}; {cost}",
            self.requests
        )
    }
}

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
    fn resource_pack(&self) -> Option<std::sync::Arc<blocksmith_render::ResourcePack>> {
        None
    }

    /// Optional shared coordination for GPU work initiated by this frontend.
    #[cfg(feature = "render")]
    fn render_lock(&self) -> Option<Arc<tokio::sync::Mutex<()>>> {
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
    /// Record the provider- or Rig-priced usage of one completed model request.
    fn on_completion_usage(&self, _usage: &rig::completion::Usage) {}
    /// Mark reasoning from a model turn that was rejected and retried.
    fn on_reasoning_discard(&self, _turn: u64) {}
    /// Show `prompt`, read one line of user input. `None` means EOF.
    fn read_line(&self, prompt: &str) -> Option<String>;
    /// Ask a blocking question and asynchronously wait for user feedback.
    fn request_feedback(&self, question: &str) -> IoFuture<'_, Option<String>>;
    /// Begin a user-visible yield. Implementations without a resumable user
    /// channel should return `false`.
    fn begin_yield(&self, _message: &str) -> bool {
        false
    }
    /// Begin a user-visible pause after a model failure. Implementations
    /// without a resumable user channel should return `false`.
    fn begin_error_pause(&self, _message: &str) -> bool {
        false
    }
    /// Resolves when the current model stream should be interrupted for yield.
    fn yield_requested(&self) -> IoFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
    /// Wait for the user response that resumes a yielded agent.
    fn wait_for_yield_response(&self) -> IoFuture<'_, Option<String>> {
        Box::pin(async { None })
    }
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
    yield_signal: tokio::sync::Notify,
    resume_after_yield: bool,
    usage: Mutex<UsageTotals>,
    #[cfg(feature = "render")]
    resource_pack: Option<std::sync::Arc<blocksmith_render::ResourcePack>>,
}

impl CliIo {
    pub fn new() -> Self {
        CliIo {
            stdin: Arc::new(Mutex::new(std::io::stdin())),
            cancellation: SessionCancellation::default(),
            yield_signal: tokio::sync::Notify::new(),
            resume_after_yield: true,
            usage: Mutex::new(UsageTotals::default()),
            #[cfg(feature = "render")]
            resource_pack: None,
        }
    }

    #[cfg(feature = "render")]
    pub fn set_resource_pack(&mut self, pack: blocksmith_render::ResourcePack) {
        self.resource_pack = Some(std::sync::Arc::new(pack));
    }

    pub fn set_resume_after_yield(&mut self, resume: bool) {
        self.resume_after_yield = resume;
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
    fn resource_pack(&self) -> Option<std::sync::Arc<blocksmith_render::ResourcePack>> {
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

    fn on_completion_usage(&self, usage: &rig::completion::Usage) {
        let mut totals = self
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        totals.record(*usage);
        eprintln!("{}", totals.summary_line());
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

    fn begin_yield(&self, message: &str) -> bool {
        eprintln!("Agent yielded: {message}");
        self.yield_signal.notify_one();
        true
    }

    fn begin_error_pause(&self, message: &str) -> bool {
        if !self.resume_after_yield {
            return false;
        }
        eprintln!("Model run failed: {message}");
        true
    }

    fn yield_requested(&self) -> IoFuture<'_, ()> {
        Box::pin(self.yield_signal.notified())
    }

    fn wait_for_yield_response(&self) -> IoFuture<'_, Option<String>> {
        if !self.resume_after_yield {
            return Box::pin(async { Some(String::new()) });
        }
        eprintln!("Agent is waiting. Enter a response to continue, or leave it blank to finish and save the schematic.");
        let stdin = self.stdin.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                eprint!("> ");
                let _ = std::io::stderr().flush();
                read_stdin_line(&stdin)
            })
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

    #[tokio::test]
    async fn headless_cli_yield_finishes_without_reading_stdin() {
        let mut cli = CliIo::new();
        cli.set_resume_after_yield(false);
        let io: Arc<dyn HarnessIo> = Arc::new(cli);

        assert!(io.begin_yield("Ready."));
        io.yield_requested().await;
        assert_eq!(io.wait_for_yield_response().await, Some(String::new()));
        assert!(!io.begin_error_pause("model run failed"));
    }

    #[test]
    fn usage_totals_sum_rig_prices_and_keep_partial_costs_visible() {
        let mut totals = UsageTotals::default();
        totals.record(
            rig::completion::Usage::new()
                .input_tokens(10)
                .output_tokens(4)
                .total_tokens(14)
                .cost(rig::completion::Cost::from_total(0.002)),
        );
        totals.record(
            rig::completion::Usage::new()
                .input_tokens(6)
                .output_tokens(2)
                .total_tokens(8),
        );

        assert_eq!(totals.requests, 2);
        assert_eq!(totals.input_tokens, Some(16));
        assert_eq!(totals.output_tokens, Some(6));
        assert_eq!(totals.total_tokens, Some(22));
        assert_eq!(totals.estimated_cost_usd, Some(0.002));
        assert_eq!(totals.priced_requests, 1);
        assert_eq!(totals.unpriced_requests, 1);
        assert!(!totals.cost_complete);
        assert!(totals.tokens_complete);
        assert!(totals.summary_line().contains("at least $0.002000"));
    }

    #[test]
    fn incomplete_rig_cost_retains_its_lower_bound() {
        let cost: rig::completion::Cost =
            serde_json::from_value(serde_json::json!({"total": 0.001, "incomplete": true}))
                .unwrap();
        let mut totals = UsageTotals::default();
        totals.record(rig::completion::Usage::new().cost(cost));

        assert_eq!(totals.estimated_cost_usd, Some(0.001));
        assert_eq!(totals.incomplete_cost_requests, 1);
        assert!(!totals.cost_complete);
        assert!(totals.summary_line().contains("at least $0.001000"));
    }

    #[test]
    fn missing_usage_is_not_reported_as_zero_cost_or_zero_tokens() {
        let mut totals = UsageTotals::default();
        totals.record(rig::completion::Usage::new());

        assert_eq!(totals.requests, 1);
        assert_eq!(totals.input_tokens, None);
        assert_eq!(totals.output_tokens, None);
        assert_eq!(totals.estimated_cost_usd, None);
        assert_eq!(totals.unpriced_requests, 1);
        assert_eq!(totals.unreported_usage_requests, 1);
        assert!(!totals.cost_complete);
        let serialized = serde_json::to_value(&totals).unwrap();
        assert_eq!(serialized["requests"], 1);
        assert!(serialized.get("usage").is_none());
    }
}
