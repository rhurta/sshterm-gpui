# PD5 runner core

`crates/sshterm-core/src/runner.rs` implements the standalone script parser, async executor, variable resolver, and output buffer. `crates/sshterm-core/src/vault/scripts.rs` adds script-variable declarations to the scripts vault. This layer does not yet own a live SSH session, terminal UI, clock, or GPUI integration (PD6).

## Script parsing

`parse(source: &str) -> Result<Script, RunnerError>` parses a line-oriented script into `Script { steps: Vec<Step> }`. Each line is trimmed; empty lines and lines beginning with `#` are skipped. Remaining lines are split at the first `:` into an operation and a trimmed argument. Errors report the 1-based line number.

Supported operations:

- `send: <text>` and `send_raw: <text>` produce `Step::Send` and `Step::SendRaw`.
- `expect: <pattern>` produces `Step::Expect { pattern, timeout, on_timeout }`.
  - A plain pattern is a literal; matching single or double quotes are stripped and always force literal interpretation, so `expect: 'literal'` and `expect: '/foo/bar'` are literals even when the content looks like a slash-delimited regex.
  - An unquoted pattern written as `/expr/` or `/expr/flags` (flags `i`, `m`, `s`) is a regex, compiled as `(?flags)expr`; an invalid regex fails with `invalid expect regex`. Anything else is literal text, including paths such as `/usr/bin` and patterns with unknown flags such as `/x/g`. Quote the pattern to match slash-delimited text literally. The former `expect_regex` operation was removed in S1 (D10).
  - Optional whitespace-separated options are `timeout=<duration>` (default `10s`) and `on_timeout=abort|continue` (default `abort`). Any other `name=value` option is rejected. Options are split outside matching quoted patterns and slash-delimited regexes, so `name=value` text inside those patterns is preserved; quote a plain literal containing a space-separated `name=value` token. Duration syntax is an integer optionally followed by `ms` or `s`; a bare integer means seconds.
- `sleep: <duration>` produces `Step::Sleep` using the same duration syntax (`500ms`, `5s`, or bare seconds).
- `confirm: <prompt>` produces `Step::Confirm`.
- `secret: <name> [prompt]` produces `Step::Secret`; the name ends at the first space and the prompt is the remainder (empty when omitted).
- `run: <script-name>` produces `Step::Run`.

Unknown operations and malformed lines fail parsing. Only `expect` strips surrounding matching quotes; other arguments are taken from the line remainder. `parse` does not interpolate variables; interpolation happens during execution.

## Execution, sessions, and hooks

`execute<S: Session + Send, H: RunnerHooks>(script, scripts, variables, session, hooks, cancelled) -> Result<RunReport, RunnerError>` is async. It walks the steps in order against a caller-provided `Session` and `RunnerHooks`, using `scripts: &HashMap<String, Script>` for `run` steps and `cancelled: &AtomicBool` for cooperative cancellation.

