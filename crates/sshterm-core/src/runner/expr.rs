//! Expression language used by `set`, `default`, `append`, `if` and `elif`.
//!
//! Grammar, from lowest to highest precedence:
//! `or`, `and`, `not`, one comparison, postfix indexing, primary. Identifiers
//! without quotes are variable references; text is always quoted.

use regex::Regex;

use super::funcs::{self, Arg, ArgKind};
use super::value::{Value, parse_number};
use super::vars::template_names;
use super::{RunnerError, Variables};

const MAX_NESTING: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
    StartsWith,
    EndsWith,
    Matches,
    In,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    /// Quoted text. It is a template: `{{name}}` is interpolated.
    Text(String),
    Number(String),
    /// Regex source with its flags already folded in as `(?flags)`. Only valid
    /// as the right operand of `matches`.
    Regex(String),
    Var(String),
    List(Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    /// Call of a built-in function (see `funcs`).
    Call {
        name: String,
        args: Vec<Expr>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Str(String),
    Num(String),
    Regex(String),
    Ident(String),
    Cmp(CmpOp),
    And,
    Or,
    Not,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
}

/// Folds `i`, `m` and `s` flags into the regex source and validates it.
pub(super) fn compile_regex_source(expr: &str, flags: &str) -> Result<String, String> {
    let mut seen = String::new();
    for flag in flags.chars() {
        if !matches!(flag, 'i' | 'm' | 's') || seen.contains(flag) {
            return Err("unsupported regex flags".into());
        }
        seen.push(flag);
    }
    let source = if seen.is_empty() {
        expr.to_string()
    } else {
        format!("(?{seen}){expr}")
    };
    Regex::new(&source).map_err(|_| "invalid regex".to_string())?;
    Ok(source)
}

/// Words the expression language reserves; they cannot name a variable.
pub(super) fn is_keyword(name: &str) -> bool {
    matches!(
        name,
        "and" | "or" | "not" | "contains" | "startswith" | "endswith" | "matches" | "in"
    )
}

pub(super) fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn tokenize(source: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '(' => {
                toks.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                toks.push(Tok::RParen);
                i += 1;
            }
            '[' => {
                toks.push(Tok::LBracket);
                i += 1;
            }
            ']' => {
                toks.push(Tok::RBracket);
                i += 1;
            }
            ',' => {
                toks.push(Tok::Comma);
                i += 1;
            }
            '\'' | '"' => {
                let quote = c;
                i += 1;
                let mut text = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let d = chars[i];
                    if d == '\\' && chars.get(i + 1) == Some(&quote) {
                        text.push(quote);
                        i += 2;
                    } else if d == quote {
                        closed = true;
                        i += 1;
                        break;
                    } else {
                        text.push(d);
                        i += 1;
                    }
                }
                if !closed {
                    return Err("unterminated string".into());
                }
                toks.push(Tok::Str(text));
            }
            '/' => {
                i += 1;
                let mut expr = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let d = chars[i];
                    if d == '\\' {
                        expr.push(d);
                        if let Some(next) = chars.get(i + 1) {
                            expr.push(*next);
                        }
                        i += 2;
                    } else if d == '/' {
                        closed = true;
                        i += 1;
                        break;
                    } else {
                        expr.push(d);
                        i += 1;
                    }
                }
                if !closed {
                    return Err("unterminated regex".into());
                }
                let mut flags = String::new();
                while i < chars.len() && chars[i].is_ascii_alphabetic() {
                    flags.push(chars[i]);
                    i += 1;
                }
                toks.push(Tok::Regex(compile_regex_source(&expr, &flags)?));
            }
            '=' | '!' | '<' | '>' => {
                let with_eq = chars.get(i + 1) == Some(&'=');
                let op = match (c, with_eq) {
                    ('=', true) => CmpOp::Eq,
                    ('!', true) => CmpOp::Ne,
                    ('<', true) => CmpOp::Le,
                    ('>', true) => CmpOp::Ge,
                    ('<', false) => CmpOp::Lt,
                    ('>', false) => CmpOp::Gt,
                    _ => return Err(format!("unexpected character: {c}")),
                };
                i += if with_eq { 2 } else { 1 };
                toks.push(Tok::Cmp(op));
            }
            c if c.is_ascii_digit()
                || (c == '-'
                    && chars.get(i + 1).is_some_and(char::is_ascii_digit)
                    && !matches!(
                        toks.last(),
                        Some(
                            Tok::Str(_) | Tok::Num(_) | Tok::Ident(_) | Tok::RParen | Tok::RBracket
                        )
                    )) =>
            {
                let mut text = String::new();
                if c == '-' {
                    text.push('-');
                    i += 1;
                }
                while i < chars.len() && chars[i].is_ascii_digit() {
                    text.push(chars[i]);
                    i += 1;
                }
                if chars.get(i) == Some(&'.') && chars.get(i + 1).is_some_and(char::is_ascii_digit)
                {
                    text.push('.');
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        text.push(chars[i]);
                        i += 1;
                    }
                }
                toks.push(Tok::Num(text));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut word = String::new();
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    word.push(chars[i]);
                    i += 1;
                }
                toks.push(match word.as_str() {
                    "and" => Tok::And,
                    "or" => Tok::Or,
                    "not" => Tok::Not,
                    "contains" => Tok::Cmp(CmpOp::Contains),
                    "startswith" => Tok::Cmp(CmpOp::StartsWith),
                    "endswith" => Tok::Cmp(CmpOp::EndsWith),
                    "matches" => Tok::Cmp(CmpOp::Matches),
                    "in" => Tok::Cmp(CmpOp::In),
                    _ => Tok::Ident(word),
                });
            }
            other => return Err(format!("unexpected character: {other}")),
        }
    }
    Ok(toks)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn take(&mut self) -> Option<Tok> {
        let tok = self.toks.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.peek() == Some(tok) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return Err("expression nested too deeply".into());
        }
        Ok(())
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while self.eat(&Tok::Or) {
            let right = self.parse_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_not()?;
        while self.eat(&Tok::And) {
            let right = self.parse_not()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, String> {
        if self.eat(&Tok::Not) {
            self.enter()?;
            let inner = self.parse_not()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_cmp()
    }

    fn parse_cmp(&mut self) -> Result<Expr, String> {
        let left = self.parse_postfix()?;
        if let Some(Tok::Cmp(op)) = self.peek().cloned() {
            self.pos += 1;
            let right = self.parse_postfix()?;
            return Ok(Expr::Cmp(op, Box::new(left), Box::new(right)));
        }
        Ok(left)
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        while self.eat(&Tok::LBracket) {
            self.enter()?;
            let index = self.parse_or()?;
            self.depth -= 1;
            if !self.eat(&Tok::RBracket) {
                return Err("expected ]".into());
            }
            expr = Expr::Index(Box::new(expr), Box::new(index));
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.take() {
            Some(Tok::Str(text)) => Ok(Expr::Text(text)),
            Some(Tok::Num(text)) => Ok(Expr::Number(text)),
            Some(Tok::Regex(source)) => Ok(Expr::Regex(source)),
            Some(Tok::Ident(name)) => {
                if self.peek() != Some(&Tok::LParen) {
                    return Ok(Expr::Var(name));
                }
                let Some(signature) = funcs::signature(&name) else {
                    return Err(format!("unknown function: {name}"));
                };
                self.pos += 1;
                self.enter()?;
                let mut args = Vec::new();
                if !self.eat(&Tok::RParen) {
                    loop {
                        args.push(self.parse_or()?);
                        if self.eat(&Tok::Comma) {
                            continue;
                        }
                        if self.eat(&Tok::RParen) {
                            break;
                        }
                        return Err("expected , or )".into());
                    }
                }
                self.depth -= 1;
                if args.len() != signature.len() {
                    return Err(format!(
                        "{name} takes {} argument{}",
                        signature.len(),
                        if signature.len() == 1 { "" } else { "s" }
                    ));
                }
                Ok(Expr::Call { name, args })
            }
            Some(Tok::LParen) => {
                self.enter()?;
                let inner = self.parse_or()?;
                self.depth -= 1;
                if !self.eat(&Tok::RParen) {
                    return Err("expected )".into());
                }
                Ok(inner)
            }
            Some(Tok::LBracket) => {
                self.enter()?;
                let mut items = Vec::new();
                if !self.eat(&Tok::RBracket) {
                    loop {
                        items.push(self.parse_or()?);
                        if self.eat(&Tok::Comma) {
                            continue;
                        }
                        if self.eat(&Tok::RBracket) {
                            break;
                        }
                        return Err("expected , or ]".into());
                    }
                }
                self.depth -= 1;
                Ok(Expr::List(items))
            }
            Some(_) => Err("unexpected token in expression".into()),
            None => Err("expression ended unexpectedly".into()),
        }
    }
}

/// Parses an expression. Errors carry no line number; the script parser adds it.
pub fn parse_expr(source: &str) -> Result<Expr, String> {
    let toks = tokenize(source)?;
    if toks.is_empty() {
        return Err("missing expression".into());
    }
    let mut parser = Parser {
        toks,
        pos: 0,
        depth: 0,
    };
    let expr = parser.parse_or()?;
    if parser.pos != parser.toks.len() {
        return Err("unexpected token in expression".into());
    }
    check_regex_positions(&expr)?;
    Ok(expr)
}

/// A `/regex/` literal is only valid after `matches` or as the regex argument
/// of a function; the regex arguments must be literals.
fn check_regex_positions(expr: &Expr) -> Result<(), String> {
    match expr {
        Expr::Regex(_) => {
            Err("a /regex/ literal is only allowed after matches or as a function argument".into())
        }
        Expr::Text(_) | Expr::Number(_) | Expr::Var(_) => Ok(()),
        Expr::List(items) => items.iter().try_for_each(check_regex_positions),
        Expr::Index(base, index) => {
            check_regex_positions(base)?;
            check_regex_positions(index)
        }
        Expr::Not(inner) => check_regex_positions(inner),
        Expr::And(left, right) | Expr::Or(left, right) => {
            check_regex_positions(left)?;
            check_regex_positions(right)
        }
        Expr::Cmp(CmpOp::Matches, left, right) => {
            if !matches!(**right, Expr::Regex(_)) {
                return Err("matches needs a /regex/ literal".into());
            }
            check_regex_positions(left)
        }
        Expr::Cmp(_, left, right) => {
            check_regex_positions(left)?;
            check_regex_positions(right)
        }
        Expr::Call { name, args } => {
            let signature = funcs::signature(name).unwrap_or(&[]);
            for (position, (arg, kind)) in args.iter().zip(signature).enumerate() {
                if *kind == ArgKind::Regex {
                    if !matches!(arg, Expr::Regex(_)) {
                        return Err(format!(
                            "{name} needs a /regex/ literal as argument {}",
                            position + 1
                        ));
                    }
                } else {
                    check_regex_positions(arg)?;
                }
            }
            Ok(())
        }
    }
}

fn error(message: impl Into<String>) -> RunnerError {
    RunnerError(message.into())
}

pub(super) fn eval_bool(expr: &Expr, variables: &Variables) -> Result<bool, RunnerError> {
    Ok(eval(expr, variables)?.truthy())
}

pub(super) fn eval(expr: &Expr, variables: &Variables) -> Result<Value, RunnerError> {
    match expr {
        Expr::Text(template) => Ok(Value::Text(variables.interpolate(template)?)),
        Expr::Number(text) => Ok(Value::Text(text.clone())),
        Expr::Regex(_) => Err(error("a /regex/ literal cannot be used as a value")),
        Expr::Var(name) => variables.get_for_expression(name).cloned(),
        Expr::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match eval(item, variables)? {
                    Value::Text(text) => out.push(text),
                    Value::List(_) => return Err(error("nested lists are not supported")),
                }
            }
            Ok(Value::List(out))
        }
        Expr::Index(base, index) => {
            let Value::List(items) = eval(base, variables)? else {
                return Err(error("only lists can be indexed"));
            };
            let index = eval(index, variables)?;
            let position: i64 = index
                .as_text()
                .and_then(|text| text.trim().parse().ok())
                .ok_or_else(|| error("list index must be an integer"))?;
            let len = items.len() as i64;
            let resolved = if position < 0 {
                len + position
            } else {
                position
            };
            Ok(Value::Text(
                usize::try_from(resolved)
                    .ok()
                    .and_then(|i| items.get(i))
                    .cloned()
                    .unwrap_or_default(),
            ))
        }
        Expr::Not(inner) => Ok(Value::from_bool(!eval_bool(inner, variables)?)),
        Expr::And(left, right) => Ok(Value::from_bool(
            eval_bool(left, variables)? && eval_bool(right, variables)?,
        )),
        Expr::Or(left, right) => Ok(Value::from_bool(
            eval_bool(left, variables)? || eval_bool(right, variables)?,
        )),
        Expr::Call { name, args } => {
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(match arg {
                    Expr::Regex(source) => Arg::Regex(source),
                    other => Arg::Value(eval(other, variables)?),
                });
            }
            funcs::call(name, &values)
        }
        Expr::Cmp(CmpOp::Matches, left, right) => {
            let Expr::Regex(source) = &**right else {
                return Err(error("matches needs a /regex/ literal"));
            };
            let Value::Text(text) = eval(left, variables)? else {
                return Err(error("matches needs a text on the left"));
            };
            let regex = Regex::new(source).map_err(|_| error("invalid regex"))?;
            Ok(Value::from_bool(regex.is_match(&text)))
        }
        Expr::Cmp(op, left, right) => {
            let left = eval(left, variables)?;
            let right = eval(right, variables)?;
            compare(*op, &left, &right).map(Value::from_bool)
        }
    }
}

