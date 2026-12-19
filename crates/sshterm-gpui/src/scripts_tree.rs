//! Pure scripts-tree helpers for the scripts dialogs, ported from the Svelte
//! `src/lib/scriptsTree.ts` so filtering, folder targeting and name suggestion
//! behave exactly like the original console.

use std::collections::HashSet;

use sshterm_core::vault::scripts::ScriptSummary;

/// Longest suggested name, matching `suggestScriptName(body, 60)`.
pub const NAME_SUGGESTION_MAX: usize = 60;

/// One rendered tree row.
#[derive(Debug, PartialEq, Eq)]
pub struct ScriptRow {
    pub id: String,
    pub name: String,
    pub is_folder: bool,
    pub depth: usize,
    /// Folders only: rendered open.
    pub open: bool,
    pub favorite: bool,
}

pub fn node_id(node: &ScriptSummary) -> &str {
    match node {
        ScriptSummary::Folder { id, .. } | ScriptSummary::Script { id, .. } => id,
    }
}

pub fn node_name(node: &ScriptSummary) -> &str {
    match node {
        ScriptSummary::Folder { name, .. } | ScriptSummary::Script { name, .. } => name,
    }
}

pub fn find<'a>(nodes: &'a [ScriptSummary], id: &str) -> Option<&'a ScriptSummary> {
    nodes.iter().find_map(|node| match node {
        ScriptSummary::Folder { children, .. } => {
            if node_id(node) == id {
                Some(node)
            } else {
                find(children, id)
            }
        }
        ScriptSummary::Script { .. } => (node_id(node) == id).then_some(node),
    })
}

/// The folder containing `id`: `Some(None)` is the top level, `None` means the
/// node was not found.
pub fn parent_folder_id(nodes: &[ScriptSummary], id: &str) -> Option<Option<String>> {
    fn walk(nodes: &[ScriptSummary], id: &str, parent: Option<String>) -> Option<Option<String>> {
        for node in nodes {
            if node_id(node) == id {
                return Some(parent);
            }
            if let ScriptSummary::Folder { children, .. } = node {
                if let found @ Some(_) = walk(children, id, Some(node_id(node).to_string())) {
                    return found;
                }
            }
        }
        None
    }
    walk(nodes, id, None)
}

/// The folder to act on for a selection: the folder itself, the folder holding
/// a script, or the top level when nothing is selected.
pub fn target_folder_id(nodes: &[ScriptSummary], selected: Option<&str>) -> Option<String> {
    let selected = selected?;
    match find(nodes, selected)? {
        ScriptSummary::Folder { id, .. } => Some(id.clone()),
        ScriptSummary::Script { .. } => parent_folder_id(nodes, selected).flatten(),
    }
}

fn subtree_has_match(node: &ScriptSummary, query: &str, matches: &HashSet<String>) -> bool {
    match node {
        ScriptSummary::Script { id, name, .. } => {
            name.to_lowercase().contains(query) || matches.contains(id)
        }
        ScriptSummary::Folder { name, children, .. } => {
            name.to_lowercase().contains(query)
                || children
                    .iter()
                    .any(|child| subtree_has_match(child, query, matches))
        }
    }
}

/// The rows to show, in order. Without a query, folders follow `expanded`. With
/// one, matching scripts (`matches` holds body matches) and folders are shown
/// with their ancestors, all open, and a matching folder shows its whole
/// contents.
pub fn visible_rows(
    nodes: &[ScriptSummary],
    expanded: &HashSet<String>,
    query: &str,
    matches: &HashSet<String>,
) -> Vec<ScriptRow> {
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
    walk(nodes, 0, false, &query, matches, expanded, &mut rows);
    rows
}

