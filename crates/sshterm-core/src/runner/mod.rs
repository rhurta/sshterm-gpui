//! Script runner: line-oriented script parser, variable table, executor and the
//! bounded output buffer used by `expect`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;

mod buffer;
mod exec;
mod parse;
#[cfg(test)]
mod tests;
mod vars;

pub use buffer::OutputBuffer;
pub use exec::execute;
pub use parse::parse;
pub use vars::{Variables, resolve_variables};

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
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Script {
    pub steps: Vec<Step>,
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
