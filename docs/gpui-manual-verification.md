# GPUI live-verification checklist

Remaining manual checks after the December 2026 runs that verified vault lock
keep-open options (§1.1), local/reverse/SOCKS tunnel start-stop (§1.2), the
jump-route badge (§1.6), the Spanish pass (§2.1), terminal diagnostics (§2.2),
the WSL picker (§2.4) and window geometry (§2.6). Tick the matching boxes in
`gpui-port-gaps.md` and `gpui-tauri-parity-checklist.md` as items pass, and note
the hardware limits.

## How to run

- Dev build: `target\debug\sshterm-gpui.exe` (auto-unlocks once from
  `target\debug\config\dev-password`; later unlocks need the master password).
- Debug log: `target\debug\logs\debug.log`; session logs in the same `logs/`
  folder.
- Keep `SSHTERM_DEV_PASSWORD` / `dev-password` on a development machine only.
- Use a disposable vault and non-production credentials.

## 1. Jump-route badge (register §1.6) — verified live 2026-12

- [x] Save a connection with a **2-hop** chain (`A → B → target`).
- [x] Open it: the tab shows `↗ A +1` (first hop + remaining count).
- [x] Hover the tab/badge: tooltip shows the full `A → B → target` route.
- [x] Open a **1-hop** connection: badge shows `↗ A` with no `+N`.
- [x] Open a **direct** connection: no badge.
- [x] With two tabs (1-hop and 2-hop) confirm each badge matches its tab.

## 2. Localization pass (register §2.1) — verified live 2026-12

Switch Settings → Language → **Español** (applies immediately, no restart).
Check each surface for Spanish text and no leftover English/placeholders:

- [x] Lock screen: title, password labels, errors, and its language selector.
- [x] Settings: every section, search results, hints, save/save-error text.
- [x] Workspace title bar and tree header/context menus.
- [x] Terminal tab right-click menu: Abrir enlace, Copiar enlace, Copiar,
      Pegar, Seleccionar todo, Seleccionar nada.
- [x] Link hint: `Ctrl+clic para abrir`.
- [x] Multi-line paste warning: title, `%{lines}` count, Pegar/Cancelar.
- [x] Tunnel Manager: title, search, statuses, Iniciar/Detener/Iniciar todos/
      Detener todos, empty and vault-locked states.
- [x] Import dialog: title, source list (OpenSSH/PuTTY/WinSSHTerm/JSON), path,
      Explorar, Vista previa, Importar, result and reason/notice lines.
- [x] Export dialog: title, format list, JSON plaintext warning, Elegir
      archivo…, result line.
- [x] Native file-picker titles: "Elegir el archivo de origen" (import) and
      "Elegir un archivo de clave privada" (key picker).
- [x] Connection editor, properties pane, command console, SFTP panel, scripts
      dialog, highlight tester.
- [x] Restart with Spanish selected: it persists.
- [x] Tray menu is Spanish after the restart (known: the native menu is built
      once at startup, so the switch only reaches it on relaunch).
- [x] Theme names stay in English (intentional) and everything else switches.
- [x] Switch back to English and spot-check two or three screens.

## 3. Terminal diagnostics (register §2.2) — verified live 2026-12

- [x] `debug.log` contains `session.created transport=ssh` / `session.ended`.
- [x] `terminal.resize.request` and `terminal.resize.complete` appear.
- [x] `terminal.metrics` lines appear after a resize; repeated resizes to the
      same size do not append duplicates.
- [x] Scrolling produces no `terminal.buffer.change` events — known
      implementation gap, record it as blocked, not a failure.
- [x] `clear`/screen erase produces no erase event — same gap.
- [x] Log contains no output text, terminal content, or SSH keys. With
      `debug_logging` on it now records raw `input.key.down` /
      `input.replace_text` / `input.replace_and_mark` events (every typed
      character) to debug the native text input; treat debug.log as sensitive.
- [x] Session log files (`logs/<connection>_<stamp>.log`) match the configured
      log mode.

Command: `Get-Content target\debug\logs\debug.log -Tail 40`

## 4. WSL distribution picker (register §2.4) — verified live 2026-12

This machine lists **Ubuntu**, **docker-desktop** and **wsl-vpnkit**
(`wsl -l -v`), so the multi-distro path is testable.

- [x] Open a WSL terminal from the tree: a picker lists the installed distros.
- [x] Choose **Ubuntu**: the session opens inside Ubuntu (`wsl.exe -d Ubuntu`).
- [x] Cancel the picker: nothing opens, app stays responsive.
- [ ] With a single distro installed the default opens without a picker
      (hardware limit on this machine unless one is temporarily unregistered).
- [ ] With WSL absent the error path is shown (not testable without uninstall).
- [x] Drag-to-pane still opens the default distro.

## 5. Scripts library with its own password (register §2.5) — verified live 2026-12

The dev `config/` folder had a `scripts.vault` protected by a password different
from the connections master password, so the unlock prompt was reachable.
(Without a separate-password file the library opens silently with the master
password, which is why the interface never appeared before.)

- [x] Open Scripts while locked: masked password field + **Unlock**.
- [x] Wrong password: inline error, dialog stays open.
- [x] Empty password: validation error, no request sent.
- [x] Cancel: returns to the locked scripts dialog without crashing.
- [x] Correct password: list loads and console favorites refresh.
- [x] Lock the vault: scripts library closes; reopening prompts to unlock.
- [x] Relaunch the app with a separate-password scripts vault: unlock is
      requested again and succeeds.

## 6. Window size/position (register §2.6) — implemented, verified live 2026-12

Native geometry persistence is in scope (requested 2026-12) and implemented:

- [x] Non-secret `[window]` fields in `config.toml` (`x`, `y`, `width`,
      `height`, `maximized`).
- [x] Save on move/resize/maximize (debounced 500 ms) and on close.
- [x] Restore inside the desktop bounds; oversized or off-screen rects are
      clamped to a connected display, with unplugged-display fallback.
- [x] Multi-monitor: the display containing the saved centre, else the largest
      overlap, else the nearest display.
- [x] Minimized/maximized state: `maximized = true` keeps the restore rect and
      reopens maximized.
- [x] Verified live: a saved 1100×700 at (300,200) reopened with an identical
      client rect and a maximize round-trip reopened maximized.

## 7. Full parity walk and interaction checks

- [ ] Walk `gpui-tauri-parity-checklist.md` against the documented migration
      baseline; remove intentionally out-of-scope rows.
- [ ] Keyboard-only: tab order, Enter/Esc in dialogs, shortcuts, focus returns
      to the terminal after a dialog closes.
- [ ] Errors: locked vault during import/export/tunnel start, bad import path,
      unreadable file, missing WSL.
- [ ] Empty states: empty vault, no search matches, no configured tunnels, no
      scripts, disconnected session.

## 8. Optional: remaining lock combinations

The five representative rounds already passed (all off, all on, each option
alone). If exhaustive coverage is wanted: terminal+tunnels, terminal+SFTP,
tunnels+SFTP. Expect exactly the two enabled resources to survive.

## Known implementation gaps (do not mark as test failures)

- Idle lock timeout (roadmap M9).
- Buffer-change and screen-erase diagnostic events.
- Live tray-menu rebuild after a language switch.
- Host-key change confirmation UI with old/new fingerprints.
- Auto-reconnect with exponential backoff.
- Release packaging/signing.
- M10 native `russh` transport and per-connection engine selector.
