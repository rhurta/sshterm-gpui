use std::time::Duration;

use super::expr::{compile_regex_source, is_identifier, is_keyword};
use super::vars::declaration_name;
use super::{
    ExpectCapture, ExpectPattern, Expr, IfArm, RunnerError, Script, Step, TimeoutPolicy, parse_expr,
};
use crate::vault::scripts::ScriptVariable;

/// Parse line-oriented scripts. Expect accepts optional `timeout=Ns` and `on_timeout=abort|continue`.
pub fn parse(source: &str) -> Result<Script, RunnerError> {
    let mut current: Vec<Step> = Vec::new();
    let mut params: Vec<ScriptVariable> = Vec::new();
    let mut open: Vec<OpenBlock> = Vec::new();
    for (i, line) in source.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line_error = |message: &str| RunnerError(format!("line {}: {message}", i + 1));
        let (op, arg) = split_line(line).ok_or_else(|| line_error("expected operation:"))?;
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
                open.push(OpenBlock::If(OpenIf {
                    line: i + 1,
                    arms: Vec::new(),
                    pending: Some(condition),
                    in_else: false,
                    saved: std::mem::take(&mut current),
                }));
                continue;
            }
            "foreach" => {
                if open.len() >= MAX_BLOCK_DEPTH {
                    return Err(line_error("blocks are nested deeper than 8"));
                }
                let (index, var, source) = parse_foreach(arg).map_err(|m| line_error(&m))?;
                open.push(OpenBlock::ForEach {
                    line: i + 1,
                    index,
                    var,
                    source,
                    saved: std::mem::take(&mut current),
                });
                continue;
            }
            "elif" => {
                let condition = parse_condition(arg).map_err(|m| line_error(&m))?;
                let top = match open.last_mut() {
                    Some(OpenBlock::If(top)) => top,
                    Some(OpenBlock::ForEach { .. }) => {
                        return Err(line_error("elif inside foreach needs its own if"));
                    }
                    None => return Err(line_error("elif without a matching if")),
                };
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
                let top = match open.last_mut() {
                    Some(OpenBlock::If(top)) => top,
                    Some(OpenBlock::ForEach { .. }) => {
                        return Err(line_error("else inside foreach needs its own if"));
                    }
                    None => return Err(line_error("else without a matching if")),
                };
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
                match open
                    .pop()
                    .ok_or_else(|| line_error("end without a matching if or foreach"))?
                {
                    OpenBlock::If(mut top) => {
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
                    }
                    OpenBlock::ForEach {
                        index,
                        var,
                        source,
                        saved,
                        ..
                    } => {
                        let body = std::mem::replace(&mut current, saved);
                        current.push(Step::ForEach {
                            index,
                            var,
                            source,
                            body,
                        });
                    }
                }
                continue;
            }
            _ => {}
        }
        let step =
            match op.trim() {
                "send" => Step::Send(arg.into()),
                "send_raw" => Step::SendRaw(arg.into()),
                "expect" => {
                    let (pattern_text, options) = split_expect_options(arg);
                    let mut timeout = Duration::from_secs(10);
                    let mut on_timeout = TimeoutPolicy::Abort;
                    let mut capture = ExpectCapture::default();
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
                        } else if let Some(value) = option.strip_prefix("capture=") {
                            capture.before = Some(target_name(value).map_err(|m| line_error(&m))?);
                        } else if let Some(value) = option.strip_prefix("match=") {
                            capture.matched = Some(target_name(value).map_err(|m| line_error(&m))?);
                        } else if let Some(value) = option.strip_prefix("echo=") {
                            capture.keep_echo = match value {
                                "keep" => true,
                                "strip" => false,
                                _ => return Err(line_error("echo must be keep or strip")),
                            };
                        } else {
                            return Err(RunnerError(format!(
                                "line {}: invalid expect option",
                                i + 1
                            )));
                        }
                    }
                    Step::Expect {
                        pattern: parse_pattern(pattern_text).map_err(|m| line_error(&m))?,
                        timeout,
                        on_timeout,
                        capture,
                    }
                }
                "prompt" => {
                    let (pattern_text, options) = split_expect_options(arg);
                    if pattern_text.is_empty() {
                        return Err(line_error("missing prompt pattern"));
                    }
                    let mut timeout = None;
                    let mut settle = None;
                    for option in options {
                        if let Some(value) = option.strip_prefix("timeout=") {
                            timeout = Some(
                                parse_duration(value)
                                    .ok_or_else(|| line_error("invalid prompt timeout"))?,
                            );
                        } else if let Some(value) = option.strip_prefix("settle=") {
                            settle = Some(
                                parse_duration(value)
                                    .ok_or_else(|| line_error("invalid prompt settle"))?,
                            );
                        } else {
                            return Err(line_error("invalid prompt option"));
                        }
                    }
                    Step::Prompt {
                        pattern: parse_pattern(pattern_text).map_err(|m| line_error(&m))?,
                        timeout,
                        settle,
                    }
                }
                "capture" => {
                    let Some((name, command)) = arg.split_once('=') else {
                        return Err(line_error("expected name = command"));
                    };
                    let command = command.trim();
                    if command.is_empty() {
                        return Err(line_error("missing command"));
                    }
                    Step::Capture {
                        name: target_name(name.trim()).map_err(|m| line_error(&m))?,
                        command: command.to_string(),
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
                "width" => Step::Width(match arg {
                    "default" => None,
                    columns => Some(
                        columns
                            .parse::<u16>()
                            .ok()
                            .filter(|columns| (MIN_WIDTH..=MAX_WIDTH).contains(columns))
                            .ok_or_else(|| {
                                line_error(&format!(
                                    "width needs a number of columns from {MIN_WIDTH} to {MAX_WIDTH}, or default"
                                ))
                            })?,
                    ),
                }),
                "set" | "default" | "append" => {
                    let (name, expr) = parse_assignment(arg).map_err(|m| line_error(&m))?;
                    match op {
                        "set" => Step::Set { name, expr },
                        "default" => Step::Default { name, expr },
                        _ => Step::Append { name, expr },
                    }
                }
                "unset" => {
                    if !is_identifier(arg) || arg.starts_with('_') || is_keyword(arg) {
                        return Err(line_error("unset needs a variable name"));
                    }
                    Step::Unset(arg.into())
                }
                "break" | "continue" => {
                    if !arg.is_empty() {
                        return Err(line_error("break and continue take no arguments"));
                    }
                    if !open
                        .iter()
                        .any(|block| matches!(block, OpenBlock::ForEach { .. }))
                    {
                        return Err(line_error("break and continue only work inside foreach"));
                    }
                    if op == "break" {
                        Step::Break
                    } else {
                        Step::Continue
                    }
                }
                "return" | "exit" => {
                    if !arg.is_empty() {
                        return Err(line_error("return and exit take no arguments"));
                    }
                    if op == "return" {
                        Step::Return
                    } else {
                        Step::Exit
                    }
                }
                "fail" => Step::Fail(arg.into()),
                "log" => {
                    if arg.is_empty() {
                        return Err(line_error("missing log text"));
                    }
                    Step::Log(arg.into())
                }
                _ => return Err(RunnerError(format!("line {}: unknown operation", i + 1))),
            };
        current.push(step);
    }
    if let Some(unclosed) = open.last() {
        let (kind, line) = match unclosed {
            OpenBlock::If(block) => ("if", block.line),
            OpenBlock::ForEach { line, .. } => ("foreach", *line),
        };
        return Err(RunnerError(format!(
            "line {line}: {kind} block is never closed with end"
        )));
    }
    Ok(Script {
        steps: current,
        params,
    })
}

