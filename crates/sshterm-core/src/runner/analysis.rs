//! Static checks for the script editor.
//!
//! `analyze` reports what can be known without running the script: syntax
//! errors (the first one, as the parser stops there) and, when the syntax is
//! right, mistakes that would fail at run time or that are probably typos.
//! Reading a variable that is not declared or assigned earlier is only a
//! warning, because the connection or the host may provide it.

use std::collections::{HashMap, HashSet};
use std::fmt;

use super::parse::{parse, split_expect_options, split_line};
use super::parse_expr;
use super::vars::template_refs;
use crate::vault::scripts::ScriptVariable;

/// Variables the host always provides to a script.
pub const PREDEFINED_VARIABLES: &[&str] = &[
    "host", "port", "user", "name", "folder", "date", "time", "datetime",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// 1-based line number.
    pub line: usize,
    pub severity: Severity,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// What the editor knows beyond the script text.
#[derive(Clone, Debug, Default)]
pub struct AnalysisContext {
    /// Inputs declared as script metadata (the `param:` lines are found in the text).
    pub declared: Vec<ScriptVariable>,
    /// Names the connection or the host provide at run time, besides the predefined ones.
    pub external: Vec<String>,
    /// Saved scripts that `run:` can call; `None` when the library is not known.
    pub library: Option<Vec<String>>,
    /// The host seeds `_prompt` before the run.
    pub prompt_seeded: bool,
}

fn declaration(variable: &ScriptVariable) -> (&str, bool) {
    match variable {
        ScriptVariable::Text { name, .. } | ScriptVariable::Choice { name, .. } => (name, false),
        ScriptVariable::Secret { name, .. } => (name, true),
    }
}

fn from_parse_error(error: &super::RunnerError) -> Diagnostic {
    let text = error.0.as_str();
    let parsed = text
        .strip_prefix("line ")
        .and_then(|rest| rest.split_once(": "))
        .and_then(|(number, message)| Some((number.parse::<usize>().ok()?, message)));
    match parsed {
        Some((line, message)) => Diagnostic {
            line,
            severity: Severity::Error,
            message: message.to_string(),
        },
        None => Diagnostic {
            line: 1,
            severity: Severity::Error,
            message: text.to_string(),
        },
    }
}

pub fn analyze(source: &str, context: &AnalysisContext) -> Vec<Diagnostic> {
    let script = match parse(source) {
        Ok(script) => script,
        Err(error) => return vec![from_parse_error(&error)],
    };
    let mut walker = Walker::new(context);
    for variable in &script.params {
        let (name, secret) = declaration(variable);
        walker.declare(name, secret);
    }
    for (index, raw) in source.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((op, arg)) = split_line(line) {
            walker.line(index + 1, op, arg);
        }
    }
    walker.finish()
}

struct Block {
    /// Loop variables to forget at `end`, with whether they existed before.
    loop_vars: Vec<(String, bool)>,
}

