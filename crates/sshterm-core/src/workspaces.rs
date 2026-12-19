use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitOrientation {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceNode {
    Panel {
        connection_ids: Vec<String>,
        active_connection_id: Option<String>,
    },
    Split {
        orientation: SplitOrientation,
        ratio: f64,
        first: Box<WorkspaceNode>,
        second: Box<WorkspaceNode>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedWorkspace {
    pub format_version: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub root: WorkspaceNode,
    pub focused_panel: Vec<bool>,
    #[serde(default)]
    pub visibility: WorkspaceVisibility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceVisibility {
    pub connections: bool,
    pub sessions: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    Invalid(String),
    Io(String),
    FormatVersion(u32),
}
impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(s) | Self::Io(s) => f.write_str(s),
            Self::FormatVersion(v) => write!(f, "unsupported workspace format version {v}"),
        }
    }
}
impl std::error::Error for WorkspaceError {}
impl From<io::Error> for WorkspaceError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl SavedWorkspace {
    pub fn validate(&self) -> Result<(), WorkspaceError> {
        if self.format_version != FORMAT_VERSION {
            return Err(WorkspaceError::FormatVersion(self.format_version));
        }
        if self.name.trim().is_empty() {
            return Err(WorkspaceError::Invalid("workspace name is empty".into()));
        }
        validate_node(&self.root)?;
        Ok(())
    }
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), WorkspaceError> {
        self.validate()?;
        let bytes =
            serde_json::to_vec_pretty(self).map_err(|e| WorkspaceError::Invalid(e.to_string()))?;
        if let Some(parent) = path.as_ref().parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, bytes)?;
        Ok(())
    }
    pub fn load(path: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        let value: Self = serde_json::from_slice(&fs::read(path)?)
            .map_err(|e| WorkspaceError::Invalid(e.to_string()))?;
        value.validate()?;
        Ok(value)
    }

    /// Load every JSON snapshot in a directory in stable filename order.
    /// Missing directories are treated as an empty workspace collection so a
    /// first launch does not need a special setup step.
    pub fn list(dir: impl AsRef<Path>) -> Result<Vec<Self>, WorkspaceError> {
        let dir = dir.as_ref();
        let mut paths: Vec<PathBuf> = match fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        paths.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
        paths.into_iter().map(Self::load).collect()
    }
    /// Resolve connection references without changing the saved layout; missing IDs stay visible to callers.
    pub fn missing_connections<'a>(
        &'a self,
        known: &std::collections::HashSet<String>,
    ) -> Vec<&'a str> {
        let mut out = Vec::new();
        collect_missing(&self.root, known, &mut out);
        out
    }
}
fn validate_node(n: &WorkspaceNode) -> Result<(), WorkspaceError> {
    match n {
        WorkspaceNode::Panel {
            connection_ids,
            active_connection_id,
        } => {
            if connection_ids.iter().any(|x| x.trim().is_empty()) {
                return Err(WorkspaceError::Invalid("connection ID is empty".into()));
            }
            if let Some(active) = active_connection_id {
                if !connection_ids.contains(active) {
                    return Err(WorkspaceError::Invalid(
                        "active connection is not in panel".into(),
                    ));
                }
            }
        }
        WorkspaceNode::Split {
            ratio,
            first,
            second,
            ..
        } => {
            if !ratio.is_finite() || *ratio <= 0.0 || *ratio >= 1.0 {
                return Err(WorkspaceError::Invalid(
                    "split ratio must be between zero and one".into(),
                ));
            }
            validate_node(first)?;
            validate_node(second)?;
        }
    }
    Ok(())
}
fn collect_missing<'a>(
    n: &'a WorkspaceNode,
    k: &std::collections::HashSet<String>,
    out: &mut Vec<&'a str>,
) {
    match n {
        WorkspaceNode::Panel { connection_ids, .. } => out.extend(
            connection_ids
                .iter()
                .filter(|id| !k.contains(*id))
                .map(String::as_str),
        ),
        WorkspaceNode::Split { first, second, .. } => {
            collect_missing(first, k, out);
            collect_missing(second, k, out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> SavedWorkspace {
        SavedWorkspace {
            format_version: 1,
            name: "Ops".into(),
            description: "prod".into(),
            root: WorkspaceNode::Panel {
                connection_ids: vec!["a".into(), "b".into()],
                active_connection_id: Some("b".into()),
            },
            focused_panel: vec![],
            visibility: WorkspaceVisibility::default(),
        }
    }
    #[test]
    fn round_trip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("w.json");
        let w = sample();
        w.save(&p).unwrap();
        assert_eq!(SavedWorkspace::load(p).unwrap(), w);
    }
    #[test]
    fn rejects_invalid_and_reports_missing() {
        let mut w = sample();
        w.name = " ".into();
        assert!(w.validate().is_err());
        w = sample();
        let known = ["a".to_string()].into_iter().collect();
        assert_eq!(w.missing_connections(&known), vec!["b"]);
    }
    #[test]
    fn missing_file_is_io_error() {
        let d = tempfile::tempdir().unwrap();
        assert!(matches!(
            SavedWorkspace::load(d.path().join("absent")),
            Err(WorkspaceError::Io(_))
        ));
    }

    #[test]
    fn list_is_sorted_and_ignores_non_json_files() {
        let d = tempfile::tempdir().unwrap();
        let mut beta = sample();
        beta.name = "Beta".into();
        beta.save(d.path().join("b.json")).unwrap();
        let mut alpha = sample();
        alpha.name = "Alpha".into();
        alpha.save(d.path().join("a.json")).unwrap();
        fs::write(d.path().join("notes.txt"), "not a workspace").unwrap();

        let listed = SavedWorkspace::list(d.path()).unwrap();
        assert_eq!(
            listed.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(),
            ["Alpha", "Beta"]
        );
        assert!(
            SavedWorkspace::list(d.path().join("missing"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn nested_four_panel_layout_round_trips_in_order() {
        let panel = |id: &str| WorkspaceNode::Panel {
            connection_ids: vec![id.into()],
            active_connection_id: Some(id.into()),
        };
        let workspace = SavedWorkspace {
            format_version: 1,
            name: "Grid".into(),
            description: String::new(),
            root: WorkspaceNode::Split {
                orientation: SplitOrientation::Horizontal,
                ratio: 0.5,
                first: Box::new(WorkspaceNode::Split {
                    orientation: SplitOrientation::Vertical,
                    ratio: 0.4,
                    first: Box::new(panel("a")),
                    second: Box::new(panel("b")),
                }),
                second: Box::new(WorkspaceNode::Split {
                    orientation: SplitOrientation::Vertical,
                    ratio: 0.6,
                    first: Box::new(panel("c")),
                    second: Box::new(panel("d")),
                }),
            },
            focused_panel: vec![true, false, false, false],
            visibility: WorkspaceVisibility {
                connections: true,
                sessions: true,
            },
        };
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("grid.json");
        workspace.save(&path).unwrap();
        assert_eq!(SavedWorkspace::load(path).unwrap(), workspace);
    }
}