- `Session` is an async trait with `send`, `send_raw`, `expect(&ExpectPattern, Duration, Duration) -> Result<ExpectOutcome, RunnerError>` (timeout and settle, since S2), and `sleep`. The implementation owns timeout mechanics for `expect` and returns an unmatched outcome when the deadline expires; on a match it returns the output before the match and the matched text. Default `expect_cancellable` and `sleep_cancellable` methods check the cancellation flag before delegating and can be overridden by a session implementation.
- `RunnerHooks` supplies async `confirm(prompt) -> Result<bool, RunnerError>` and `secret(name, prompt) -> Result<Option<String>, RunnerError>`, plus an optional `log(message)` (default: ignore) that receives the `log:` lines as they are written.
- `Send`/`SendRaw` expand outbound text and call the matching session method. Outbound interpolation allows protected values.
- `Expect` expands the pattern with general interpolation (protected values rejected), then calls `session.expect_cancellable`. A `false` result under `TimeoutPolicy::Abort` returns `RunnerError("expect timed out")`; under `Continue` execution proceeds to the next step. Matching and timeout enforcement remain session responsibilities.
- `Sleep` calls `session.sleep_cancellable`.
- `Confirm` expands the prompt with general interpolation, calls `hooks.confirm`, and returns `RunnerError("script confirmation declined")` when declined.
- `Secret` expands the prompt with general interpolation, calls `hooks.secret`, returns `RunnerError("secret unavailable: <name>")` on `None`, and on `Some(value)` inserts the value and protects that name.
- `Run` looks up the child script in the `scripts` map (`unknown script: <name>` when missing) and executes it inline with the same session, hooks, variables, and cancellation flag. Nesting deeper than 5 returns `RunnerError("nested script depth exceeds 5")`.
- Steps append `StepStatus::Completed` to `RunReport::steps` in execution order; a `Run` step's completion is appended after its nested script finishes. Errors return early without recording the failing step as completed.
- Cancellation is checked before every step and again immediately after each non-`Run` step finishes. If the flag is set before a step, `execute` returns `Ok(RunReport)` with a final `StepStatus::Cancelled` and runs nothing further. If the flag is set while a step is running, that step may finish and be recorded as `Completed` before `Cancelled` is appended. `Send`, `SendRaw`, `Confirm`, and `Secret` have no in-flight cancellation mechanism. Default `expect_cancellable`/`sleep_cancellable` observe the flag only before starting their operation; sessions may override them to poll during waits. Cancellation is therefore cooperative, not preemptive. A default-session expect that short-circuits on cancellation returns `false`, which can surface as `expect timed out` under `Abort`.

`RunReport` holds the step statuses and, since S3, the lines written by `log:`. Conditionals and variable assignment arrived with S1, output capture with S2 and loops with S3 (see [scripting-s1.md](scripting-s1.md), [scripting-s2.md](scripting-s2.md) and [scripting-s3.md](scripting-s3.md)).

## Variables and secret handling

`Variables` holds resolved values (a text or, since S1, a list of texts), a list of protected names and the set of read-only built-ins.

- General interpolation supports `{{name}}`, `{{name|default}}`, and `\{{` for a literal `{{` (S1 replaced the former `{{{{` escape). Names are trimmed, values are inserted verbatim without recursive expansion, a missing name without a default returns `missing variable: <name>`, and an unterminated `{{` returns `unterminated variable`.
- Protected names fail general interpolation with `protected variable cannot be interpolated`. General interpolation is used for expect patterns, confirm prompts, and secret prompts.
- Outbound interpolation, used by `Send` and `SendRaw`, is the only interpolation path that allows protected values. A secret can therefore be expanded only into text sent to the session.
- `Variables`' custom `Debug` prints keys and protected names but never values. `RunReport` stores statuses only, and runner-generated errors contain names rather than interpolated values. Secret text is passed to `Session::send`/`send_raw` by design, so session and hook implementations remain responsible for not logging their inputs.

`resolve_variables(declarations, predefined, connection, runtime) -> Result<Variables, RunnerError>` merges declared script variables:

- `predefined` entries are copied first and can never be overridden. Declaring a variable whose exact name is in `predefined` returns `script variable conflicts with predefined variable: <name>`. Connection and runtime maps are consulted only for declared names.
- Precedence for a declared variable is `runtime` > `connection` > non-empty declaration default. `Text` and `Choice` defaults apply only when non-empty; `Secret` has no default.
- Declared `Secret` names are added to the protected list regardless of whether the value came from `connection` or `runtime`.
- After merging, a present `Choice` value must be one of `choices` (`invalid choice for <name>`), and a `required` variable must be present and non-empty (`missing required variables: <name>`). Validation returns on the first failure.
- Declaration-shape validation (name syntax, uniqueness, choice lists, and default membership) is performed by the vault save API in `scripts.rs`, not by `resolve_variables`.

## Output buffer

`OutputBuffer` is a synchronous, ANSI-stripping bounded buffer for deterministic expect polling in a host or tests.

