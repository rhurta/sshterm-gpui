//! Script runner: line-oriented script parser, variable table, executor and the
//! bounded output buffer used by `expect`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;

mod analysis;
mod buffer;
mod exec;
mod expr;
mod funcs;
mod highlight;
mod parse;
mod scope;
mod simulate;
#[cfg(test)]
mod tests;
mod value;
mod vars;

use crate::vault::scripts::ScriptVariable;

pub use analysis::{AnalysisContext, Diagnostic, PREDEFINED_VARIABLES, Severity, analyze};
pub use buffer::OutputBuffer;
pub use exec::execute;
pub use expr::{CmpOp, Expr, parse_expr};
pub use highlight::{Span, TokenKind, highlight};
pub use parse::{looks_like_script, parse};
pub use scope::scope_script;
pub use simulate::{
    LibraryScript, SimEvent, Simulation, simulate, simulate_source, simulate_source_with_library,
};
pub use value::Value;
pub use vars::{Variables, merge_declarations, resolve_variables};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpectPattern {
    Literal(String),
    Regex(String),
}
/// Result of waiting for a pattern.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExpectOutcome {
    pub matched: bool,
    /// Output received before the match. It is consumed from the session.
    pub before: String,
    /// The text that matched.
    pub matched_text: String,
    /// Output was dropped from the front of the bounded buffer, so `before` is incomplete.
    pub truncated: bool,
}
impl ExpectOutcome {
    pub fn timed_out() -> Self {
        Self::default()
    }
    pub fn found(before: impl Into<String>, matched_text: impl Into<String>) -> Self {
        Self {
            matched: true,
            before: before.into(),
            matched_text: matched_text.into(),
            truncated: false,
        }
    }
}
/// Where an `expect` stores what it received (`capture=`, `match=`, `echo=keep`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExpectCapture {
    /// Variable that receives the output before the match.
    pub before: Option<String>,
    /// Variable that receives the matched text.
    pub matched: Option<String>,
    /// Keep the echoed command line at the start of the captured output.
    pub keep_echo: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutPolicy {
    Abort,
    Continue,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Send(String),
    SendRaw(String),
    Expect {
        pattern: ExpectPattern,
        timeout: Duration,
        on_timeout: TimeoutPolicy,
        capture: ExpectCapture,
    },
    /// `prompt: /re/ [timeout=] [settle=]`: prompt used by `capture:`.
    Prompt {
        pattern: ExpectPattern,
        timeout: Option<Duration>,
        settle: Option<Duration>,
    },
    /// `capture: name = command`: sends the command and stores its output.
    Capture {
        name: String,
        command: String,
    },
    Sleep(Duration),
    /// `width: N` pins the remote terminal to N columns until the run ends or
    /// `width: default` gives it back.
    Width(Option<u16>),
    Confirm(String),
    Secret {
        name: String,
        prompt: String,
    },
    Run(String),
    /// `default: name = expr`: assigns only when the variable is missing or empty.
    Default {
        name: String,
        expr: Expr,
    },
    /// `set: name = expr`
    Set {
        name: String,
        expr: Expr,
    },
    /// `unset: name`
    Unset(String),
    /// `append: list = expr`
    Append {
        name: String,
        expr: Expr,
    },
    /// `foreach: [index,] item in list` ... `end`
    ForEach {
        index: Option<String>,
        var: String,
        source: Expr,
        body: Vec<Step>,
    },
    /// `break` and `continue` apply to the innermost `foreach`.
    Break,
    Continue,
    /// `return` ends the current script; `exit` ends the whole run.
    Return,
    Exit,
    /// `fail: message` ends the run with an error.
    Fail(String),
    /// `log: text` writes a line to the run log.
    Log(String),
    /// `if` / `elif` / `else` / `end`. Only the first arm whose condition is
    /// true runs; `otherwise` runs when none is.
    If {
        arms: Vec<IfArm>,
        otherwise: Option<Vec<Step>>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IfArm {
    pub condition: Expr,
    pub body: Vec<Step>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Script {
    pub steps: Vec<Step>,
    /// Inputs declared with `param:` lines in the script body.
    pub params: Vec<ScriptVariable>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerError(pub String);
impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for RunnerError {}

/// Session operations are kept behind a small async interface so the runner can
/// be used by the GUI and exercised with deterministic in-memory sessions.
#[async_trait]
pub trait Session {
    async fn send(&mut self, text: &str) -> Result<(), RunnerError>;
    async fn send_raw(&mut self, text: &str) -> Result<(), RunnerError>;
    /// Wait for a pattern. Implementations own the timeout mechanism and return
    /// an unmatched outcome when the deadline expires. On a match the output up
    /// to the end of the match is consumed and returned. With a non-zero
    /// `settle`, a match only counts once no further output arrives for that long.
    async fn expect(
        &mut self,
        pattern: &ExpectPattern,
        timeout: Duration,
        settle: Duration,
    ) -> Result<ExpectOutcome, RunnerError>;
    async fn sleep(&mut self, duration: Duration) -> Result<(), RunnerError>;
    /// Sets the width of the remote terminal, or gives it back with `None`.
    /// Programs and devices that format their output by width then produce the
    /// same lines whatever the size of the window. The default does nothing.
    async fn set_width(&mut self, _columns: Option<u16>) -> Result<(), RunnerError> {
        Ok(())
    }
    async fn expect_cancellable(
        &mut self,
        pattern: &ExpectPattern,
        timeout: Duration,
        settle: Duration,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<ExpectOutcome, RunnerError> {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(ExpectOutcome::timed_out());
        }
        self.expect(pattern, timeout, settle).await
    }
    async fn sleep_cancellable(
        &mut self,
        duration: Duration,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), RunnerError> {
        if !cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            self.sleep(duration).await?;
        }
        Ok(())
    }
}

#[async_trait]
pub trait RunnerHooks: Send + Sync {
    async fn confirm(&self, prompt: &str) -> Result<bool, RunnerError>;
    async fn secret(&self, name: &str, prompt: &str) -> Result<Option<String>, RunnerError>;
    /// Receives each line written by `log:` while the script runs. The lines are
    /// also collected in `RunReport::logs`.
    async fn log(&self, _message: &str) {}
    /// Called once when the run ends, whether it succeeded, failed or was
    /// cancelled, with the variables as they were (see `Variables::snapshot`).
    async fn finished(&self, _variables: &[(String, String)]) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    Completed,
    Cancelled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    pub steps: Vec<StepStatus>,
    /// Lines written by `log:`, in order.
    pub logs: Vec<String>,
}