struct Walker<'a> {
    context: &'a AnalysisContext,
    defined: HashSet<String>,
    secrets: HashSet<String>,
    warned: HashSet<String>,
    referenced: HashSet<String>,
    params: HashMap<String, usize>,
    library: Option<HashSet<&'a str>>,
    blocks: Vec<Block>,
    /// One flag per nesting level: the previous step ended that level's flow.
    dead: Vec<bool>,
    prompt_seen: bool,
    matched_set: bool,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> Walker<'a> {
    fn new(context: &'a AnalysisContext) -> Self {
        let mut walker = Walker {
            context,
            defined: PREDEFINED_VARIABLES.iter().map(|n| n.to_string()).collect(),
            secrets: HashSet::new(),
            warned: HashSet::new(),
            referenced: HashSet::new(),
            params: HashMap::new(),
            library: context
                .library
                .as_ref()
                .map(|names| names.iter().map(String::as_str).collect()),
            blocks: Vec::new(),
            dead: vec![false],
            prompt_seen: false,
            matched_set: false,
            diagnostics: Vec::new(),
        };
        for variable in &context.declared {
            let (name, secret) = declaration(variable);
            walker.declare(name, secret);
        }
        walker.defined.extend(context.external.iter().cloned());
        walker
    }

    fn declare(&mut self, name: &str, secret: bool) {
        self.defined.insert(name.to_string());
        if secret {
            self.secrets.insert(name.to_string());
        }
    }

    fn report(&mut self, line: usize, severity: Severity, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            line,
            severity,
            message: message.into(),
        });
    }

    fn read(&mut self, line: usize, name: &str, has_default: bool) {
        self.referenced.insert(name.to_string());
        if has_default {
            return;
        }
        let problem = match name {
            "_matched" | "_match" if !self.matched_set => {
                Some(format!("{name} is only set after an expect or capture"))
            }
            "_prompt" if !self.prompt_seen && !self.context.prompt_seeded => {
                Some("_prompt is only set after prompt:".to_string())
            }
            "_matched" | "_match" | "_prompt" => None,
            _ if self.defined.contains(name) => None,
            _ => Some(format!(
                "variable {name} is not declared or assigned before this line; it has to come from the connection"
            )),
        };
        if let Some(message) = problem {
            if self.warned.insert(name.to_string()) {
                self.report(line, Severity::Warning, message);
            }
        }
    }

    fn read_template(&mut self, line: usize, text: &str, secrets_allowed: bool) {
        for (name, has_default) in template_refs(text) {
            if self.secrets.contains(&name) && !secrets_allowed {
                self.report(
                    line,
                    Severity::Error,
                    format!("secret variable {name} can only be used by send and send_raw"),
                );
            }
            self.read(line, &name, has_default);
        }
    }

    fn read_expression(&mut self, line: usize, source: &str) {
        let Ok(expr) = parse_expr(source) else {
            return;
        };
        let mut names = Vec::new();
        expr.references(&mut names);
        for name in names {
            if self.secrets.contains(&name) {
                self.report(
                    line,
                    Severity::Error,
                    format!("secret variable {name} cannot be used in an expression"),
                );
            }
            self.read(line, &name, false);
        }
    }

    fn assign(&mut self, line: usize, name: &str) {
        if PREDEFINED_VARIABLES.contains(&name) {
            self.report(
                line,
                Severity::Error,
                format!("cannot assign predefined variable: {name}"),
            );
        } else if self.secrets.contains(name) {
            self.report(
                line,
                Severity::Error,
                format!("cannot assign secret variable: {name}"),
            );
        }
        self.defined.insert(name.to_string());
    }

    fn open_block(&mut self, loop_vars: Vec<String>) {
        let loop_vars = loop_vars
            .into_iter()
            .map(|name| {
                let existed = self.defined.contains(&name);
                self.defined.insert(name.clone());
                (name, existed)
            })
            .collect();
        self.blocks.push(Block { loop_vars });
        self.dead.push(false);
    }

    fn close_block(&mut self) {
        if let Some(block) = self.blocks.pop() {
            for (name, existed) in block.loop_vars {
                if !existed {
                    self.defined.remove(&name);
                }
            }
        }
        self.dead.pop();
    }

    fn line(&mut self, line: usize, op: &str, arg: &str) {
        let depth = self.blocks.len();
        if self.dead[depth] && !matches!(op, "elif" | "else" | "end") {
            self.report(
                line,
                Severity::Warning,
                "this step can never run: the previous step ends the flow",
            );
            self.dead[depth] = false;
        }
        match op {
            "send" | "send_raw" => self.read_template(line, arg, true),
            "confirm" | "log" | "fail" => self.read_template(line, arg, false),
            "secret" => {
                let (name, prompt) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
                self.read_template(line, prompt, false);
                self.declare(name, true);
            }
            "run" => {
                if let Some(library) = &self.library {
                    if !library.contains(arg) {
                        self.report(line, Severity::Warning, format!("unknown script: {arg}"));
                    }
                }
            }
            "expect" | "prompt" => {
                let (pattern, options) = split_expect_options(arg);
                self.read_template(line, pattern, false);
                if op == "prompt" {
                    self.prompt_seen = true;
                } else {
                    self.matched_set = true;
                    for option in options {
                        let target = option
                            .strip_prefix("capture=")
                            .or_else(|| option.strip_prefix("match="));
                        if let Some(name) = target {
                            self.assign(line, name);
                        }
                    }
                }
            }
            "capture" => {
                if let Some((name, command)) = arg.split_once('=') {
                    self.read_template(line, command, false);
                    if !self.prompt_seen && !self.context.prompt_seeded {
                        self.report(
                            line,
                            Severity::Warning,
                            "capture needs a prompt: add prompt: before it",
                        );
                    }
                    self.assign(line, name.trim());
                    self.matched_set = true;
                }
            }
            "set" | "default" | "append" => {
                if let Some((name, expr)) = arg.split_once('=') {
                    self.read_expression(line, expr);
                    self.assign(line, name.trim());
                }
            }
            "unset" => {
                if PREDEFINED_VARIABLES.contains(&arg) || self.secrets.contains(arg) {
                    self.report(
                        line,
                        Severity::Error,
                        format!("cannot unset a predefined or secret variable: {arg}"),
                    );
                } else {
                    self.defined.remove(arg);
                }
            }
            "param" => {
                if let Some(name) = arg.split_whitespace().next() {
                    self.params.insert(name.to_string(), line);
                }
            }
            "if" => {
                self.read_expression(line, arg);
                self.open_block(Vec::new());
            }
            "elif" => {
                self.read_expression(line, arg);
                self.dead[depth] = false;
            }
            "else" => self.dead[depth] = false,
            "foreach" => {
                let (names, source) = arg.split_once(" in ").unwrap_or(("", arg));
                self.read_expression(line, source);
                let loop_vars = names
                    .split(',')
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>();
                for name in &loop_vars {
                    if PREDEFINED_VARIABLES.contains(&name.as_str()) {
                        self.report(
                            line,
                            Severity::Error,
                            format!("cannot assign predefined variable: {name}"),
                        );
                    }
                }
                self.open_block(loop_vars);
            }
            "end" => self.close_block(),
            _ => {}
        }
        if matches!(op, "return" | "exit" | "fail" | "break" | "continue") {
            let depth = self.blocks.len();
            self.dead[depth] = true;
        }
    }

    fn finish(mut self) -> Vec<Diagnostic> {
        let mut unused: Vec<(usize, String)> = self
            .params
            .iter()
            .filter(|(name, _)| !self.referenced.contains(*name))
            .map(|(name, line)| (*line, name.clone()))
            .collect();
        unused.sort();
        for (line, name) in unused {
            self.report(
                line,
                Severity::Warning,
                format!("param {name} is never used"),
            );
        }
        self.diagnostics
            .sort_by(|a, b| (a.line, a.severity).cmp(&(b.line, b.severity)));
        self.diagnostics
    }
}
