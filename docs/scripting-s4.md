# Scripting S4: editor support

S4 adds what makes the language comfortable to write: colours, checks before running, a dry run and a
place to read what `log:` wrote. The logic is in `sshterm_core::runner` (headless and tested); the GPUI
console only displays it (`crates/sshterm-gpui/src/script_check.rs`).

## Highlighting

`runner::highlight(source) -> Vec<Span>` returns non-overlapping spans (`start..end` in UTF-8 bytes) with a
`TokenKind`: `Comment`, `Operation`, `Control`, `Name`, `Template` (`{{x}}`), `String`, `Number`, `Regex`,
`Operator`, `Function`, `Option` (`timeout=`, `secret`...) and `Error` (unknown operation, unknown function,
stray character). It never fails: unfinished lines still get colours.

The console paints the spans as editor decorations with theme colours. Plain command text is not coloured:
a draft is treated as a script when `runner::looks_like_script` finds a line that starts with a script
operation (`send: ...`, `end`), or when a script is loaded. Colours refresh on every edit; a theme change shows
on the next edit.

## Static analysis

`runner::analyze(source, &AnalysisContext) -> Vec<Diagnostic>` (`line`, `severity`, `message`), sorted by line.

- **Errors from the parser** (one, because the parser stops at the first): unclosed or stray blocks,
  `break` outside `foreach`, `param` inside a block, unknown function or operation, invalid regex...
- **Errors found afterwards:** assigning or unsetting a predefined variable (`host`, `port`, `user`, `name`,
  `folder`, `date`, `time`, `datetime`) or a secret; a secret used anywhere except `send` and `send_raw`
  (patterns, `log:`, `confirm:`, expressions...).
- **Warnings:** a variable read before anything declared or assigned it (it may come from the connection;
  reported once per name; `{{x|default}}` is exempt), `_matched`/`_match` before an `expect` or `capture`,
  `_prompt` before `prompt:`, `capture:` without a prompt, `run:` of a script that is not in the library
  (when the library is known), a `param` that is never used, and a step that can never run because the
  previous one ended the flow (`exit`, `return`, `fail`, `break`, `continue`).

`AnalysisContext` carries the inputs declared as metadata (so they count as defined and secrets are known),
names the host provides, the library of saved scripts and whether `_prompt` is seeded.

## Dry run

`runner::simulate_source(source, metadata, library) -> Simulation` runs the **real executor** against a session
that sends nothing. `Simulation` has the ordered `events` (what would be sent, expected, confirmed, logged, or
waited for), the final `variables` (secrets masked, long values cut), the executed `steps` and the `error` that
stopped it, if any.

- Declared inputs take their default, the first choice or a `‹name›` marker; secrets are `••••••`.
- Output from the equipment is a marker: a `capture:` stores `‹output›`, so a `foreach` over `lines()` of it
  runs once; every `expect` matches (so `_matched` is true); `sleep` does not wait; `confirm:` is accepted.
- It checks the text, the variables and the structure. It cannot tell what the equipment would answer, and
  branches that depend on that follow the marker.
- The execution limits apply, so a runaway loop ends with the usual error.

`Variables::snapshot()` is the list used for the final variables.

## In the console

- **Check** opens a dialog with the problems, the simulation (omitted when there is a syntax error) and the
  final variables. It works on the text in the editor with the metadata of the loaded script. The saved scripts
  are the library: `run:` is resolved in the simulation (each called script contributes its declared inputs)
  and an unknown name is reported as a warning.
- **Under the editor** the first three problems of the draft are listed as you type (red for errors, amber for
  warnings, with a count of the rest), only while the draft looks like a script or a script is loaded. The
  analysis there does not know the library, so it does not warn about unknown `run:` names; Check does.
- **Log** appears after a manual run and brings the Log tab forward (see Tabs below). `ManualScriptHooks` collects the
  lines and the final variables through `RunnerHooks::log` and `RunnerHooks::finished`, so they survive a failed or
  cancelled run.
- **Saving** a script reports the number of problems and the first one in the console status line (red when
  any is an error). The save is never blocked.
- The **script help** text was rewritten to describe S1 to S3.

## Hooks

`RunnerHooks::finished(variables)` is called once when a run ends (success, error or cancellation) with
`Variables::snapshot()`. `runner::LibraryScript` (a script plus its declared inputs) and
`simulate_source_with_library` let the host give the dry run the whole library.

## Not included

A progress panel that updates while the script runs (the log and the variables are shown after it ends).

## `confirm:` and `secret:` in manual runs

A script run from the console can now ask questions while it runs:

- `confirm: text` opens a yes/no dialog with the text. **Continue** goes on; **Cancel**, Escape or the close button
  answer no and stop the run with `script confirmation declined`.
- `secret: name [prompt]` opens a dialog with a masked field (the prompt, or `Value for name`). **Use** gives the
  value to the script; dismissing the dialog stops the run with `secret unavailable: name`. The value is not kept
  by the console and, as before, can only be interpolated by `send` and `send_raw`.

How it works: the runner is on another thread, so `ManualScriptHooks` sends a `ScriptPrompt` (with a reply
channel) to the console, which shows it in `script_prompts.rs`. Dialogs are answered one at a time, in order. If the
window disappears or the dialog is dropped without an answer, the hook fails and the run ends with an error.
`ManualScriptHooks` created without a prompt channel keeps refusing both operations.

## Tabs

The console and the log are tabs of the bottom area of the dock (`DockPlacement::Bottom`) instead of a fixed
strip at the bottom of the window:

- **Console** holds the editor and all its buttons (Send, Check, Run, Save, Load, Help). The area is resized with the
  mouse as far as the window allows (the old limit was 400 px) and the tabs can be moved like any other tab.
- **Log** shows what every manual run wrote, newest run first: a header with the script and the session, its `log:`
  lines, the error if there was one and the variables at the end (secrets masked). The text can be selected and
  copied; typing in it has no effect. *Copy all* and *Clear* are in its toolbar and it keeps about 200,000
  characters. The Log button of the console brings this tab forward.
- The toggle button and Ctrl+Alt+K show or hide the whole bottom area. The state and the height are saved. If a
  layout change leaves the tabs out of the dock (for instance when one was dragged into the center and the center
  was rebuilt), they are put back in the bottom area.
