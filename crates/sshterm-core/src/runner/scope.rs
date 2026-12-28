//! Moves a script's declared variables into a private scope.
//!
//! The host resolves a nested script's declarations under prefixed names (for
//! example `__post_login_nested.0.mode`). This rewrites every reference in the
//! script (templates, expressions and assignment targets) so the nested script
//! reads and writes its own copies without touching the caller's variables.

use std::collections::HashSet;

use super::vars::rewrite_template;
use super::{ExpectCapture, ExpectPattern, IfArm, Script, Step};

/// Returns a copy of `script` where every name in `declared` is prefixed with `scope`.
pub fn scope_script(script: &Script, declared: &HashSet<&str>, scope: &str) -> Script {
    let rename = |name: &str| -> Option<String> {
        declared.contains(name).then(|| format!("{scope}{name}"))
    };
    Script {
        steps: scope_steps(&script.steps, &rename),
        params: script.params.clone(),
    }
}

fn scope_steps(steps: &[Step], rename: &dyn Fn(&str) -> Option<String>) -> Vec<Step> {
    let template = |text: &str| rewrite_template(text, rename);
    let target = |name: &str| rename(name).unwrap_or_else(|| name.to_string());
    steps
        .iter()
        .map(|step| match step {
            Step::Send(text) => Step::Send(template(text)),
            Step::SendRaw(text) => Step::SendRaw(template(text)),
            Step::Expect {
                pattern,
                timeout,
                on_timeout,
                capture,
            } => Step::Expect {
                pattern: scope_pattern(pattern, &template),
                timeout: *timeout,
                on_timeout: *on_timeout,
                capture: ExpectCapture {
                    before: capture.before.as_deref().map(target),
                    matched: capture.matched.as_deref().map(target),
                    keep_echo: capture.keep_echo,
                },
            },
            Step::Prompt {
                pattern,
                timeout,
                settle,
            } => Step::Prompt {
                pattern: scope_pattern(pattern, &template),
                timeout: *timeout,
                settle: *settle,
            },
            Step::Capture { name, command } => Step::Capture {
                name: target(name),
                command: template(command),
            },
            Step::Sleep(duration) => Step::Sleep(*duration),
            Step::Width(columns) => Step::Width(*columns),
            Step::Confirm(prompt) => Step::Confirm(template(prompt)),
            Step::Secret { name, prompt } => Step::Secret {
                name: name.clone(),
                prompt: template(prompt),
            },
            Step::Run(name) => Step::Run(name.clone()),
            Step::Default { name, expr } => Step::Default {
                name: target(name),
                expr: expr.rewritten(rename, &template),
            },
            Step::Set { name, expr } => Step::Set {
                name: target(name),
                expr: expr.rewritten(rename, &template),
            },
            Step::Append { name, expr } => Step::Append {
                name: target(name),
                expr: expr.rewritten(rename, &template),
            },
            Step::Unset(name) => Step::Unset(target(name)),
            Step::ForEach {
                index,
                var,
                source,
                body,
            } => Step::ForEach {
                index: index.as_deref().map(target),
                var: target(var),
                source: source.rewritten(rename, &template),
                body: scope_steps(body, rename),
            },
            Step::Break => Step::Break,
            Step::Continue => Step::Continue,
            Step::Return => Step::Return,
            Step::Exit => Step::Exit,
            Step::Fail(message) => Step::Fail(template(message)),
            Step::Log(text) => Step::Log(template(text)),
            Step::If { arms, otherwise } => Step::If {
                arms: arms
                    .iter()
                    .map(|arm| IfArm {
                        condition: arm.condition.rewritten(rename, &template),
                        body: scope_steps(&arm.body, rename),
                    })
                    .collect(),
                otherwise: otherwise.as_ref().map(|body| scope_steps(body, rename)),
            },
        })
        .collect()
}

fn scope_pattern(pattern: &ExpectPattern, template: &dyn Fn(&str) -> String) -> ExpectPattern {
    match pattern {
        ExpectPattern::Literal(text) => ExpectPattern::Literal(template(text)),
        ExpectPattern::Regex(text) => ExpectPattern::Regex(template(text)),
    }
}
