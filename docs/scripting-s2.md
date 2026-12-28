# Scripting S2: output capture and functions

S2 builds on [scripting-s1.md](scripting-s1.md). It lets a script keep what a command printed and
work on it with text and list functions.

## `Session::expect` returns the output

`Session::expect(pattern, timeout, settle)` now returns an `ExpectOutcome`:

| Field | Meaning |
| --- | --- |
| `matched` | `false` when the deadline expired |
| `before` | output received before the match, consumed from the session |
| `matched_text` | the text that matched |
| `truncated` | output was dropped from the front of the bounded buffer, so `before` is incomplete |

A non-zero `settle` makes a match count only after no further output has arrived for that long. The GPUI
implementation (`PostLoginTap::wait_for_outcome`) re-checks the buffer whenever output arrives during the
settle window, so a prompt pattern cannot fire on a chunk that happens to end in `#` or `>`. If the deadline
passes while settling, the match stands. The old `wait_for` is kept as a wrapper without settle.

The tap keeps up to **1 MiB** of output (it was 64 KiB). A capture that outgrows it fails with
`captured output exceeded the session buffer` instead of returning a cut text.

## `expect` options

`expect: <pattern> [timeout=10s] [on_timeout=abort|continue] [capture=var] [match=var] [echo=keep|strip]`

- `capture=var` stores the output received before the match. The echoed command line is removed (see below)
  unless `echo=keep`. The partial last line (the start of the prompt) is **kept**; `capture:` removes it.
- `match=var` stores the matched text.
- With `on_timeout=continue`, a timeout leaves both variables empty.
- After every `expect`, `_matched` is `true` or `false` and `_match` holds the matched text.
- Target names follow the assignment rules: they cannot start with `_` and cannot be built-ins or secrets.

## `prompt:` and `capture:`

```
prompt: /[>#] *$/ timeout=30s settle=150ms
capture: out = show version
```

- `prompt: <pattern> [timeout=10s] [settle=150ms]` sets the prompt used by `capture:`. It uses the same
  pattern syntax as `expect`. Each `prompt:` resets omitted options to their defaults. The active prompt is
  mirrored in `_prompt` (`/regex/` or a quoted literal).
- A host can seed the prompt before running by inserting `_prompt` in the variables (the same syntax).
  There is no per-connection `ready_pattern` yet, so without either, `capture:` fails with
  `capture needs a prompt: set one with prompt:`.
- `capture: name = command` sends the command (templates are interpolated), waits for the prompt and stores
  the output without the echoed command line and without the partial prompt line. Newlines are normalized to
  `\n`. A timeout is an error (`capture timed out waiting for the prompt`); use `send:` plus
  `expect: ... on_timeout=continue capture=name` when a miss must be tolerated.
- The command is everything after the first `=`, so it can contain `=` and `|`.

Echo removal looks for a line equal to the last command (trimmed) in the **first three lines** of the output
and drops everything up to it, which also discards leftovers of earlier steps. If the device does not echo,
the text is left as is. A `send:` whose template contains a secret is not remembered, so a line that equals the
secret is never removed.

## The terminal width

Programs and network devices often format their output by the width of the terminal (`ls` in columns, `ps`,
`show` commands that wrap long lines), so the lines of a capture would depend on the size of the window.

- `width: N` (20 to 2000) pins the remote terminal to N columns until the run ends; `width: default` gives it
  back earlier. Put it before the first `capture:`. The change is sent in the same queue as the script's input,
  so it takes effect before the next command, and it is undone when the run ends, fails or is cancelled.
- The echoed command is found ignoring whitespace and may span several lines, so a long command that the terminal
  wrapped (or padded, as readline does at the margin) no longer leaves lines in the capture.

## Functions

Calls use a closed set, are checked when the script is parsed (name, argument count and regex literals) and
type-checked when they run. A function name used without parentheses is an ordinary variable.

| Function | Result |
| --- | --- |
| `lines(t)` | non-empty lines, without `\r` |
| `split(t, sep)` | parts around a literal separator (empty parts are kept; an empty separator is an error) |
| `trim(t)`, `upper(t)`, `lower(t)` | trimmed, upper-case, lower-case text |
| `replace(t, /re/, text)` | replaces every match with `text`, which is literal (`$1` is not expanded) |
| `match(t, /re/)` | first group (or the whole match without groups) of the first match, or empty |
| `findall(t, /re/)` | the same extraction for every match, as a list |
| `filter(l, /re/)`, `exclude(l, /re/)` | items that match, or that do not |
| `count(l)` | number of items |
| `first(l)`, `last(l)` | first or last item, or empty |
| `join(l, sep)` | list to text |
| `range(a, b)` | integers from `a` to `b`, both included; empty if `a > b`; at most 10000 items |
| `shq(t)` | text in single quotes safe for a POSIX shell |

A regex argument must be written as a `/regex/` literal. Regex literals are valid only after `matches` or as
such an argument.

## Example

```
prompt: /[>#] *$/
capture: brief = show ip interface brief
set: down = findall(brief, /^([^ ]+) +[^ ]+ +[^ ]+ +[^ ]+ +down/m)
if: count(down) == 0
  send: echo nothing is down
else
  send: echo down: {{down}}
end
```

## Notes for hosts

- `Session` implementations must adopt the new `expect` signature. `expect_cancellable` takes the extra
  `settle` argument.
- `runner::scope_script` also renames `capture=` / `match=` targets, `capture:` targets and `prompt:` /
  `capture:` templates of a nested script.
- Captured text comes from the remote host. S3 adds the checks that stop control characters in captured
  values from being sent back as commands (see [scripting-s3.md](scripting-s3.md)).

## Not in S2

Loops, the control operations and the execution limits arrive in [S3](scripting-s3.md); editor support is S4.
