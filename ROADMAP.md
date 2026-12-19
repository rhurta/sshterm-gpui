# SSHTerm GPUI roadmap

This repository is the native Rust + GPUI application. The former Tauri/Svelte
application is maintained separately in [rhurta/sshterm](https://github.com/rhurta/sshterm).

## Current implementation

The GPUI application and its shared Rust crates cover:

- Encrypted vault, connection/folder management, import and export.
- SSH sessions, jump hosts, local/reverse/SOCKS forwarding and tunnel management.
- SFTP browsing and transfers, plus local PowerShell and WSL sessions.
- Multi-pane workspace, draggable tabs, terminal rendering and session logs.
- Command console with Active, Selected and All broadcast modes, protected-session
  filtering, optional multi-target confirmation, scripts and syntax highlighting.
- Keyboard-first command palette (Ctrl+Alt+P) over one workspace action registry.
- Themes, localization, settings, lock behavior, tray integration and window-state
  persistence.

## Daily productivity milestones

The daily-productivity work lands in approval-gated milestones, one at a time.

- **PD1 — Command palette and action registry (implemented).** Ctrl+Alt+P opens a
  keyboard-first palette over the workspace's existing actions. Query focus,
  Up/Down selection, Enter execution, Escape dismissal and focus restoration are
  covered in [docs/productivity-pd1.md](docs/productivity-pd1.md).
- **PD2 — Connection metadata and recents (implemented).** Encrypted connection
  tags and notes, tag-aware tree search, config-backed recent connections in the
  tree and command palette, and a clear-recents action are documented in
  [docs/productivity-pd2.md](docs/productivity-pd2.md).
- **PD3 — Selective broadcast (in progress).** Existing Active, Selected and All
  modes, protected-session filtering and confirmation are in place. Folder, tag
  and workspace destinations resolved at send time, with the full safety and
  localization coverage, remain PD3 work. See
  [docs/productivity-pd3.md](docs/productivity-pd3.md).
- PD4–PD6 — workspaces, script runner and post-login expectations. Not started;
  each needs its own approval.

## Development and validation

Run the application and validate the workspace from the repository root:

```powershell
cargo run -p sshterm-gpui
cargo fmt --all -- --check
cargo test --workspace --locked
cargo build --workspace --locked --release
```

The Windows GitHub Actions workflow runs formatting, tests and the optimized
workspace build. It publishes the `sshterm-gpui-windows-x64` artifact.

## Project notes

- [GPUI implementation notes](docs/gpui-rewrite.md) — architecture, current behavior
  and implementation details.
- [Manual verification checklist](docs/gpui-manual-verification.md) — interactive
  acceptance checks.
- [GPUI port gaps](docs/gpui-port-gaps.md) — tracked follow-up work.
- The remaining `docs/` files contain feature designs, implementation history,
  test results and migration reference material.
