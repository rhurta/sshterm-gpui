//! Built-in functions available in expressions (a closed set).

use regex::{Captures, NoExpand, Regex};

use super::RunnerError;
use super::value::Value;

const MAX_RANGE: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArgKind {
    Text,
    List,
    /// Must be written as a `/regex/` literal.
    Regex,
}

pub(super) enum Arg<'a> {
    Value(Value),
    Regex(&'a str),
}

pub(super) fn signature(name: &str) -> Option<&'static [ArgKind]> {
    use ArgKind::{List, Regex, Text};
    Some(match name {
        "lines" | "trim" | "upper" | "lower" | "shq" => &[Text],
        "split" | "range" => &[Text, Text],
        "replace" => &[Text, Regex, Text],
        "match" | "findall" => &[Text, Regex],
        "filter" | "exclude" => &[List, Regex],
        "count" | "first" | "last" => &[List],
        "join" => &[List, Text],
        _ => return None,
    })
}

fn error(message: impl Into<String>) -> RunnerError {
    RunnerError(message.into())
}

fn text<'a>(name: &str, args: &'a [Arg], index: usize) -> Result<&'a str, RunnerError> {
    match args.get(index) {
        Some(Arg::Value(Value::Text(text))) => Ok(text),
        _ => Err(error(format!(
            "{name} needs a text in argument {}",
            index + 1
        ))),
    }
}

fn list<'a>(name: &str, args: &'a [Arg], index: usize) -> Result<&'a [String], RunnerError> {
    match args.get(index) {
        Some(Arg::Value(Value::List(items))) => Ok(items),
        _ => Err(error(format!(
            "{name} needs a list in argument {}",
            index + 1
        ))),
    }
}

fn regex(name: &str, args: &[Arg], index: usize) -> Result<Regex, RunnerError> {
    match args.get(index) {
        Some(Arg::Regex(source)) => {
            Regex::new(source).map_err(|_| error(format!("{name} has an invalid regex")))
        }
        _ => Err(error(format!(
            "{name} needs a /regex/ literal in argument {}",
            index + 1
        ))),
    }
}

/// First capture group when the regex has groups, otherwise the whole match.
fn extract(regex: &Regex, captures: &Captures) -> String {
    let index = usize::from(regex.captures_len() > 1);
    captures
        .get(index)
        .map_or_else(String::new, |m| m.as_str().to_string())
}

fn integer(name: &str, text: &str) -> Result<i64, RunnerError> {
    text.trim()
        .parse()
        .map_err(|_| error(format!("{name} needs integers")))
}

pub(super) fn call(name: &str, args: &[Arg]) -> Result<Value, RunnerError> {
    Ok(match name {
        "lines" => Value::List(
            text(name, args, 0)?
                .split('\n')
                .map(|line| line.trim_end_matches('\r'))
                .filter(|line| !line.is_empty())
                .map(String::from)
                .collect(),
        ),
        "split" => {
            let separator = text(name, args, 1)?;
            if separator.is_empty() {
                return Err(error("split needs a non-empty separator"));
            }
            Value::List(
                text(name, args, 0)?
                    .split(separator)
                    .map(String::from)
                    .collect(),
            )
        }
        "trim" => Value::Text(text(name, args, 0)?.trim().to_string()),
        "upper" => Value::Text(text(name, args, 0)?.to_uppercase()),
        "lower" => Value::Text(text(name, args, 0)?.to_lowercase()),
        "shq" => Value::Text(format!("'{}'", text(name, args, 0)?.replace('\'', "'\\''"))),
        "replace" => {
            let re = regex(name, args, 1)?;
            let replacement = text(name, args, 2)?;
            Value::Text(
                re.replace_all(text(name, args, 0)?, NoExpand(replacement))
                    .into_owned(),
            )
        }
        "match" => {
            let re = regex(name, args, 1)?;
            Value::Text(
                re.captures(text(name, args, 0)?)
                    .map(|captures| extract(&re, &captures))
                    .unwrap_or_default(),
            )
        }
        "findall" => {
            let re = regex(name, args, 1)?;
            Value::List(
                re.captures_iter(text(name, args, 0)?)
                    .map(|captures| extract(&re, &captures))
                    .collect(),
            )
        }
        "filter" | "exclude" => {
            let re = regex(name, args, 1)?;
            let keep = name == "filter";
            Value::List(
                list(name, args, 0)?
                    .iter()
                    .filter(|item| re.is_match(item) == keep)
                    .cloned()
                    .collect(),
            )
        }
        "count" => Value::Text(list(name, args, 0)?.len().to_string()),
        "first" => Value::Text(list(name, args, 0)?.first().cloned().unwrap_or_default()),
        "last" => Value::Text(list(name, args, 0)?.last().cloned().unwrap_or_default()),
        "join" => Value::Text(list(name, args, 0)?.join(text(name, args, 1)?)),
        "range" => {
            let from = integer(name, text(name, args, 0)?)?;
            let to = integer(name, text(name, args, 1)?)?;
            if to >= from && to - from >= MAX_RANGE {
                return Err(error("range is too large"));
            }
            Value::List((from..=to).map(|n| n.to_string()).collect())
        }
        _ => return Err(error(format!("unknown function: {name}"))),
    })
}
