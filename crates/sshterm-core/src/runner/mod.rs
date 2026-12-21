//! Script runner: line-oriented script parser, variable table, executor and the
//! bounded output buffer used by `expect`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;

mod buffer;
mod exec;
mod expr;
mod parse;
mod scope;
#[cfg(test)]
mod tests;
mod value;
mod vars;

use crate::vault::scripts::ScriptVariable;

pub use buffer::OutputBuffer;
pub use exec::execute;
pub use expr::{CmpOp, Expr, parse_expr};
pub use parse::parse;
pub use scope::scope_script;
pub use value::Value;
pub use vars::{Variables, merge_declarations, resolve_variables};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpectPattern {
    Literal(String),
    Regex(String),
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
    },
    Sleep(Duration),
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
    /// `false` when the deadline expires.
    async fn expect(
        &mut self,
        pattern: &ExpectPattern,
        timeout: Duration,
    ) -> Result<bool, RunnerError>;
    async fn sleep(&mut self, duration: Duration) -> Result<(), RunnerError>;
    async fn expect_cancellable(
        &mut self,
        pattern: &ExpectPattern,
        timeout: Duration,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, RunnerError> {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        self.expect(pattern, timeout).await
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    Completed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunReport {
    pub steps: Vec<StepStatus>,
}
