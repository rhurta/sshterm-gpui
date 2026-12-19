//! TOML-backed syntax-highlight rules, ported from the Tauri backend
//! (`src-tauri/src/highlight.rs`) so both frontends match identically.
//!
//! Rule files are plain text in the portable highlight directory. Regexes use
//! Rust's linear-time engine with explicit size and nesting bounds; matching
//! never touches the PTY byte stream, it only produces cell ranges.

use std::fs;
use std::path::{Path, PathBuf};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_SAMPLE_BYTES: usize = 64 * 1024;
const MAX_RULES: usize = 128;
const MAX_PATTERN_BYTES: usize = 2 * 1024;
const MAX_MATCHES_PER_RULE: usize = 500;
const MAX_LINE_BYTES: usize = 4096;
const MAX_LINES: usize = 100;
const MAX_SETS: usize = 32;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RuleScope {
    Prompt,
    Command,
    Output,
    #[default]
    Any,
}

impl RuleScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Command => "command",
            Self::Output => "output",
            Self::Any => "any",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HighlightRule {
    pub name: String,
    #[serde(default)]
    pub scope: RuleScope,
    pub pattern: String,
    #[serde(default)]
    pub fg: Option<String>,
    #[serde(default)]
    pub bg: Option<String>,
    #[serde(default)]
    pub bold: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RuleSet {
    pub name: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default, rename = "rule")]
    pub rules: Vec<HighlightRule>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleSetStatus {
    pub name: String,
    pub file: String,
    pub rule_count: usize,
    pub valid: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HighlightMatch {
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub rule_name: String,
    pub scope: String,
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HighlightTestResult {
    pub set_name: String,
    pub prompt_matches: bool,
    pub matches: Vec<HighlightMatch>,
}

fn compile(pattern: &str) -> Result<Regex, String> {
    if pattern.is_empty() || pattern.len() > MAX_PATTERN_BYTES {
        return Err("pattern must contain 1–2048 bytes".into());
    }
    RegexBuilder::new(pattern)
        .size_limit(1 << 20)
        .nest_limit(64)
        .build()
        .map_err(|error| format!("invalid regex: {error}"))
}

fn validate_color(value: &Option<String>) -> Result<(), String> {
    if let Some(color) = value {
        let valid = color.len() == 7
            && color.starts_with('#')
            && color[1..].bytes().all(|byte| byte.is_ascii_hexdigit());
        if !valid {
            return Err(format!("invalid color '{color}'; expected #RRGGBB"));
        }
    }
    Ok(())
}

fn parse_rule_set(path: &Path) -> Result<RuleSet, String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_FILE_BYTES {
        return Err("rule file exceeds 256 KiB".into());
    }
    let source = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let set: RuleSet = toml::from_str(&source).map_err(|error| error.to_string())?;
    if set.name.trim().is_empty() {
        return Err("rule set name cannot be empty".into());
    }
    if set.rules.len() > MAX_RULES {
        return Err("rule set exceeds 128 rules".into());
    }
    if let Some(prompt) = &set.prompt {
        compile(prompt)?;
    }
    let mut names = std::collections::BTreeSet::new();
    for rule in &set.rules {
        if rule.name.trim().is_empty() {
            return Err("rule name cannot be empty".into());
        }
        if !names.insert(rule.name.to_ascii_lowercase()) {
            return Err(format!("duplicate rule name '{}'", rule.name));
        }
        compile(&rule.pattern)?;
        validate_color(&rule.fg)?;
        validate_color(&rule.bg)?;
    }
    Ok(set)
}

fn rule_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn display_name(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("invalid")
        .to_string()
}

/// Every rule file in `dir`, valid or not, with its parse status.
pub fn list(dir: &Path) -> Result<Vec<RuleSetStatus>, String> {
    let mut output = Vec::new();
    for path in rule_files(dir)? {
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string();
        match parse_rule_set(&path) {
            Ok(set) => output.push(RuleSetStatus {
                name: set.name,
                file,
                rule_count: set.rules.len(),
                valid: true,
                error: None,
            }),
            Err(error) => output.push(RuleSetStatus {
                name: display_name(&path),
                file,
                rule_count: 0,
                valid: false,
                error: Some(error),
            }),
        }
    }
    Ok(output)
}

/// The parsed, valid rule sets whose names appear in `wanted`.
pub fn load_sets(dir: &Path, wanted: &[String]) -> Result<Vec<RuleSet>, String> {
    let wanted: std::collections::BTreeSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut sets = Vec::new();
    for path in rule_files(dir)? {
        if let Ok(set) = parse_rule_set(&path) {
            if wanted.contains(set.name.as_str()) {
                sets.push(set);
            }
        }
    }
    Ok(sets)
}

fn match_rule_sets(rule_sets: &[RuleSet], lines: &[String]) -> Result<Vec<HighlightMatch>, String> {
    let compiled = compile_sets(rule_sets)?;
    Ok(match_compiled(&compiled, lines))
}

struct CompiledSet {
    prompt: Option<Regex>,
    rules: Vec<(HighlightRule, Regex)>,
}

fn compile_sets(rule_sets: &[RuleSet]) -> Result<Vec<CompiledSet>, String> {
    let mut compiled = Vec::with_capacity(rule_sets.len());
    for set in rule_sets {
        let prompt = set.prompt.as_deref().map(compile).transpose()?;
        let mut rules = Vec::with_capacity(set.rules.len());
        for rule in &set.rules {
            rules.push((rule.clone(), compile(&rule.pattern)?));
        }
        compiled.push(CompiledSet { prompt, rules });
    }
    Ok(compiled)
}

fn match_compiled(compiled: &[CompiledSet], lines: &[String]) -> Vec<HighlightMatch> {
    let mut output = Vec::new();
    for set in compiled {
        for (line_index, line) in lines.iter().enumerate() {
            let prompt_end = set
                .prompt
                .as_ref()
                .and_then(|regex| regex.find(line))
                .map(|found| found.end());
            for (rule, regex) in &set.rules {
                let (text, offset) = match rule.scope {
                    RuleScope::Prompt => match prompt_end {
                        Some(end) => (&line[..end], 0),
                        None => continue,
                    },
                    RuleScope::Command => match prompt_end {
                        Some(end) => (&line[end..], end),
                        None => continue,
                    },
                    RuleScope::Output if prompt_end.is_some() => continue,
                    RuleScope::Output | RuleScope::Any => (line.as_str(), 0),
                };
                for found in regex.find_iter(text).take(MAX_MATCHES_PER_RULE) {
                    output.push(HighlightMatch {
                        line: line_index,
                        start: line[..offset + found.start()].chars().count(),
                        end: line[..offset + found.end()].chars().count(),
                        rule_name: rule.name.clone(),
                        scope: rule.scope.as_str().into(),
                        fg: rule.fg.clone(),
                        bg: rule.bg.clone(),
                        bold: rule.bold,
                    });
                }
            }
        }
    }
    output
}

/// Rule sets compiled once, for callers that match repeatedly (the terminal
/// decoration layer) instead of re-reading and re-compiling files per request.
pub struct Matcher {
    compiled: Vec<CompiledSet>,
}

impl Matcher {
    pub fn load(dir: &Path, wanted: &[String]) -> Result<Self, String> {
        if wanted.len() > MAX_SETS {
            return Err("highlight_request_too_large".into());
        }
        let sets = load_sets(dir, wanted)?;
        Ok(Self {
            compiled: compile_sets(&sets)?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.compiled.is_empty()
    }

    /// Character ranges per input line, same semantics as [`match_lines`].
    pub fn match_lines(&self, lines: &[String]) -> Result<Vec<HighlightMatch>, String> {
        if lines.len() > MAX_LINES {
            return Err("highlight_request_too_large".into());
        }
        let total_bytes: usize = lines.iter().map(String::len).sum();
        if total_bytes > MAX_SAMPLE_BYTES || lines.iter().any(|line| line.len() > MAX_LINE_BYTES) {
            return Err("highlight_request_too_large".into());
        }
        Ok(match_compiled(&self.compiled, lines))
    }
}

/// Match terminal lines against the named rule sets. Ranges are character
/// offsets within each line, ready to become cell decorations.
pub fn match_lines(
    dir: &Path,
    rule_sets: &[String],
    lines: &[String],
) -> Result<Vec<HighlightMatch>, String> {
    if rule_sets.len() > MAX_SETS || lines.len() > MAX_LINES {
        return Err("highlight_request_too_large".into());
    }
    let total_bytes: usize = lines.iter().map(String::len).sum();
    if total_bytes > MAX_SAMPLE_BYTES || lines.iter().any(|line| line.len() > MAX_LINE_BYTES) {
        return Err("highlight_request_too_large".into());
    }
    if rule_sets.is_empty() || lines.is_empty() {
        return Ok(Vec::new());
    }
    let sets = load_sets(dir, rule_sets)?;
    match_rule_sets(&sets, lines)
}

/// Dry-run one rule set against a sample, for the rules tester.
pub fn test_set(dir: &Path, set_name: &str, sample: &str) -> Result<HighlightTestResult, String> {
    if sample.len() > MAX_SAMPLE_BYTES {
        return Err("sample exceeds 64 KiB".into());
    }
    for path in rule_files(dir)? {
        let set = match parse_rule_set(&path) {
            Ok(set) => set,
            Err(_) => continue,
        };
        if set.name != set_name {
            continue;
        }
        let prompt_matches = set
            .prompt
            .as_deref()
            .map(compile)
            .transpose()?
            .is_some_and(|regex| regex.is_match(sample));
        let lines: Vec<String> = sample
            .split('\n')
            .map(|line| line.trim_end_matches('\r').to_string())
            .collect();
        let matches = match_rule_sets(std::slice::from_ref(&set), &lines)?;
        return Ok(HighlightTestResult {
            set_name: set_name.to_string(),
            prompt_matches,
            matches,
        });
    }
    Err("highlight_rule_set_not_found".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_rule_file_and_matches_sample() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("linux.toml");
        fs::write(
            &path,
            r##"
name = "linux"
prompt = '^\w+@\w+'

[[rule]]
name = "ip"
scope = "any"
pattern = '\b(?:\d{1,3}\.){3}\d{1,3}\b'
fg = "#e3b341"
bold = true
"##,
        )
        .unwrap();
        let set = parse_rule_set(&path).unwrap();
        assert_eq!(set.name, "linux");
        let regex = compile(&set.rules[0].pattern).unwrap();
        assert_eq!(regex.find("host 10.0.0.1").unwrap().as_str(), "10.0.0.1");
    }

    #[test]
    fn rejects_invalid_regex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad-regex.toml");
        fs::write(
            &path,
            r##"
name = "bad"
[[rule]]
name = "broken"
pattern = "("
"##,
        )
        .unwrap();
        assert!(parse_rule_set(&path).unwrap_err().contains("invalid regex"));
    }

    #[test]
    fn rejects_invalid_colors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad-color.toml");
        fs::write(
            &path,
            r##"
name = "bad"
[[rule]]
name = "ip"
pattern = 'ip'
fg = "#12"
"##,
        )
        .unwrap();
        assert!(parse_rule_set(&path).unwrap_err().contains("invalid color"));
    }

    #[test]
    fn matches_multiple_buffer_lines_with_character_ranges() {
        let set = RuleSet {
            name: "test".into(),
            prompt: None,
            rules: vec![HighlightRule {
                name: "ip".into(),
                scope: RuleScope::Any,
                pattern: r"10\.0\.0\.1".into(),
                fg: Some("#e3b341".into()),
                bg: None,
                bold: true,
            }],
        };
        let lines = vec!["host 10.0.0.1".into(), "no address".into()];
        let matches = match_rule_sets(&[set], &lines).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(
            (matches[0].line, matches[0].start, matches[0].end),
            (0, 5, 13)
        );
        assert!(matches[0].bold);
    }

    #[test]
    fn scoped_rules_distinguish_prompt_command_and_output() {
        let set = RuleSet {
            name: "scopes".into(),
            prompt: Some(r"^user@host:\$ ".into()),
            rules: vec![
                HighlightRule {
                    name: "prompt".into(),
                    scope: RuleScope::Prompt,
                    pattern: r"^user@host:".into(),
                    fg: None,
                    bg: None,
                    bold: false,
                },
                HighlightRule {
                    name: "command".into(),
                    scope: RuleScope::Command,
                    pattern: r"^sudo".into(),
                    fg: None,
                    bg: None,
                    bold: false,
                },
                HighlightRule {
                    name: "output".into(),
                    scope: RuleScope::Output,
                    pattern: r"ERROR".into(),
                    fg: None,
                    bg: None,
                    bold: false,
                },
            ],
        };
        let lines = vec![
            "user@host:$ sudo reboot".into(),
            "ERROR: service stopped".into(),
        ];
        let matches = match_rule_sets(&[set], &lines).unwrap();
        assert!(
            matches
                .iter()
                .any(|item| item.rule_name == "prompt" && item.line == 0)
        );
        assert!(
            matches
                .iter()
                .any(|item| item.rule_name == "command" && item.line == 0)
        );
        assert!(
            matches
                .iter()
                .any(|item| item.rule_name == "output" && item.line == 1)
        );
        assert!(
            !matches
                .iter()
                .any(|item| item.rule_name == "output" && item.line == 0)
        );
    }

    #[test]
    fn list_reports_invalid_files_without_failing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ok.toml"), "name = \"ok\"\n").unwrap();
        fs::write(
            dir.path().join("bad.toml"),
            "name = \"bad\"\n[[rule]]\nname = \"x\"\npattern = \"(\"\n",
        )
        .unwrap();
        let status = list(dir.path()).unwrap();
        assert_eq!(status.len(), 2);
        assert!(status.iter().any(|s| s.name == "ok" && s.valid));
        assert!(status.iter().any(|s| s.name == "bad" && !s.valid));
    }

    #[test]
    fn match_lines_enforces_request_limits() {
        let dir = tempfile::tempdir().unwrap();
        let sets = vec!["linux".to_string()];
        assert!(match_lines(dir.path(), &sets, &["x".repeat(MAX_LINE_BYTES + 1)]).is_err());
        let many: Vec<String> = (0..MAX_LINES + 1).map(|_| "x".into()).collect();
        assert!(match_lines(dir.path(), &sets, &many).is_err());
    }

    #[test]
    fn test_set_rejects_oversized_samples() {
        let dir = tempfile::tempdir().unwrap();
        assert!(test_set(dir.path(), "missing", &"x".repeat(MAX_SAMPLE_BYTES + 1)).is_err());
    }

    #[test]
    fn matcher_matches_identically_to_match_lines() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("linux.toml"),
            r##"
name = "linux"
prompt = '^\w+@\w+'
[[rule]]
name = "ip"
pattern = '\b(?:\d{1,3}\.){3}\d{1,3}\b'
fg = "#e3b341"
bold = true
"##,
        )
        .unwrap();
        let lines = vec!["user@host 10.0.0.1".to_string(), "plain".to_string()];
        let via_files = match_lines(dir.path(), &["linux".into()], &lines).unwrap();
        let matcher = Matcher::load(dir.path(), &["linux".into()]).unwrap();
        assert_eq!(matcher.match_lines(&lines).unwrap(), via_files);
        assert!(Matcher::load(dir.path(), &[]).unwrap().is_empty());
    }
}
