# GPUI rewrite — implementation notes

This repository contains the native Rust + GPUI implementation only. The former
Tauri 2 + Svelte 5 application is maintained separately in
[rhurta/sshterm](https://github.com/rhurta/sshterm). Everything described here
lives in the Cargo workspace at the repository root.

- **M1** (workspace shell, vault lock screen, local terminals, tabs, themes,
  command console) — done, verified interactively.
- **M2** (core SFTP / local-fs port, SFTP dual-pane UI, GPUI command console,
  connections tree, drag & drop, tiling, identity-color editing and tree tints,
  highlight, forwarding, jump hosts) — done and verified with scripted UI
  input + screenshots. Identity colors also resolve through inherited folder
  colors and mark connection tabs with a slim color bar beside the title while
  tinting terminal backgrounds.
- **Settings dialog** — ported with live search, theme and terminal preference
  updates (including scrollback size), background image and opacity, startup
  window backdrop, the global highlight-rule tester, config persistence,
  shortcut help, session-log controls, and the lock-behavior options (keep
  terminal sessions, tunnels or SFTP sessions open while locked). Sections are
  sorted into Language / Appearance / Terminal / Keyboard / Behavior /
  Diagnostics with separator lines, standard gpui-kit controls and outlined
  buttons. Windows close-to-tray behavior and tray restore/exit are implemented
  and manually verified. Remaining migration and feature-parity notes are in the
  [GPUI parity checklist](./gpui-tauri-parity-checklist.md).

Run it:

```sh
cargo run -p sshterm-gpui            # debug (UI deps are opt-level 3, see below)
cargo test --workspace --locked
cargo build --workspace --locked --release
```

`Cargo.toml` forces `opt-level = 3` for `gpui-pre`, `gpui-component`,
`alacritty_terminal`, `rustybuzz`, `taffy`, `ttf-parser` in dev builds —
without this, debug GPUI is unusably slow.

The Windows CI GPUI job runs the workspace test and build commands above and
publishes `sshterm-gpui-windows-x64` with the release executable. Tests
marked as ignored, such as those requiring local SSH servers or an interactive
console, are not run by this job.

## Workspace layout

| Crate | Role |
| --- | --- |
| `crates/sshterm-core` | Headless domain: vault crypto/store, config, sessions, OpenSSH transport, SFTP, local filesystem, highlight rules, askpass, paths, logging. No UI deps. |
| `crates/sshterm-terminal` | GPUI terminal view vendored from kivutar/zzy, with a pluggable I/O backend instead of a hardcoded local PTY. |
| `crates/sshterm-gpui` | The app: workspace, connections tree, connection dialog, terminal panels, command console, lock screen, theme bridge. |

`crates/gpui-terminal` is a legacy crate excluded from the workspace.

### sshterm-core modules

- `vault/`, `vault_service.rs`, `store/` — Argon2id-derived key,
  ChaCha20-Poly1305 vault encryption (RustCrypto crates), TOML-backed
  connection/folder store. `store::highlight_resolve(vault, connection_id)`
  resolves folder-inherited highlight rule sets.
- `session.rs` — prepares an SSH session: resolves jump chain, forwards
  (`store::resolve_forwards`), identity, known-hosts path; enforces the jump
  credential guards (below).
- `transport/openssh.rs` — builds the `ssh.exe` command line, generates the
  per-session `-F` config (ProxyJump hops, known-hosts with spaces), spawns
  via `portable-pty`, askpass wiring. Also contains an independent-tunnel API
  (`build_tunnel_command` / `spawn_tunnel_process`) for application-owned
  tunnel processes. Session forwards ride the session's ssh command
  (`-L/-R/-D` + `ExitOnForwardFailure=yes`); independent forwards are managed
  by `TunnelManager` and exposed in the GPUI Tunnel Manager/title-bar status.
  The manager shows saved descriptions and endpoints for enabled and disabled
  forwards; only enabled forwards are sent to OpenSSH.
- `sftp.rs`, `local_fs.rs` — ported from the Tauri backend (M2); drive the
  GPUI SFTP dual-pane panel (`sftp_panel.rs`).
- `highlight.rs` — TOML rule sets → compiled `Matcher` (regex cache). Limits:
  100 lines / 4096 bytes per line / 64 KiB sample / 32 sets / 500 matches per
  rule. Scopes: `prompt`, `command`, `output`, `any`; char-offset ranges.
- `askpass/` — helper executable + pipe protocol for password prompts.
- `paths.rs` — portable deployment: config/vault/highlight dirs resolve next
  to the executable (or the configured data dir), so an **existing vault from
  the Svelte app can be opened** by placing the GPUI exe next to the same
  `config/` folder, or pointing the lock screen at it.

### sshterm-terminal (vendored)

Vendored from <https://github.com/kivutar/zzy> — MIT, (c) 2026 Jean-André
Santoni. Local changes (documented in `src/lib.rs` header):

- local-shell `pty.rs` replaced by `backend.rs` (`TerminalIo` / `OutputSink`
  traits) so the same view renders local PTYs and ssh sessions;
- settings trimmed to terminal options; i18n routed through a translator hook
  (`sshterm_terminal::i18n::set_translator`) into the `rust-i18n` catalogs in
  `crates/sshterm-gpui/locales/{en,es}.yml`, with English fallbacks;
- **highlight overlay added**: `HighlightSpan { start, end, fg, bg, bold }`,
  `TerminalView::set_highlight(HashMap<i32, Vec<HighlightSpan>>)`,
  `highlight_snapshot() -> (i32, Vec<String>)`.

Line keys are stable grid lines (`line_idx - history_size`), so spans survive
scrollback growth. `render.rs` applies per-cell char-range overrides **before**
run-extend comparison; when spans overlap, later rules win
(`spans.iter().rev().find(...)`).

### sshterm-gpui modules

- `workspace.rs` — panes/split tree, tab strips, drag & drop, focus, opening
  connections/local shells into the targeted pane. Settings is at the bottom
  of the vertical toolbar and is only rendered after the vault is unlocked.
- `connection_tree.rs` — folders with counts, identity color dots, lock icons
  on protected rows, built-in **PowerShell** and **WSL** rows that cannot be
  deleted, and a 32 px header (matching the tab strip) with icon-only **New connection**, **New folder**,
  **Import**, and **Export** actions (tooltips describe each action). Row context
  menus provide Connect, Edit…, Duplicate, New connection…, New folder…,
  Rename…, and Delete. Typing while the tree has focus moves to the search box and seeds it with the typed character; Down leaves the search box and hands navigation to the tree's own arrow keys.
- `import_dialog.rs` / `export_dialog.rs` — connection-tree import/export flows
  backed by `sshterm_core::store`. Import supports OpenSSH `~/.ssh/config`,
  PuTTY's Windows registry, WinSSHTerm `connections.xml`, and SSH Term JSON
  exports (so an export can be restored on another machine); it previews
  candidates, skipped entries, warnings and notices before applying, with a
  duplicate policy (`skip` or `copy`). Export writes either the full JSON
  connection payload (including plaintext secrets, with an explicit warning) or
  an OpenSSH client config (without passwords or private-key contents). Both
  dialogs use the native file chooser; file parsing/writing runs off the UI
  thread. `file_picker.rs` provides the native open/save chooser wrapper.
- `properties_panel.rs` — selected connection or folder as a searchable,
  editable property/value grid: no node id, every saved parameter (name, host,
  port, user, auth method, keepalive, protection, terminal colors, SFTP port and
  start folder, highlight sets), jump hosts and forwards as read-only rows,
  identity-color swatches with inheritance plus a small color picker and a text
  "Clear" action, and masked secrets behind an eye control. Text fields save on
  Enter or blur through the store. The auth method is a gpui-kit combobox that
  decides which credential row exists — password field, key file with a Browse
  action, or neither for the agent — and switching it reloads that method's saved
  secret so a passphrase never appears as a password. Highlight sets are a
  searchable multi-select combobox. Edit opens the connection dialog from the
  header for jump hosts and forwards.
- `file_picker.rs` — thin wrapper over `rfd`: it opens the operating system's
  file chooser on a blocking worker, starting in the saved key's folder, and
  applies the chosen path on the UI thread. No browser of our own is shipped.
- `connection_dialog.rs` — sections General / Auth / Advanced / Jumps /
  Tunnels / SFTP / Highlight / Colors; the Auth section is an explicit method
  combobox (no inference from filled fields) that shows the password field or the
  key file with a Browse action; jump-hop rows with disable/reorder/remove;
  add-hop searchable combobox lists other saved connections (self excluded); SFTP
  port and start folder are edited here as well.
- `terminal_panel.rs` — wraps `TerminalView`, owns the `HighlightLayer`
  (snapshot-compare cache: re-matches only when the visible buffer changes)
  and hex-color parsing for rule colors.
- `console.rs` — command console (send-to targeting, broadcast confirmation).
- `sftp_panel.rs` — SFTP dual-pane browser (local + remote), opened from the
  tree's **Open SFTP** action. See the SFTP section below.
- `settings_dialog.rs` — sizeable searchable settings dialog. Sections are
  collected and sorted, separated by `Separator::horizontal()`, and use
  gpui-kit `Label`, `Checkbox`, `Input`, `Slider`, `DropdownButton` and outlined
  `Button`s. Theme, appearance and terminal behavior (including scrollback lines)
  apply live; unsupported shell behavior is identified in the dialog and tracked
  in the parity checklist.
- `lock_screen.rs` — vault unlock, themed from `config.toml` before unlock. The
  reverse transition lives in `Workspace::lock` (title bar, tray, Ctrl+Alt+L),
  which honors the keep-open preferences before dropping the vault.
- `dev_unlock.rs` — development-only lock-screen shortcut: submits
  `SSHTERM_DEV_PASSWORD` once (compiled out of release builds; see Testing).
- `theme.rs` — maps the 7 persisted `AppTheme` ids (dark, light, nord, mocha,
  macchiato, frappe, latte) to gpui-component theme mode + terminal
  `ThemeChoice` palettes. Theme ids are persisted; never rename them. It also
  sets the description-list label tokens the properties grid uses, which would
  otherwise keep the component's unthemed default.

## Feature semantics worth knowing

### Highlight

- Rule sets are resolved **once at tab open** (folder inheritance included).
  Editing a rule TOML affects newly opened tabs, not running ones.
- Pipeline: core `Matcher` → panel `HighlightLayer::refresh` (skips work when
  `highlight_snapshot()` is unchanged) → `set_highlight` → renderer overrides.
- Local shells get no rule sets; only their own ANSI colors render.
- Verified live: prompt/command/output scopes, IP/error rules, span stability
  across scrollback paging and tab switches, no leakage between tabs.

### SFTP

- `sftp_panel.rs` is a center-dock tab ("SFTP · {name}") with two independent
  panes: **Local** (`local_fs`) and **Remote** (a dedicated russh SFTP session
  opened via `SftpManager::open_prepared`, separate from any terminal session).
  Closing the tab closes the SFTP session.
- Each pane, top to bottom: an action toolbar (new-folder / rename / delete,
  then Upload / Download at the right); a path row (drive picker on **Local**,
  up, refresh, an editable path input and a **Go** button); a name filter;
  sortable Name / Size / Modified column headers; and a `uniform_list` of
  entries (icon, name, size, modified) whose rows line up under those headers.
- **GPUI gotcha:** `uniform_list` lays each item out as a root with a definite
  width, so a width-auto row element shrink-wraps to its content and the
  size / modified cells bunch up under the wrong headers. Give the row an
  explicit `.w_full()`. (Same reason the list itself needs `.h_full()` inside
  a sized flex container — `Auto` sizing has no intrinsic height.)
- Selection: click, ctrl+click (toggle), shift+click (range), plus keyboard —
  Up/Down move, Shift+Up/Down extend, Enter opens; Left goes to the parent
  folder of that pane and Right opens the selected folder (no-op for files and
  symlinks); typing jumps into the filter, where Down selects and Enter opens
  the focused folder and clears the filter. Upload / Download act on the
  source pane's selection and target the other pane's current directory.
- Delete removes files and symlinks; directories only when **empty** (matching
  the Svelte app). Failures are reported in a dismissible panel-level notice
  banner, not the per-pane error field — a pane refresh (which every delete
  triggers) would wipe a per-pane error and make the failure invisible.
- Transfers run in core (`transfer_start`) and report progress through an
  emitter bridged to the panel; transfer rows render in a bottom strip with
  per-item progress, cancel and **Clear finished**. The strip is a resizable
  panel (80–400 px) that collapses while there are no transfers. On completion
  the destination pane auto-refreshes (download also refreshes local),
  mirroring the Svelte `SftpBrowser`.
- Overwrite conflicts: `transfer_start` returns conflicting destination names
  and no transfer id when `overwrite=false`; the panel then opens an
  "Overwrite existing files?" dialog whose OK re-runs the transfer with
  `overwrite=true`.
- **GPUI gotcha:** a dialog opened from inside `Render::render` registers but
  its entrance animation never advances (stuck at zero visibility — invisible
  yet focusable). Open dialogs from event handlers, or defer out of the render
  pass with `window.defer` (the conflict dialog is queued in `pending_conflicts`
  by the async completion and opened via `defer`).
- **GPUI gotcha:** `cx.subscribe` callbacks already receive `&mut Self` as
  their first argument; calling `weak.update(cx, …)` on the same entity inside
  the callback panics ("already being updated"). Use the first argument.
- Verified live against a real server: connect (ssh-agent, legacy fallback
  when session binding is rejected), browse both panes, mkdir/rename/delete on
  both sides, double-click + typed-path navigation, filter and keyboard
  navigation, multi-select (mouse and Shift+arrows), upload/download with
  progress and auto-refresh, overwrite dialog, go-up, resizable transfers
  strip, delete-failure notice, layout presets keep the tab, tab close drops
  the session.

### Jump hosts

- Hops are rendered into a generated per-session ssh config passed with `-F`;
  disabled hops are skipped by `resolve_jump_chain`.
- Guards (surfaced as tab errors):
  - `jump_ambiguous_credentials` — `user@host` must be unique across hops and
    target, because Windows askpass prompts omit the port and identical
    identities would receive each other's passwords.
  - `jump_key_auth_unsupported` — per-hop key paths are rejected (one askpass
    identity per chain).
- Chain auth uses the ssh-agent / default identity; passwords go through
  askpass.

### Windows ssh.exe quoting quirks (bugs found & fixed during E2E)

1. **`-o` values must not contain literal quote characters.** ssh.exe fails
   with `command-line line 0: invalid quotes`. `std::process::Command` escapes
   `"` as `\"` and delivers literal quotes; bash-quoted args arrive unquoted
   (CRT quote-toggle), which is why interactive probes misled us. Fix:
   space-free known-hosts paths go on the command line verbatim
   (`-o UserKnownHostsFile=C:/...`); paths **with spaces** move into the `-F`
   config file, whose parser handles quoted paths correctly
   (`session_config_needed` in `transport/openssh.rs`).
2. **`-F` paths must use forward slashes.** ssh.exe re-spawns itself for
   ProxyJump hops and strips backslashes from the config path
   (`Can't open user config file C:Usersrodol...`). The `-F` argument is now
   emitted with `\` → `/`.
3. **MSYS ssh ≠ Windows OpenSSH.** Git Bash `/usr/bin/ssh` cannot talk to the
   Windows ssh-agent named pipe; it silently offers only file identities.
   Always use `/c/Windows/System32/OpenSSH/ssh.exe` (and `ssh-add.exe`,
   `ssh-agent.exe`) when testing agent auth from a shell. In `cargo test`
   launched from Git Bash, prepend that dir to `PATH` so the E2E tests resolve
   the right `ssh`.

### Forwarding

Session-bound forwards are appended to the session ssh command (`-L/-R/-D`)
with `ExitOnForwardFailure=yes`, so a failed bind kills the session with a
visible error instead of silently continuing. Verified live: `127.0.0.1:8080`
LISTENING owned by the ssh child, HTTP request forwarded through the remote
box. Independent tunnels (no terminal session) are managed separately: the
Tunnel Manager lists all saved forwards, including disabled ones, and shows
their descriptions, endpoints and runtime states. Only enabled forwards start;
stopping releases the SSH process and allows a later restart.

### Drag & drop / tiling

- Tabs drag between panes (reorder on strip, move on body, split on edge) and
  keep the terminal alive — sessions live in the workspace, not in pane state.
- Connections drag from the tree onto a pane to open there.
- Known quirk: dropping on empty workspace space appends a new pane at the
  end rather than splitting the nearest one.

### Pane keyboard navigation and tab menus (Phase A)

- `Ctrl+Alt+1..4` switch layout presets; `Ctrl+Alt+Left/Right/Up/Down` focus the
  neighboring pane; `Ctrl+Alt+,` / `Ctrl+Alt+.` cycle panes; `Ctrl+Alt+Shift+Arrows`
  move the active tab into the neighboring pane. All are handled in the
  AltGr-aware `intercept_keystrokes` closure in `workspace.rs`; neighbor math
  lives in `pane_nav.rs` (rect overlap over the dock `PaneTree`, unit-tested).
- Saved-connection terminal tabs carry a lock/unlock **broadcast protection**
  control in the title; toggling it writes `Connection.protected` through the
  store and fans out to every open tab for that connection.
- Terminal and SFTP tab titles open a **right-click context menu** with **Close
  all but this tab** and **Close all tabs in this pane**, matching Svelte. The
  base `Tab` only stops propagation for left clicks, so a `context_menu` on the
  title bubbles correctly (the dock's own ellipsis menu appears only in
  single-panel title mode).
- Tabs opened through a jump chain show a compact **`↗ hop +N`** badge in the
  accent color; the full route is the tab-menu tooltip.
- Opening WSL asks which distribution to use when more than one is installed.

### Tree selection and shared chrome tokens

- `Workspace::active_connection_id` derives the saved connection behind the
  focused pane (terminal panel, or the active SFTP tab when no terminal holds the
  flag) and `Workspace::sync_tree_selection` is the single writer of the tree
  highlight, called from every open, activate, move and close path.
- `ConnectionTree::rebuild` restores the selected id across rebuilds, and
  `select_connection` expands only the node's ancestors and scrolls it into
  view; a row's identity colour is a left border so it cannot hide the selection.
- Dialogs size from `theme::dialog_size(window.viewport_size())` and text uses
  `theme::text::{HERO, SECTION, BODY, CONTROL, META}`; icons use
  `theme::ICON_ROW` or `theme::ICON_TOOLBAR`.

## Testing

### Unit suites (most recently verified)

- `sshterm-core`: 189 passed, 4 ignored E2E tests (below).
- `sshterm-terminal`: 34 passed, 1 ignored.
- `sshterm-gpui`: 53 passed (run with `--locked`; includes the `pane_nav`
  geometry tests, the lock-plan tests, the type-to-search tests and the
  lock-option search tests).

### Development lock-screen shortcut

Debug builds submit a master password once, when the lock screen first draws, so
a development session does not retype it. The password comes from
`SSHTERM_DEV_PASSWORD`, or from the file `config/dev-password` beside the
executable (for the dev build: `target/debug/config/dev-password`, ignored by
git together with the vault):

```powershell
$env:SSHTERM_DEV_PASSWORD = '<your dev vault password>'
cargo run -p sshterm-gpui

# or, once, so every launch picks it up:
Set-Content target\debug\config\dev-password -Value '<your dev vault password>' -NoNewline
```

It creates the vault when none exists next to the executable
(`config/sshterm.vault`) and unlocks it when one does; a wrong password just
shows the usual error on the lock screen. The value is used once per process, so
a Lock followed by an unlock requires typing the password again. Release builds
do not compile this path at all
(`#[cfg(debug_assertions)]` in `dev_unlock.rs` and `lock_screen.rs`), and a
launch without either source behaves exactly like the shipped app. The variable
is inherited by the processes the app spawns (`ssh.exe`), so keep both sources to
a development machine and never point them at a real vault.

### Ignored E2E tests (`transport/openssh.rs`)

`real_ssh_completes_a_jump_chain_with_a_fresh_known_hosts` — **verified
green** against two temporary WSL sshd instances:

```sh
SSHTERM_E2E_HOP_PORT=22221 SSHTERM_E2E_TARGET_PORT=22222 SSHTERM_E2E_USER=root \
PATH="/c/Windows/System32/OpenSSH:$PATH" \
cargo test -p sshterm-core real_ssh_completes_a_jump_chain -- --ignored --nocapture
```

Fixture recipe (WSL, keys + configs in a temp dir `$D` visible as `/mnt/c/...`):

1. `ssh-keygen -t ed25519` for hop host key, target host key, and a client key;
   client pub → `$D/authorized_keys`.
2. Two sshd configs: `Port 22221/22222`, `ListenAddress 127.0.0.1`,
   `HostKey $D/{hop,target}_key`, `AuthorizedKeysFile $D/authorized_keys`,
   `PasswordAuthentication no`, `KbdInteractiveAuthentication no`, `UsePAM no`,
   `StrictModes no` (drvfs perms), `PidFile`, `LogLevel VERBOSE`, `-E logfile`.
3. Start both with `wsl -u root -e /usr/sbin/sshd -f <conf> -E <log>`;
   Windows reaches them via WSL2 localhost forwarding.
4. Load the client key into the **Windows** agent
   (`/c/Windows/System32/OpenSSH/ssh-add.exe $D/client_key`); the test sets
   `key_path = None` so auth must go through the agent.
5. Asserts: output contains `SSHTERM_E2E_OK` and the fresh known_hosts file
   has exactly 2 lines (hop + target host keys).
6. Cleanup: kill sshd via pidfiles, `ssh-add -d` **only** the scratch key,
   remove `$D`.

`real_ssh_password_hop_is_not_starved_by_agent_keys` — needs a
password-auth sshd hop with `MaxAuthTries` lower than the agent key count;
not run (no password fixture). Env vars documented in the test header.

### Scripted UI verification

Harness: `%LOCALAPPDATA%/Temp/sshterm-ui-test/uitest.ps1` (not in repo).
Actions: `shot|keys|click|dblclick|rclick|drag|activate|rect`, SendKeys syntax,
saves PNGs to the CWD. Verification screenshots from the highlight/jump-host
sessions are archived in `%LOCALAPPDATA%/Temp/sshterm-ui-test/shots/`.
Gotchas: kill `sshterm-gpui.exe` before rebuilding; background launches need
long timeouts; delayed "exit code 1" task notifications are reaps of old
killed launches, not new failures; if captures go black check the input
desktop / screen saver.

## Components used — authors & licenses

| Component | Version | Author / project | License |
| --- | --- | --- | --- |
| gpui (`gpui-pre` snapshot of zed@f126950) | 0.3.14 | Zed Industries (Nathan Sobo et al.) | Apache-2.0 |
| gpui-kit (facade: gpui + base + component + assets) | 0.11.0 | Longbridge (gpui-kit maintainers, huacnlee) | Apache-2.0 |
| gpui-component (styled widget library) | 0.11.0 | Longbridge (huacnlee and contributors) | Apache-2.0 |
| zzy terminal view (vendored into `sshterm-terminal`) | snapshot | Jean-André Santoni (kivutar) | MIT, (c) 2026 |
| alacritty_terminal (VT parser / grid) | 0.25.1 | Alacritty project contributors | Apache-2.0 |
| portable-pty (local shells, ssh spawn) | 0.9 | Wez Furlong / WezTerm project | MIT |
| russh / russh-sftp (core SSH/SFTP protocol) | 0.65.2 / 3.0.1 | russh contributors (Eugeny et al.) | Apache-2.0 |
| rfd (native file chooser for SSH key fields) | 0.18 | PolyMeilex and contributors | MIT |
| argon2, chacha20poly1305, hmac, sha1 (vault crypto) | — | RustCrypto project | MIT/Apache-2.0 |
| Catppuccin palettes (mocha/macchiato/frappe/latte) | — | Catppuccin organization | MIT |
| Nord palette | — | Sven Greb (arcticicestudio) | MIT |

Local modifications to vendored code are listed in the
`sshterm-terminal` section above; the vendored LICENSE is kept in
`crates/sshterm-terminal/LICENSE`.

## Deferred / not yet ported

- Settings: **localization is now live** for the lock screen, settings dialog,
  workspace title bar, connection tree, terminal panel, terminal context menu and
  multi-line paste confirmation, tunnel manager, import/export dialogs,
  connection editor, properties pane, command console, SFTP panel, scripts
  dialog, highlighting tester and tray menu, via rust-i18n catalogs in
  `crates/sshterm-gpui/locales/{en,es}.yml`; the language selector in Settings
  (and on the lock screen) applies `set_locale` immediately and persists. Theme
  names intentionally stay in English, and the native tray menu picks up a
  language switch on the next launch. Terminal diagnostics now include typed size/layout metrics (terminal view, dock
  panel, workspace row) written only when sizes change; buffer-change and redraw
  events remain. Vault lock and its keep-open options are live-verified (each
  option alone, all on, and all off; kept tabs stay usable after unlock).
- Workspace / connection management: import/export flows are implemented and
  manually verified, including JSON export → JSON import round-trips with folder
  hierarchy, auth and duplicate policy. WSL distribution selection is
  implemented and live-verified with a multi-distro machine.
- Tunnels / application shell: independent tunnel start/stop is live-verified,
  and the main window restores its last size/position/maximized state, clamped to
  a connected display. The separate-password scripts-library unlock path is
  live-verified too.
- See the [GPUI parity checklist](./gpui-tauri-parity-checklist.md) for the
  migration reference and agreed implementation order.
- The old Svelte app's docs (`docs/*.md`, `.agents/skills/sshterm-ui-design`)
  describe the Tauri stack; this file is the reference for the GPUI port.