const MAX_BLOCK_DEPTH: usize = 8;

/// Columns `width:` accepts.
const MIN_WIDTH: u16 = 20;
const MAX_WIDTH: u16 = 2000;

/// Every operation a script line can start with.
pub(super) const OPERATIONS: &[&str] = &[
    "send", "send_raw", "expect", "sleep", "confirm", "secret", "run", "param", "default", "set",
    "unset", "append", "prompt", "capture", "width", "if", "elif", "else", "end", "foreach",
    "break", "continue", "return", "exit", "fail", "log",
];

/// Operations that open, continue, close or leave a block.
pub(super) fn is_control_operation(op: &str) -> bool {
    matches!(
        op,
        "if" | "elif"
            | "else"
            | "end"
            | "foreach"
            | "break"
            | "continue"
            | "return"
            | "exit"
            | "fail"
    )
}

/// Operations that may be written without the colon because they take no argument.
fn is_bare_operation(line: &str) -> bool {
    matches!(
        line,
        "else" | "end" | "break" | "continue" | "return" | "exit"
    )
}

/// Splits a trimmed script line into its operation and argument.
pub(super) fn split_line(line: &str) -> Option<(&str, &str)> {
    match line.split_once(':') {
        Some((op, arg)) => Some((op.trim(), arg.trim())),
        None if is_bare_operation(line) => Some((line, "")),
        None => None,
    }
}

