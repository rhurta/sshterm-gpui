# PD4 saved workspaces — approval plan

Use this checklist to review saved workspace persistence and restore behavior. Automated results below are the observed results from the implementation run; rerun both commands on the review commit and record fresh output before approval.

## Automated verification

1. Run `cargo fmt --all -- --check` — expected to exit 0 with no formatting changes.
2. Run `cargo test -p sshterm-gpui` — expected to exit 0; review the focused workspace tests and any GPUI/model coverage.
3. Run `cargo test --workspace --locked` — observed run: 416 passed, 5 ignored, 0 failed. The command must exit 0 on the review commit. The observed count is a reference, not a substitute for rerunning.

## Manual approval

Use a test profile with at least four saved connections. Avoid real credentials in sample names or descriptions.

1. **Save from keyboard and palette.** Arrange four connections in a nested horizontal/vertical split; set a non-default tab order, active tab, focused panel, connection-sidebar visibility, and command-console visibility. Save using Ctrl+Alt+S, confirm the name field is focused first, and enter a name plus optional description with surrounding whitespace. Repeat from the command palette. Pass when each action creates a separately listed snapshot and the palette rows appear in filename order.
2. **Duplicate-name protection.** Save a workspace, then submit the same sanitized name again with a changed description or layout. Pass when a localized warning says to choose another name, the dialog remains open with the typed name and description unchanged, and the original JSON contents remain byte-for-byte unchanged. Then save a unique name and confirm that normal saving still succeeds.
3. **Inspect persisted JSON.** Open the saved snapshot file. Pass when it represents the named tree, split orientation/ratios, ordered connection IDs, active connection, focus path, trimmed description, connection-sidebar visibility, and command-console visibility in `visibility.sessions`, and contains no credentials or terminal contents. Do not expect SFTP tabs or local shells to be represented.
4. **Restore.** Change the current layout, sidebar visibility, and command-console visibility, then select the snapshot in the palette. Pass when the nested four-panel arrangement, tab ordering, active tabs, focus marker, sidebar visibility, and command-console visibility are restored. Split ratios are converted to weighted 1000-unit slot hints, so allow for viewport-related adjustment rather than requiring pixel-identical proportions.
5. **Missing connection recovery.** Remove or make one referenced connection unavailable, then restore the snapshot. Pass when available connections reopen, the missing ID is omitted from the rebuilt dock, and a visible notification reports the missing connection while the remaining workspace stays usable.
6. **Localization.** Switch the UI between English and Spanish and inspect the save action, duplicate-name warning, optional description label, command-palette entries, and relevant restore/missing-connection text. Pass when the strings are present and readable in both locales.

## Approval record

Record review commit, command exit codes and summaries, each manual check as pass/fail, and any defect with reproduction steps. Approve PD4 only when both commands pass and all applicable manual checks pass. Do not infer concurrency guarantees or dialog behavior from this checklist; they are not specified by the current implementation report.
