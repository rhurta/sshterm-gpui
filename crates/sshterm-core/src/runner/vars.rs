use std::collections::HashMap;
use std::fmt;

use super::RunnerError;
use crate::vault::scripts::ScriptVariable;

#[derive(Clone, Default)]
pub struct Variables {
    pub(super) values: HashMap<String, String>,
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
    pub(super) fn interpolate_outbound(&self, input: &str) -> Result<String, RunnerError> {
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
