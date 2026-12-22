use std::collections::HashMap;
use std::time::Duration;

use super::expr::{eval, eval_bool};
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

/// Drops everything up to and including the echoed command line, looking only
/// at the first lines (anything before it is leftover output of earlier steps).
fn strip_echo(text: String, last_sent: Option<&str>) -> String {
    let Some(sent) = last_sent.map(str::trim).filter(|sent| !sent.is_empty()) else {
        return text;
    };
    let mut offset = 0;
    for line in text.split_inclusive('\n').take(3) {
        offset += line.len();
        if line.trim() == sent {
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
    }
    if let Some(name) = &capture.matched {
        variables.assign(name, Value::Text(outcome.matched_text.clone()))?;
    }
    Ok(())
}

/// Execute scripts against a session. `cancelled` is checked before every step;
/// an in-flight session operation may finish before cancellation is observed.
pub async fn execute<S: Session + Send, H: RunnerHooks>(
    script: &Script,
    scripts: &HashMap<String, Script>,
    variables: &mut Variables,
    session: &mut S,
    hooks: &H,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<RunReport, RunnerError> {
    let mut report = RunReport { steps: Vec::new() };
    use std::sync::atomic::Ordering;
    let mut last_sent: Option<String> = None;
    let mut prompt: Option<Prompt> = match variables.get_text("_prompt").filter(|t| !t.is_empty()) {
        Some(text) => Some(Prompt {
            pattern: parse_pattern(text).map_err(RunnerError)?,
            timeout: DEFAULT_PROMPT_TIMEOUT,
            settle: DEFAULT_PROMPT_SETTLE,
        }),
        None => None,
    };
    // Each frame is a slice of steps (a script body or one `if` branch), the
    // position inside it and the `run:` depth. `usize::MAX` marks the end of a
    // nested `run:`.
    let mut stack: Vec<(&[Step], usize, usize)> = vec![(script.steps.as_slice(), 0, 0)];
    while let Some((current, index, depth)) = stack.pop() {
        if index == usize::MAX {
            report.steps.push(StepStatus::Completed);
            continue;
        }
        if index >= current.len() {
            continue;
        }
        if cancelled.load(Ordering::Relaxed) {
            report.steps.push(StepStatus::Cancelled);
            return Ok(report);
        }
        let step = &current[index];
        stack.push((current, index + 1, depth));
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
                let command = variables.interpolate(command)?;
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
                    variables.insert("_matched", "true");
                    variables.insert("_match", outcome.matched_text);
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
                if depth >= 5 {
                    return Err(RunnerError("nested script depth exceeds 5".into()));
                }
                let child = scripts
                    .get(name)
                    .ok_or_else(|| RunnerError(format!("unknown script: {name}")))?;
                stack.push((current, usize::MAX, depth));
                stack.push((child.steps.as_slice(), 0, depth + 1));
                continue;
            }
            Step::Set { name, expr } => {
                let value = eval(expr, variables)?;
                variables.assign(name, value)?;
            }
            Step::Default { name, expr } => {
                variables.check_assignable(name)?;
                if variables.is_unset_or_empty(name) {
                    let value = eval(expr, variables)?;
                    variables.assign(name, value)?;
                }
            }
            Step::Unset(name) => variables.unset(name)?,
            Step::Append { name, expr } => {
                let Value::Text(item) = eval(expr, variables)? else {
                    return Err(RunnerError("append needs a text value".into()));
                };
                variables.append(name, item)?;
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
                    stack.push((body, 0, depth));
                }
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
