//! Syntax highlighting for the script editor.
//!
//! `highlight` is lenient: it never fails, it marks what it does not
//! understand as `Error` and the spans never overlap, so an editor can paint
//! them as they are. Offsets are UTF-8 byte offsets into the source.

use super::funcs::signature;
use super::parse::{OPERATIONS, is_control_operation, split_expect_options, split_line};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Comment,
    /// `send`, `set`, `capture`...
    Operation,
    /// `if`, `foreach`, `end`, `break`, `fail`...
    Control,
    /// A variable name.
    Name,
    /// A `{{variable}}` reference.
    Template,
    String,
    Number,
    Regex,
    /// `==`, `and`, `contains`, `in`...
    Operator,
    Function,
    /// `timeout=`, `capture=`, `secret`, `required`...
    Option,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

pub fn highlight(source: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for raw in source.split_inclusive('\n') {
        highlight_line(raw.trim_end_matches(['\n', '\r']), offset, &mut spans);
        offset += raw.len();
    }
    spans
}

fn push(out: &mut Vec<Span>, start: usize, end: usize, kind: TokenKind) {
    if end > start {
        out.push(Span { start, end, kind });
    }
}

/// Offset of `part` inside `whole`; `part` must be a slice of `whole`.
fn offset_in(whole: &str, part: &str) -> usize {
    part.as_ptr() as usize - whole.as_ptr() as usize
}

fn highlight_line(line: &str, base: usize, out: &mut Vec<Span>) {
    let body = line.trim();
    if body.is_empty() {
        return;
    }
    let start = base + offset_in(line, body);
    if body.starts_with('#') {
        push(out, start, start + body.len(), TokenKind::Comment);
        return;
    }
    let Some((op, arg)) = split_line(body) else {
        push(out, start, start + body.len(), TokenKind::Error);
        return;
    };
    let op_start = start + offset_in(body, op);
    let known = OPERATIONS.contains(&op);
    let kind = if !known {
        TokenKind::Error
    } else if is_control_operation(op) {
        TokenKind::Control
    } else {
        TokenKind::Operation
    };
    push(out, op_start, op_start + op.len(), kind);
    if !known || arg.is_empty() {
        return;
    }
    let arg_start = start + offset_in(body, arg);
    match op {
        "send" | "send_raw" | "confirm" | "log" | "fail" => templates(arg, arg_start, out),
        "secret" => {
            let name_end = arg.find(char::is_whitespace).unwrap_or(arg.len());
            push(out, arg_start, arg_start + name_end, TokenKind::Name);
            templates(&arg[name_end..], arg_start + name_end, out);
        }
        "run" => push(out, arg_start, arg_start + arg.len(), TokenKind::String),
        "sleep" | "width" => push(out, arg_start, arg_start + arg.len(), TokenKind::Number),
        "expect" | "prompt" => pattern_and_options(arg, arg_start, out),
        "capture" => match arg.split_once('=') {
            Some((name, command)) => {
                let name = name.trim_end();
                push(out, arg_start, arg_start + name.len(), TokenKind::Name);
                let command_start = arg_start + arg.len() - command.len();
                templates(command, command_start, out);
            }
            None => push(out, arg_start, arg_start + arg.len(), TokenKind::Name),
        },
        "param" => param_tokens(arg, arg_start, out),
        "set" | "default" | "append" => match arg.split_once('=') {
            Some((name, expr)) => {
                let name = name.trim_end();
                push(out, arg_start, arg_start + name.len(), TokenKind::Name);
                expression(expr, arg_start + arg.len() - expr.len(), out);
            }
            None => expression(arg, arg_start, out),
        },
        "unset" => push(out, arg_start, arg_start + arg.len(), TokenKind::Name),
        "if" | "elif" => expression(arg, arg_start, out),
        "foreach" => match arg.find(" in ") {
            Some(at) => {
                let names = &arg[..at];
                let mut position = 0;
                for part in names.split(',') {
                    let trimmed = part.trim();
                    let lead = part.len() - part.trim_start().len();
                    push(
                        out,
                        arg_start + position + lead,
                        arg_start + position + lead + trimmed.len(),
                        TokenKind::Name,
                    );
                    position += part.len() + 1;
                }
                push(
                    out,
                    arg_start + at + 1,
                    arg_start + at + 3,
                    TokenKind::Operator,
                );
                let source = &arg[at + 4..];
                expression(source, arg_start + arg.len() - source.len(), out);
            }
            None => expression(arg, arg_start, out),
        },
        _ => {}
    }
}

/// Marks the `{{name}}` references of a template.
fn templates(text: &str, base: usize, out: &mut Vec<Span>) {
    let mut cursor = 0;
    while let Some(found) = text[cursor..].find("{{") {
        let open = cursor + found;
        if text[..open].ends_with('\\') {
            cursor = open + 2;
            continue;
        }
        let Some(close) = text[open + 2..].find("}}") else {
            break;
        };
        let end = open + 2 + close + 2;
        push(out, base + open, base + end, TokenKind::Template);
        cursor = end;
    }
}

