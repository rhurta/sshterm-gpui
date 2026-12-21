use std::time::Duration;

use regex::Regex;

use super::expr::is_identifier;
use super::vars::declaration_name;
use super::{ExpectPattern, Expr, IfArm, RunnerError, Script, Step, TimeoutPolicy, parse_expr};
use crate::vault::scripts::ScriptVariable;

/// Parse line-oriented scripts. Expect accepts optional `timeout=Ns` and `on_timeout=abort|continue`.
pub fn parse(source: &str) -> Result<Script, RunnerError> {
    let mut current: Vec<Step> = Vec::new();
    let mut params: Vec<ScriptVariable> = Vec::new();
    let mut open: Vec<OpenIf> = Vec::new();
    for (i, line) in source.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line_error = |message: &str| RunnerError(format!("line {}: {message}", i + 1));
        let (op, arg) = match line.split_once(':') {
            Some((op, arg)) => (op.trim(), arg.trim()),
            None if matches!(line, "else" | "end") => (line, ""),
            None => return Err(line_error("expected operation:")),
        };
        match op {
            "param" => {
                if !open.is_empty() {
                    return Err(line_error("param must be declared outside blocks"));
                }
                let declaration = parse_param(arg).map_err(|m| line_error(&m))?;
                if params
                    .iter()
                    .any(|p| declaration_name(p) == declaration_name(&declaration))
                {
                    return Err(line_error("duplicate param"));
                }
                params.push(declaration);
                continue;
            }
            "if" => {
                if open.len() >= MAX_BLOCK_DEPTH {
                    return Err(line_error("blocks are nested deeper than 8"));
                }
                let condition = parse_condition(arg).map_err(|m| line_error(&m))?;
                open.push(OpenIf {
                    line: i + 1,
                    arms: Vec::new(),
                    pending: Some(condition),
                    in_else: false,
                    saved: std::mem::take(&mut current),
                });
                continue;
            }
            "elif" => {
                let condition = parse_condition(arg).map_err(|m| line_error(&m))?;
                let top = open
                    .last_mut()
                    .ok_or_else(|| line_error("elif without a matching if"))?;
                if top.in_else {
                    return Err(line_error("elif after else"));
                }
                let previous = top
                    .pending
                    .replace(condition)
                    .ok_or_else(|| line_error("internal parser state"))?;
                top.arms.push(IfArm {
                    condition: previous,
                    body: std::mem::take(&mut current),
                });
                continue;
            }
            "else" => {
                if !arg.is_empty() {
                    return Err(line_error("else takes no arguments"));
                }
                let top = open
                    .last_mut()
                    .ok_or_else(|| line_error("else without a matching if"))?;
                if top.in_else {
                    return Err(line_error("duplicate else"));
                }
                let previous = top
                    .pending
                    .take()
                    .ok_or_else(|| line_error("internal parser state"))?;
                top.arms.push(IfArm {
                    condition: previous,
                    body: std::mem::take(&mut current),
                });
                top.in_else = true;
                continue;
            }
            "end" => {
                if !arg.is_empty() {
                    return Err(line_error("end takes no arguments"));
                }
                let mut top = open
                    .pop()
                    .ok_or_else(|| line_error("end without a matching if"))?;
                let body = std::mem::replace(&mut current, std::mem::take(&mut top.saved));
                let otherwise = if top.in_else {
                    Some(body)
                } else {
                    let condition = top
                        .pending
                        .take()
                        .ok_or_else(|| line_error("internal parser state"))?;
                    top.arms.push(IfArm { condition, body });
                    None
                };
                current.push(Step::If {
                    arms: top.arms,
                    otherwise,
                });
                continue;
            }
            _ => {}
        }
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
                "set" | "default" | "append" => {
                    let (name, expr) = parse_assignment(arg).map_err(|m| line_error(&m))?;
                    match op {
                        "set" => Step::Set { name, expr },
                        "default" => Step::Default { name, expr },
                        _ => Step::Append { name, expr },
                    }
                }
                "unset" => {
                    if !is_identifier(arg) || arg.starts_with('_') {
                        return Err(line_error("unset needs a variable name"));
                    }
                    Step::Unset(arg.into())
                }
                _ => return Err(RunnerError(format!("line {}: unknown operation", i + 1))),
            };
        current.push(step);
    }
    if let Some(unclosed) = open.last() {
        return Err(RunnerError(format!(
            "line {}: if block is never closed with end",
            unclosed.line
        )));
    }
    Ok(Script {
        steps: current,
        params,
    })
}

