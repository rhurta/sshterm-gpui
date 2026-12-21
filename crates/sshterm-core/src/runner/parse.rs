use std::time::Duration;

use regex::Regex;

use super::{ExpectPattern, RunnerError, Script, Step, TimeoutPolicy};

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
