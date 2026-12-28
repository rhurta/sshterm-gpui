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
- **PD4 — Saved workspaces (implemented for the supported GPUI surface).** Added
  validated, serializable JSON snapshots, deterministic listing, keyboard/palette
  save and open actions, dock reconstruction for known terminal connections,
  active-tab/focus restoration, and visible missing-connection reporting. Split
  ratios use weighted dock slot hints; SFTP/local tabs and terminal contents are
  intentionally excluded. See
  [docs/productivity-pd4.md](docs/productivity-pd4.md).
- **PD5 — Runner core and script variables (implemented).** The core runner now
  covers line-oriented parsing (`send`, `send_raw`, `expect`,
  `sleep`, `confirm`, `secret`, `run`), a 10-second default expect timeout with
  `timeout`/`on_timeout` policies, async execution through `Session` and
  `RunnerHooks`, cooperative cancellation between steps with limited in-flight
  hooks, depth-limited `run` nesting, variable schema and
  precedence/required/choice resolution, outbound-only protected secret
  interpolation with redacted `Debug`/reports, a 64 KiB ANSI-stripping
  chunk-safe `OutputBuffer`, and vault variable metadata read/save APIs with
  legacy-library compatibility. Conditionals, loops, output capture and GPUI
  session/post-login integration are not included. See
  [docs/productivity-pd5.md](docs/productivity-pd5.md).
- **S1 — Scripting: variables, expressions and conditionals (implemented).** The
  runner module is split into `parse`, `vars`, `expr`, `exec`, `scope` and
  `buffer`. Scripts gain `param:` input declarations (merged with the vault
  metadata, `param:` wins), `default:`, `set:`, `unset:` and `append:`, list
  values, an expression language and `if` / `elif` / `else` / `end` blocks. The
  literal-brace escape is now `\{{`, and `expect` uses one rule: `/expr/flags` is a regex,
  anything else is literal (the `expect_regex` alias was removed). See
  [docs/scripting-s1.md](docs/scripting-s1.md). `foreach` and the other control
  operations (S3) are not included.
- **S2 — Scripting: output capture and functions (implemented).**
  `Session::expect` now returns an `ExpectOutcome` (output before the match,
  matched text, truncation flag) and takes a `settle` time. `expect` gains
  `capture=`, `match=` and `echo=`; `prompt:` and `capture:` run a command and
  store its output; `_matched`, `_match` and `_prompt` are set by the runner;
  expressions gain 14 text and list functions. The GPUI output tap keeps 1 MiB
  and a capture that outgrows it fails. See
  [docs/scripting-s2.md](docs/scripting-s2.md).
- **S3 — Scripting: loops, control operations and limits (implemented).**
  `foreach: [i,] item in list` with `break` and `continue`, `return`, `exit`,
  `fail:` and `log:` (delivered through `RunnerHooks::log` and
  `RunReport::logs`). Runs are bounded: 1000 items per loop, 20000 steps, 10000
  items per list. Values that came from remote output are tracked, and sending
  one that contains control characters (as `send:`, `send_raw:` or a `capture:`
  command) is refused. See [docs/scripting-s3.md](docs/scripting-s3.md). The
  editor support and the progress panel (S4) are not included.
- **S4 — Scripting: editor support (implemented).** `runner::highlight` colours
  the console draft with theme colours (only when it looks like a script or a
  script is loaded), `runner::analyze` reports syntax errors and likely mistakes,
  and `runner::simulate_source` dry-runs a script with the real executor. The
  console gets a Check button (problems, simulated output and final variables)
  and a Log button with the `log:` lines of the last manual run; saving a script
  reports the problems in the status line without blocking the save. The first
  problems of the draft are listed under the editor as it changes, `run:` is
  resolved in the simulation, and the Log dialog also shows the variables at the
  end of the run (`RunnerHooks::finished`). Manual runs can use `confirm:` and
  `secret:`: the console asks them in dialogs (`script_prompts.rs`). The script
  help text was rewritten for S1 to S3. The console and a new selectable Log are
  now tabs of the dock's bottom area, and `width:` plus an echo strip that
  survives wrapped commands keep captures independent of the window size. See
  [docs/scripting-s4.md](docs/scripting-s4.md).
- **PD6 — Post-login and GPUI session integration (not implemented).** The PD5
  core runner/script-variable foundation is in place, but the GPUI session
  adapter, post-login flow and prompt UI remain unimplemented.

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
