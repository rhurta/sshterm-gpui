use std::collections::HashMap;
use std::time::Duration;

use super::expr::{eval, eval_bool, is_untrusted_expr};
use super::parse::parse_pattern;
use super::{
    ExpectCapture, ExpectOutcome, ExpectPattern, RunReport, RunnerError, RunnerHooks, Script,
    Session, Step, StepStatus, TimeoutPolicy, Value, Variables,
};

const DEFAULT_PROMPT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_PROMPT_SETTLE: Duration = Duration::from_millis(150);

/// Prompt used by `capture:` (set with `prompt:` or seeded through `_prompt`).
struct Prompt {
    pattern: ExpectPattern,
    timeout: Duration,
    settle: Duration,
}

fn interpolate_pattern(
    pattern: &ExpectPattern,
    variables: &Variables,
) -> Result<ExpectPattern, RunnerError> {
    Ok(match pattern {
        ExpectPattern::Literal(s) => ExpectPattern::Literal(variables.interpolate(s)?),
        ExpectPattern::Regex(s) => ExpectPattern::Regex(variables.interpolate(s)?),
    })
}

/// CRLF to LF and no stray carriage returns.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "")
}

/// Drops everything up to and including the echoed command, starting the search
/// in one of the first lines (anything before it is leftover output of earlier
/// steps). The echo of a long command can be broken over several lines by the
/// remote terminal and padded with blanks, so the comparison ignores whitespace
/// and may span as many lines as the command needs.
fn strip_echo(text: String, last_sent: Option<&str>) -> String {
    let Some(sent) = last_sent else {
        return text;
    };
    let wanted: String = sent.chars().filter(|c| !c.is_whitespace()).collect();
    if wanted.is_empty() {
        return text;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    for start in 0..lines.len().min(3) {
        let mut seen = String::new();
        let mut end = start;
        for line in &lines[start..] {
            seen.extend(line.chars().filter(|c| !c.is_whitespace()));
            end += 1;
            if seen.len() >= wanted.len() {
                break;
            }
        }
        if seen == wanted {
            let offset: usize = lines[..end].iter().map(|line| line.len()).sum();
            return text[offset..].to_string();
        }
    }
    text
}

/// Drops the last, partial line: it is the start of the prompt that matched.
fn drop_prompt_line(text: &str) -> &str {
    text.rfind('\n').map_or("", |index| &text[..index])
}

fn record_outcome(
    variables: &mut Variables,
    outcome: &ExpectOutcome,
    capture: &ExpectCapture,
    last_sent: Option<&str>,
) -> Result<(), RunnerError> {
    variables.insert("_matched", if outcome.matched { "true" } else { "false" });
    variables.insert("_match", outcome.matched_text.clone());
    variables.mark_untrusted("_match");
    if let Some(name) = &capture.before {
        let text = if outcome.matched {
            if outcome.truncated {
                return Err(RunnerError(
                    "captured output exceeded the session buffer".into(),
                ));
            }
            let text = normalize_newlines(&outcome.before);
            if capture.keep_echo {
                text
            } else {
                strip_echo(text, last_sent)
            }
        } else {
            String::new()
        };
        variables.assign(name, Value::Text(text))?;
        variables.mark_untrusted(name.clone());
    }
    if let Some(name) = &capture.matched {
        variables.assign(name, Value::Text(outcome.matched_text.clone()))?;
        variables.mark_untrusted(name.clone());
    }
    Ok(())
}

/// Limits that keep a script from running away (decision D6: constants in v1).
const MAX_FOREACH_ITEMS: usize = 1000;
const MAX_STEPS: usize = 20_000;
const MAX_RUN_DEPTH: usize = 5;

/// One entry of the executor's stack: a slice of steps (a script body, an `if`
/// branch or a `foreach` body) and the position inside it.
struct Frame<'a> {
    steps: &'a [Step],
    index: usize,
    /// Depth of nested `run:` calls.
    depth: usize,
    kind: FrameKind<'a>,
}

enum FrameKind<'a> {
    /// A script body or one branch of an `if`.
    Body,
    /// The body of a script started by `run:`; `return` stops here.
    Run,
    /// Marks the end of a `run:`; counts the call as one completed step.
    RunEnd,
    /// The body of a `foreach`; reaching its end starts the next iteration.
    Loop(Box<LoopState<'a>>),
}