#[allow(clippy::too_many_arguments)]
fn walk(
    nodes: &[ScriptSummary],
    depth: usize,
    force_all: bool,
    query: &str,
    matches: &HashSet<String>,
    expanded: &HashSet<String>,
    rows: &mut Vec<ScriptRow>,
) {
    for node in nodes {
        if !query.is_empty() && !force_all && !subtree_has_match(node, query, matches) {
            continue;
        }
        match node {
            ScriptSummary::Script {
                id, name, favorite, ..
            } => rows.push(ScriptRow {
                id: id.clone(),
                name: name.clone(),
                is_folder: false,
                depth,
                open: false,
                favorite: *favorite,
            }),
            ScriptSummary::Folder { id, name, children } => {
                let folder_matches = name.to_lowercase().contains(query);
                let open = if query.is_empty() {
                    expanded.contains(id)
                } else {
                    true
                };
                rows.push(ScriptRow {
                    id: id.clone(),
                    name: name.clone(),
                    is_folder: true,
                    depth,
                    open,
                    favorite: false,
                });
                if open {
                    walk(
                        children,
                        depth + 1,
                        force_all || (!query.is_empty() && folder_matches),
                        query,
                        matches,
                        expanded,
                        rows,
                    );
                }
            }
        }
    }
}

pub fn move_destinations(nodes: &[ScriptSummary], exclude: &str) -> Vec<(String, String)> {
    fn walk(nodes: &[ScriptSummary], exclude: &str, path: &str, out: &mut Vec<(String, String)>) {
        for node in nodes {
            if let ScriptSummary::Folder { id, name, children } = node {
                if id == exclude {
                    continue;
                }
                let label = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path} / {name}")
                };
                out.push((id.clone(), label.clone()));
                walk(children, exclude, &label, out);
            }
        }
    }
    let mut destinations = Vec::new();
    walk(nodes, exclude, "", &mut destinations);
    destinations
}

