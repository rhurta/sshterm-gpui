//! Dry run: the real executor against a session that sends nothing.
//!
//! It shows what a script would send, with its variables already substituted,
//! the `log:` lines, and the variables at the end. Output that would come from
//! the remote host is replaced by markers: a `capture:` stores `‹output›` (so a
//! `foreach` over `lines()` of it runs once), every `expect` matches, and
//! `sleep` does not wait. It checks the text, the variables and the structure,
//! not what the equipment would answer.

use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use async_trait::async_trait;

use super::{
    ExpectOutcome, ExpectPattern, RunnerError, RunnerHooks, Script, Session, Variables, execute,
    merge_declarations, parse,
};
use crate::vault::scripts::ScriptVariable;

const OUTPUT_MARKER: &str = "‹output›";
const SECRET_MASK: &str = "••••••";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimEvent {
    Send(String),
    SendRaw(String),
    /// The pattern, written as in a script (`/regex/` or `'literal'`).
    Expect(String),
    Sleep(Duration),
    /// `width:`; `None` gives the terminal its own width back.
    Width(Option<u16>),
    Confirm(String),
    Secret(String),
    Log(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Simulation {
    pub events: Vec<SimEvent>,
    /// Variables at the end of the run (see `Variables::snapshot`).
    pub variables: Vec<(String, String)>,
    /// Executed steps (loop iterations make it longer).
    pub steps: usize,
    /// Why the run stopped early, if it did.
    pub error: Option<String>,
}

type Events = Arc<Mutex<Vec<SimEvent>>>;

fn record(events: &Events, event: SimEvent) {
    events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(event);
}

struct DrySession {
    events: Events,
}

#[async_trait]
impl Session for DrySession {
    async fn send(&mut self, text: &str) -> Result<(), RunnerError> {
        record(&self.events, SimEvent::Send(text.to_string()));
        Ok(())
    }

    async fn send_raw(&mut self, text: &str) -> Result<(), RunnerError> {
        record(&self.events, SimEvent::SendRaw(text.to_string()));
        Ok(())
    }

    async fn expect(
        &mut self,
        pattern: &ExpectPattern,
        _timeout: Duration,
        _settle: Duration,
    ) -> Result<ExpectOutcome, RunnerError> {
        let shown = match pattern {
            ExpectPattern::Literal(text) => format!("'{text}'"),
            ExpectPattern::Regex(source) => format!("/{source}/"),
        };
        record(&self.events, SimEvent::Expect(shown));
        Ok(ExpectOutcome::found(
            format!("{OUTPUT_MARKER}\n‹prompt›"),
            "‹match›",
        ))
    }

    async fn sleep(&mut self, duration: Duration) -> Result<(), RunnerError> {
        record(&self.events, SimEvent::Sleep(duration));
        Ok(())
    }

    async fn set_width(&mut self, columns: Option<u16>) -> Result<(), RunnerError> {
        record(&self.events, SimEvent::Width(columns));
        Ok(())
    }
}

struct DryHooks {
    events: Events,
}

#[async_trait]
impl RunnerHooks for DryHooks {
    async fn confirm(&self, prompt: &str) -> Result<bool, RunnerError> {
        record(&self.events, SimEvent::Confirm(prompt.to_string()));
        Ok(true)
    }

    async fn secret(&self, name: &str, _prompt: &str) -> Result<Option<String>, RunnerError> {
        record(&self.events, SimEvent::Secret(name.to_string()));
        Ok(Some(SECRET_MASK.to_string()))
    }

    async fn log(&self, message: &str) {
        record(&self.events, SimEvent::Log(message.to_string()));
    }
}

/// Runs a future that never really waits (everything the dry session does is immediate).
fn run_to_completion<F: Future>(future: F) -> Option<F::Output> {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

/// Dry-runs `script` with the given variables.
pub fn simulate(
    script: &Script,
    library: &HashMap<String, Script>,
    mut variables: Variables,
) -> Simulation {
    let events: Events = Arc::default();
    let mut session = DrySession {
        events: Arc::clone(&events),
    };
    let hooks = DryHooks {
        events: Arc::clone(&events),
    };
    let cancelled = AtomicBool::new(false);
    let outcome = run_to_completion(execute(
        script,
        library,
        &mut variables,
        &mut session,
        &hooks,
        &cancelled,
    ));
    let (steps, error) = match outcome {
        Some(Ok(report)) => (report.steps.len(), None),
        Some(Err(error)) => (0, Some(error.0)),
        None => (0, Some("the simulation could not complete".to_string())),
    };
    let events = events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    Simulation {
        events,
        variables: variables.snapshot(),
        steps,
        error,
    }
}

/// A saved script that `run:` can call, with everything it declares as input
/// (its metadata merged with its `param:` lines).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryScript {
    pub script: Script,
    pub declarations: Vec<ScriptVariable>,
}

/// Parses `source` and dry-runs it. Declared inputs take their default (or the
/// first choice, or a `‹name›` marker); secrets are masked. A called script only
/// has the inputs its own `param:` lines declare; see `simulate_source_with_library`.
pub fn simulate_source(
    source: &str,
    metadata: &[ScriptVariable],
    library: &HashMap<String, Script>,
) -> Simulation {
    let library = library
        .iter()
        .map(|(name, script)| {
            (
                name.clone(),
                LibraryScript {
                    script: script.clone(),
                    declarations: script.params.clone(),
                },
            )
        })
        .collect();
    simulate_source_with_library(source, metadata, &library)
}

/// Like `simulate_source`, with the declared inputs of every called script.
pub fn simulate_source_with_library(
    source: &str,
    metadata: &[ScriptVariable],
    library: &HashMap<String, LibraryScript>,
) -> Simulation {
    let script = match parse(source) {
        Ok(script) => script,
        Err(error) => {
            return Simulation {
                error: Some(error.0),
                ..Simulation::default()
            };
        }
    };
    let mut variables = Variables::default();
    let (declarations, _) = merge_declarations(metadata, &script);
    let called = library.values().flat_map(|entry| entry.declarations.iter());
    for declaration in declarations.iter().chain(called) {
        match declaration {
            ScriptVariable::Text { name, default, .. } => {
                if variables.get(name).is_none() {
                    let value = if default.is_empty() {
                        format!("‹{name}›")
                    } else {
                        default.clone()
                    };
                    variables.insert(name, value);
                }
            }
            ScriptVariable::Choice {
                name,
                default,
                choices,
                ..
            } => {
                if variables.get(name).is_none() {
                    let value = if default.is_empty() {
                        choices.first().cloned().unwrap_or_default()
                    } else {
                        default.clone()
                    };
                    variables.insert(name, value);
                }
            }
            ScriptVariable::Secret { name, .. } => {
                variables.insert(name, SECRET_MASK);
                variables.protect(name.clone());
            }
        }
    }
    let scripts: HashMap<String, Script> = library
        .iter()
        .map(|(name, entry)| (name.clone(), entry.script.clone()))
        .collect();
    simulate(&script, &scripts, variables)
}
