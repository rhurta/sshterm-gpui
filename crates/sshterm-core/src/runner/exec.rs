use std::collections::HashMap;

use super::expr::{eval, eval_bool};
use super::{
    ExpectPattern, RunReport, RunnerError, RunnerHooks, Script, Session, Step, StepStatus,
    TimeoutPolicy, Value, Variables,
};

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
            Step::Send(s) => session.send(&variables.interpolate_outbound(s)?).await?,
            Step::SendRaw(s) => {
                session
                    .send_raw(&variables.interpolate_outbound(s)?)
                    .await?
            }
            Step::Expect {
                pattern,
                timeout,
                on_timeout,
            } => {
                let pattern = match pattern {
                    ExpectPattern::Literal(s) => ExpectPattern::Literal(variables.interpolate(s)?),
                    ExpectPattern::Regex(s) => ExpectPattern::Regex(variables.interpolate(s)?),
                };
                if !session
                    .expect_cancellable(&pattern, *timeout, cancelled)
                    .await?
                    && *on_timeout == TimeoutPolicy::Abort
                {
                    return Err(RunnerError("expect timed out".into()));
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