/// A default script name taken from the first meaningful line of the text: the
/// shebang is skipped and leading comment punctuation is stripped.
pub fn suggest_script_name(body: &str, max: usize) -> String {
    for raw in body.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if raw.starts_with("#!") {
            continue;
        }
        let line = raw
            .trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '#' | '/' | '*' | ';' | ':' | '!' | '-')
            })
            .trim();
        if line.is_empty() {
            continue;
        }
        if line.chars().count() > max {
            let cut: String = line.chars().take(max.saturating_sub(1)).collect();
            return format!("{}…", cut.trim_end());
        }
        return line.to_string();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: &str, name: &str, children: Vec<ScriptSummary>) -> ScriptSummary {
        ScriptSummary::Folder {
            id: id.into(),
            name: name.into(),
            children,
        }
    }

    fn script(id: &str, name: &str, favorite: bool) -> ScriptSummary {
        ScriptSummary::Script {
            id: id.into(),
            name: name.into(),
            updated_at: 0,
            size: 0,
            favorite,
        }
    }

    fn sample() -> Vec<ScriptSummary> {
        vec![
            script("top", "uptime check", true),
            folder("ops", "Ops", vec![script("disk", "disk usage", false)]),
            folder(
                "db",
                "Database",
                vec![folder(
                    "pg",
                    "Postgres",
                    vec![script("vacuum", "VACUUM", false)],
                )],
            ),
        ]
    }

    fn names(rows: &[ScriptRow]) -> Vec<String> {
        rows.iter()
            .map(|row| format!("{}{}", "  ".repeat(row.depth), row.name))
            .collect()
    }

    #[test]
    fn rows_follow_expansion_without_a_query() {
        let tree = sample();
        let collapsed = visible_rows(&tree, &HashSet::new(), "", &HashSet::new());
        assert_eq!(names(&collapsed), vec!["uptime check", "Ops", "Database"]);

        let expanded: HashSet<String> = ["ops".to_string(), "db".to_string()].into();
        let open = visible_rows(&tree, &expanded, "", &HashSet::new());
        assert_eq!(
            names(&open),
            vec![
                "uptime check",
                "Ops",
                "  disk usage",
                "Database",
                "  Postgres"
            ]
        );
        assert!(open[1].open && open[3].open && !open[4].open);
        assert!(open[0].favorite && !open[0].is_folder);
    }

    #[test]
    fn a_query_opens_ancestors_and_shows_a_matching_folder_whole() {
        let tree = sample();
        let by_name = visible_rows(&tree, &HashSet::new(), "vacuum", &HashSet::new());
        assert_eq!(
            names(&by_name),
            vec!["Database", "  Postgres", "    VACUUM"]
        );
        assert!(by_name.iter().all(|row| row.open || !row.is_folder));

        // A body match only surfaces through the id set the search returns.
        let matches: HashSet<String> = ["disk".to_string()].into();
        let by_body = visible_rows(&tree, &HashSet::new(), "df -h", &matches);
        assert_eq!(names(&by_body), vec!["Ops", "  disk usage"]);
        assert!(visible_rows(&tree, &HashSet::new(), "df -h", &HashSet::new()).is_empty());

        // A folder name match shows its whole subtree, unfiltered.
        let folder_match = visible_rows(&tree, &HashSet::new(), "postgres", &HashSet::new());
        assert_eq!(
            names(&folder_match),
            vec!["Database", "  Postgres", "    VACUUM"]
        );
    }

    #[test]
    fn target_folder_resolves_selection_to_its_folder() {
        let tree = sample();
        assert_eq!(target_folder_id(&tree, None), None);
        assert_eq!(target_folder_id(&tree, Some("top")), None);
        assert_eq!(target_folder_id(&tree, Some("ops")).as_deref(), Some("ops"));
        assert_eq!(
            target_folder_id(&tree, Some("disk")).as_deref(),
            Some("ops")
        );
        assert_eq!(
            target_folder_id(&tree, Some("vacuum")).as_deref(),
            Some("pg")
        );
        assert_eq!(target_folder_id(&tree, Some("missing")), None);
    }

    #[test]
    fn move_destinations_exclude_a_folder_and_its_descendants() {
        let tree = sample();
        assert_eq!(
            move_destinations(&tree, "db"),
            vec![("ops".into(), "Ops".into())],
        );
        assert_eq!(
            move_destinations(&tree, "vacuum"),
            vec![
                ("ops".into(), "Ops".into()),
                ("db".into(), "Database".into()),
                ("pg".into(), "Database / Postgres".into()),
            ],
        );
    }

    #[test]
    fn name_suggestions_skip_shebangs_and_comment_punctuation() {
        assert_eq!(
            suggest_script_name("#!/bin/bash\ndf -h\n", NAME_SUGGESTION_MAX),
            "df -h"
        );
        assert_eq!(
            suggest_script_name(
                "# restart the agent\r\nsystemctl restart x\r\n",
                NAME_SUGGESTION_MAX
            ),
            "restart the agent"
        );
        assert_eq!(
            suggest_script_name("\n\n   \nls -la", NAME_SUGGESTION_MAX),
            "ls -la"
        );
        assert_eq!(suggest_script_name("", NAME_SUGGESTION_MAX), "");
        assert_eq!(suggest_script_name("#!/bin/sh", NAME_SUGGESTION_MAX), "");

        let long = "x".repeat(80);
        let suggested = suggest_script_name(&long, 10);
        assert_eq!(suggested.chars().count(), 10);
        assert!(suggested.ends_with('…'));
    }

    #[test]
    fn find_locates_nested_nodes() {
        let tree = sample();
        assert_eq!(node_name(find(&tree, "vacuum").unwrap()), "VACUUM");
        assert!(find(&tree, "nope").is_none());
        assert_eq!(parent_folder_id(&tree, "top"), Some(None));
        assert_eq!(parent_folder_id(&tree, "vacuum"), Some(Some("pg".into())));
        assert_eq!(parent_folder_id(&tree, "nope"), None);
    }
}
