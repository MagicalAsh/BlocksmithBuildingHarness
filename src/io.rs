//! Input/output seam between the harness and any front-end.
//!
//! The CLI ([`CliIo`]) prints tool calls/results and reads lines from
//! stdin. A future web UI implements the same trait to push events over
//! a socket and read user input from the page — neither the world, the
//! tools, nor the session loop need to change.

use serde_json::Value;
use std::io::{BufRead, Write};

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
    /// Assistant text produced outside tool calls.
    fn on_assistant_text(&self, text: &str);
    /// Show `prompt`, read one line of user input. `None` means EOF.
    fn read_line(&self, prompt: &str) -> Option<String>;
}

/// Discards all events and reads EOF — for tests and headless runs.
#[derive(Debug, Default)]
pub struct NullIo;

impl HarnessIo for NullIo {
    fn on_tool_call(&self, _tool: &str, _args: &Value) {}
    fn on_tool_result(&self, _tool: &str, _result: &Value) {}
    fn on_assistant_text(&self, _text: &str) {}
    fn read_line(&self, _prompt: &str) -> Option<String> {
        None
    }
}

/// Terminal front-end: event lines on stdout, prompts on stderr/stdin.
pub struct CliIo {
    stdin: std::sync::Mutex<std::io::Stdin>,
    #[cfg(feature = "render")]
    resource_pack: Option<std::sync::Arc<minecraft_render::ResourcePack>>,
}

impl CliIo {
    pub fn new() -> Self {
        CliIo {
            stdin: std::sync::Mutex::new(std::io::stdin()),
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
        let stdin = self.stdin.lock().ok()?;
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
            Err(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn null_io_reads_eof() {
        let io: Arc<dyn HarnessIo> = Arc::new(NullIo);
        assert!(io.read_line("?").is_none());
    }
}