- `default_capacity()` is 64 KiB (`65,536` bytes), used by `with_default_capacity()`. `new(capacity)` clamps capacity to at least 1 byte.
- `push(&str)` feeds characters through an ANSI state machine that removes CSI sequences (`ESC [` through the final byte `@`..`~`), OSC sequences (terminated by BEL or `ESC \`), and other two-character ESC sequences. The state is retained across `push` calls, so escape sequences split across chunks are stripped correctly.
- After each `push`, if retained text exceeds capacity, the oldest prefix is drained to keep at most `capacity` bytes as a suffix. Draining advances to a UTF-8 character boundary, so the retained suffix may be slightly shorter and never splits a character.
- `find(&ExpectPattern) -> Result<Option<usize>, RunnerError>` searches the currently retained text and returns the byte offset immediately after the first match. Literals are case-sensitive substrings. Regexes are compiled with `Regex::new` on each call, have no implicit case-insensitivity (use `(?i)`), and return `invalid expect regex` on failure. Text already discarded cannot be matched.
- `text()` returns the retained plain text. `consume_prefix(end)` drains through `end` only when `end` is in bounds and on a UTF-8 character boundary; otherwise it does nothing. Passing the offset returned by `find` consumes through the match. The buffer does not poll or wait; callers push output chunks and query it.

## Vault variable metadata and compatibility

`scripts.rs` stores declarations in `ScriptNode::Script.variables: Vec<ScriptVariable>` and returns them in `ScriptsData::get(id) -> ScriptDetail.variables`. `summaries()` omits bodies and variables, and `FavoriteScript` contains only id, name, and folder path. Script bodies remain limited to `MAX_SCRIPT_BYTES` (256 KiB); names are trimmed, at most 100 characters, and reject control characters; the scripts vault version remains 1.

`ScriptVariable` is a serde-tagged enum using lowercase `"type": "text" | "choice" | "secret"`:

- `text`: required `name`; optional `label` (default `""`), `required` (default `true`), and `default` (default `""`).
- `choice`: required `name`; optional `label` (default `""`), `required` (default `true`), `choices` (default `[]`), and `default` (default `""`).
- `secret`: required `name`; optional `label` (default `""`) and `required` (default `true`). It has no default field.

When `variables` is `Some`, `save_script_with_variables` validates declarations before saving: names must be non-empty and ASCII alphanumeric or `_`, and unique case-insensitively; choice lists must be non-empty with no empty or duplicate entries; and a non-empty choice default must be present in `choices`. Failures return `ScriptError::InvalidVariable` (`invalid_variable`).

- `save_script(...)` keeps its existing signature and delegates with no variable replacement: updating by ID or overwriting by name preserves existing declarations, and new scripts start with none.
- `save_script_with_variables(..., variables: Option<Vec<ScriptVariable>>)`: `Some` replaces declarations after validation; `None` preserves existing declarations on update/overwrite and creates new scripts with an empty list. `get` exposes the stored declarations through `ScriptDetail`.
- Backward compatibility: `variables` has `#[serde(default)]` and is omitted when empty, so legacy libraries without it deserialize to an empty list. Missing `favorite`, `body`, and `updated_at` also default; `ScriptsData` defaults a missing `version` to 1 and `tree` to empty, so `{}` loads the default library. Variable fields use the serde defaults above, so minimal declarations deserialize with `label: ""`, `required: true`, `default: ""`, and `choices: []` as applicable.
- Secret values are never stored in vault metadata; declarations store only type, name, label, required, and non-secret choice/default metadata. Runtime secret values come from resolver inputs or the `secret` hook.

## Limitations and non-goals

- PD6 integration (GPUI session adapter, live post-login flow, prompt UI, and host clock) is not implemented in these modules.
- There are no conditionals, loops, output capture, or broadcast UI. `execute` does not use `OutputBuffer`; it delegates expect matching and timeouts to `Session` and confirmation/secrets to `RunnerHooks`.
- Cancellation is cooperative as described above, and nested `run` depth is capped at 5. Parser quoting does not provide escapes; wrap a pattern in matching single or double quotes to force literal interpretation of slash-delimited syntax.