fn compare(op: CmpOp, left: &Value, right: &Value) -> Result<bool, RunnerError> {
    match op {
        CmpOp::Eq | CmpOp::Ne => {
            let equal = match (left, right) {
                (Value::Text(a), Value::Text(b)) => match (parse_number(a), parse_number(b)) {
                    (Some(x), Some(y)) => x == y,
                    _ => a == b,
                },
                (Value::List(a), Value::List(b)) => a == b,
                _ => false,
            };
            Ok(if op == CmpOp::Eq { equal } else { !equal })
        }
        CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
            let numbers = match (left, right) {
                (Value::Text(a), Value::Text(b)) => parse_number(a).zip(parse_number(b)),
                _ => None,
            };
            let Some((a, b)) = numbers else {
                return Err(error("ordering comparisons need numbers"));
            };
            Ok(match op {
                CmpOp::Lt => a < b,
                CmpOp::Le => a <= b,
                CmpOp::Gt => a > b,
                _ => a >= b,
            })
        }
        CmpOp::Contains => match (left, right) {
            (Value::Text(a), Value::Text(b)) => Ok(a.contains(b.as_str())),
            (Value::List(items), Value::Text(b)) => Ok(items.contains(b)),
            _ => Err(error(
                "contains needs a text or list on the left and a text on the right",
            )),
        },
        CmpOp::StartsWith | CmpOp::EndsWith => match (left, right) {
            (Value::Text(a), Value::Text(b)) => Ok(if op == CmpOp::StartsWith {
                a.starts_with(b.as_str())
            } else {
                a.ends_with(b.as_str())
            }),
            _ => Err(error("startswith and endswith need texts")),
        },
        CmpOp::In => match (left, right) {
            (Value::Text(a), Value::List(items)) => Ok(items.contains(a)),
            _ => Err(error("in needs a text on the left and a list on the right")),
        },
        CmpOp::Matches => Err(error("matches needs a /regex/ literal")),
    }
}

