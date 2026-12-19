# PD3 — Selective broadcast

Status: in progress.

## Goal

Extend the GPUI command console so a command can be sent to an intentional set
of connected sessions. PD3 builds on the existing Active, Selected and All
broadcast modes and adds saved-connection folder and tag destinations, resolved
against the current vault when a send starts.

## Existing behavior

The console resolves targets at send time, ignores disconnected sessions and
deduplicates session IDs. Active targets the active connected session. Selected
targets checked sessions; All targets every eligible connected session.
Protected sessions are excluded from Selected and All unless explicitly opted
in; Active is a deliberate single-session action. Multi-line commands and
multi-target broadcasts can require confirmation. Sends run sequentially in
target order and report successes and failures.

## PD3 scope

- Add folder, tag and workspace destinations while retaining Active, Selected
  and All behavior.
- Resolve dynamic destinations at send time using current connection metadata.
  Folder and tag matching should use PD2 connection metadata where applicable.
- Preserve the configured permanent-destination limit and protected-session
guard. Require confirmation for dangerous commands and multi-target sends.
- Localize new labels and status text, and cover target resolution and safety
  behavior with deterministic unit tests.

PD3 does not include live keystroke mirroring, the former Tauri application,
workspaces as a product feature (PD4), the script runner (PD5), or post-login
expectations (PD6).

## Verification

The milestone acceptance checks are `cargo fmt --all -- --check` and
`cargo test -p sshterm-gpui`. They have not been run as part of this documentation
update. See [PD2](productivity-pd2.md) for the connection metadata contract.
