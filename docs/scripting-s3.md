# Scripting S3: loops, control operations and limits

S3 builds on [S1](scripting-s1.md) and [S2](scripting-s2.md). It adds `foreach`, the operations that end a
script early, `log:`, bounded execution and the protection for text that came from the remote host.

## `foreach`

```
foreach: line in lines(out)
  if: line startswith '#'
    continue
  end
  send: echo {{line}}
end
```

- `foreach: item in list` or `foreach: index, item in list`. The list is an expression of list type and is
  evaluated once. A text is an error (`foreach needs a list; use lines() or split() on a text`). An empty
  list runs nothing. The index starts at 0.
- The loop variables exist only for the loop: afterwards each one gets back its previous value, or is
  removed if it did not exist. They obey the assignment rules (no built-ins, secrets or names starting with `_`).
- `end` closes it. Loops and `if` blocks nest together up to 8 levels. `elif` and `else` always belong to an
  `if`, never directly to a `foreach`.
- Names that are expression keywords (`and`, `or`, `not`, `contains`, `startswith`, `endswith`, `matches`,
  `in`) cannot name a variable anywhere (`set`, `param`, `capture`, loops...).

## Control operations

| Operation | Effect |
| --- | --- |
| `break` | leaves the innermost `foreach` |
| `continue` | goes to the next item of the innermost `foreach` |
| `return` | ends the current script; in a script started with `run:` the caller continues |
| `exit` | ends the whole run as successful |
| `fail: message` | ends the run with an error; the message is a template (empty: `script failed`) |
| `log: text` | writes a line to the run log; the text is a template and cannot use secrets |

`break` and `continue` only parse inside a `foreach`. The colon is optional for `else`, `end`, `break`,
`continue`, `return` and `exit`, which take no argument. Loop variables are restored when `break`, `return` or
`exit` leave a loop.

`log:` lines go to `RunnerHooks::log(message)` as they are written and are also collected in
`RunReport::logs`. Hosts that do not override `log` ignore them; the GPUI app does not show them yet (the
progress panel is part of S4).

## Limits

| Limit | Value | What happens |
| --- | --- | --- |
| items in a `foreach` | 1000 | error before the first iteration |
| executed steps per run | 20000 (every step and every loop iteration counts) | error `script exceeded the limit of 20000 steps` |
| nested blocks (`if` and `foreach`) | 8 | parse error |
| nested `run:` | 5 | error |
| items in a list variable | 10000 | error on assignment or `append` |
| captured output | 1 MiB (the session buffer) | error, see S2 |

They are constants in this version. A script can always be cancelled: the flag is checked before every step.

## Untrusted values

Text that comes from the remote host (the output of `capture:`, `expect ... capture=` and `match=`, and
`_match`) is marked as untrusted, and so is anything derived from it: assignments, `default:` and `append:`
whose expression reads an untrusted variable (also through templates and functions such as `shq`), and the
variable of a `foreach` over an untrusted list.

An untrusted value that contains a control character (anything `char::is_control` accepts except the tab:
newline, carriage return, ESC, backspace, DEL...) cannot be sent. The run stops with
`the value of name has control characters and cannot be sent` when it is interpolated into:

- `send:` and `send_raw:`
- the command of `capture:`

This closes the hole where remote output such as `a; rm -rf /` followed by a newline is replayed as another
command. Use `lines()` to work line by line. `shq()` quotes shell metacharacters but does not remove control
characters, so it does not make a multi-line value sendable.

Assigning a trusted value (`set: x = 'literal'`) clears the mark. The check does not apply where the text stays
local: `log:`, `confirm:`, `fail:`, `expect` patterns and expressions.

## Executor notes

The executor walks a stack of frames: a script body, an `if` branch, a `foreach` body (with its list, position
and the values to restore) or the end marker of a `run:`. It is still iterative and checks cancellation before
each step. A loop whose body ends starts the next iteration; `break` and `continue` drop frames up to the
innermost loop, `return` up to the script's own frame.

`RunReport::steps` records one `Completed` per executed step, so loops make it longer. `runner::scope_script`
also renames `foreach` variables, `fail:` and `log:` templates of nested scripts.

## Not in S3

The progress panel, editor highlighting, static validation and the dry run (S4).