struct LoopState<'a> {
    items: Vec<String>,
    position: usize,
    var: &'a str,
    index_var: Option<&'a str>,
    untrusted: bool,
    /// Values the loop variables had before the loop, to put back afterwards.
    saved: Vec<(String, Option<Value>, bool)>,
}

impl<'a> LoopState<'a> {
    fn new(
        items: Vec<String>,
        var: &'a str,
        index_var: Option<&'a str>,
        untrusted: bool,
        variables: &Variables,
    ) -> Self {
        let saved = std::iter::once(var)
            .chain(index_var)
            .map(|name| {
                (
                    name.to_string(),
                    variables.get(name).cloned(),
                    variables.is_untrusted(name),
                )
            })
            .collect();
        Self {
            items,
            position: 0,
            var,
            index_var,
            untrusted,
            saved,
        }
    }

    /// Sets the loop variables for the current iteration.
    fn bind(&self, variables: &mut Variables) -> Result<(), RunnerError> {
        variables.assign(self.var, Value::Text(self.items[self.position].clone()))?;
        if self.untrusted {
            variables.mark_untrusted(self.var);
        }
        if let Some(index_var) = self.index_var {
            variables.assign(index_var, Value::Text(self.position.to_string()))?;
        }
        Ok(())
    }

    fn restore(&self, variables: &mut Variables) {
        for (name, previous, untrusted) in &self.saved {
            variables.restore(name, previous.clone(), *untrusted);
        }
    }
}

/// Counts one executed step (or loop iteration) against the run limit.
fn count_step(steps_run: &mut usize) -> Result<(), RunnerError> {
    *steps_run += 1;
    if *steps_run > MAX_STEPS {
        return Err(RunnerError(format!(
            "script exceeded the limit of {MAX_STEPS} steps"
        )));
    }
    Ok(())
}