const MAX_BLOCK_DEPTH: usize = 8;

/// An `if` block whose `end` has not been seen yet.
struct OpenIf {
    line: usize,
    arms: Vec<IfArm>,
    /// Condition of the arm being collected; `None` once `else` was seen.
    pending: Option<Expr>,
    in_else: bool,
    /// Steps collected before the block opened.
    saved: Vec<Step>,
}

fn parse_condition(arg: &str) -> Result<Expr, String> {
    if arg.is_empty() {
        return Err("missing condition".into());
    }
    parse_expr(arg)
}

/// Parses `name = expression` for `set`, `default` and `append`.
fn parse_assignment(arg: &str) -> Result<(String, Expr), String> {
    let Some(eq) = arg.find('=') else {
        return Err("expected name = expression".into());
    };
    let name = arg[..eq].trim();
    if name.is_empty() {
        return Err("missing variable name".into());
    }
    if !is_identifier(name) {
        return Err(format!("invalid variable name: {name}"));
    }
    if name.starts_with('_') {
        return Err("variable names starting with _ are reserved".into());
    }
    let rest = arg[eq + 1..].trim();
    if rest.starts_with('=') {
        return Err("expected name = expression".into());
    }
    Ok((name.to_string(), parse_expr(rest)?))
}

/// Splits on whitespace, honouring single and double quotes (quotes are removed).
fn split_quoted(arg: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    for c in arg.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_token = true;
            }
            None if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(c);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".into());
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Parses `param: name [default=v] [choices=a,b,c] [secret] [required] [label='T']`.
fn parse_param(arg: &str) -> Result<ScriptVariable, String> {
    let tokens = split_quoted(arg)?;
    let Some((name, options)) = tokens.split_first() else {
        return Err("missing variable name".into());
    };
    if !is_identifier(name) {
        return Err(format!("invalid variable name: {name}"));
    }
    if name.starts_with('_') {
        return Err("variable names starting with _ are reserved".into());
    }
    let mut default: Option<String> = None;
    let mut choices: Option<Vec<String>> = None;
    let mut label = String::new();
    let mut secret = false;
    let mut required = false;
    for option in options {
        if option == "secret" {
            secret = true;
        } else if option == "required" {
            required = true;
        } else if let Some((key, value)) = option.split_once('=') {
            match key {
                "default" => default = Some(value.to_string()),
                "label" => label = value.to_string(),
                "choices" => {
                    choices = Some(
                        value
                            .split(',')
                            .map(|choice| choice.trim().to_string())
                            .collect(),
                    );
                }
                _ => return Err(format!("unknown param option: {key}")),
            }
        } else {
            return Err(format!("unknown param option: {option}"));
        }
    }
    if secret {
        if choices.is_some() || default.is_some() {
            return Err("a secret param cannot have choices or a default".into());
        }
        return Ok(ScriptVariable::Secret {
            name: name.clone(),
            label,
            required,
        });
    }
    let default = default.unwrap_or_default();
    match choices {
        Some(choices) => {
            let mut unique = std::collections::HashSet::new();
            if choices.iter().any(|c| c.is_empty() || !unique.insert(c)) {
                return Err("choices must be unique and not empty".into());
            }
            if !default.is_empty() && !choices.contains(&default) {
                return Err("the default must be one of the choices".into());
            }
            Ok(ScriptVariable::Choice {
                name: name.clone(),
                label,
                required,
                choices,
                default,
            })
        }
        None => Ok(ScriptVariable::Text {
            name: name.clone(),
            label,
            required,
            default,
        }),
    }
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