/// A quoted string, split so that its `{{name}}` references keep their own colour.
fn string_with_templates(text: &str, base: usize, out: &mut Vec<Span>) {
    let mut inner = Vec::new();
    templates(text, 0, &mut inner);
    let mut cursor = 0;
    for span in inner {
        push(out, base + cursor, base + span.start, TokenKind::String);
        push(out, base + span.start, base + span.end, TokenKind::Template);
        cursor = span.end;
    }
    push(out, base + cursor, base + text.len(), TokenKind::String);
}

fn is_duration(value: &str) -> bool {
    let digits = value.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && value.len() > digits.len()
}

fn pattern_and_options(arg: &str, base: usize, out: &mut Vec<Span>) {
    let (pattern, options) = split_expect_options(arg);
    let pattern_start = base + offset_in(arg, pattern);
    if pattern.starts_with('\'') || pattern.starts_with('"') {
        string_with_templates(pattern, pattern_start, out);
    } else if pattern.starts_with('/')
        && pattern.len() > 1
        && pattern.rfind('/').is_some_and(|i| i > 0)
    {
        push(
            out,
            pattern_start,
            pattern_start + pattern.len(),
            TokenKind::Regex,
        );
    } else {
        templates(pattern, pattern_start, out);
    }
    for option in options {
        let start = base + offset_in(arg, option);
        match option.split_once('=') {
            Some((key, value)) => {
                push(out, start, start + key.len() + 1, TokenKind::Option);
                if is_duration(value) {
                    push(
                        out,
                        start + key.len() + 1,
                        start + option.len(),
                        TokenKind::Number,
                    );
                }
            }
            None => push(out, start, start + option.len(), TokenKind::Error),
        }
    }
}

fn param_tokens(arg: &str, base: usize, out: &mut Vec<Span>) {
    let mut position = 0;
    let mut first = true;
    let bytes = arg.as_bytes();
    while position < bytes.len() {
        if bytes[position].is_ascii_whitespace() {
            position += 1;
            continue;
        }
        let start = position;
        let mut quote: Option<u8> = None;
        let mut equals = None;
        while position < bytes.len() {
            let byte = bytes[position];
            match quote {
                Some(q) if byte == q => quote = None,
                Some(_) => {}
                None if byte == b'\'' || byte == b'"' => quote = Some(byte),
                None if byte.is_ascii_whitespace() => break,
                None if byte == b'=' && equals.is_none() => equals = Some(position),
                None => {}
            }
            position += 1;
        }
        let token_start = base + start;
        if first {
            push(out, token_start, base + position, TokenKind::Name);
            first = false;
        } else if let Some(eq) = equals {
            push(out, token_start, base + eq + 1, TokenKind::Option);
            let value = &arg[eq + 1..position];
            if value.starts_with('\'') || value.starts_with('"') {
                push(out, base + eq + 1, base + position, TokenKind::String);
            }
        } else {
            push(out, token_start, base + position, TokenKind::Option);
        }
    }
}

/// Lenient lexer for the expression language.
fn expression(text: &str, base: usize, out: &mut Vec<Span>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'\'' || c == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != c {
                if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&c) {
                    i += 1;
                }
                i += 1;
            }
            let end = (i + 1).min(bytes.len());
            string_with_templates(&text[start..end], base + start, out);
            i = end;
        } else if c == b'/' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'/' {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            push(out, base + start, base + i, TokenKind::Regex);
        } else if c.is_ascii_digit()
            || (c == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            push(out, base + start, base + i, TokenKind::Number);
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &text[start..i];
            let calls = text[i..].trim_start().starts_with('(');
            let kind = if super::expr::is_keyword(word) {
                TokenKind::Operator
            } else if calls && signature(word).is_some() {
                TokenKind::Function
            } else if calls {
                TokenKind::Error
            } else {
                TokenKind::Name
            };
            push(out, base + start, base + i, kind);
        } else if matches!(c, b'=' | b'!' | b'<' | b'>') {
            let start = i;
            i += 1;
            if bytes.get(i) == Some(&b'=') {
                i += 1;
            }
            let kind = if &text[start..i] == "=" || &text[start..i] == "!" {
                TokenKind::Error
            } else {
                TokenKind::Operator
            };
            push(out, base + start, base + i, kind);
        } else {
            // Brackets, parentheses and commas stay plain; anything else is unknown.
            let char_len = text[i..].chars().next().map_or(1, char::len_utf8);
            if !matches!(c, b'(' | b')' | b'[' | b']' | b',') {
                push(out, base + i, base + i + char_len, TokenKind::Error);
            }
            i += char_len;
        }
    }
}