/// Execute scripts against a session. `cancelled` is checked before every step;
/// an in-flight session operation may finish before cancellation is observed.
/// `hooks.finished` receives the variables when the run ends, however it ends.
pub async fn execute<S: Session + Send, H: RunnerHooks>(
    script: &Script,
    scripts: &HashMap<String, Script>,
    variables: &mut Variables,
    session: &mut S,
    hooks: &H,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<RunReport, RunnerError> {
    let mut width_pinned = false;
    let result = execute_steps(
        script,
        scripts,
        variables,
        session,
        hooks,
        cancelled,
        &mut width_pinned,
    )
    .await;
    if width_pinned {
        // Give the terminal back its own width, however the run ended.
        let _ = session.set_width(None).await;
    }
    hooks.finished(&variables.snapshot()).await;
    result
}

async fn execute_steps<S: Session + Send, H: RunnerHooks>(
    script: &Script,
    scripts: &HashMap<String, Script>,
    variables: &mut Variables,
    session: &mut S,
    hooks: &H,
    cancelled: &std::sync::atomic::AtomicBool,
    width_pinned: &mut bool,
) -> Result<RunReport, RunnerError> {
    let mut report = RunReport::default();
    use std::sync::atomic::Ordering;
    let mut last_sent: Option<String> = None;
    let mut steps_run = 0usize;
    let mut prompt: Option<Prompt> = match variables.get_text("_prompt").filter(|t| !t.is_empty()) {
        Some(text) => Some(Prompt {
            pattern: parse_pattern(text).map_err(RunnerError)?,
            timeout: DEFAULT_PROMPT_TIMEOUT,
            settle: DEFAULT_PROMPT_SETTLE,
        }),
        None => None,
    };
    let mut stack: Vec<Frame> = vec![Frame {
        steps: script.steps.as_slice(),
        index: 0,
        depth: 0,
        kind: FrameKind::Body,
    }];
    while let Some(mut frame) = stack.pop() {
        if matches!(frame.kind, FrameKind::RunEnd) {
            report.steps.push(StepStatus::Completed);
            continue;
        }
        if frame.index >= frame.steps.len() {
            // End of a body. A loop body starts the next iteration.
            if let FrameKind::Loop(mut state) = frame.kind {
                state.position += 1;
                if state.position < state.items.len() {
                    count_step(&mut steps_run)?;
                    state.bind(variables)?;
                    frame.kind = FrameKind::Loop(state);
                    frame.index = 0;
                    stack.push(frame);
                } else {
                    state.restore(variables);
                }
            }
            continue;
        }
        if cancelled.load(Ordering::Relaxed) {
            report.steps.push(StepStatus::Cancelled);
            return Ok(report);
        }
        count_step(&mut steps_run)?;
        let steps = frame.steps;
        let depth = frame.depth;
        let step = &steps[frame.index];
        frame.index += 1;
        stack.push(frame);
        match step {
            Step::Send(s) => {
                session.send(&variables.interpolate_outbound(s)?).await?;
                // Kept only to strip the echo; a line that carries a secret is not kept.
                last_sent = variables.interpolate(s).ok();
            }
            Step::SendRaw(s) => {
                session
                    .send_raw(&variables.interpolate_outbound(s)?)
                    .await?
            }
            Step::Expect {
                pattern,
                timeout,
                on_timeout,
                capture,
            } => {
                let pattern = interpolate_pattern(pattern, variables)?;
                let outcome = session
                    .expect_cancellable(&pattern, *timeout, Duration::ZERO, cancelled)
                    .await?;
                if !outcome.matched && *on_timeout == TimeoutPolicy::Abort {
                    return Err(RunnerError("expect timed out".into()));
                }
                record_outcome(variables, &outcome, capture, last_sent.as_deref())?;
            }
            Step::Width(columns) => {
                session.set_width(*columns).await?;
                *width_pinned = columns.is_some();
            }
            Step::Prompt {
                pattern,
                timeout,
                settle,
            } => {
                let pattern = interpolate_pattern(pattern, variables)?;
                variables.insert(
                    "_prompt",
                    match &pattern {
                        ExpectPattern::Regex(source) => format!("/{source}/"),
                        ExpectPattern::Literal(text) => format!("'{text}'"),
                    },
                );
                prompt = Some(Prompt {
                    pattern,
                    timeout: timeout.unwrap_or(DEFAULT_PROMPT_TIMEOUT),
                    settle: settle.unwrap_or(DEFAULT_PROMPT_SETTLE),
                });
            }
            Step::Capture { name, command } => {
                let Some(prompt) = &prompt else {
                    return Err(RunnerError(
                        "capture needs a prompt: set one with prompt:".into(),
                    ));
                };
                let command = variables.interpolate_command(command)?;
                session.send(&command).await?;
                last_sent = Some(command);
                let outcome = session
                    .expect_cancellable(&prompt.pattern, prompt.timeout, prompt.settle, cancelled)
                    .await?;
                if outcome.matched {
                    if outcome.truncated {
                        return Err(RunnerError(
                            "captured output exceeded the session buffer".into(),
                        ));
                    }
                    let text = normalize_newlines(&outcome.before);
                    let text = strip_echo(text, last_sent.as_deref());
                    variables.assign(name, Value::Text(drop_prompt_line(&text).to_string()))?;
                    variables.mark_untrusted(name.clone());
                    variables.insert("_matched", "true");
                    variables.insert("_match", outcome.matched_text);
                    variables.mark_untrusted("_match");
                } else if !cancelled.load(Ordering::Relaxed) {
                    return Err(RunnerError(
                        "capture timed out waiting for the prompt".into(),
                    ));
                }
            }
            Step::Sleep(d) => session.sleep_cancellable(*d, cancelled).await?,
            Step::Confirm(prompt) => {
                if !hooks.confirm(&variables.interpolate(prompt)?).await? {
                    return Err(RunnerError("script confirmation declined".into()));
                }
            }
            Step::Secret { name, prompt } => {
                let value = hooks
                    .secret(name, &variables.interpolate(prompt)?)
                    .await?
                    .ok_or_else(|| RunnerError(format!("secret unavailable: {name}")))?;
                variables.insert(name, value);
                variables.protect(name.clone());
            }
            Step::Run(name) => {
                if depth >= MAX_RUN_DEPTH {
                    return Err(RunnerError(format!(
                        "nested script depth exceeds {MAX_RUN_DEPTH}"
                    )));
                }
                let child = scripts
                    .get(name)
                    .ok_or_else(|| RunnerError(format!("unknown script: {name}")))?;
                stack.push(Frame {
                    steps: &[],
                    index: 0,
                    depth,
                    kind: FrameKind::RunEnd,
                });
                stack.push(Frame {
                    steps: child.steps.as_slice(),
                    index: 0,
                    depth: depth + 1,
                    kind: FrameKind::Run,
                });
                continue;
            }
            Step::Set { name, expr } => {
                let untrusted = is_untrusted_expr(expr, variables);
                let value = eval(expr, variables)?;
                variables.assign(name, value)?;
                if untrusted {
                    variables.mark_untrusted(name.clone());
                }
            }
            Step::Default { name, expr } => {
                variables.check_assignable(name)?;
                if variables.is_unset_or_empty(name) {
                    let untrusted = is_untrusted_expr(expr, variables);
                    let value = eval(expr, variables)?;
                    variables.assign(name, value)?;
                    if untrusted {
                        variables.mark_untrusted(name.clone());
                    }
                }
            }
            Step::Unset(name) => variables.unset(name)?,
            Step::Append { name, expr } => {
                let untrusted = is_untrusted_expr(expr, variables);
                let Value::Text(item) = eval(expr, variables)? else {
                    return Err(RunnerError("append needs a text value".into()));
                };
                variables.append(name, item)?;
                if untrusted {
                    variables.mark_untrusted(name.clone());
                }
            }
            Step::If { arms, otherwise } => {
                let mut chosen: Option<&[Step]> = None;
                for arm in arms {
                    if eval_bool(&arm.condition, variables)? {
                        chosen = Some(arm.body.as_slice());
                        break;
                    }
                }
                if let Some(body) = chosen.or(otherwise.as_deref()) {
                    stack.push(Frame {
                        steps: body,
                        index: 0,
                        depth,
                        kind: FrameKind::Body,
                    });
                }
            }
            Step::ForEach {
                index,
                var,
                source,
                body,
            } => {
                let untrusted = is_untrusted_expr(source, variables);
                let Value::List(items) = eval(source, variables)? else {
                    return Err(RunnerError(
                        "foreach needs a list; use lines() or split() on a text".into(),
                    ));
                };
                if items.len() > MAX_FOREACH_ITEMS {
                    return Err(RunnerError(format!(
                        "foreach has {} items; the limit is {MAX_FOREACH_ITEMS}",
                        items.len()
                    )));
                }
                if !items.is_empty() {
                    let state = LoopState::new(items, var, index.as_deref(), untrusted, variables);
                    state.bind(variables)?;
                    stack.push(Frame {
                        steps: body.as_slice(),
                        index: 0,
                        depth,
                        kind: FrameKind::Loop(Box::new(state)),
                    });
                }
            }
            Step::Break => {
                // Drop frames up to and including the innermost loop.
                while let Some(frame) = stack.pop() {
                    if let FrameKind::Loop(state) = frame.kind {
                        state.restore(variables);
                        break;
                    }
                }
            }
            Step::Continue => {
                // Drop the frames above the innermost loop and end its body.
                while let Some(top) = stack.last_mut() {
                    if matches!(top.kind, FrameKind::Loop(_)) {
                        top.index = top.steps.len();
                        break;
                    }
                    stack.pop();
                }
            }
            Step::Return => {
                // Drop frames up to and including the current script's body.
                while let Some(frame) = stack.pop() {
                    match frame.kind {
                        FrameKind::Loop(state) => state.restore(variables),
                        FrameKind::Run => break,
                        _ => {}
                    }
                }
            }
            Step::Exit => {
                report.steps.push(StepStatus::Completed);
                for frame in stack.drain(..) {
                    if let FrameKind::Loop(state) = frame.kind {
                        state.restore(variables);
                    }
                }
                return Ok(report);
            }
            Step::Fail(message) => {
                let message = variables.interpolate(message)?;
                return Err(RunnerError(if message.trim().is_empty() {
                    "script failed".into()
                } else {
                    message
                }));
            }
            Step::Log(text) => {
                let line = variables.interpolate(text)?;
                hooks.log(&line).await;
                report.logs.push(line);
            }
        }
        report.steps.push(StepStatus::Completed);
        if cancelled.load(Ordering::Relaxed) {
            report.steps.push(StepStatus::Cancelled);
            return Ok(report);
        }
    }
    Ok(report)
}
