use regex::Regex;
use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use crate::vault::scripts::ScriptVariable;
use async_trait::async_trait;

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

/// Parse line-oriented scripts. Expect accepts optional `timeout=Ns` and `on_timeout=abort|continue`.
pub fn parse(source: &str) -> Result<Script, RunnerError> {
    let mut steps = Vec::new();
    for (i, line) in source.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (op, arg) = line
            .split_once(':')
            .ok_or_else(|| RunnerError(format!("line {}: expected operation:", i + 1)))?;
        let arg = arg.trim();
        let step =
            match op.trim() {
                "send" => Step::Send(arg.into()),
                "send_raw" => Step::SendRaw(arg.into()),
                "expect" | "expect_regex" => {
                    let (pattern_text, options) = split_expect_options(arg);
                    let mut timeout = Duration::from_secs(10);
                    let mut on_timeout = TimeoutPolicy::Abort;
                    for option in options {
                        if let Some(value) = option.strip_prefix("timeout=") {
                            timeout = parse_duration(value).ok_or_else(|| {
                                RunnerError(format!("line {}: invalid expect timeout", i + 1))
                            })?;
                        } else if let Some(value) = option.strip_prefix("on_timeout=") {
                            on_timeout = match value {
                                "abort" => TimeoutPolicy::Abort,
                                "continue" => TimeoutPolicy::Continue,
                                _ => {
                                    return Err(RunnerError(format!(
                                        "line {}: invalid timeout policy",
                                        i + 1
                                    )));
                                }
                            };
                        } else {
                            return Err(RunnerError(format!(
                                "line {}: invalid expect option",
                                i + 1
                            )));
                        }
                    }
                    let quoted = is_quoted(pattern_text);
                    let pattern_text = unquote(pattern_text);
                    let pattern = if op.trim() == "expect_regex" {
                        ExpectPattern::Regex(pattern_text.into())
                    } else if quoted {
                        ExpectPattern::Literal(pattern_text.into())
                    } else if pattern_text.starts_with('/')
                        && !pattern_text[1..].contains('/')
                        && !pattern_text.contains(' ')
                        && !pattern_text.contains('.')
                    {
                        ExpectPattern::Literal(pattern_text.into())
                    } else if pattern_text.starts_with('/')
                        && pattern_text.rfind('/').is_some_and(|p| p > 0)
                    {
                        let end = pattern_text.rfind('/').unwrap();
                        let expr = &pattern_text[1..end];
                        let flags = &pattern_text[end + 1..];
                        if flags != "" && flags != "i" {
                            return Err(RunnerError(format!(
                                "line {}: unsupported regex flags",
                                i + 1
                            )));
                        }
                        ExpectPattern::Regex(if flags == "i" {
                            format!("(?i){expr}")
                        } else {
                            expr.into()
                        })
                    } else {
                        ExpectPattern::Literal(pattern_text.into())
                    };
                    if let ExpectPattern::Regex(expr) = &pattern {
                        Regex::new(expr).map_err(|_| {
                            RunnerError(format!("line {}: invalid expect regex", i + 1))
                        })?;
                    }
                    Step::Expect {
                        pattern,
                        timeout,
                        on_timeout,
                    }
                }
                "sleep" => Step::Sleep(parse_duration(arg).ok_or_else(|| {
                    RunnerError(format!("line {}: invalid sleep duration", i + 1))
                })?),
                "confirm" => Step::Confirm(arg.into()),
                "secret" => {
                    if arg.is_empty() {
                        return Err(RunnerError(format!("line {}: missing secret name", i + 1)));
                    }
                    let (name, prompt) = arg.split_once(' ').unwrap_or((arg, ""));
                    Step::Secret {
                        name: name.into(),
                        prompt: prompt.into(),
                    }
                }
                "run" => {
                    if arg.is_empty() {
                        return Err(RunnerError(format!("line {}: missing script name", i + 1)));
                    }
                    Step::Run(arg.into())
                }
                _ => return Err(RunnerError(format!("line {}: unknown operation", i + 1))),
            };
        steps.push(step);
    }
    Ok(Script { steps })
}

fn is_quoted(text: &str) -> bool {
    text.len() >= 2
        && ((text.starts_with('\'') && text.ends_with('\''))
            || (text.starts_with('"') && text.ends_with('"')))
}