/// True when the expression reads a variable that holds remote text.
pub(super) fn is_untrusted_expr(expr: &Expr, variables: &Variables) -> bool {
    let mut names = Vec::new();
    expr.references(&mut names);
    names.iter().any(|name| variables.is_untrusted(name))
}

impl Expr {
    /// Names of the variables the expression reads, including those inside
    /// text templates.
    pub(super) fn references(&self, out: &mut Vec<String>) {
        match self {
            Expr::Text(text) => out.extend(template_names(text)),
            Expr::Var(name) => out.push(name.clone()),
            Expr::Number(_) | Expr::Regex(_) => {}
            Expr::List(items) => items.iter().for_each(|item| item.references(out)),
            Expr::Index(base, index) => {
                base.references(out);
                index.references(out);
            }
            Expr::Not(inner) => inner.references(out),
            Expr::And(left, right) | Expr::Or(left, right) | Expr::Cmp(_, left, right) => {
                left.references(out);
                right.references(out);
            }
            Expr::Call { args, .. } => args.iter().for_each(|arg| arg.references(out)),
        }
    }

    /// Copy of the expression with variable names renamed and text templates
    /// rewritten. Used to move a script's declared variables into a nested scope.
    pub(super) fn rewritten(
        &self,
        rename: &dyn Fn(&str) -> Option<String>,
        template: &dyn Fn(&str) -> String,
    ) -> Expr {
        let again = |expr: &Expr| Box::new(expr.rewritten(rename, template));
        match self {
            Expr::Text(text) => Expr::Text(template(text)),
            Expr::Var(name) => Expr::Var(rename(name).unwrap_or_else(|| name.clone())),
            Expr::Number(_) | Expr::Regex(_) => self.clone(),
            Expr::List(items) => Expr::List(
                items
                    .iter()
                    .map(|item| item.rewritten(rename, template))
                    .collect(),
            ),
            Expr::Index(base, index) => Expr::Index(again(base), again(index)),
            Expr::Not(inner) => Expr::Not(again(inner)),
            Expr::And(left, right) => Expr::And(again(left), again(right)),
            Expr::Or(left, right) => Expr::Or(again(left), again(right)),
            Expr::Cmp(op, left, right) => Expr::Cmp(*op, again(left), again(right)),
            Expr::Call { name, args } => Expr::Call {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|arg| arg.rewritten(rename, template))
                    .collect(),
            },
        }
    }
}
