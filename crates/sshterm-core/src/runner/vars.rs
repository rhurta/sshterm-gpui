use std::collections::{HashMap, HashSet};
use std::fmt;

use super::value::Value;
use super::{RunnerError, Script};
use crate::vault::scripts::ScriptVariable;

/// Script variable table. Names in `readonly` (built-ins) and `protected`
/// (secrets) cannot be assigned or removed by a script.
#[derive(Clone, Default)]
pub struct Variables {
    pub(super) values: HashMap<String, Value>,
    protected: Vec<String>,
    readonly: HashSet<String>,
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
    /// Inserts a text value, bypassing the assignment rules (host-side setup).
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.values.insert(name.into(), Value::Text(value.into()));
    }
    pub fn insert_value(&mut self, name: impl Into<String>, value: Value) {
        self.values.insert(name.into(), value);
    }
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }
    pub fn get_text(&self, name: &str) -> Option<&str> {
        self.values.get(name).and_then(Value::as_text)
    }
    /// Marks a name as a built-in: scripts can read it but not assign or unset it.
    pub fn mark_readonly(&mut self, name: impl Into<String>) {
        self.readonly.insert(name.into());
    }
    pub fn is_readonly(&self, name: &str) -> bool {
        self.readonly.contains(name)
    }
    pub fn is_protected(&self, name: &str) -> bool {
        self.protected.iter().any(|p| p == name)
    }
    pub(super) fn check_assignable(&self, name: &str) -> Result<(), RunnerError> {
        if self.is_readonly(name) {
            return Err(RunnerError(format!(
                "cannot assign predefined variable: {name}"
            )));
        }
        if self.is_protected(name) {
            return Err(RunnerError(format!(
                "cannot assign secret variable: {name}"
            )));
        }
        Ok(())
    }
    /// `set:` semantics.
    pub fn assign(&mut self, name: &str, value: Value) -> Result<(), RunnerError> {
        self.check_assignable(name)?;
        self.values.insert(name.to_string(), value);
        Ok(())
    }
    /// `unset:` semantics. Removing a missing variable is not an error.
    pub fn unset(&mut self, name: &str) -> Result<(), RunnerError> {
        self.check_assignable(name)?;
        self.values.remove(name);
        Ok(())
    }
    /// `append:` semantics: creates the list when the variable does not exist.
    pub fn append(&mut self, name: &str, item: String) -> Result<(), RunnerError> {
        self.check_assignable(name)?;
        match self.values.get_mut(name) {
            None => {
                self.values
                    .insert(name.to_string(), Value::List(vec![item]));
            }
            Some(Value::List(items)) => items.push(item),
            Some(Value::Text(_)) => {
                return Err(RunnerError(format!(
                    "cannot append to a text variable: {name}"
                )));
            }
        }
        Ok(())
    }
    /// True when the variable is missing, an empty text or an empty list.
    pub(super) fn is_unset_or_empty(&self, name: &str) -> bool {
        self.values.get(name).is_none_or(Value::is_empty)
    }
    pub(super) fn get_for_expression(&self, name: &str) -> Result<&Value, RunnerError> {
        if self.is_protected(name) {
            return Err(RunnerError(
                "protected variable cannot be used in an expression".into(),
            ));
        }
        self.values
            .get(name)
            .ok_or_else(|| RunnerError(format!("missing variable: {name}")))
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
            let before = &rest[..i];
            rest = &rest[i + 2..];
            // `\{{` writes literal braces.
            if let Some(escaped) = before.strip_suffix('\\') {
                out.push_str(escaped);
                out.push_str("{{");
                continue;
            }
            out.push_str(before);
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
                Some(v) => out.push_str(&v.joined()),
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
    Ok(Variables {
        values: values
            .into_iter()
            .map(|(name, value)| (name, Value::Text(value)))
            .collect(),
        protected,
        readonly: predefined.keys().cloned().collect(),
    })
}

pub(super) fn declaration_name(declaration: &ScriptVariable) -> &str {
    match declaration {
        ScriptVariable::Text { name, .. }
        | ScriptVariable::Choice { name, .. }
        | ScriptVariable::Secret { name, .. } => name,
    }
}

/// Merges the declarations stored as script metadata with the `param:` lines
/// of the script body. A `param:` replaces the whole metadata declaration of the
/// same name (no field merging) and a warning is returned for each ignored one.
pub fn merge_declarations(
    metadata: &[ScriptVariable],
    script: &Script,
) -> (Vec<ScriptVariable>, Vec<String>) {
    let mut merged = Vec::with_capacity(metadata.len() + script.params.len());
    let mut warnings = Vec::new();
    for declaration in metadata {
        let name = declaration_name(declaration);
        if script.params.iter().any(|p| declaration_name(p) == name) {
            warnings.push(format!(
                "metadata variable {name} is ignored: the script declares it with param:"
            ));
        } else {
            merged.push(declaration.clone());
        }
    }
    merged.extend(script.params.iter().cloned());
    (merged, warnings)
}

/// Rewrites `{{name}}` tokens of a template through `rename`, keeping defaults
/// and escaped `\{{` untouched. Mirrors [`Variables::interpolate`] scanning.
pub(super) fn rewrite_template(input: &str, rename: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("{{") {
        let before = &rest[..start];
        rest = &rest[start + 2..];
        if before.ends_with('\\') {
            out.push_str(before);
            out.push_str("{{");
            continue;
        }
        out.push_str(before);
        let Some(end) = rest.find("}}") else {
            out.push_str("{{");
            out.push_str(rest);
            return out;
        };
        let token = &rest[..end];
        rest = &rest[end + 2..];
        let (name, default) = token
            .split_once('|')
            .map_or((token, None), |(name, default)| (name, Some(default)));
        out.push_str("{{");
        match rename(name.trim()) {
            Some(renamed) => {
                out.push_str(&renamed);
                if let Some(default) = default {
                    out.push('|');
                    out.push_str(default);
                }
            }
            None => out.push_str(token),
        }
        out.push_str("}}");
    }
    out.push_str(rest);
    out
}
