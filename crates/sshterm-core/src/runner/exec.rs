use std::collections::HashMap;

use super::{
    ExpectPattern, RunReport, RunnerError, RunnerHooks, Script, Session, Step, StepStatus,
    TimeoutPolicy, Variables,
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
    let mut stack: Vec<(&Script, usize, usize)> = vec![(script, 0, 0)];
    while let Some((current, index, depth)) = stack.pop() {
        if index == usize::MAX {
            report.steps.push(StepStatus::Completed);
            continue;
        }
        if index >= current.steps.len() {
            continue;
        }
        if cancelled.load(Ordering::Relaxed) {
            report.steps.push(StepStatus::Cancelled);
            return Ok(report);
        }
        let step = &current.steps[index];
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
                stack.push((child, 0, depth + 1));
                continue;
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
