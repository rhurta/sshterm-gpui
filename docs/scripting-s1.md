# Scripting S1: variables, expressions and `if`

S1 extends the line-oriented script language of the runner (`crates/sshterm-core/src/runner`).
Every line is still `operation: argument`. This document covers what S1 adds; the PD5
operations (`send`, `send_raw`, `expect`, `sleep`, `confirm`, `secret`, `run`) are described in
[productivity-pd5.md](productivity-pd5.md).

## Values and names

- A value is a **text** or a **list** of texts. Numbers are texts that are read as numbers when
  compared (plain decimals only: `42`, `-3`, `3.5`; `inf`, `nan`, exponents and `+5` are not numbers).
- Names are `[A-Za-z_][A-Za-z0-9_]*`. Scripts cannot assign names that start with `_`; those are
  reserved for the runner.
- Built-ins (`Variables::mark_readonly`) and secrets cannot be assigned, appended to or unset.
  Secrets also cannot be read in expressions; they are only expanded by `send` and `send_raw`.

## Defining variables

| Operation | Effect |
| --- | --- |
| `param: name [default=v] [choices=a,b,c] [secret] [required] [label='Text']` | Declares an input, like the vault metadata. Top level only. |
| `default: name = expr` | Assigns only if the variable is missing or empty. The expression is not evaluated otherwise. |
| `set: name = expr` | Assigns a text or list. |
| `unset: name` | Removes the variable. A missing variable is not an error. |
| `append: list = expr` | Adds a text to a list, creating it if needed. Appending to a text variable is an error. |

`param:` and the metadata edited in the scripts dialog describe the same thing. They are merged with
`runner::merge_declarations(metadata, &script)`: when a name is in both, the `param:` replaces the whole
metadata declaration (fields are not mixed) and a warning string is returned for the ignored entry. Both
the post-login loader and the nested `run:` loader use the merged list.

A `param:` without `required` is optional (the vault default of "required" only applies to metadata).
Precedence at run time is unchanged: runtime value, then connection value, then declaration default.

## Expressions

Used by `set`, `default`, `append`, `if` and `elif`.

- Literals: `'text'` or `"text"` (a template: `{{name}}` is interpolated, `\'` escapes the quote),
  numbers, lists `['a', 'b']` and `[]`, and regexes `/pattern/ims`, which are only allowed after `matches`.
- An unquoted identifier is a variable reference; a missing variable is an error.
- `list[0]` and `list[-1]` index a list; an out-of-range index gives an empty text.
- Operators, lowest to highest precedence: `or`, `and`, `not`, one comparison, parentheses.
  `and` / `or` are lazy.
- Comparisons: `==` `!=` (numeric when both sides are numbers), `<` `<=` `>` `>=` (numbers only),
  `contains` (substring or list item), `startswith`, `endswith`, `matches /re/`, `in` (item in list).
- A bare expression is true unless it is an empty text, `0`, `false` (any case) or an empty list.
- Function calls are rejected with `unknown function: name`; the function library arrives in S2.

Interpolation (`{{name}}`, `{{name|default}}`) joins a list with single spaces and uses `\{{` for a literal
`{{`. The previous `{{{{` escape was removed.

## Conditionals

```
if: mode == 'fast'
  send: run --fast
elif: mode in ['safe', 'slow']
  send: run --safe
else
  send: run
end
```

- `end` is mandatory. The colon after `else` and `end` is optional; they take no argument.
- Blocks nest up to 8 levels. Errors report the line, for example `line 3: if block is never closed with end`
  (the line where the block was opened).
- The `if` itself is recorded as one completed step in `RunReport`, followed by the steps of the chosen branch.

## Nested scripts and scopes

The executor now walks a stack of step slices (script bodies and `if` branches), still iteratively and
checking cancellation before each step.

The GPUI post-login loader keeps PD5's behaviour: the declared variables of a script called with `run:` are
resolved under a private prefix and shadow the caller's. This now lives in the core as
`runner::scope_script`, which renames declared names in templates, expressions, `set` / `default` /
`append` / `unset` targets and `if` conditions. Variables that are not declared (for example ones created with
`set:`) live in the single shared table.

## Not in S1

Output capture, `prompt:`, `capture:`, the text and list functions (S2) and `foreach`, `break`, `continue`,
`return`, `exit`, `fail` and `log` (S3).