fn unquote(text: &str) -> &str {
    if is_quoted(text) {
        &text[1..text.len() - 1]
    } else {
        text
    }
}

fn parse_duration(value: &str) -> Option<Duration> {
    let (number, unit) = value.trim().split_at(
        value
            .trim()
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.trim().len()),
    );
    let n: u64 = number.parse().ok()?;
    match unit {
        "" | "s" => Some(Duration::from_secs(n)),
        "ms" => Some(Duration::from_millis(n)),
        _ => None,
    }
}

fn split_expect_options(arg: &str) -> (&str, Vec<&str>) {
    if let Some(end) = quoted_expect_end(arg) {
        return (&arg[..end], option_tokens(&arg[end..]));
    }
    if arg.starts_with('/') {
        if let Some(end) = slash_expect_end(arg) {
            return (&arg[..end], option_tokens(&arg[end..]));
        }
    }
    let mut tokens = Vec::new();
    let mut start = None;
    for (i, c) in arg.char_indices() {
        if c.is_whitespace() {
            if let Some(token_start) = start.take() {
                tokens.push((token_start, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(token_start) = start {
        tokens.push((token_start, arg.len()));
    }
    let option_start = tokens
        .iter()
        .skip(1)
        .find_map(|&(start, end)| is_expect_option_token(&arg[start..end]).then_some(start));
    if let Some(start) = option_start {
        return (arg[..start].trim_end(), option_tokens(&arg[start..]));
    }
    (arg, Vec::new())
}

fn quoted_expect_end(text: &str) -> Option<usize> {
    let quote = text.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let close = text[1..].find(quote)? + 1;
    let end = close + quote.len_utf8();
    let tail = &text[end..];
    if tail.is_empty() || tail.chars().next().is_some_and(char::is_whitespace) {
        Some(end)
    } else {
        None
    }
}

fn slash_expect_end(text: &str) -> Option<usize> {
    let mut closing = None;
    for (i, c) in text.char_indices().skip(1) {
        if c != '/' {
            continue;
        }
        let tail = &text[i + 1..];
        let flags_len = usize::from(tail.starts_with('i'));
        let after_flags = &tail[flags_len..];
        if after_flags.is_empty() || after_flags.chars().next().is_some_and(char::is_whitespace) {
            closing = Some(i + 1 + flags_len);
        }
    }
    closing
}

fn is_expect_option_token(token: &str) -> bool {
    token
        .split_once('=')
        .is_some_and(|(key, _)| !key.is_empty())
}

fn option_tokens(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

#[derive(Clone, Default)]
pub struct Variables {
    values: HashMap<String, String>,
    protected: Vec<String>,
}
impl fmt::Debug for Variables {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Variables")
            .field("values", &self.values.keys().collect::<Vec<_>>())
            .field("protected", &self.protected)
            .finish()
    }
}
impl Variables {
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.values.insert(name.into(), value.into());
    }
    pub fn protect(&mut self, name: impl Into<String>) {
        let n = name.into();
        if !self.protected.contains(&n) {
            self.protected.push(n)
        }
    }
    pub fn interpolate(&self, input: &str) -> Result<String, RunnerError> {
        self.interpolate_inner(input, false)
    }
    fn interpolate_outbound(&self, input: &str) -> Result<String, RunnerError> {
        self.interpolate_inner(input, true)
    }
    fn interpolate_inner(&self, input: &str, allow_protected: bool) -> Result<String, RunnerError> {
        let mut out = String::new();
        let mut rest = input;
        while let Some(i) = rest.find("{{") {
            out.push_str(&rest[..i]);
            rest = &rest[i + 2..];
            if let Some(tail) = rest.strip_prefix("{{") {
                out.push_str("{{");
                rest = tail;
                continue;
            }
            let end = rest
                .find("}}")
                .ok_or_else(|| RunnerError("unterminated variable".into()))?;
            let token = &rest[..end];
            rest = &rest[end + 2..];
            let (name, default) = token
                .split_once('|')
                .map_or((token, None), |(n, d)| (n, Some(d)));
            let name = name.trim();
            if !allow_protected && self.protected.iter().any(|p| p == name) {
                return Err(RunnerError(
                    "protected variable cannot be interpolated".into(),
                ));
            }
            match self.values.get(name) {
                Some(v) => out.push_str(v),
                None => match default {
                    Some(v) => out.push_str(v),
                    None => return Err(RunnerError(format!("missing variable: {name}"))),
                },
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

/// Resolve declared script inputs. Built-ins always win; explicit runtime values
/// override connection values, which override declaration defaults.
pub fn resolve_variables(
    declarations: &[ScriptVariable],
    predefined: &HashMap<String, String>,
    connection: &HashMap<String, String>,
    runtime: &HashMap<String, String>,
) -> Result<Variables, RunnerError> {
    let mut values = predefined.clone();
    let mut protected = Vec::new();
    for declaration in declarations {
        let (name, required, default, choices, secret) = match declaration {
            ScriptVariable::Text {
                name,
                required,
                default,
                ..
            } => (name, *required, Some(default.as_str()), None, false),
            ScriptVariable::Choice {
                name,
                required,
                default,
                choices,
                ..
            } => (
                name,
                *required,
                Some(default.as_str()),
                Some(choices),
                false,
            ),
            ScriptVariable::Secret { name, required, .. } => (name, *required, None, None, true),
        };
        if predefined.contains_key(name) {
            return Err(RunnerError(format!(
                "script variable conflicts with predefined variable: {name}"
            )));
        }
        if let Some(value) = default.filter(|v| !v.is_empty()) {
            values.insert(name.clone(), value.into());
        }
        if let Some(value) = connection.get(name) {
            values.insert(name.clone(), value.clone());
        }
        if let Some(value) = runtime.get(name) {
            values.insert(name.clone(), value.clone());
        }
        if secret {
            protected.push(name.clone());
        }
        if let Some(choices) = choices {
            if let Some(value) = values.get(name) {
                if !choices.contains(value) {
                    return Err(RunnerError(format!("invalid choice for {name}")));
                }
            }
        }
        if required && values.get(name).is_none_or(String::is_empty) {
            return Err(RunnerError(format!("missing required variables: {name}")));
        }
        if !secret && !values.contains_key(name) {
            values.insert(name.clone(), String::new());
        }
    }
    Ok(Variables { values, protected })
}

/// ANSI-stripped bounded output buffer supporting deterministic expect polling.
#[derive(Clone, Debug)]
pub struct OutputBuffer {
    text: String,
    capacity: usize,
    ansi_state: AnsiState,
}
#[derive(Clone, Copy, Debug, Default)]
enum AnsiState {
    #[default]
    Text,
    Escape,
    Csi,
    Osc,
    OscEscape,
}
impl OutputBuffer {
    pub fn default_capacity() -> usize {
        64 * 1024
    }
    pub fn with_default_capacity() -> Self {
        Self::new(Self::default_capacity())
    }
    pub fn new(capacity: usize) -> Self {
        Self {
            text: String::new(),
            capacity: capacity.max(1),
            ansi_state: AnsiState::Text,
        }
    }
    pub fn push(&mut self, s: &str) {
        for c in s.chars() {
            match self.ansi_state {
                AnsiState::Text if c == '\x1b' => self.ansi_state = AnsiState::Escape,
                AnsiState::Text => self.text.push(c),
                AnsiState::Escape => {
                    self.ansi_state = match c {
                        '[' => AnsiState::Csi,
                        ']' => AnsiState::Osc,
                        _ => AnsiState::Text,
                    }
                }
                AnsiState::Csi => {
                    if ('@'..='~').contains(&c) {
                        self.ansi_state = AnsiState::Text;
                    }
                }
                AnsiState::Osc => {
                    if c == '\x07' {
                        self.ansi_state = AnsiState::Text;
                    } else if c == '\x1b' {
                        self.ansi_state = AnsiState::OscEscape;
                    }
                }
                AnsiState::OscEscape => {
                    self.ansi_state = if c == '\\' {
                        AnsiState::Text
                    } else if c == '\x1b' {
                        AnsiState::OscEscape
                    } else {
                        AnsiState::Osc
                    }
                }
            }
        }
        if self.text.len() > self.capacity {
            let mut start = self.text.len() - self.capacity;
            while !self.text.is_char_boundary(start) {
                start += 1
            }
            self.text.drain(..start);
        }
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn find(&self, p: &ExpectPattern) -> Result<Option<usize>, RunnerError> {
        let found = match p {
            ExpectPattern::Literal(s) => self.text.find(s).map(|i| (i, s.len())),
            ExpectPattern::Regex(s) => {
                let r = Regex::new(s).map_err(|_| RunnerError("invalid expect regex".into()))?;
                r.find(&self.text).map(|m| (m.start(), m.end() - m.start()))
            }
        };
        Ok(found.map(|(i, n)| i + n))
    }
    pub fn consume_prefix(&mut self, end: usize) {
        if end <= self.text.len() && self.text.is_char_boundary(end) {
            self.text.drain(..end);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    struct SimSession {
        events: Vec<String>,
        expect_results: VecDeque<Result<bool, RunnerError>>,
    }

    impl SimSession {
        fn with_expect_results(
            expect_results: impl IntoIterator<Item = Result<bool, RunnerError>>,
        ) -> Self {
            Self {
                events: Vec::new(),
                expect_results: expect_results.into_iter().collect(),
            }
        }
    }

    #[async_trait]
    impl Session for SimSession {
        async fn send(&mut self, text: &str) -> Result<(), RunnerError> {
            self.events.push(format!("send:{text}"));
            Ok(())
        }

        async fn send_raw(&mut self, text: &str) -> Result<(), RunnerError> {
            self.events.push(format!("send_raw:{text}"));
            Ok(())
        }

        async fn expect(
            &mut self,
            pattern: &ExpectPattern,
            _timeout: Duration,
        ) -> Result<bool, RunnerError> {
            let description = match pattern {
                ExpectPattern::Literal(value) => format!("literal:{value}"),
                ExpectPattern::Regex(value) => format!("regex:{value}"),
            };
            self.events.push(format!("expect:{description}"));
            self.expect_results.pop_front().unwrap_or(Ok(false))
        }

        async fn sleep(&mut self, duration: Duration) -> Result<(), RunnerError> {
            self.events.push(format!("sleep:{duration:?}"));
            Ok(())
        }
    }

    struct SimHooks {
        events: Arc<Mutex<Vec<String>>>,
        secret_value: Option<String>,
    }

    impl SimHooks {
        fn new(secret_value: Option<&str>) -> Self {
            Self {
                events: Arc::new(Mutex::new(Vec::new())),
                secret_value: secret_value.map(str::to_owned),
            }
        }
    }

    #[async_trait]
    impl RunnerHooks for SimHooks {
        async fn confirm(&self, prompt: &str) -> Result<bool, RunnerError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("confirm:{prompt}"));
            Ok(true)
        }

        async fn secret(&self, name: &str, prompt: &str) -> Result<Option<String>, RunnerError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("secret:{name}:{prompt}"));
            Ok(self.secret_value.clone())
        }
    }

    async fn run(
        script: &Script,
        session: &mut SimSession,
        hooks: &SimHooks,
        variables: &mut Variables,
        cancelled: &AtomicBool,
    ) -> Result<RunReport, RunnerError> {
        let scripts = HashMap::new();
        execute(script, &scripts, variables, session, hooks, cancelled).await
    }
    #[test]
    fn parses_plain_script() {
        assert_eq!(parse("send: hello\nexpect: ready").unwrap().steps.len(), 2)
    }
    #[test]
    fn rejects_empty_secret_name_with_line_number() {
        assert_eq!(
            parse("secret:").unwrap_err(),
            RunnerError("line 1: missing secret name".into())
        );
        assert_eq!(
            parse("secret:   ").unwrap_err(),
            RunnerError("line 1: missing secret name".into())
        );
        assert_eq!(
            parse("send: hi\n# comment\nsecret:  ").unwrap_err(),
            RunnerError("line 3: missing secret name".into())
        );
    }
    #[test]
    fn rejects_empty_run_script_name_with_line_number() {
        assert_eq!(
            parse("run:").unwrap_err(),
            RunnerError("line 1: missing script name".into())
        );
        assert_eq!(
            parse("run: \t").unwrap_err(),
            RunnerError("line 1: missing script name".into())
        );
        assert_eq!(
            parse("\nrun:   ").unwrap_err(),
            RunnerError("line 2: missing script name".into())
        );
    }
    #[test]
    fn parses_secret_and_run_with_required_operands() {
        let script = parse("secret: password\nsecret: token Enter token\nrun: child").unwrap();
        assert_eq!(
            script.steps,
            vec![
                Step::Secret {
                    name: "password".into(),
                    prompt: String::new(),
                },
                Step::Secret {
                    name: "token".into(),
                    prompt: "Enter token".into(),
                },
                Step::Run("child".into()),
            ]
        );
    }
    #[test]
    fn parses_expect_timeout_default_and_override() {
        let script = parse("expect: ready\nexpect: /READY/i timeout=15s").unwrap();
        assert!(
            matches!(script.steps[0], Step::Expect { timeout, .. } if timeout == Duration::from_secs(10))
        );
        assert!(
            matches!(script.steps[1], Step::Expect { timeout, pattern: ExpectPattern::Regex(_), .. } if timeout == Duration::from_secs(15))
        );
    }
    #[test]
    fn quoted_expect_slash_pattern_is_literal() {
        let script =
            parse("expect: '/foo/bar'\nexpect: \"/a/b/i\" timeout=2s\nexpect: /READY/i").unwrap();
        assert!(
            matches!(&script.steps[0], Step::Expect { pattern: ExpectPattern::Literal(s), .. } if s == "/foo/bar")
        );
        assert!(
            matches!(&script.steps[1], Step::Expect { pattern: ExpectPattern::Literal(s), timeout, .. } if s == "/a/b/i" && *timeout == Duration::from_secs(2))
        );
        assert!(
            matches!(&script.steps[2], Step::Expect { pattern: ExpectPattern::Regex(s), .. } if s == "(?i)READY")
        );
    }
    #[test]
    fn expect_options_accept_whitespace_separators() {
        let script = parse(
            "expect: ready\ttimeout=2s   on_timeout=continue\nexpect: prompt on_timeout=continue  timeout=500ms",
        )
        .unwrap();
        assert!(matches!(
            &script.steps[0],
            Step::Expect {
                pattern: ExpectPattern::Literal(s),
                timeout,
                on_timeout: TimeoutPolicy::Continue,
            } if s == "ready" && *timeout == Duration::from_secs(2)
        ));
        assert!(matches!(
            &script.steps[1],
            Step::Expect {
                pattern: ExpectPattern::Literal(s),
                timeout,
                on_timeout: TimeoutPolicy::Continue,
            } if s == "prompt" && *timeout == Duration::from_millis(500)
        ));
    }
    #[test]
    fn expect_options_reject_unknown_key_value_tokens() {
        assert_eq!(
            parse("expect: ready bogus=1").unwrap_err(),
            RunnerError("line 1: invalid expect option".into())
        );
        assert_eq!(
            parse("expect: ready\tbogus=1").unwrap_err(),
            RunnerError("line 1: invalid expect option".into())
        );
        assert_eq!(
            parse("send: hi\nexpect: ready bogus=1 timeout=2s").unwrap_err(),
            RunnerError("line 2: invalid expect option".into())
        );
        assert_eq!(
            parse("expect: ready timeout=2s junk").unwrap_err(),
            RunnerError("line 1: invalid expect option".into())
        );
    }
    #[test]
    fn expect_option_text_inside_quoted_and_slash_patterns_is_preserved() {
        let script = parse(
            "expect: 'ready timeout=5' timeout=2s\nexpect: /ready timeout=5/ on_timeout=continue",
        )
        .unwrap();
        assert!(matches!(
            &script.steps[0],
            Step::Expect {
                pattern: ExpectPattern::Literal(s),
                timeout,
                on_timeout: TimeoutPolicy::Abort,
            } if s == "ready timeout=5" && *timeout == Duration::from_secs(2)
        ));
        assert!(matches!(
            &script.steps[1],
            Step::Expect {
                pattern: ExpectPattern::Regex(s),
                timeout,
                on_timeout: TimeoutPolicy::Continue,
            } if s == "ready timeout=5" && *timeout == Duration::from_secs(10)
        ));
    }
    #[test]
    fn expect_plain_pattern_text_is_preserved() {
        let script =
            parse("expect: hello world\nexpect: user=name\nexpect: /a b/ timeout=1s").unwrap();
        assert!(matches!(
            &script.steps[0],
            Step::Expect { pattern: ExpectPattern::Literal(s), .. } if s == "hello world"
        ));
        assert!(matches!(
            &script.steps[1],
            Step::Expect { pattern: ExpectPattern::Literal(s), .. } if s == "user=name"
        ));
        assert!(matches!(
            &script.steps[2],
            Step::Expect { pattern: ExpectPattern::Regex(s), timeout, .. }
                if s == "a b" && *timeout == Duration::from_secs(1)
        ));
    }
    #[test]
    fn interpolation_defaults_escape_and_protect() {
        let mut v = Variables::default();
        v.insert("host", "db");
        v.protect("password");
        assert_eq!(
            v.interpolate("{{host}} {{missing|ok}} {{{{x").unwrap(),
            "db ok {{x"
        );
        assert!(v.interpolate("{{password}}").is_err())
    }
    #[test]
    fn declared_variables_follow_precedence_and_validate() {
        let decl = vec![ScriptVariable::Choice {
            name: "mode".into(),
            label: String::new(),
            required: true,
            choices: vec!["fast".into(), "safe".into()],
            default: "safe".into(),
        }];
        let mut connection = HashMap::new();
        connection.insert("mode".into(), "fast".into());
        let mut runtime = HashMap::new();
        runtime.insert("mode".into(), "safe".into());
        let vars = resolve_variables(&decl, &HashMap::new(), &connection, &runtime).unwrap();
        assert_eq!(vars.values.get("mode").map(String::as_str), Some("safe"));
        runtime.insert("mode".into(), "bad".into());
        assert!(resolve_variables(&decl, &HashMap::new(), &connection, &runtime).is_err());
    }

    #[test]
    fn missing_optional_declared_text_resolves_to_empty() {
        let decl = vec![ScriptVariable::Text {
            name: "optional".into(),
            label: String::new(),
            required: false,
            default: String::new(),
        }];
        let vars =
            resolve_variables(&decl, &HashMap::new(), &HashMap::new(), &HashMap::new()).unwrap();
        assert_eq!(vars.interpolate("value={{optional}}"), Ok("value=".into()));
    }
    #[test]
    fn protected_secret_can_be_sent_but_general_interpolation_and_debug_redact() {
        let mut vars = Variables::default();
        vars.insert("pw", "classified");
        vars.protect("pw");
        assert!(vars.interpolate("{{pw}}").is_err());
        assert!(!format!("{vars:?}").contains("classified"));
        assert_eq!(vars.interpolate_outbound("{{pw}}").unwrap(), "classified");
    }
    #[test]
    fn bounded_ansi_expect_consumes() {
        let mut b = OutputBuffer::new(12);
        b.push("\x1b[31mHELLO\x1b[0m world");
        assert!(b.text().len() <= 12);
        assert_eq!(
            b.find(&ExpectPattern::Literal("world".into())).unwrap(),
            Some(11)
        );
        b.consume_prefix(11);
        assert!(b.text().is_empty())
    }
    #[test]
    fn literal_expect_is_case_sensitive_and_default_buffer_is_64k() {
        let mut b = OutputBuffer::with_default_capacity();
        b.push("Ready");
        assert_eq!(OutputBuffer::default_capacity(), 65536);
        assert_eq!(
            b.find(&ExpectPattern::Literal("ready".into())).unwrap(),
            None
        );
        b.push("\x1b]0;title\x07");
        assert_eq!(b.text(), "Ready");
    }
    #[test]
    fn output_buffer_discards_chunked_csi_and_osc_sequences() {
        let mut b = OutputBuffer::new(64);
        b.push("ok\x1b[");
        b.push("31mPass");
        b.push("\x1b]0;title");
        b.push(" text\x1b");
        b.push("\\word\x1b[0");
        b.push("m!");
        assert_eq!(b.text(), "okPassword!");
        let end = b
            .find(&ExpectPattern::Literal("Password".into()))
            .unwrap()
            .unwrap();
        assert_eq!(end, 10);
        b.consume_prefix(end);
        assert_eq!(b.text(), "!");
    }

    #[tokio::test]
    async fn executor_preserves_expect_then_send_order() {
        let script = Script {
            steps: vec![
                Step::Send("login".into()),
                Step::Expect {
                    pattern: ExpectPattern::Literal("ready".into()),
                    timeout: Duration::from_secs(7),
                    on_timeout: TimeoutPolicy::Abort,
                },
                Step::Send("next".into()),
            ],
        };
        let mut session = SimSession::with_expect_results([Ok(true)]);
        let hooks = SimHooks::new(None);
        let mut variables = Variables::default();
        let cancelled = AtomicBool::new(false);

        let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
            .await
            .unwrap();

        assert_eq!(
            session.events,
            ["send:login", "expect:literal:ready", "send:next"]
        );
        assert_eq!(report.steps, vec![StepStatus::Completed; 3]);
    }

    #[tokio::test]
    async fn nested_run_completes_child_before_parent_continuation() {
        let parent = parse("run: child\nsend: after").unwrap();
        let child = parse("send: inside").unwrap();
        let scripts = HashMap::from([(String::from("child"), child)]);
        let mut session = SimSession::with_expect_results([]);
        let hooks = SimHooks::new(None);
        let mut variables = Variables::default();
        let cancelled = AtomicBool::new(false);

        let report = execute(
            &parent,
            &scripts,
            &mut variables,
            &mut session,
            &hooks,
            &cancelled,
        )
        .await
        .unwrap();

        assert_eq!(session.events, ["send:inside", "send:after"]);
        assert_eq!(report.steps, vec![StepStatus::Completed; 3]);
    }

    #[tokio::test]
    async fn nested_run_rejects_depth_greater_than_five() {
        let names = ["one", "two", "three", "four", "five", "six"];
        let mut scripts = HashMap::new();
        for pair in names.windows(2) {
            scripts.insert(
                pair[0].to_owned(),
                parse(&format!("run: {}", pair[1])).unwrap(),
            );
        }
        scripts.insert("six".into(), parse("send: too-deep").unwrap());
        let parent = parse("run: one").unwrap();
        let mut session = SimSession::with_expect_results([]);
        let hooks = SimHooks::new(None);
        let mut variables = Variables::default();
        let cancelled = AtomicBool::new(false);

        let error = execute(
            &parent,
            &scripts,
            &mut variables,
            &mut session,
            &hooks,
            &cancelled,
        )
        .await
        .unwrap_err();

        assert_eq!(error, RunnerError("nested script depth exceeds 5".into()));
        assert!(session.events.is_empty());
    }

    #[tokio::test]
    async fn executor_reports_scripted_expect_timeout() {
        let script = Script {
            steps: vec![Step::Expect {
                pattern: ExpectPattern::Literal("ready".into()),
                timeout: Duration::from_secs(30),
                on_timeout: TimeoutPolicy::Abort,
            }],
        };
        let mut session = SimSession::with_expect_results([Ok(false)]);
        let hooks = SimHooks::new(None);
        let mut variables = Variables::default();
        let cancelled = AtomicBool::new(false);

        let error = run(&script, &mut session, &hooks, &mut variables, &cancelled)
            .await
            .unwrap_err();

        assert_eq!(error, RunnerError("expect timed out".into()));
        assert_eq!(session.events, ["expect:literal:ready"]);
    }

    #[tokio::test]
    async fn continue_timeout_allows_following_send() {
        let script = parse("expect: ready on_timeout=continue\nsend: next").unwrap();
        let mut session = SimSession::with_expect_results([Ok(false)]);
        let hooks = SimHooks::new(None);
        let mut variables = Variables::default();
        let cancelled = AtomicBool::new(false);

        let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
            .await
            .unwrap();

        assert_eq!(session.events, ["expect:literal:ready", "send:next"]);
        assert_eq!(report.steps, vec![StepStatus::Completed; 2]);
    }

    #[tokio::test]
    async fn executor_returns_cancelled_before_running_a_step() {
        let script = Script {
            steps: vec![Step::Send("must-not-send".into())],
        };
        let mut session = SimSession::with_expect_results([]);
        let hooks = SimHooks::new(None);
        let mut variables = Variables::default();
        let cancelled = AtomicBool::new(true);

        let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
            .await
            .unwrap();

        assert_eq!(report.steps, vec![StepStatus::Cancelled]);
        assert!(session.events.is_empty());
    }

    #[tokio::test]
    async fn executor_keeps_secret_out_of_report_and_debug_events() {
        let secret = "super-secret-value";
        let script = Script {
            steps: vec![Step::Secret {
                name: "password".into(),
                prompt: "Password".into(),
            }],
        };
        let mut session = SimSession::with_expect_results([]);
        let hooks = SimHooks::new(Some(secret));
        let mut variables = Variables::default();
        let cancelled = AtomicBool::new(false);

        let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
            .await
            .unwrap();
        let report_debug = format!("{report:?}");
        let session_debug = format!("{:?}", session.events);
        let hooks_debug = format!("{:?}", hooks.events.lock().unwrap());

        assert_eq!(report.steps, vec![StepStatus::Completed]);
        assert!(!report_debug.contains(secret));
        assert!(!session_debug.contains(secret));
        assert!(!hooks_debug.contains(secret));
    }
}
