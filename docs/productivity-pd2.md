# PD2 — Connection metadata and recents

PD2 adds encrypted tags and notes to saved connections and tracks recent
connections in the non-secret application config.

Connection tags and notes are serialized with each `Connection` in the vault.
Older vaults deserialize with empty metadata, and vault imports/exports preserve
the fields through the existing connection serialization. Tags are trimmed,
case-insensitively deduplicated, limited to 32 characters each and 20 per
connection. Notes are plain text with a 10 KB UTF-8 byte limit.

The GPUI properties pane edits both fields and reports validation errors without
discarding the user's input. The connection tree shows tag chips and a note
marker with the first non-empty note line as its tooltip. Search supports
case-insensitive free-text matching across connection details, tags and notes;
each `#tag` token is an exact tag filter, and multiple filters combine with AND.

The recent list stores only connection IDs and Unix-millisecond timestamps in
`config.toml`, keeps the newest 20 entries, removes deleted IDs when the vault
is available, and survives restarts. Recent connections appear in the tree and
the command palette. The tree and palette both provide a clear-recents action.
The command palette also filters saved connections by `#tag` tokens; each
additional tag narrows the results, and typing `#` offers matching saved tags
that can be selected to complete the current token.

## Validation

- Core tests cover legacy vault defaults, metadata serialization round-trips,
  tag/note limits and AND tag-filter behavior.
- Config tests cover persistence, de-duplication, the 20-entry cap, pruning and
  clearing recents.
- The palette test suite verifies grouped action/recent command paths.

The Tauri application is unchanged.