/// True when some line starts with a script operation (`send: ...`, `end`, ...).
/// Plain command text, such as `show version`, does not.
pub fn looks_like_script(source: &str) -> bool {
    source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(split_line)
        .any(|(op, _)| OPERATIONS.contains(&op))
}

/// Variable name that a script may write to (`capture=`, `match=`, `capture:`).
fn target_name(name: &str) -> Result<String, String> {
    if !is_identifier(name) {
        return Err(format!("invalid variable name: {name}"));
    }
    check_not_reserved(name)?;
    Ok(name.to_string())
}

/// Names starting with `_` belong to the runner and expression keywords cannot
/// be referenced, so neither can be written by a script.
fn check_not_reserved(name: &str) -> Result<(), String> {
    if name.starts_with('_') {
        return Err("variable names starting with _ are reserved".into());
    }
    if is_keyword(name) {
        return Err(format!("{name} is a reserved word"));
    }
    Ok(())
}

/// Parses `[index,] item in list` for `foreach`.
fn parse_foreach(arg: &str) -> Result<(Option<String>, String, Expr), String> {
    let Some(at) = arg.find(" in ") else {
        return Err("expected [index,] item in list".into());
    };
    let names: Vec<&str> = arg[..at].split(',').map(str::trim).collect();
    let source = arg[at + 4..].trim();
    if names.len() > 2 {
        return Err("foreach takes at most an index and an item name".into());
    }
    for name in &names {
        if name.is_empty() {
            return Err("missing variable name".into());
        }
        if !is_identifier(name) {
            return Err(format!("invalid variable name: {name}"));
        }
        check_not_reserved(name)?;
    }
    if names.len() == 2 && names[0] == names[1] {
        return Err("the index and the item need different names".into());
    }
    if source.is_empty() {
        return Err("missing list".into());
    }
    let (index, var) = match names.as_slice() {
        [item] => (None, (*item).to_string()),
        [index, item] => (Some((*index).to_string()), (*item).to_string()),
        _ => return Err("expected [index,] item in list".into()),
    };
    Ok((index, var, parse_expr(source)?))
}

/// Pattern syntax shared by `expect` and `prompt`: quotes force literal text,
/// `/expr/flags` is a regex and anything else is literal.
pub(super) fn parse_pattern(text: &str) -> Result<ExpectPattern, String> {
    let quoted = is_quoted(text);
    let text = unquote(text);
    match split_regex_literal(text) {
        Some((expr, flags)) if !quoted => compile_regex_source(expr, flags)
            .map(ExpectPattern::Regex)
            .map_err(|_| "invalid expect regex".to_string()),
        _ => Ok(ExpectPattern::Literal(text.into())),
    }
}

/// A block whose `end` has not been seen yet.
enum OpenBlock {
    If(OpenIf),
    ForEach {
        line: usize,
        index: Option<String>,
        var: String,
        source: Expr,
        /// Steps collected before the block opened.
        saved: Vec<Step>,
    },
}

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
    check_not_reserved(name)?;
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
    check_not_reserved(name)?;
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

pub(super) fn split_expect_options(arg: &str) -> (&str, Vec<&str>) {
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
        let flags_len = tail
            .bytes()
            .take_while(|b| matches!(b, b'i' | b'm' | b's'))
            .count();
        let after_flags = &tail[flags_len..];
        if after_flags.is_empty() || after_flags.chars().next().is_some_and(char::is_whitespace) {
            closing = Some(i + 1 + flags_len);
        }
    }
    closing
}

/// `/expr/flags` with flags in `i`, `m`, `s` is a regex; anything else is literal text.
fn split_regex_literal(text: &str) -> Option<(&str, &str)> {
    if !text.starts_with('/') {
        return None;
    }
    let end = text.rfind('/').filter(|&end| end > 0)?;
    let flags = &text[end + 1..];
    flags
        .bytes()
        .all(|b| matches!(b, b'i' | b'm' | b's'))
        .then(|| (&text[1..end], flags))
}

fn is_expect_option_token(token: &str) -> bool {
    token
        .split_once('=')
        .is_some_and(|(key, _)| !key.is_empty())
}

fn option_tokens(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}
