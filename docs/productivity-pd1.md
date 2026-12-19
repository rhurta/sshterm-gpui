# PD1 — Command palette and action registry

Status: implemented on `feat/productividad-diaria`. This milestone is GPUI-only;
the former Tauri application is untouched.

## Goal

Give the workspace one keyboard-first discovery surface for actions that already
exist. The palette does not add behavior: it exposes the current workspace,
terminal, layout and connection actions, then runs the same methods the toolbar
and title bar use.

## Interaction

- **Ctrl+Alt+P** opens or closes the palette.
- The query field is focused as soon as the palette renders.
- Typing filters labels and the English keyword list for every action.
- **Up/Down** moves the highlighted row; **Enter** runs the highlighted action.
- **Escape** closes the palette. Clicking the dimmed backdrop also closes it.
- When the palette closes, focus returns to the element that had it before
  opening. If that element disappeared while the palette was open (for example,
  its tab was closed), focus falls back to the workspace root.

The palette is only available after the vault is unlocked. Locking the vault
closes it first.

## Architecture

`crates/sshterm-gpui/src/command_palette.rs` owns the registry and the palette
surface:

- `PaletteCommand` is the stable command id.
- `ACTIONS` maps each id to its localized label key, icon, and search keywords.
  It lists only actions that already exist in the workspace.
- `CommandPalette` holds the gpui-component `CommandState` and the focus handle
  captured at open time.
- `CommandPalette::render` draws a modal overlay. It uses gpui-component's
  `Command`, so filtering, keyboard navigation and row rendering stay inside the
  existing component library rather than a bespoke list.
- `command_at` maps the confirmed row back to `PaletteCommand`.

`crates/sshterm-gpui/src/workspace.rs` owns execution:

- `ToggleCommandPalette` is bound to Ctrl+Alt+P next to the existing Ctrl+Alt+K
  and Ctrl+Alt+L bindings.
- `run_palette_command` matches every `PaletteCommand`; Rust's exhaustive match
  forces a handler when a command is added.
- Confirmation is deferred twice: gpui-component reports it after its own state
  update, and the workspace defers closing plus execution one more effect. The
  palette is never observed half-updated, and the action runs through the same
  `Workspace` methods as the visible controls.
- Settings and Tunnel Manager are exposed as `Workspace` methods so the palette
  and the title bar share one call path instead of duplicating dialog setup.

## Registered actions

| Action | Existing behavior |
| --- | --- |
| Toggle command console | Ctrl+Alt+K / toolbar |
| Lock vault | Ctrl+Alt+L / title bar |
| Find in active terminal | title bar |
| Single / columns / rows / grid layout | Ctrl+Alt+1…4 / toolbar |
| Split right / split down | toolbar |
| Toggle connection tree | toolbar |
| Toggle connection properties | toolbar |
| Focus connection search | connection tree |
| New connection | connection tree header |
| New folder | connection tree header |
| Settings | title-bar gear |
| Tunnels | title-bar tunnel button |

No speculative or not-yet-implemented action is registered.

## Preserved behavior

- Ctrl+Alt+K still toggles the command console.
- Ctrl+Alt+L still locks the vault.
- Ctrl+letter input still reaches the remote terminal; the palette only claims
  Ctrl+Alt+P through the normal keymap.
- The Ctrl+Alt intercept that protects AltGr characters is unchanged.
- Tauri code, theme tokens and the existing Rust i18n `tr`/`tr_with` helpers are
  reused, not replaced.

## Tests

Deterministic unit coverage lives in `command_palette.rs`:

- every command appears exactly once in `ACTIONS`;
- every registry row maps back to its command and out-of-range rows are ignored;
- every action has a label key and search keywords.

Required verification for the milestone:

```powershell
cargo fmt --all -- --check
cargo test -p sshterm-gpui --locked
```

## Out of scope

PD2 metadata/recent history, PD3 selective broadcast, PD4 workspaces, PD5
script runner and PD6 post-login/expect workflows. Also out of scope: the Tauri
application, new theme tokens, and unrelated refactors.
