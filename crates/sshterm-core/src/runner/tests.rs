use super::*;
use crate::vault::scripts::ScriptVariable;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

struct SimSession {
    events: Vec<String>,
    expect_results: VecDeque<Result<ExpectOutcome, RunnerError>>,
}

impl SimSession {
    fn with_expect_results(
        expect_results: impl IntoIterator<Item = Result<bool, RunnerError>>,
    ) -> Self {
        Self {
            events: Vec::new(),
            expect_results: expect_results
                .into_iter()
                .map(|result| {
                    result.map(|matched| ExpectOutcome {
                        matched,
                        ..ExpectOutcome::default()
                    })
                })
                .collect(),
        }
    }

    fn with_outcomes(outcomes: impl IntoIterator<Item = ExpectOutcome>) -> Self {
        Self {
            events: Vec::new(),
            expect_results: outcomes.into_iter().map(Ok).collect(),
        }
    }
}

#[async_trait]
impl Session for SimSession {
    async fn send(&mut self, text: &str) -> Result<(), RunnerError> {
        self.events.push(format!("send:{text}"));
        Ok(())
    }

    async fn send_raw(&mut self, text: &str) -> Result<(), RunnerError> {
        self.events.push(format!("send_raw:{text}"));
        Ok(())
    }

    async fn expect(
        &mut self,
        pattern: &ExpectPattern,
        _timeout: Duration,
        settle: Duration,
    ) -> Result<ExpectOutcome, RunnerError> {
        let description = match pattern {
            ExpectPattern::Literal(value) => format!("literal:{value}"),
            ExpectPattern::Regex(value) => format!("regex:{value}"),
        };
        if settle.is_zero() {
            self.events.push(format!("expect:{description}"));
        } else {
            self.events.push(format!(
                "expect:{description} settle={}ms",
                settle.as_millis()
            ));
        }
        self.expect_results
            .pop_front()
            .unwrap_or(Ok(ExpectOutcome::timed_out()))
    }

    async fn set_width(&mut self, columns: Option<u16>) -> Result<(), RunnerError> {
        self.events.push(format!("width:{columns:?}"));
        Ok(())
    }

    async fn sleep(&mut self, duration: Duration) -> Result<(), RunnerError> {
        self.events.push(format!("sleep:{duration:?}"));
        Ok(())
    }
}

struct SimHooks {
    events: Arc<Mutex<Vec<String>>>,
    secret_value: Option<String>,
}

impl SimHooks {
    fn new(secret_value: Option<&str>) -> Self {
        Self {
            events: Arc::new(Mutex::new(Vec::new())),
            secret_value: secret_value.map(str::to_owned),
        }
    }
}

#[async_trait]
impl RunnerHooks for SimHooks {
    async fn confirm(&self, prompt: &str) -> Result<bool, RunnerError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("confirm:{prompt}"));
        Ok(true)
    }

    async fn secret(&self, name: &str, prompt: &str) -> Result<Option<String>, RunnerError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("secret:{name}:{prompt}"));
        Ok(self.secret_value.clone())
    }

    async fn log(&self, message: &str) {
        self.events.lock().unwrap().push(format!("log:{message}"));
    }

    async fn finished(&self, variables: &[(String, String)]) {
        let shown: Vec<String> = variables.iter().map(|(n, v)| format!("{n}={v}")).collect();
        self.events
            .lock()
            .unwrap()
            .push(format!("finished:{}", shown.join(",")));
    }
}

async fn run(
    script: &Script,
    session: &mut SimSession,
    hooks: &SimHooks,
    variables: &mut Variables,
    cancelled: &AtomicBool,
) -> Result<RunReport, RunnerError> {
    let scripts = HashMap::new();
    execute(script, &scripts, variables, session, hooks, cancelled).await
}
#[test]
fn parses_plain_script() {
    assert_eq!(parse("send: hello\nexpect: ready").unwrap().steps.len(), 2)
}
#[test]
fn rejects_empty_secret_name_with_line_number() {
    assert_eq!(
        parse("secret:").unwrap_err(),
        RunnerError("line 1: missing secret name".into())
    );
    assert_eq!(
        parse("secret:   ").unwrap_err(),
        RunnerError("line 1: missing secret name".into())
    );
    assert_eq!(
        parse("send: hi\n# comment\nsecret:  ").unwrap_err(),
        RunnerError("line 3: missing secret name".into())
    );
}
#[test]
fn rejects_empty_run_script_name_with_line_number() {
    assert_eq!(
        parse("run:").unwrap_err(),
        RunnerError("line 1: missing script name".into())
    );
    assert_eq!(
        parse("run: \t").unwrap_err(),
        RunnerError("line 1: missing script name".into())
    );
    assert_eq!(
        parse("\nrun:   ").unwrap_err(),
        RunnerError("line 2: missing script name".into())
    );
}
#[test]
fn parses_secret_and_run_with_required_operands() {
    let script = parse("secret: password\nsecret: token Enter token\nrun: child").unwrap();
    assert_eq!(
        script.steps,
        vec![
            Step::Secret {
                name: "password".into(),
                prompt: String::new(),
            },
            Step::Secret {
                name: "token".into(),
                prompt: "Enter token".into(),
            },
            Step::Run("child".into()),
        ]
    );
}
#[test]
fn parses_expect_timeout_default_and_override() {
    let script = parse("expect: ready\nexpect: /READY/i timeout=15s").unwrap();
    assert!(
        matches!(script.steps[0], Step::Expect { timeout, .. } if timeout == Duration::from_secs(10))
    );
    assert!(
        matches!(script.steps[1], Step::Expect { timeout, pattern: ExpectPattern::Regex(_), .. } if timeout == Duration::from_secs(15))
    );
}
#[test]
fn quoted_expect_slash_pattern_is_literal() {
    let script =
        parse("expect: '/foo/bar'\nexpect: \"/a/b/i\" timeout=2s\nexpect: /READY/i").unwrap();
    assert!(
        matches!(&script.steps[0], Step::Expect { pattern: ExpectPattern::Literal(s), .. } if s == "/foo/bar")
    );
    assert!(
        matches!(&script.steps[1], Step::Expect { pattern: ExpectPattern::Literal(s), timeout, .. } if s == "/a/b/i" && *timeout == Duration::from_secs(2))
    );
    assert!(
        matches!(&script.steps[2], Step::Expect { pattern: ExpectPattern::Regex(s), .. } if s == "(?i)READY")
    );
}
#[test]
fn expect_options_accept_whitespace_separators() {
    let script = parse(
        "expect: ready\ttimeout=2s   on_timeout=continue\nexpect: prompt on_timeout=continue  timeout=500ms",
    )
    .unwrap();
    assert!(matches!(
               &script.steps[0],
               Step::Expect {
                   pattern: ExpectPattern::Literal(s),
                   timeout,
                   on_timeout: TimeoutPolicy::Continue,
    ..
               } if s == "ready" && *timeout == Duration::from_secs(2)
           ));
    assert!(matches!(
               &script.steps[1],
               Step::Expect {
                   pattern: ExpectPattern::Literal(s),
                   timeout,
                   on_timeout: TimeoutPolicy::Continue,
    ..
               } if s == "prompt" && *timeout == Duration::from_millis(500)
           ));
}
#[test]
fn expect_options_reject_unknown_key_value_tokens() {
    assert_eq!(
        parse("expect: ready bogus=1").unwrap_err(),
        RunnerError("line 1: invalid expect option".into())
    );
    assert_eq!(
        parse("expect: ready\tbogus=1").unwrap_err(),
        RunnerError("line 1: invalid expect option".into())
    );
    assert_eq!(
        parse("send: hi\nexpect: ready bogus=1 timeout=2s").unwrap_err(),
        RunnerError("line 2: invalid expect option".into())
    );
    assert_eq!(
        parse("expect: ready timeout=2s junk").unwrap_err(),
        RunnerError("line 1: invalid expect option".into())
    );
}
#[test]
fn expect_option_text_inside_quoted_and_slash_patterns_is_preserved() {
    let script = parse(
        "expect: 'ready timeout=5' timeout=2s\nexpect: /ready timeout=5/ on_timeout=continue",
    )
    .unwrap();
    assert!(matches!(
               &script.steps[0],
               Step::Expect {
                   pattern: ExpectPattern::Literal(s),
                   timeout,
                   on_timeout: TimeoutPolicy::Abort,
    ..
               } if s == "ready timeout=5" && *timeout == Duration::from_secs(2)
           ));
    assert!(matches!(
               &script.steps[1],
               Step::Expect {
                   pattern: ExpectPattern::Regex(s),
                   timeout,
                   on_timeout: TimeoutPolicy::Continue,
    ..
               } if s == "ready timeout=5" && *timeout == Duration::from_secs(10)
           ));
}
#[test]
fn expect_plain_pattern_text_is_preserved() {
    let script = parse("expect: hello world\nexpect: user=name\nexpect: /a b/ timeout=1s").unwrap();
    assert!(matches!(
        &script.steps[0],
        Step::Expect { pattern: ExpectPattern::Literal(s), .. } if s == "hello world"
    ));
    assert!(matches!(
        &script.steps[1],
        Step::Expect { pattern: ExpectPattern::Literal(s), .. } if s == "user=name"
    ));
    assert!(matches!(
        &script.steps[2],
        Step::Expect { pattern: ExpectPattern::Regex(s), timeout, .. }
            if s == "a b" && *timeout == Duration::from_secs(1)
    ));
}
#[test]
fn interpolation_defaults_escape_and_protect() {
    let mut v = Variables::default();
    v.insert("host", "db");
    v.protect("password");
    assert_eq!(
        v.interpolate("{{host}} {{missing|ok}} \\{{x").unwrap(),
        "db ok {{x"
    );
    assert!(v.interpolate("{{password}}").is_err())
}
#[test]
fn declared_variables_follow_precedence_and_validate() {
    let decl = vec![ScriptVariable::Choice {
        name: "mode".into(),
        label: String::new(),
        required: true,
        choices: vec!["fast".into(), "safe".into()],
        default: "safe".into(),
    }];
    let mut connection = HashMap::new();
    connection.insert("mode".into(), "fast".into());
    let mut runtime = HashMap::new();
    runtime.insert("mode".into(), "safe".into());
    let vars = resolve_variables(&decl, &HashMap::new(), &connection, &runtime).unwrap();
    assert_eq!(vars.get_text("mode"), Some("safe"));
    runtime.insert("mode".into(), "bad".into());
    assert!(resolve_variables(&decl, &HashMap::new(), &connection, &runtime).is_err());
}

#[test]
fn missing_optional_declared_text_resolves_to_empty() {
    let decl = vec![ScriptVariable::Text {
        name: "optional".into(),
        label: String::new(),
        required: false,
        default: String::new(),
    }];
    let vars = resolve_variables(&decl, &HashMap::new(), &HashMap::new(), &HashMap::new()).unwrap();
    assert_eq!(vars.interpolate("value={{optional}}"), Ok("value=".into()));
}
#[test]
fn protected_secret_can_be_sent_but_general_interpolation_and_debug_redact() {
    let mut vars = Variables::default();
    vars.insert("pw", "classified");
    vars.protect("pw");
    assert!(vars.interpolate("{{pw}}").is_err());
    assert!(!format!("{vars:?}").contains("classified"));
    assert_eq!(vars.interpolate_outbound("{{pw}}").unwrap(), "classified");
}
#[test]
fn bounded_ansi_expect_consumes() {
    let mut b = OutputBuffer::new(12);
    b.push("\x1b[31mHELLO\x1b[0m world");
    assert!(b.text().len() <= 12);
    assert_eq!(
        b.find(&ExpectPattern::Literal("world".into())).unwrap(),
        Some(11)
    );
    b.consume_prefix(11);
    assert!(b.text().is_empty())
}
#[test]
fn literal_expect_is_case_sensitive_and_default_buffer_is_64k() {
    let mut b = OutputBuffer::with_default_capacity();
    b.push("Ready");
    assert_eq!(OutputBuffer::default_capacity(), 65536);
    assert_eq!(
        b.find(&ExpectPattern::Literal("ready".into())).unwrap(),
        None
    );
    b.push("\x1b]0;title\x07");
    assert_eq!(b.text(), "Ready");
}
#[test]
fn output_buffer_discards_chunked_csi_and_osc_sequences() {
    let mut b = OutputBuffer::new(64);
    b.push("ok\x1b[");
    b.push("31mPass");
    b.push("\x1b]0;title");
    b.push(" text\x1b");
    b.push("\\word\x1b[0");
    b.push("m!");
    assert_eq!(b.text(), "okPassword!");
    let end = b
        .find(&ExpectPattern::Literal("Password".into()))
        .unwrap()
        .unwrap();
    assert_eq!(end, 10);
    b.consume_prefix(end);
    assert_eq!(b.text(), "!");
}

#[tokio::test]
async fn executor_preserves_expect_then_send_order() {
    let script = Script {
        params: Vec::new(),
        steps: vec![
            Step::Send("login".into()),
            Step::Expect {
                pattern: ExpectPattern::Literal("ready".into()),
                timeout: Duration::from_secs(7),
                on_timeout: TimeoutPolicy::Abort,
                capture: ExpectCapture::default(),
            },
            Step::Send("next".into()),
        ],
    };
    let mut session = SimSession::with_expect_results([Ok(true)]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);

    let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
        .await
        .unwrap();

    assert_eq!(
        session.events,
        ["send:login", "expect:literal:ready", "send:next"]
    );
    assert_eq!(report.steps, vec![StepStatus::Completed; 3]);
}

#[tokio::test]
async fn nested_run_completes_child_before_parent_continuation() {
    let parent = parse("run: child\nsend: after").unwrap();
    let child = parse("send: inside").unwrap();
    let scripts = HashMap::from([(String::from("child"), child)]);
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);

    let report = execute(
        &parent,
        &scripts,
        &mut variables,
        &mut session,
        &hooks,
        &cancelled,
    )
    .await
    .unwrap();

    assert_eq!(session.events, ["send:inside", "send:after"]);
    assert_eq!(report.steps, vec![StepStatus::Completed; 3]);
}

#[tokio::test]
async fn nested_run_rejects_depth_greater_than_five() {
    let names = ["one", "two", "three", "four", "five", "six"];
    let mut scripts = HashMap::new();
    for pair in names.windows(2) {
        scripts.insert(
            pair[0].to_owned(),
            parse(&format!("run: {}", pair[1])).unwrap(),
        );
    }
    scripts.insert("six".into(), parse("send: too-deep").unwrap());
    let parent = parse("run: one").unwrap();
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);

    let error = execute(
        &parent,
        &scripts,
        &mut variables,
        &mut session,
        &hooks,
        &cancelled,
    )
    .await
    .unwrap_err();

    assert_eq!(error, RunnerError("nested script depth exceeds 5".into()));
    assert!(session.events.is_empty());
}

#[tokio::test]
async fn executor_reports_scripted_expect_timeout() {
    let script = Script {
        params: Vec::new(),
        steps: vec![Step::Expect {
            pattern: ExpectPattern::Literal("ready".into()),
            timeout: Duration::from_secs(30),
            on_timeout: TimeoutPolicy::Abort,
            capture: ExpectCapture::default(),
        }],
    };
    let mut session = SimSession::with_expect_results([Ok(false)]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);

    let error = run(&script, &mut session, &hooks, &mut variables, &cancelled)
        .await
        .unwrap_err();

    assert_eq!(error, RunnerError("expect timed out".into()));
    assert_eq!(session.events, ["expect:literal:ready"]);
}

#[tokio::test]
async fn continue_timeout_allows_following_send() {
    let script = parse("expect: ready on_timeout=continue\nsend: next").unwrap();
    let mut session = SimSession::with_expect_results([Ok(false)]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);

    let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
        .await
        .unwrap();

    assert_eq!(session.events, ["expect:literal:ready", "send:next"]);
    assert_eq!(report.steps, vec![StepStatus::Completed; 2]);
}

#[tokio::test]
async fn executor_returns_cancelled_before_running_a_step() {
    let script = Script {
        params: Vec::new(),
        steps: vec![Step::Send("must-not-send".into())],
    };
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(true);

    let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
        .await
        .unwrap();

    assert_eq!(report.steps, vec![StepStatus::Cancelled]);
    assert!(session.events.is_empty());
}

#[tokio::test]
async fn executor_keeps_secret_out_of_report_and_debug_events() {
    let secret = "super-secret-value";
    let script = Script {
        params: Vec::new(),
        steps: vec![Step::Secret {
            name: "password".into(),
            prompt: "Password".into(),
        }],
    };
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(Some(secret));
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);

    let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
        .await
        .unwrap();
    let report_debug = format!("{report:?}");
    let session_debug = format!("{:?}", session.events);
    let hooks_debug = format!("{:?}", hooks.events.lock().unwrap());

    assert_eq!(report.steps, vec![StepStatus::Completed]);
    assert!(!report_debug.contains(secret));
    assert!(!session_debug.contains(secret));
    assert!(!hooks_debug.contains(secret));
}

// ---------------------------------------------------------------------------
// S1: variables, expressions and `if` blocks
// ---------------------------------------------------------------------------

fn eval_with(source: &str, vars: &Variables) -> Result<Value, RunnerError> {
    let expr = parse_expr(source).unwrap_or_else(|e| panic!("parse {source:?}: {e}"));
    super::expr::eval(&expr, vars)
}

fn text(value: &str) -> Value {
    Value::Text(value.into())
}

fn list(items: &[&str]) -> Value {
    Value::List(items.iter().map(|item| item.to_string()).collect())
}

fn run_script(
    source: &str,
    variables: &mut Variables,
) -> (Result<RunReport, RunnerError>, Vec<String>) {
    let script = parse(source).unwrap();
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let cancelled = AtomicBool::new(false);
    let result = futures_block(run(&script, &mut session, &hooks, variables, &cancelled));
    (result, session.events)
}

fn futures_block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn escape_for_literal_braces_is_backslash_brace_brace() {
    let mut v = Variables::default();
    v.insert("host", "db");
    assert_eq!(v.interpolate("\\{{host}} {{host}}").unwrap(), "{{host}} db");
    // The old doubled-brace escape is gone: `{{{{x` is now an unterminated variable.
    assert!(v.interpolate("{{{{x").is_err());
}

#[test]
fn list_values_interpolate_joined_by_spaces() {
    let mut v = Variables::default();
    v.insert_value("ifs", list(&["ge-0/0/0", "ge-0/0/1"]));
    assert_eq!(
        v.interpolate("show {{ifs}}").unwrap(),
        "show ge-0/0/0 ge-0/0/1"
    );
}

#[test]
fn expression_precedence_and_lazy_evaluation() {
    let v = Variables::default();
    assert_eq!(eval_with("not 'a' == 'b'", &v), Ok(text("true")));
    assert_eq!(
        eval_with("'1' == '1' or 'x' == 'y' and 'a' == 'b'", &v),
        Ok(text("true"))
    );
    assert_eq!(
        eval_with("('1' == '1' or 'x' == 'y') and 'a' == 'b'", &v),
        Ok(text("false"))
    );
    // The right side is never evaluated, so the missing variable is not an error.
    assert_eq!(eval_with("'' != '' and missing > 5", &v), Ok(text("false")));
    assert_eq!(eval_with("'1' == '1' or missing", &v), Ok(text("true")));
    assert!(eval_with("missing", &v).is_err());
}

#[test]
fn comparisons_are_numeric_only_when_both_sides_are_numbers() {
    let v = Variables::default();
    assert_eq!(eval_with("'10' == '10.0'", &v), Ok(text("true")));
    assert_eq!(eval_with("'abc' == 'abc'", &v), Ok(text("true")));
    assert_eq!(eval_with("'abc' != 'abd'", &v), Ok(text("true")));
    assert_eq!(eval_with("'9' < '10'", &v), Ok(text("true")));
    assert_eq!(eval_with("-3 < 2", &v), Ok(text("true")));
    assert_eq!(eval_with("2.5 >= 2.5", &v), Ok(text("true")));
    assert!(eval_with("'abc' < '10'", &v).is_err());
    assert!(eval_with("'inf' > '1'", &v).is_err());
    assert!(eval_with("'1e3' > '1'", &v).is_err());
    assert!(eval_with("'+5' > '1'", &v).is_err());
}

#[test]
fn text_and_list_operators() {
    let mut v = Variables::default();
    v.insert("out", "interface ge-0/0/1 is down");
    v.insert_value("ifs", list(&["a", "b", "c"]));
    assert_eq!(eval_with("out contains 'is down'", &v), Ok(text("true")));
    assert_eq!(
        eval_with("out startswith 'interface'", &v),
        Ok(text("true"))
    );
    assert_eq!(eval_with("out endswith 'down'", &v), Ok(text("true")));
    assert_eq!(eval_with("out matches /GE-[0-9]+/i", &v), Ok(text("true")));
    assert_eq!(eval_with("out matches /^down/", &v), Ok(text("false")));
    assert_eq!(eval_with("ifs contains 'b'", &v), Ok(text("true")));
    assert_eq!(eval_with("'c' in ifs", &v), Ok(text("true")));
    assert_eq!(eval_with("'z' in ifs", &v), Ok(text("false")));
    assert_eq!(eval_with("ifs == ['a', 'b', 'c']", &v), Ok(text("true")));
    assert_eq!(eval_with("ifs == 'a'", &v), Ok(text("false")));
    assert!(eval_with("ifs startswith 'a'", &v).is_err());
    assert!(eval_with("'a' in 'abc'", &v).is_err());
}

#[test]
fn list_literals_and_indexing() {
    let mut v = Variables::default();
    v.insert("x", "two");
    assert_eq!(
        eval_with("['one', x, 3]", &v),
        Ok(list(&["one", "two", "3"]))
    );
    assert_eq!(eval_with("[]", &v), Ok(list(&[])));
    assert_eq!(eval_with("['a', 'b', 'c'][0]", &v), Ok(text("a")));
    assert_eq!(eval_with("['a', 'b', 'c'][-1]", &v), Ok(text("c")));
    assert_eq!(eval_with("['a', 'b'][5]", &v), Ok(text("")));
    assert_eq!(eval_with("['a', 'b'][-5]", &v), Ok(text("")));
    assert!(eval_with("[['a']]", &v).is_err());
    assert!(eval_with("'abc'[0]", &v).is_err());
}

#[test]
fn truthiness_follows_the_documented_rules() {
    for falsy in ["''", "'0'", "'false'", "'FALSE'", "[]"] {
        assert_eq!(
            eval_with(&format!("not {falsy}"), &Variables::default()),
            Ok(text("true")),
            "{falsy}"
        );
    }
    for truthy in ["'x'", "'1'", "'no'", "['']"] {
        assert_eq!(
            eval_with(&format!("not {truthy}"), &Variables::default()),
            Ok(text("false")),
            "{truthy}"
        );
    }
}

#[test]
fn expression_templates_interpolate_and_protect_secrets() {
    let mut v = Variables::default();
    v.insert("host", "db1");
    v.insert("pw", "classified");
    v.protect("pw");
    assert_eq!(eval_with("'{{host}}-x'", &v), Ok(text("db1-x")));
    assert_eq!(eval_with("\"{{host}}\" == 'db1'", &v), Ok(text("true")));
    assert_eq!(eval_with("'it\\'s'", &v), Ok(text("it's")));
    assert!(eval_with("pw", &v).is_err());
    assert!(eval_with("'{{pw}}'", &v).is_err());
}

#[test]
fn expression_syntax_errors_are_reported() {
    for bad in [
        "",
        "'open",
        "/open",
        "a ==",
        "a b",
        "(a",
        "[a",
        "a[0",
        "a = b",
        "nope(x)",
        "x matches 'text'",
        "x == /re/",
        "/re/",
        "x matches /(/",
        "x matches /a/g",
        "@",
    ] {
        assert!(parse_expr(bad).is_err(), "expected an error for {bad:?}");
    }
    assert_eq!(parse_expr("nope(x)").unwrap_err(), "unknown function: nope");
    let deep = format!("{}1{}", "(".repeat(40), ")".repeat(40));
    assert_eq!(
        parse_expr(&deep).unwrap_err(),
        "expression nested too deeply"
    );
}

#[test]
fn assign_unset_and_append_respect_readonly_and_secrets() {
    let mut v = Variables::default();
    v.insert("host", "db");
    v.mark_readonly("host");
    v.insert("pw", "classified");
    v.protect("pw");
    assert!(v.assign("host", text("x")).is_err());
    assert!(v.assign("pw", text("x")).is_err());
    assert!(v.unset("host").is_err());
    assert!(v.append("pw", "x".into()).is_err());
    assert_eq!(v.get_text("host"), Some("db"));

    v.assign("mode", text("safe")).unwrap();
    assert_eq!(v.get_text("mode"), Some("safe"));
    assert!(v.append("mode", "x".into()).is_err());
    v.unset("mode").unwrap();
    v.unset("mode").unwrap();
    assert_eq!(v.get("mode"), None);
    v.append("items", "a".into()).unwrap();
    v.append("items", "b".into()).unwrap();
    assert_eq!(v.get("items"), Some(&list(&["a", "b"])));
}

#[test]
fn param_declares_text_choice_and_secret_inputs() {
    let script = parse(
        "param: threshold default=85 label='Umbral de uso (%)'\n\
         param: vrf default=ims choices=ims,mgmt,oam required label=VRF\n\
         param: token secret required\n\
         param: plain",
    )
    .unwrap();
    assert_eq!(
        script.params,
        vec![
            ScriptVariable::Text {
                name: "threshold".into(),
                label: "Umbral de uso (%)".into(),
                required: false,
                default: "85".into(),
            },
            ScriptVariable::Choice {
                name: "vrf".into(),
                label: "VRF".into(),
                required: true,
                choices: vec!["ims".into(), "mgmt".into(), "oam".into()],
                default: "ims".into(),
            },
            ScriptVariable::Secret {
                name: "token".into(),
                label: String::new(),
                required: true,
            },
            ScriptVariable::Text {
                name: "plain".into(),
                label: String::new(),
                required: false,
                default: String::new(),
            },
        ]
    );
    assert!(script.steps.is_empty());
}

#[test]
fn param_rejects_invalid_declarations_with_line_numbers() {
    for (source, line) in [
        ("param:", 1),
        ("send: x\nparam: 1bad", 2),
        ("param: _hidden", 1),
        ("param: a\nparam: a", 2),
        ("param: a choices=x,y default=z", 1),
        ("param: a choices=x,,y", 1),
        ("param: a secret default=x", 1),
        ("param: a mystery=1", 1),
        ("param: a stray", 1),
        ("param: a label='open", 1),
        ("if: 'a'\nparam: a\nend", 2),
    ] {
        let error = parse(source).unwrap_err();
        assert!(
            error.0.starts_with(&format!("line {line}:")),
            "{source:?} -> {error}"
        );
    }
}

#[test]
fn parses_assignment_operations() {
    let script = parse(
        "set: n = '3'\n\
         default: vrf = 'ims'\n\
         append: seen = n\n\
         unset: n",
    )
    .unwrap();
    assert_eq!(
        script.steps,
        vec![
            Step::Set {
                name: "n".into(),
                expr: Expr::Text("3".into()),
            },
            Step::Default {
                name: "vrf".into(),
                expr: Expr::Text("ims".into()),
            },
            Step::Append {
                name: "seen".into(),
                expr: Expr::Var("n".into()),
            },
            Step::Unset("n".into()),
        ]
    );
}

#[test]
fn assignment_syntax_errors_carry_line_numbers() {
    for (source, line) in [
        ("set: x", 1),
        ("set: = 'a'", 1),
        ("set: 1x = 'a'", 1),
        ("set: _x = 'a'", 1),
        ("send: ok\nset: x == 'a'", 2),
        ("set: x =", 1),
        ("append: x = nope(y)", 1),
        ("unset: ", 1),
        ("unset: _x", 1),
        ("default: a b = 'c'", 1),
    ] {
        let error = parse(source).unwrap_err();
        assert!(
            error.0.starts_with(&format!("line {line}:")),
            "{source:?} -> {error}"
        );
    }
}

#[test]
fn parses_if_elif_else_with_and_without_colons() {
    for terminator in ["else:\nsend: c\nend:", "else\nsend: c\nend"] {
        let script = parse(&format!(
            "send: before\nif: x == '1'\nsend: a\nelif: x == '2'\nsend: b\n{terminator}\nsend: after"
        ))
        .unwrap();
        assert_eq!(script.steps.len(), 3);
        assert_eq!(script.steps[0], Step::Send("before".into()));
        assert_eq!(script.steps[2], Step::Send("after".into()));
        let Step::If { arms, otherwise } = &script.steps[1] else {
            panic!("expected if");
        };
        assert_eq!(arms.len(), 2);
        assert_eq!(arms[0].body, vec![Step::Send("a".into())]);
        assert_eq!(arms[1].body, vec![Step::Send("b".into())]);
        assert_eq!(otherwise.as_deref(), Some(&[Step::Send("c".into())][..]));
    }
}

#[test]
fn parses_nested_if_and_if_without_else() {
    let script = parse(
        "if: a\n\
         if: b\n\
         send: inner\n\
         end\n\
         send: outer\n\
         end",
    )
    .unwrap();
    let Step::If { arms, otherwise } = &script.steps[0] else {
        panic!("expected if");
    };
    assert!(otherwise.is_none());
    assert_eq!(arms[0].body.len(), 2);
    assert!(matches!(arms[0].body[0], Step::If { .. }));
    assert_eq!(arms[0].body[1], Step::Send("outer".into()));
}

#[test]
fn block_errors_report_the_offending_line() {
    for (source, line, needle) in [
        ("send: a\nif: x\nsend: b", 2, "never closed"),
        ("if: x\nif: y\nend", 1, "never closed"),
        ("end", 1, "without a matching if"),
        ("else", 1, "without a matching if"),
        ("elif: x", 1, "without a matching if"),
        ("if: x\nelse\nelif: y\nend", 3, "elif after else"),
        ("if: x\nelse\nelse\nend", 3, "duplicate else"),
        ("if:\nend", 1, "missing condition"),
        ("if: x\nelif:\nend", 2, "missing condition"),
        ("if: x\nelse: now\nend", 2, "no arguments"),
        ("if: x\nend: now", 2, "no arguments"),
        ("if: x ==", 1, "expression"),
    ] {
        let error = parse(source).unwrap_err();
        assert!(
            error.0.starts_with(&format!("line {line}:")) && error.0.contains(needle),
            "{source:?} -> {error}"
        );
    }
}

#[test]
fn blocks_nest_at_most_eight_levels() {
    let build = |depth: usize| {
        let mut source = String::new();
        for _ in 0..depth {
            source.push_str("if: 'x'\n");
        }
        source.push_str("send: deep\n");
        for _ in 0..depth {
            source.push_str("end\n");
        }
        source
    };
    assert!(parse(&build(8)).is_ok());
    let error = parse(&build(9)).unwrap_err();
    assert!(error.0.starts_with("line 9:") && error.0.contains("deeper than 8"));
}

#[test]
fn merge_declarations_lets_param_replace_metadata() {
    let metadata = vec![
        ScriptVariable::Text {
            name: "threshold".into(),
            label: "From the form".into(),
            required: true,
            default: "50".into(),
        },
        ScriptVariable::Secret {
            name: "token".into(),
            label: String::new(),
            required: true,
        },
    ];
    let script = parse("param: threshold default=85").unwrap();
    let (merged, warnings) = merge_declarations(&metadata, &script);
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0], metadata[1]);
    assert_eq!(
        merged[1],
        ScriptVariable::Text {
            name: "threshold".into(),
            label: String::new(),
            required: false,
            default: "85".into(),
        }
    );
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("threshold"));

    let (all, none) = merge_declarations(&metadata, &parse("send: x").unwrap());
    assert_eq!(all, metadata);
    assert!(none.is_empty());
}

#[test]
fn if_runs_only_the_first_true_branch() {
    let source = "if: mode == 'a'\nsend: A\nelif: mode == 'b'\nsend: B\nelif: mode == 'b' or mode == 'c'\nsend: C\nelse\nsend: other\nend\nsend: done";
    for (mode, expected) in [
        ("a", "send:A"),
        ("b", "send:B"),
        ("c", "send:C"),
        ("z", "send:other"),
    ] {
        let mut variables = Variables::default();
        variables.insert("mode", mode);
        let (result, events) = run_script(source, &mut variables);
        result.unwrap();
        assert_eq!(events, [expected, "send:done"], "mode {mode}");
    }
}

#[test]
fn if_without_a_true_branch_and_without_else_runs_nothing() {
    let mut variables = Variables::default();
    let (result, events) = run_script("if: '0'\nsend: never\nend\nsend: after", &mut variables);
    let report = result.unwrap();
    assert_eq!(events, ["send:after"]);
    assert_eq!(report.steps, vec![StepStatus::Completed; 2]);
}

#[tokio::test]
async fn nested_if_and_run_share_the_frame_stack() {
    let parent = parse("if: 'x'\nrun: child\nsend: after-run\nend\nsend: last").unwrap();
    let child = parse("send: in-child\nif: '1' == '1'\nsend: child-branch\nend").unwrap();
    let scripts = HashMap::from([(String::from("child"), child)]);
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);
    let report = execute(
        &parent,
        &scripts,
        &mut variables,
        &mut session,
        &hooks,
        &cancelled,
    )
    .await
    .unwrap();
    assert_eq!(
        session.events,
        [
            "send:in-child",
            "send:child-branch",
            "send:after-run",
            "send:last"
        ]
    );
    // if + run + two sends in the child (+ its if) + after-run + last.
    assert_eq!(report.steps.len(), 7);
}

#[test]
fn set_default_append_and_unset_drive_later_steps() {
    let mut variables = Variables::default();
    variables.insert("retries", "5");
    variables.insert("empty", "");
    let (result, events) = run_script(
        "default: retries = '3'\n\
         default: empty = 'filled'\n\
         default: fresh = 'new'\n\
         set: ips = ['10.0.0.1']\n\
         append: ips = '10.0.0.2'\n\
         set: first = ips[0]\n\
         send: ping {{retries}} {{empty}} {{fresh}} {{first}} {{ips}}\n\
         unset: fresh\n\
         send: {{fresh|gone}}",
        &mut variables,
    );
    result.unwrap();
    assert_eq!(
        events,
        [
            "send:ping 5 filled new 10.0.0.1 10.0.0.1 10.0.0.2",
            "send:gone"
        ]
    );
}

#[test]
fn assignment_rules_are_enforced_at_run_time() {
    let mut variables = Variables::default();
    variables.insert("host", "db");
    variables.mark_readonly("host");
    variables.insert("pw", "classified");
    variables.protect("pw");

    for source in [
        "set: host = 'x'",
        "default: host = 'x'",
        "unset: host",
        "set: pw = 'x'",
        "append: pw = 'x'",
        "set: n = '1'\nappend: n = 'x'",
        "append: list = ['x']",
        "if: '1' < 'abc'\nsend: no\nend",
        "set: x = pw",
    ] {
        let mut vars = variables.clone();
        let (result, events) = run_script(source, &mut vars);
        assert!(result.is_err(), "{source:?} should fail");
        assert!(
            events.iter().all(|e| !e.contains("classified")),
            "{source:?}"
        );
    }
}

#[test]
fn default_does_not_evaluate_when_a_value_exists() {
    let mut variables = Variables::default();
    variables.insert("x", "kept");
    // `missing` would be an error if the expression were evaluated.
    let (result, _) = run_script("default: x = missing", &mut variables);
    result.unwrap();
    assert_eq!(variables.get_text("x"), Some("kept"));
}

#[tokio::test]
async fn a_secret_can_still_be_sent_from_inside_a_branch() {
    let script = parse("if: '1'\nsecret: pw ask\nsend: {{pw}}\nend").unwrap();
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(Some("classified"));
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);
    let report = run(&script, &mut session, &hooks, &mut variables, &cancelled)
        .await
        .unwrap();
    assert_eq!(session.events, ["send:classified"]);
    assert!(!format!("{report:?}").contains("classified"));
}

#[test]
fn scope_script_renames_declared_names_everywhere() {
    use std::collections::HashSet;

    let script = parse(
        "param: mode default=a\n\
         set: copy = mode\n\
         default: mode = 'x'\n\
         if: mode == 'a' and other == '1'\n\
         send: {{mode}} {{other}} {{mode|dflt}} \\{{mode}}\n\
         else\n\
         append: seen = '{{mode}}'\n\
         end\n\
         unset: mode\n\
         expect: {{mode}}\n\
         confirm: ok {{mode}}",
    )
    .unwrap();
    let declared: HashSet<&str> = ["mode"].into_iter().collect();
    let scoped = scope_script(&script, &declared, "s.");

    let Step::Set { name, expr } = &scoped.steps[0] else {
        panic!("expected set");
    };
    assert_eq!(name, "copy");
    assert_eq!(expr, &Expr::Var("s.mode".into()));
    let Step::Default { name, .. } = &scoped.steps[1] else {
        panic!("expected default");
    };
    assert_eq!(name, "s.mode");
    let Step::If { arms, otherwise } = &scoped.steps[2] else {
        panic!("expected if");
    };
    assert_eq!(
        arms[0].condition,
        Expr::And(
            Box::new(Expr::Cmp(
                CmpOp::Eq,
                Box::new(Expr::Var("s.mode".into())),
                Box::new(Expr::Text("a".into())),
            )),
            Box::new(Expr::Cmp(
                CmpOp::Eq,
                Box::new(Expr::Var("other".into())),
                Box::new(Expr::Text("1".into())),
            )),
        )
    );
    assert_eq!(
        arms[0].body,
        vec![Step::Send(
            "{{s.mode}} {{other}} {{s.mode|dflt}} \\{{mode}}".into()
        )]
    );
    assert_eq!(
        otherwise.as_ref().unwrap(),
        &vec![Step::Append {
            name: "seen".into(),
            expr: Expr::Text("{{s.mode}}".into()),
        }]
    );
    assert_eq!(scoped.steps[3], Step::Unset("s.mode".into()));
    assert_eq!(
        scoped.steps[4],
        Step::Expect {
            pattern: ExpectPattern::Literal("{{s.mode}}".into()),
            timeout: Duration::from_secs(10),
            on_timeout: TimeoutPolicy::Abort,
            capture: ExpectCapture::default(),
        }
    );
    assert_eq!(scoped.steps[5], Step::Confirm("ok {{s.mode}}".into()));
    assert_eq!(scoped.params, script.params);
}

// ---------------------------------------------------------------------------
// D10: one rule for expect patterns
// ---------------------------------------------------------------------------

fn expect_pattern(source: &str) -> ExpectPattern {
    let Step::Expect { pattern, .. } = &parse(source).unwrap().steps[0] else {
        panic!("expected an expect step");
    };
    pattern.clone()
}

#[test]
fn expect_pattern_between_slashes_is_a_regex_and_anything_else_is_literal() {
    assert_eq!(
        expect_pattern("expect: /READY/"),
        ExpectPattern::Regex("READY".into())
    );
    assert_eq!(
        expect_pattern("expect: /ready/i timeout=3s"),
        ExpectPattern::Regex("(?i)ready".into())
    );
    assert_eq!(
        expect_pattern("expect: /^up$/ms"),
        ExpectPattern::Regex("(?ms)^up$".into())
    );
    assert_eq!(
        expect_pattern("expect: /a b/ timeout=1s"),
        ExpectPattern::Regex("a b".into())
    );
    // Paths, unknown flags and quoted text stay literal.
    assert_eq!(
        expect_pattern("expect: /usr/bin"),
        ExpectPattern::Literal("/usr/bin".into())
    );
    assert_eq!(
        expect_pattern("expect: /x/g"),
        ExpectPattern::Literal("/x/g".into())
    );
    assert_eq!(
        expect_pattern("expect: '/READY/i'"),
        ExpectPattern::Literal("/READY/i".into())
    );
    assert_eq!(
        expect_pattern("expect: Password:"),
        ExpectPattern::Literal("Password:".into())
    );
    assert!(parse("expect: /(/").is_err());
}

#[test]
fn expect_regex_alias_is_gone() {
    let error = parse("expect_regex: /x/").unwrap_err();
    assert!(error.0.contains("unknown operation"), "{error}");
}

// ---------------------------------------------------------------------------
// S2: functions, capture and prompt
// ---------------------------------------------------------------------------

fn run_with(
    source: &str,
    session: &mut SimSession,
    variables: &mut Variables,
) -> Result<RunReport, RunnerError> {
    let script = parse(source).unwrap_or_else(|e| panic!("parse failed: {e}"));
    let hooks = SimHooks::new(None);
    let cancelled = AtomicBool::new(false);
    futures_block(run(&script, session, &hooks, variables, &cancelled))
}

fn outcome(before: &str, matched_text: &str) -> ExpectOutcome {
    ExpectOutcome::found(before, matched_text)
}

#[test]
fn text_functions() {
    let mut v = Variables::default();
    v.insert("out", "alpha\r\n\r\nbeta\n gamma \n");
    assert_eq!(
        eval_with("lines(out)", &v),
        Ok(list(&["alpha", "beta", " gamma "]))
    );
    assert_eq!(
        eval_with("split('a,,b', ',')", &v),
        Ok(list(&["a", "", "b"]))
    );
    assert!(eval_with("split('a', '')", &v).is_err());
    assert_eq!(eval_with("trim('  x \n')", &v), Ok(text("x")));
    assert_eq!(eval_with("upper('aBc')", &v), Ok(text("ABC")));
    assert_eq!(eval_with("lower('aBc')", &v), Ok(text("abc")));
    assert_eq!(
        eval_with("replace('a1b22', /[0-9]+/, '#')", &v),
        Ok(text("a#b#"))
    );
    // The replacement is literal: `$1` is not expanded.
    assert_eq!(
        eval_with("replace('abc', /(b)/, '[$1]')", &v),
        Ok(text("a[$1]c"))
    );
    assert_eq!(eval_with("shq('it\\'s')", &v), Ok(text("'it'\\''s'")));
    assert_eq!(eval_with("shq('plain')", &v), Ok(text("'plain'")));
}

#[test]
fn match_and_findall_use_the_first_group_or_the_whole_match() {
    let v = Variables::default();
    assert_eq!(
        eval_with("match('load 91% used', /([0-9]+)%/)", &v),
        Ok(text("91"))
    );
    assert_eq!(
        eval_with("match('load 91% used', /[0-9]+%/)", &v),
        Ok(text("91%"))
    );
    assert_eq!(eval_with("match('nothing', /[0-9]+/)", &v), Ok(text("")));
    assert_eq!(
        eval_with("match('AB', /(x)?(B)/i)", &v),
        Ok(text("")),
        "an unmatched first group gives an empty text"
    );
    assert_eq!(
        eval_with("findall('a1 b22 c333', /[a-z]([0-9]+)/)", &v),
        Ok(list(&["1", "22", "333"]))
    );
    assert_eq!(
        eval_with("findall('a1 b22', /[a-z][0-9]+/)", &v),
        Ok(list(&["a1", "b22"]))
    );
    assert_eq!(eval_with("findall('zzz', /[0-9]/)", &v), Ok(list(&[])));
    assert_eq!(
        eval_with("findall('up\ndown\nup', /^(d[a-z]+)$/m)", &v),
        Ok(list(&["down"]))
    );
}

#[test]
fn list_functions() {
    let mut v = Variables::default();
    v.insert_value("ifs", list(&["ge-0/0/0", "xe-1/0/0", "ge-0/0/1"]));
    assert_eq!(
        eval_with("filter(ifs, /^ge-/)", &v),
        Ok(list(&["ge-0/0/0", "ge-0/0/1"]))
    );
    assert_eq!(
        eval_with("exclude(ifs, /^ge-/)", &v),
        Ok(list(&["xe-1/0/0"]))
    );
    assert_eq!(eval_with("count(ifs)", &v), Ok(text("3")));
    assert_eq!(eval_with("count([])", &v), Ok(text("0")));
    assert_eq!(eval_with("first(ifs)", &v), Ok(text("ge-0/0/0")));
    assert_eq!(eval_with("last(ifs)", &v), Ok(text("ge-0/0/1")));
    assert_eq!(eval_with("first([])", &v), Ok(text("")));
    assert_eq!(
        eval_with("join(ifs, ', ')", &v),
        Ok(text("ge-0/0/0, xe-1/0/0, ge-0/0/1"))
    );
    assert_eq!(eval_with("count(ifs) > 2", &v), Ok(text("true")));
    assert_eq!(
        eval_with("count(filter(ifs, /^zz/)) == 0", &v),
        Ok(text("true"))
    );
    assert_eq!(eval_with("first(lines('x\ny'))", &v), Ok(text("x")));
}

#[test]
fn range_is_inclusive_and_bounded() {
    let v = Variables::default();
    assert_eq!(eval_with("range(1, 3)", &v), Ok(list(&["1", "2", "3"])));
    assert_eq!(eval_with("range(2, 2)", &v), Ok(list(&["2"])));
    assert_eq!(eval_with("range(3, 1)", &v), Ok(list(&[])));
    assert_eq!(eval_with("range(-1, 1)", &v), Ok(list(&["-1", "0", "1"])));
    assert!(eval_with("range('a', 3)", &v).is_err());
    assert!(eval_with("range(1, 10001)", &v).is_err());
    assert!(eval_with("range(1, 10000)", &v).is_ok());
}

#[test]
fn function_calls_are_checked_when_parsed() {
    for (source, message) in [
        ("lines()", "lines takes 1 argument"),
        ("lines('a', 'b')", "lines takes 1 argument"),
        ("replace('a', /a/)", "replace takes 3 arguments"),
        (
            "match('a', 'a')",
            "match needs a /regex/ literal as argument 2",
        ),
        (
            "filter(['a'], x)",
            "filter needs a /regex/ literal as argument 2",
        ),
        (
            "match(/a/, /a/)",
            "only allowed after matches or as a function argument",
        ),
        (
            "upper(/a/)",
            "only allowed after matches or as a function argument",
        ),
        ("count(['a'], )", "unexpected token in expression"),
        ("count(['a'] 1)", "expected , or )"),
        ("count(['a']", "expected , or )"),
        ("nope(1)", "unknown function: nope"),
    ] {
        let error = parse_expr(source).unwrap_err();
        assert!(error.contains(message), "{source:?} -> {error}");
    }
    // A function name without a call is an ordinary variable.
    assert_eq!(parse_expr("count").unwrap(), Expr::Var("count".into()));
}

#[test]
fn function_calls_check_argument_types_when_evaluated() {
    let mut v = Variables::default();
    v.insert("t", "text");
    v.insert_value("l", list(&["a"]));
    for source in [
        "lines(l)",
        "count(t)",
        "join(t, ',')",
        "split(l, ',')",
        "trim(l)",
    ] {
        assert!(eval_with(source, &v).is_err(), "{source}");
    }
    // Secrets are not readable in function arguments either.
    v.insert("pw", "classified");
    v.protect("pw");
    assert!(eval_with("upper(pw)", &v).is_err());
}

#[test]
fn parses_expect_capture_options() {
    let script = parse(
        "expect: /#/ timeout=3s capture=out match=hit echo=keep\n\
         expect: ready echo=strip",
    )
    .unwrap();
    let Step::Expect { capture, .. } = &script.steps[0] else {
        panic!("expected expect");
    };
    assert_eq!(
        capture,
        &ExpectCapture {
            before: Some("out".into()),
            matched: Some("hit".into()),
            keep_echo: true,
        }
    );
    let Step::Expect { capture, .. } = &script.steps[1] else {
        panic!("expected expect");
    };
    assert_eq!(capture, &ExpectCapture::default());
    for source in [
        "expect: x capture=_hidden",
        "expect: x capture=1bad",
        "expect: x match=",
        "expect: x echo=maybe",
        "expect: x settle=1s",
    ] {
        assert!(parse(source).is_err(), "{source}");
    }
}

#[test]
fn parses_prompt_and_capture() {
    let script = parse(
        "prompt: /[>#] *$/ timeout=30s settle=0ms\n\
         prompt: 'router>'\n\
         capture: out = show version | include uptime\n\
         capture: cfg = grep a=b /etc/x",
    )
    .unwrap();
    assert_eq!(
        script.steps[0],
        Step::Prompt {
            pattern: ExpectPattern::Regex("[>#] *$".into()),
            timeout: Some(Duration::from_secs(30)),
            settle: Some(Duration::ZERO),
        }
    );
    assert_eq!(
        script.steps[1],
        Step::Prompt {
            pattern: ExpectPattern::Literal("router>".into()),
            timeout: None,
            settle: None,
        }
    );
    assert_eq!(
        script.steps[2],
        Step::Capture {
            name: "out".into(),
            command: "show version | include uptime".into(),
        }
    );
    assert_eq!(
        script.steps[3],
        Step::Capture {
            name: "cfg".into(),
            command: "grep a=b /etc/x".into(),
        }
    );
    for source in [
        "prompt:",
        "prompt: /x/ on_timeout=continue",
        "prompt: /x/ timeout=soon",
        "prompt: /x/ settle=soon",
        "prompt: /(/",
        "capture: out",
        "capture: out =",
        "capture: = ls",
        "capture: _out = ls",
        "capture: 1out = ls",
    ] {
        let error = parse(source).unwrap_err();
        assert!(error.0.starts_with("line 1:"), "{source} -> {error}");
    }
}

#[test]
fn capture_sends_the_command_and_stores_the_clean_output() {
    let mut session = SimSession::with_outcomes([outcome(
        " \r\nshow version\r\nline one\r\nline two\r\nrouter1",
        "#",
    )]);
    let mut variables = Variables::default();
    run_with(
        "prompt: /[>#] *$/ timeout=20s\ncapture: out = show version",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(
        session.events,
        ["send:show version", "expect:regex:[>#] *$ settle=150ms"]
    );
    assert_eq!(variables.get_text("out"), Some("line one\nline two"));
    assert_eq!(variables.get_text("_matched"), Some("true"));
    assert_eq!(variables.get_text("_match"), Some("#"));
    assert_eq!(variables.get_text("_prompt"), Some("/[>#] *$/"));
}

#[test]
fn capture_handles_missing_echo_and_empty_output() {
    for (before, expected) in [
        ("line one\r\nline two\r\nhost", "line one\nline two"),
        ("ls\r\nhost", ""),
        ("host", ""),
        ("", ""),
        ("ls\r\nfile a\r\nhost", "file a"),
    ] {
        let mut session = SimSession::with_outcomes([outcome(before, "$")]);
        let mut variables = Variables::default();
        run_with(
            "prompt: /[$] *$/\ncapture: out = ls",
            &mut session,
            &mut variables,
        )
        .unwrap();
        assert_eq!(variables.get_text("out"), Some(expected), "{before:?}");
    }
}

#[test]
fn capture_only_strips_the_echo_near_the_start() {
    let before = "a\r\nb\r\nc\r\nls\r\nhost";
    let mut session = SimSession::with_outcomes([outcome(before, "$")]);
    let mut variables = Variables::default();
    run_with(
        "prompt: /[$]$/\ncapture: out = ls",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(variables.get_text("out"), Some("a\nb\nc\nls"));
}

#[test]
fn capture_interpolates_the_command_and_expands_lists() {
    let mut session = SimSession::with_outcomes([outcome("x\nhost", "$")]);
    let mut variables = Variables::default();
    variables.insert("iface", "ge-0/0/1");
    run_with(
        "prompt: /[$]$/\ncapture: out = show {{iface}} {{missing|none}}",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(session.events[0], "send:show ge-0/0/1 none");
}

#[test]
fn capture_errors_are_explicit() {
    let mut variables = Variables::default();
    let mut session = SimSession::with_outcomes([]);
    let error = run_with("capture: out = ls", &mut session, &mut variables).unwrap_err();
    assert!(error.0.contains("prompt"), "{error}");
    assert!(session.events.is_empty());

    let mut session = SimSession::with_outcomes([ExpectOutcome::timed_out()]);
    let error = run_with(
        "prompt: /[$]$/\ncapture: out = ls",
        &mut session,
        &mut variables,
    )
    .unwrap_err();
    assert!(error.0.contains("timed out"), "{error}");

    let mut truncated = outcome("x\nhost", "$");
    truncated.truncated = true;
    let mut session = SimSession::with_outcomes([truncated]);
    let error = run_with(
        "prompt: /[$]$/\ncapture: out = ls",
        &mut session,
        &mut variables,
    )
    .unwrap_err();
    assert!(error.0.contains("buffer"), "{error}");

    // Assignment rules apply to the capture target.
    let mut guarded = Variables::default();
    guarded.insert("host", "db");
    guarded.mark_readonly("host");
    let mut session = SimSession::with_outcomes([outcome("x\nhost", "$")]);
    assert!(
        run_with(
            "prompt: /[$]$/\ncapture: host = ls",
            &mut session,
            &mut guarded
        )
        .is_err()
    );
}

#[test]
fn prompt_can_be_seeded_through_the_prompt_variable() {
    let mut session = SimSession::with_outcomes([outcome("hi\nhost", "# ")]);
    let mut variables = Variables::default();
    variables.insert("_prompt", "/# $/");
    run_with("capture: out = echo hi", &mut session, &mut variables).unwrap();
    assert_eq!(session.events[1], "expect:regex:# $ settle=150ms");
    assert_eq!(variables.get_text("out"), Some("hi"));

    let mut variables = Variables::default();
    variables.insert("_prompt", "/(/");
    let mut session = SimSession::with_outcomes([]);
    assert!(run_with("capture: out = x", &mut session, &mut variables).is_err());
}

#[test]
fn prompt_options_set_timeout_and_settle() {
    let mut session = SimSession::with_outcomes([outcome("x\nh", "$"), outcome("y\nh", "$")]);
    let mut variables = Variables::default();
    run_with(
        "prompt: /[$]$/ settle=0ms\ncapture: a = one\nprompt: 'ready>'\ncapture: b = two",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(
        session.events,
        [
            "send:one",
            "expect:regex:[$]$",
            "send:two",
            "expect:literal:ready> settle=150ms"
        ]
    );
    assert_eq!(variables.get_text("_prompt"), Some("'ready>'"));
}

#[test]
fn expect_stores_output_and_match_and_sets_the_matched_flag() {
    let mut session = SimSession::with_outcomes([outcome("whoami\r\nroot\r\nhost", "# ")]);
    let mut variables = Variables::default();
    run_with(
        "send: whoami\nexpect: /# $/ capture=out match=hit",
        &mut session,
        &mut variables,
    )
    .unwrap();
    // `expect` does not drop the partial prompt line: only the echo.
    assert_eq!(variables.get_text("out"), Some("root\nhost"));
    assert_eq!(variables.get_text("hit"), Some("# "));
    assert_eq!(variables.get_text("_matched"), Some("true"));
    assert_eq!(variables.get_text("_match"), Some("# "));

    let mut session = SimSession::with_outcomes([outcome("whoami\r\nroot\r\nhost", "# ")]);
    let mut variables = Variables::default();
    run_with(
        "send: whoami\nexpect: /# $/ capture=out echo=keep",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(variables.get_text("out"), Some("whoami\nroot\nhost"));
}

#[test]
fn timed_out_expect_with_continue_clears_the_captures_and_flags_the_miss() {
    let mut session = SimSession::with_outcomes([ExpectOutcome::timed_out()]);
    let mut variables = Variables::default();
    variables.insert("out", "stale");
    run_with(
        "send: sudo -i\nexpect: /[Pp]assword/ timeout=3s on_timeout=continue capture=out match=hit\n\
         if: _matched\nsend: asked\nelse\nsend: no-password\nend",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(variables.get_text("out"), Some(""));
    assert_eq!(variables.get_text("hit"), Some(""));
    assert_eq!(variables.get_text("_matched"), Some("false"));
    assert_eq!(session.events.last().unwrap(), "send:no-password");

    let mut session = SimSession::with_outcomes([outcome("", "Password:")]);
    let mut variables = Variables::default();
    run_with(
        "send: sudo -i\nexpect: /[Pp]assword/ on_timeout=continue\nif: _matched\nsend: asked\nend",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(session.events.last().unwrap(), "send:asked");
}

#[test]
fn an_expect_that_times_out_still_aborts_by_default() {
    let mut session = SimSession::with_outcomes([ExpectOutcome::timed_out()]);
    let mut variables = Variables::default();
    let error = run_with("expect: x capture=out", &mut session, &mut variables).unwrap_err();
    assert!(error.0.contains("timed out"));
    assert_eq!(variables.get("out"), None);
}

#[test]
fn expect_captures_a_truncated_output_only_when_capturing() {
    let mut truncated = outcome("x", "#");
    truncated.truncated = true;
    let mut session = SimSession::with_outcomes([truncated.clone(), truncated]);
    let mut variables = Variables::default();
    run_with("expect: /#/", &mut session, &mut variables).unwrap();
    assert!(run_with("expect: /#/ capture=out", &mut session, &mut variables).is_err());
}

#[test]
fn a_secret_line_is_not_kept_for_echo_stripping() {
    let mut session = SimSession::with_outcomes([outcome("hunter2\r\nrest\r\nhost", "$")]);
    let hooks = SimHooks::new(Some("hunter2"));
    let script = parse("secret: pw ask\nsend: {{pw}}\nexpect: /[$]$/ capture=out").unwrap();
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);
    futures_block(run(
        &script,
        &mut session,
        &hooks,
        &mut variables,
        &cancelled,
    ))
    .unwrap();
    // The secret was sent but never remembered as "the last command", so a line
    // that happens to equal it is not removed as an echo.
    assert_eq!(variables.get_text("out"), Some("hunter2\nrest\nhost"));
}

#[test]
fn captured_output_drives_functions_and_conditions() {
    let before = "show ip interface brief\r\n\
        Interface IP-Address OK? Method Status Protocol\r\n\
        Gi0/1 10.0.0.1 YES manual up up\r\n\
        Gi0/2 unassigned YES unset down down\r\n\
        Gi0/3 unassigned YES unset down down\r\n\
        router1";
    let source = "prompt: /[>#] *$/\n\
        capture: brief = show ip interface brief\n\
        set: down = findall(brief, /^([^ ]+) +[^ ]+ +[^ ]+ +[^ ]+ +down/m)\n\
        if: count(down) == 0\n\
        send: none\n\
        else\n\
        send: down {{down}}\n\
        end";
    let mut session = SimSession::with_outcomes([outcome(before, "#")]);
    let mut variables = Variables::default();
    run_with(source, &mut session, &mut variables).unwrap();
    assert_eq!(session.events.last().unwrap(), "send:down Gi0/2 Gi0/3");
    assert_eq!(variables.get("down"), Some(&list(&["Gi0/2", "Gi0/3"])));

    let mut session = SimSession::with_outcomes([outcome(
        "show ip interface brief\r\nInterface IP-Address OK? Method Status Protocol\r\nrouter1",
        "#",
    )]);
    let mut variables = Variables::default();
    run_with(source, &mut session, &mut variables).unwrap();
    assert_eq!(session.events.last().unwrap(), "send:none");
}

#[test]
fn scope_script_renames_capture_targets_and_prompt_templates() {
    use std::collections::HashSet;

    let script = parse(
        "prompt: '{{mode}}>'\n\
         capture: mode = show {{mode}}\n\
         expect: x capture=mode match=other",
    )
    .unwrap();
    let declared: HashSet<&str> = ["mode"].into_iter().collect();
    let scoped = scope_script(&script, &declared, "s.");
    assert_eq!(
        scoped.steps[0],
        Step::Prompt {
            pattern: ExpectPattern::Literal("{{s.mode}}>".into()),
            timeout: None,
            settle: None,
        }
    );
    assert_eq!(
        scoped.steps[1],
        Step::Capture {
            name: "s.mode".into(),
            command: "show {{s.mode}}".into(),
        }
    );
    let Step::Expect { capture, .. } = &scoped.steps[2] else {
        panic!("expected expect");
    };
    assert_eq!(capture.before.as_deref(), Some("s.mode"));
    assert_eq!(capture.matched.as_deref(), Some("other"));
}

#[test]
fn output_buffer_reports_matches_spans_and_truncation() {
    let mut buffer = OutputBuffer::new(16);
    buffer.push("abc DEF ghi");
    assert_eq!(
        buffer
            .find_span(&ExpectPattern::Regex("D.F".into()))
            .unwrap(),
        Some((4, 7))
    );
    assert_eq!(
        buffer.find(&ExpectPattern::Literal("ghi".into())).unwrap(),
        Some(11)
    );
    assert_eq!(buffer.take_prefix(7), ("abc DEF".to_string(), false));
    assert_eq!(buffer.text(), " ghi");
    buffer.push("0123456789abcdefXYZ");
    let (text, truncated) = buffer.take_prefix(4);
    assert!(truncated);
    assert_eq!(text.len(), 4);
    let (_, truncated) = buffer.take_prefix(1);
    assert!(!truncated, "the flag resets after a consume");
}

// ---------------------------------------------------------------------------
// S3: foreach, control operations, limits and untrusted values
// ---------------------------------------------------------------------------

#[test]
fn parses_foreach_with_and_without_an_index() {
    let script = parse(
        "foreach: item in ['a', 'b']\n\
         send: {{item}}\n\
         end\n\
         foreach: i, line in lines(out)\n\
         break\n\
         end:",
    )
    .unwrap();
    assert_eq!(
        script.steps[0],
        Step::ForEach {
            index: None,
            var: "item".into(),
            source: Expr::List(vec![Expr::Text("a".into()), Expr::Text("b".into())]),
            body: vec![Step::Send("{{item}}".into())],
        }
    );
    let Step::ForEach {
        index, var, body, ..
    } = &script.steps[1]
    else {
        panic!("expected foreach");
    };
    assert_eq!(index.as_deref(), Some("i"));
    assert_eq!(var, "line");
    assert_eq!(body, &vec![Step::Break]);
}

#[test]
fn parses_nested_blocks_and_control_operations() {
    let script = parse(
        "foreach: x in xs\n\
         if: x == 'skip'\n\
         continue\n\
         elif: x == 'stop'\n\
         break\n\
         end\n\
         log: seen {{x}}\n\
         end\n\
         return:\n\
         exit\n\
         fail: boom {{x}}\n\
         fail:",
    )
    .unwrap();
    let Step::ForEach { body, .. } = &script.steps[0] else {
        panic!("expected foreach");
    };
    assert!(matches!(body[0], Step::If { .. }));
    assert_eq!(body[1], Step::Log("seen {{x}}".into()));
    assert_eq!(
        script.steps[1..],
        [
            Step::Return,
            Step::Exit,
            Step::Fail("boom {{x}}".into()),
            Step::Fail(String::new())
        ]
    );
}

#[test]
fn foreach_and_control_syntax_errors_report_the_line() {
    for (source, line, needle) in [
        ("foreach: x", 1, "expected [index,] item in list"),
        ("foreach: x in", 1, "expected [index,] item in list"),
        ("foreach: in xs", 1, "expected [index,] item in list"),
        ("foreach: , x in xs", 1, "missing variable name"),
        (
            "foreach: a, b, c in xs\nend",
            1,
            "at most an index and an item",
        ),
        ("foreach: a, a in xs\nend", 1, "different names"),
        ("foreach: 1x in xs\nend", 1, "invalid variable name"),
        ("foreach: _x in xs\nend", 1, "reserved"),
        ("foreach: and in xs\nend", 1, "reserved word"),
        ("foreach: x in a b\nend", 1, "unexpected token"),
        (
            "send: a\nforeach: x in xs\nsend: b",
            2,
            "foreach block is never closed",
        ),
        (
            "foreach: x in xs\nif: x\nend",
            1,
            "foreach block is never closed",
        ),
        (
            "foreach: x in xs\nelse\nend",
            2,
            "else inside foreach needs its own if",
        ),
        (
            "foreach: x in xs\nelif: x\nend",
            2,
            "elif inside foreach needs its own if",
        ),
        ("break", 1, "only work inside foreach"),
        ("if: 'x'\ncontinue\nend", 2, "only work inside foreach"),
        ("foreach: x in xs\nbreak: now\nend", 2, "take no arguments"),
        ("return: now", 1, "take no arguments"),
        ("exit: now", 1, "take no arguments"),
        ("log:", 1, "missing log text"),
    ] {
        let error = parse(source).unwrap_err();
        assert!(
            error.0.starts_with(&format!("line {line}:")) && error.0.contains(needle),
            "{source:?} -> {error}"
        );
    }
}

#[test]
fn keywords_cannot_name_variables() {
    for source in [
        "set: in = 'a'",
        "default: and = 'a'",
        "append: or = 'a'",
        "unset: not",
        "param: contains",
        "capture: matches = ls",
        "expect: x capture=startswith",
    ] {
        let error = parse(source).unwrap_err();
        assert!(
            error.0.contains("reserved word") || error.0.contains("unset needs"),
            "{source} -> {error}"
        );
    }
}

#[test]
fn blocks_of_both_kinds_share_the_nesting_limit() {
    let build = |depth: usize| {
        let mut source = String::new();
        for level in 0..depth {
            source.push_str(if level % 2 == 0 {
                "foreach: x in xs\n"
            } else {
                "if: 'x'\n"
            });
        }
        source.push_str("send: deep\n");
        for _ in 0..depth {
            source.push_str("end\n");
        }
        source
    };
    assert!(parse(&build(8)).is_ok());
    let error = parse(&build(9)).unwrap_err();
    assert!(error.0.starts_with("line 9:") && error.0.contains("deeper than 8"));
}

fn run_logged(
    source: &str,
    variables: &mut Variables,
) -> (Result<RunReport, RunnerError>, Vec<String>, Vec<String>) {
    let script = parse(source).unwrap_or_else(|e| panic!("parse failed: {e}"));
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let cancelled = AtomicBool::new(false);
    let result = futures_block(run(&script, &mut session, &hooks, variables, &cancelled));
    let hook_events = hooks.events.lock().unwrap().clone();
    (result, session.events, hook_events)
}

#[test]
fn foreach_runs_the_body_for_each_item_and_restores_the_variables() {
    let mut variables = Variables::default();
    variables.insert("item", "before");
    let (result, events, _) = run_logged(
        "foreach: i, item in ['a', 'b', 'c']\nsend: {{i}}={{item}}\nend\nsend: after {{item}}\nforeach: other in []\nsend: never\nend",
        &mut variables,
    );
    result.unwrap();
    assert_eq!(
        events,
        ["send:0=a", "send:1=b", "send:2=c", "send:after before"]
    );
    assert_eq!(variables.get_text("item"), Some("before"));
    assert_eq!(
        variables.get("i"),
        None,
        "an index that did not exist is removed"
    );
    assert_eq!(variables.get("other"), None);
}

#[test]
fn foreach_needs_a_list_and_respects_the_item_limit() {
    let mut variables = Variables::default();
    variables.insert("text", "a\nb");
    let (result, events, _) = run_logged("foreach: x in text\nsend: x\nend", &mut variables);
    assert!(result.unwrap_err().0.contains("needs a list"));
    assert!(events.is_empty());

    let (result, events, _) = run_logged(
        "foreach: x in lines(text)\nsend: {{x}}\nend",
        &mut variables,
    );
    result.unwrap();
    assert_eq!(events, ["send:a", "send:b"]);

    let (result, _, _) = run_logged(
        "foreach: n in range(1, 1000)\nsleep: 0ms\nend",
        &mut Variables::default(),
    );
    result.unwrap();
    let (result, _, _) = run_logged(
        "foreach: n in range(1, 1001)\nsleep: 0ms\nend",
        &mut Variables::default(),
    );
    let error = result.unwrap_err();
    assert!(
        error.0.contains("1001 items") && error.0.contains("limit is 1000"),
        "{error}"
    );
}

#[test]
fn break_and_continue_act_on_the_innermost_loop() {
    let (result, events, _) = run_logged(
        "foreach: x in ['a', 'skip', 'b', 'stop', 'c']\n\
         if: x == 'skip'\n\
         continue\n\
         end\n\
         if: x == 'stop'\n\
         break\n\
         end\n\
         send: {{x}}\n\
         end\n\
         send: done",
        &mut Variables::default(),
    );
    result.unwrap();
    assert_eq!(events, ["send:a", "send:b", "send:done"]);

    let (result, events, _) = run_logged(
        "foreach: x in ['1', '2']\n\
         foreach: y in ['a', 'b', 'c']\n\
         if: y == 'b'\n\
         break\n\
         end\n\
         send: {{x}}{{y}}\n\
         end\n\
         send: end{{x}}\n\
         end",
        &mut Variables::default(),
    );
    result.unwrap();
    assert_eq!(events, ["send:1a", "send:end1", "send:2a", "send:end2"]);
}

#[test]
fn break_restores_the_loop_variables_and_the_run_continues() {
    let mut variables = Variables::default();
    variables.insert("x", "outer");
    let (result, events, _) = run_logged(
        "foreach: x in ['a', 'b']\nbreak\nend\nsend: {{x}}",
        &mut variables,
    );
    result.unwrap();
    assert_eq!(events, ["send:outer"]);
}

#[test]
fn return_ends_only_the_current_script() {
    let parent = parse("send: one\nrun: child\nsend: three").unwrap();
    let child = parse(
        "foreach: x in ['a', 'b']\nsend: child-{{x}}\nif: x == 'a'\nreturn\nend\nend\nsend: unreachable",
    )
    .unwrap();
    let scripts = HashMap::from([(String::from("child"), child)]);
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    variables.insert("x", "kept");
    let cancelled = AtomicBool::new(false);
    let report = futures_block(execute(
        &parent,
        &scripts,
        &mut variables,
        &mut session,
        &hooks,
        &cancelled,
    ))
    .unwrap();
    assert_eq!(session.events, ["send:one", "send:child-a", "send:three"]);
    assert_eq!(variables.get_text("x"), Some("kept"));
    assert!(report.steps.iter().all(|s| *s == StepStatus::Completed));

    // At the top level `return` ends the run successfully.
    let (result, events, _) = run_logged("send: a\nreturn\nsend: b", &mut Variables::default());
    result.unwrap();
    assert_eq!(events, ["send:a"]);
}

#[test]
fn exit_ends_the_whole_run_even_from_a_nested_loop() {
    let parent = parse("send: one\nrun: child\nsend: never").unwrap();
    let child = parse("foreach: x in ['a']\nsend: child\nexit\nend").unwrap();
    let scripts = HashMap::from([(String::from("child"), child)]);
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(false);
    futures_block(execute(
        &parent,
        &scripts,
        &mut variables,
        &mut session,
        &hooks,
        &cancelled,
    ))
    .unwrap();
    assert_eq!(session.events, ["send:one", "send:child"]);
    assert_eq!(variables.get("x"), None);
}

#[test]
fn fail_ends_the_run_with_the_message() {
    let mut variables = Variables::default();
    variables.insert("host", "db1");
    let (result, events, _) = run_logged(
        "send: a\nfail: no route to {{host}}\nsend: b",
        &mut variables,
    );
    assert_eq!(result.unwrap_err().0, "no route to db1");
    assert_eq!(events, ["send:a"]);

    let (result, _, _) = run_logged("fail:", &mut Variables::default());
    assert_eq!(result.unwrap_err().0, "script failed");

    let mut secrets = Variables::default();
    secrets.insert("pw", "classified");
    secrets.protect("pw");
    let (result, _, _) = run_logged("fail: {{pw}}", &mut secrets);
    assert!(!result.unwrap_err().0.contains("classified"));
}

#[test]
fn log_reaches_the_hooks_and_the_report_in_order() {
    let mut variables = Variables::default();
    let (result, events, hook_events) = run_logged(
        "foreach: i, x in ['a', 'b']\nlog: {{i}}:{{x}}\nsend: s{{i}}\nend",
        &mut variables,
    );
    let report = result.unwrap();
    assert_eq!(report.logs, ["0:a", "1:b"]);
    assert_eq!(hook_events, ["log:0:a", "log:1:b", "finished:"]);
    assert_eq!(events, ["send:s0", "send:s1"]);

    let mut secrets = Variables::default();
    secrets.insert("pw", "classified");
    secrets.protect("pw");
    let (result, _, hook_events) = run_logged("log: {{pw}}", &mut secrets);
    assert!(result.is_err());
    // Nothing was logged; the run still reports its (masked) variables.
    assert_eq!(hook_events, ["finished:pw=••••••"]);
}

#[test]
fn the_step_limit_stops_runaway_loops() {
    let (result, _, _) = run_logged(
        "foreach: a in range(1, 200)\nforeach: b in range(1, 200)\nlog: x\nend\nend",
        &mut Variables::default(),
    );
    let error = result.unwrap_err();
    assert!(error.0.contains("limit of 20000 steps"), "{error}");
}

#[test]
fn lists_are_limited_to_ten_thousand_items() {
    let mut variables = Variables::default();
    let (result, _, _) = run_logged("set: big = range(1, 10000)", &mut variables);
    result.unwrap();
    assert_eq!(variables.get_text("big"), None);
    let (result, _, _) = run_logged("append: big = 'x'", &mut variables);
    assert!(result.unwrap_err().0.contains("10000 items"));

    let mut variables = Variables::default();
    variables.insert("csv", ",".repeat(10_000));
    let (result, _, _) = run_logged("set: parts = split(csv, ',')", &mut variables);
    assert!(result.unwrap_err().0.contains("10000 items"));
}

#[test]
fn captured_text_with_control_characters_cannot_be_sent_back() {
    let mut session = SimSession::with_outcomes([outcome("ls\r\nfile a\r\nfile b\r\nhost", "$")]);
    let mut variables = Variables::default();
    let error = run_with(
        "prompt: /[$]$/\ncapture: out = ls\nsend: rm {{out}}",
        &mut session,
        &mut variables,
    )
    .unwrap_err();
    assert!(error.0.contains("control characters"), "{error}");
    assert_eq!(
        session.events,
        ["send:ls", "expect:regex:[$]$ settle=150ms"]
    );
    assert!(variables.is_untrusted("out"));
}

#[test]
fn single_lines_without_control_characters_can_be_sent() {
    let mut session =
        SimSession::with_outcomes([outcome("ls\r\nfile a\tb\r\nfile c\r\nhost", "$")]);
    let mut variables = Variables::default();
    run_with(
        "prompt: /[$]$/\ncapture: out = ls\nforeach: name in lines(out)\nsend: cat {{name}}\nend",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(
        session.events[2..],
        ["send:cat file a\tb", "send:cat file c"]
    );
}

#[test]
fn a_control_character_inside_one_line_is_still_rejected() {
    let mut session = SimSession::with_outcomes([outcome("ls\r\nbad\u{8}name\r\nhost", "$")]);
    let mut variables = Variables::default();
    let error = run_with(
        "prompt: /[$]$/\ncapture: out = ls\nforeach: name in lines(out)\nsend: cat {{name}}\nend",
        &mut session,
        &mut variables,
    )
    .unwrap_err();
    assert!(error.0.contains("name has control characters"), "{error}");
    assert_eq!(session.events.len(), 2, "nothing was sent for the bad line");
}

#[test]
fn untrusted_values_stay_marked_through_derived_variables() {
    let mut session = SimSession::with_outcomes([outcome("ls\r\na\r\nb\r\nhost", "$")]);
    let mut variables = Variables::default();
    // The capture is multi-line, so every value derived from it must be rejected
    // when sent whole; a clean assignment clears the mark.
    for derived in [
        "set: copy = out",
        "set: copy = 'x{{out}}'",
        "set: copy = upper(out)",
        "set: copy = [out]\nset: copy = join(copy, ',')",
        "default: copy = out",
        "append: copy = out",
        "set: copy = trim(shq(out))",
    ] {
        let mut session = SimSession::with_outcomes([outcome("ls\r\na\r\nb\r\nhost", "$")]);
        let mut variables = Variables::default();
        let source =
            format!("prompt: /[$]$/\ncapture: out = ls\n{derived}\nsend: echo {{{{copy}}}}");
        let error = run_with(&source, &mut session, &mut variables).unwrap_err();
        assert!(error.0.contains("control characters"), "{derived}: {error}");
    }
    run_with(
        "prompt: /[$]$/\ncapture: out = ls\nset: copy = out\nset: copy = 'clean'\nsend: echo {{copy}}",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(session.events.last().unwrap(), "send:echo clean");
    assert!(!variables.is_untrusted("copy"));
}

#[test]
fn untrusted_checks_cover_capture_commands_send_raw_and_expect_captures() {
    let multi = "ls\r\na\r\nb\r\nhost";
    for source in [
        "prompt: /[$]$/\ncapture: out = ls\ncapture: again = cat {{out}}",
        "prompt: /[$]$/\ncapture: out = ls\nsend_raw: {{out}}",
        "send: ls\nexpect: /[$]$/ capture=out\nsend: {{out}}",
        "send: ls\nexpect: /[$]$/ match=hit\nsend: {{_match|none}}x",
    ] {
        let mut session = SimSession::with_outcomes([outcome(multi, "$\n"), outcome(multi, "$")]);
        let mut variables = Variables::default();
        let result = run_with(source, &mut session, &mut variables);
        assert!(
            result.unwrap_err().0.contains("control characters"),
            "{source}"
        );
    }
}

#[test]
fn local_messages_may_show_untrusted_values() {
    let mut session = SimSession::with_outcomes([outcome("ls\r\na\r\nb\r\nhost", "$")]);
    let mut variables = Variables::default();
    let report = run_with(
        "prompt: /[$]$/\ncapture: out = ls\nlog: got {{out}}\nconfirm: ok {{out}}",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(report.logs, ["got a\nb"]);
}

#[test]
fn loop_variables_inherit_the_mark_of_their_source() {
    let mut session = SimSession::with_outcomes([outcome("ls\r\nok\r\nhost", "$")]);
    let mut variables = Variables::default();
    variables.insert("k", "v");
    run_with(
        "prompt: /[$]$/\ncapture: out = ls\nforeach: line in lines(out)\nset: seen = line\nend\nforeach: k in ['a']\nset: clean = k\nend",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert!(variables.is_untrusted("seen"));
    assert!(!variables.is_untrusted("clean"));
    assert!(
        !variables.is_untrusted("line"),
        "the loop variable is restored"
    );
    assert_eq!(variables.get_text("k"), Some("v"));
}

#[test]
fn scope_script_renames_loops_and_messages() {
    use std::collections::HashSet;

    let script =
        parse("foreach: i, mode in modes\nlog: {{mode}} {{other}}\nfail: bad {{mode}}\nend")
            .unwrap();
    let declared: HashSet<&str> = ["mode", "modes"].into_iter().collect();
    let scoped = scope_script(&script, &declared, "s.");
    assert_eq!(
        scoped.steps[0],
        Step::ForEach {
            index: Some("i".into()),
            var: "s.mode".into(),
            source: Expr::Var("s.modes".into()),
            body: vec![
                Step::Log("{{s.mode}} {{other}}".into()),
                Step::Fail("bad {{s.mode}}".into()),
            ],
        }
    );
}

// ---------------------------------------------------------------------------
// S4: highlighting, static analysis and simulation
// ---------------------------------------------------------------------------

fn kinds(source: &str) -> Vec<(&str, TokenKind)> {
    highlight(source)
        .into_iter()
        .map(|span| (&source[span.start..span.end], span.kind))
        .collect()
}

#[test]
fn highlight_marks_operations_controls_and_comments() {
    assert_eq!(
        kinds("# note\nsend: ls\nif: x\nelse\nend:\nbreak\nnope: x\nstray line"),
        vec![
            ("# note", TokenKind::Comment),
            ("send", TokenKind::Operation),
            ("if", TokenKind::Control),
            ("x", TokenKind::Name),
            ("else", TokenKind::Control),
            ("end", TokenKind::Control),
            ("break", TokenKind::Control),
            ("nope", TokenKind::Error),
            ("stray line", TokenKind::Error),
        ]
    );
}

#[test]
fn highlight_finds_template_references_but_not_escaped_braces() {
    assert_eq!(
        kinds("send: echo {{host}} \\{{literal}} {{x|d}}"),
        vec![
            ("send", TokenKind::Operation),
            ("{{host}}", TokenKind::Template),
            ("{{x|d}}", TokenKind::Template),
        ]
    );
    assert_eq!(
        kinds("capture: out = show {{iface}} | include up"),
        vec![
            ("capture", TokenKind::Operation),
            ("out", TokenKind::Name),
            ("{{iface}}", TokenKind::Template),
        ]
    );
    assert_eq!(
        kinds("secret: pw Password of {{host}}"),
        vec![
            ("secret", TokenKind::Operation),
            ("pw", TokenKind::Name),
            ("{{host}}", TokenKind::Template),
        ]
    );
}

#[test]
fn highlight_expect_and_prompt_patterns_and_options() {
    assert_eq!(
        kinds("expect: /#/i timeout=3s capture=out on_timeout=continue"),
        vec![
            ("expect", TokenKind::Operation),
            ("/#/i", TokenKind::Regex),
            ("timeout=", TokenKind::Option),
            ("3s", TokenKind::Number),
            ("capture=", TokenKind::Option),
            ("on_timeout=", TokenKind::Option),
        ]
    );
    assert_eq!(
        kinds("prompt: 'router{{n}}>' settle=150ms"),
        vec![
            ("prompt", TokenKind::Operation),
            ("'router", TokenKind::String),
            ("{{n}}", TokenKind::Template),
            (">'", TokenKind::String),
            ("settle=", TokenKind::Option),
            ("150ms", TokenKind::Number),
        ]
    );
    assert_eq!(
        kinds("expect: Password:"),
        vec![("expect", TokenKind::Operation)]
    );
    assert_eq!(kinds("sleep: 500ms")[1], ("500ms", TokenKind::Number));
    assert_eq!(
        kinds("run: Tools/no-paging")[1],
        ("Tools/no-paging", TokenKind::String)
    );
}

#[test]
fn highlight_expressions() {
    assert_eq!(
        kinds("set: n = count(xs) > 2 and 'a{{x}}b' != \"c\" or y matches /^u/i"),
        vec![
            ("set", TokenKind::Operation),
            ("n", TokenKind::Name),
            ("count", TokenKind::Function),
            ("xs", TokenKind::Name),
            (">", TokenKind::Operator),
            ("2", TokenKind::Number),
            ("and", TokenKind::Operator),
            ("'a", TokenKind::String),
            ("{{x}}", TokenKind::Template),
            ("b'", TokenKind::String),
            ("!=", TokenKind::Operator),
            ("\"c\"", TokenKind::String),
            ("or", TokenKind::Operator),
            ("y", TokenKind::Name),
            ("matches", TokenKind::Operator),
            ("/^u/i", TokenKind::Regex),
        ]
    );
    assert_eq!(
        kinds("if: nope(x) or -3 <= first(ys) or x ~ y"),
        vec![
            ("if", TokenKind::Control),
            ("nope", TokenKind::Error),
            ("x", TokenKind::Name),
            ("or", TokenKind::Operator),
            ("-3", TokenKind::Number),
            ("<=", TokenKind::Operator),
            ("first", TokenKind::Function),
            ("ys", TokenKind::Name),
            ("or", TokenKind::Operator),
            ("x", TokenKind::Name),
            ("~", TokenKind::Error),
            ("y", TokenKind::Name),
        ]
    );
}

#[test]
fn highlight_foreach_and_param() {
    assert_eq!(
        kinds("foreach: i, line in lines(out)"),
        vec![
            ("foreach", TokenKind::Control),
            ("i", TokenKind::Name),
            ("line", TokenKind::Name),
            ("in", TokenKind::Operator),
            ("lines", TokenKind::Function),
            ("out", TokenKind::Name),
        ]
    );
    assert_eq!(
        kinds("param: vrf default=ims choices=ims,mgmt required label='Un valor'"),
        vec![
            ("param", TokenKind::Operation),
            ("vrf", TokenKind::Name),
            ("default=", TokenKind::Option),
            ("choices=", TokenKind::Option),
            ("required", TokenKind::Option),
            ("label=", TokenKind::Option),
            ("'Un valor'", TokenKind::String),
        ]
    );
}

#[test]
fn highlight_spans_are_ordered_non_overlapping_and_on_char_boundaries() {
    let source = "# ñandú ✓\nsend: echo ñ {{x}} ✓\nset: a = 'ñ{{y}}✓' contains ['é', \"ü\"]\n\
                  expect: /ñ+/ms timeout=1s\nforeach: i, é in lines('✓')\nlog: ✓ {{é}}\nend\n\
                  if: x ~ 'unterminated\nset: x = (1\nparam: a label='open\n\r\n  \n";
    let spans = highlight(source);
    assert!(!spans.is_empty());
    let mut last_end = 0;
    for span in &spans {
        assert!(span.start >= last_end, "overlap at {span:?}");
        assert!(span.end > span.start && span.end <= source.len());
        assert!(source.is_char_boundary(span.start) && source.is_char_boundary(span.end));
        last_end = span.end;
    }
    assert!(highlight("").is_empty());
}

#[test]
fn highlight_offsets_account_for_indentation_and_crlf() {
    let source = "  send: a\r\n\tset: x = 1\r\n";
    let found = kinds(source);
    assert_eq!(found[0], ("send", TokenKind::Operation));
    assert_eq!(found[1], ("set", TokenKind::Operation));
    assert!(found.contains(&("1", TokenKind::Number)));
}

#[test]
fn looks_like_script_tells_scripts_from_plain_commands() {
    assert!(looks_like_script("send: ls"));
    assert!(looks_like_script("# header\n\nend"));
    assert!(looks_like_script("ls -l\nexit"));
    assert!(!looks_like_script("show version\nshow ip route"));
    assert!(!looks_like_script("echo a: b\n# send: x"));
    assert!(!looks_like_script(""));
}

fn declared(names: &[&str]) -> AnalysisContext {
    AnalysisContext {
        declared: names
            .iter()
            .map(|name| ScriptVariable::Text {
                name: (*name).into(),
                label: String::new(),
                required: false,
                default: String::new(),
            })
            .collect(),
        ..AnalysisContext::default()
    }
}

fn messages(source: &str, context: &AnalysisContext) -> Vec<String> {
    analyze(source, context)
        .into_iter()
        .map(|d| d.to_string())
        .collect()
}

#[test]
fn analysis_reports_the_first_syntax_error_with_its_line() {
    let found = analyze("send: ok\nif: x\nsend: y", &AnalysisContext::default());
    assert_eq!(
        found,
        vec![Diagnostic {
            line: 2,
            severity: Severity::Error,
            message: "if block is never closed with end".into(),
        }]
    );
    let found = analyze("send: ok\nbogus: 1", &AnalysisContext::default());
    assert_eq!((found[0].line, found[0].severity), (2, Severity::Error));
    assert!(found[0].message.contains("unknown operation"));
}

#[test]
fn analysis_of_a_correct_script_is_empty() {
    let source = "param: vrf default=ims\n\
        prompt: /[>#] *$/\n\
        send: terminal length 0\n\
        capture: out = show {{vrf}} {{host}}\n\
        set: down = findall(out, /^([^ ]+) +down/m)\n\
        foreach: i, iface in down\n\
        log: {{i}} {{iface}}\n\
        end\n\
        if: count(down) == 0\n\
        exit\n\
        end";
    assert_eq!(
        messages(source, &AnalysisContext::default()),
        Vec::<String>::new()
    );
}

#[test]
fn analysis_warns_once_about_variables_that_nothing_provides() {
    let found = messages(
        "send: {{a}} {{a}} {{b|fallback}}\nlog: {{a}}\nset: c = d",
        &AnalysisContext::default(),
    );
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].starts_with("line 1: variable a is not declared"));
    assert!(found[1].starts_with("line 3: variable d is not declared"));
}

#[test]
fn analysis_knows_where_variables_come_from() {
    let mut context = declared(&["meta"]);
    context.external = vec!["site".into()];
    let source = "param: p\n\
        set: made = '1'\n\
        send: {{meta}} {{site}} {{p}} {{made}} {{host}} {{datetime}}\n\
        secret: pw ask\n\
        send: {{pw}}\n\
        expect: x capture=got match=hit\n\
        send: {{got}} {{hit}} {{_matched}} {{_match}}";
    assert_eq!(messages(source, &context), Vec::<String>::new());
}

#[test]
fn analysis_checks_secret_use() {
    let found = messages(
        "secret: pw ask\nsend: {{pw}}\nlog: {{pw}}\nset: x = pw\nif: pw == 'a'\nend\nset: pw = 'x'\nunset: pw",
        &AnalysisContext::default(),
    );
    assert_eq!(
        found,
        vec![
            "line 3: secret variable pw can only be used by send and send_raw",
            "line 4: secret variable pw cannot be used in an expression",
            "line 5: secret variable pw cannot be used in an expression",
            "line 7: cannot assign secret variable: pw",
            "line 8: cannot unset a predefined or secret variable: pw",
        ]
    );
    let secret_param = AnalysisContext {
        declared: vec![ScriptVariable::Secret {
            name: "token".into(),
            label: String::new(),
            required: true,
        }],
        ..AnalysisContext::default()
    };
    assert_eq!(
        messages("send: {{token}}\nconfirm: {{token}}", &secret_param),
        vec!["line 2: secret variable token can only be used by send and send_raw"]
    );
}

#[test]
fn analysis_rejects_assigning_predefined_variables() {
    let found = messages(
        "set: host = 'x'\nappend: user = 'x'\nunset: port\ncapture: name = ls\nexpect: x capture=date\nforeach: folder in ['a']\nend",
        &declared(&[]),
    );
    assert_eq!(found.len(), 7, "{found:?}");
    assert!(
        found
            .iter()
            .any(|m| m == "line 1: cannot assign predefined variable: host")
    );
    assert!(found.iter().any(|m| m.starts_with("line 3: cannot unset")));
    assert!(
        found
            .iter()
            .any(|m| m == "line 6: cannot assign predefined variable: folder")
    );
}

#[test]
fn analysis_expects_a_prompt_before_capture() {
    let source = "capture: a = ls\nprompt: /#/\ncapture: b = ls";
    assert_eq!(
        messages(source, &AnalysisContext::default()),
        vec!["line 1: capture needs a prompt: add prompt: before it"]
    );
    let seeded = AnalysisContext {
        prompt_seeded: true,
        ..AnalysisContext::default()
    };
    assert!(messages("capture: a = ls", &seeded).is_empty());
}

#[test]
fn analysis_checks_nested_script_names_when_the_library_is_known() {
    let known = AnalysisContext {
        library: Some(vec!["Tools/no-paging".into()]),
        ..AnalysisContext::default()
    };
    assert_eq!(
        messages("run: Tools/no-paging\nrun: Tools/other", &known),
        vec!["line 2: unknown script: Tools/other"]
    );
    assert!(messages("run: anything", &AnalysisContext::default()).is_empty());
}

#[test]
fn analysis_reports_unused_params_and_unreachable_steps() {
    let found = messages(
        "param: used\nparam: spare\nsend: {{used}}\nexit\nsend: never\nsend: also-never",
        &AnalysisContext::default(),
    );
    assert_eq!(
        found,
        vec![
            "line 2: param spare is never used",
            "line 5: this step can never run: the previous step ends the flow",
        ]
    );
    let found = messages(
        "foreach: x in ['a']\nif: x == 'a'\ncontinue\nelse\nsend: ok\nend\nbreak\nsend: after-break\nend\nfail: x",
        &AnalysisContext::default(),
    );
    assert_eq!(
        found,
        vec!["line 8: this step can never run: the previous step ends the flow"]
    );
}

#[test]
fn analysis_scopes_loop_variables_to_their_loop() {
    let found = messages(
        "foreach: i, item in ['a']\nsend: {{i}} {{item}}\nend\nsend: {{item}}",
        &AnalysisContext::default(),
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("line 4: variable item is not declared"));
    // A variable that already existed keeps existing after the loop.
    assert!(
        messages(
            "set: item = 'x'\nforeach: item in ['a']\nend\nsend: {{item}}",
            &AnalysisContext::default()
        )
        .is_empty()
    );
}

#[test]
fn analysis_warns_about_runner_variables_read_too_early() {
    let found = messages(
        "log: {{_matched}}\nif: _prompt\nend\nsend: x\nexpect: y\nlog: {{_matched}} {{_match}}",
        &AnalysisContext::default(),
    );
    assert_eq!(
        found,
        vec![
            "line 1: _matched is only set after an expect or capture",
            "line 2: _prompt is only set after prompt:",
        ]
    );
}

#[test]
fn analysis_output_is_sorted_by_line() {
    let found = analyze(
        "param: spare\nsend: {{late}}\nset: host = 'x'",
        &AnalysisContext::default(),
    );
    let lines: Vec<usize> = found.iter().map(|d| d.line).collect();
    assert_eq!(lines, vec![1, 2, 3]);
}

fn simulation(source: &str) -> Simulation {
    simulate_source(source, &[], &HashMap::new())
}

#[test]
fn simulation_substitutes_inputs_and_masks_secrets() {
    let metadata = vec![
        ScriptVariable::Choice {
            name: "vrf".into(),
            label: String::new(),
            required: true,
            choices: vec!["ims".into(), "mgmt".into()],
            default: String::new(),
        },
        ScriptVariable::Secret {
            name: "token".into(),
            label: String::new(),
            required: true,
        },
    ];
    let result = simulate_source(
        "param: n default=2\nparam: tag\nsend: show {{vrf}} {{n}} {{tag}}\nsend: login {{token}}",
        &metadata,
        &HashMap::new(),
    );
    assert_eq!(result.error, None);
    assert_eq!(
        result.events,
        vec![
            SimEvent::Send("show ims 2 ‹tag›".into()),
            SimEvent::Send("login ••••••".into()),
        ]
    );
    assert!(
        result
            .variables
            .contains(&("token".into(), "••••••".into()))
    );
    assert!(result.variables.contains(&("n".into(), "2".into())));
    assert_eq!(result.steps, 2);
}

#[test]
fn simulation_runs_a_capture_loop_once_with_markers() {
    let result = simulation(
        "prompt: /[>#] *$/\ncapture: out = show interfaces\nforeach: line in lines(out)\nsend: inspect {{line}}\nend\nset: found = findall(out, /(down)/)\nif: count(found) == 0\nlog: nothing down\nend",
    );
    assert_eq!(result.error, None, "{result:?}");
    assert_eq!(
        result.events,
        vec![
            SimEvent::Send("show interfaces".into()),
            SimEvent::Expect("/[>#] *$/".into()),
            SimEvent::Send("inspect ‹output›".into()),
            SimEvent::Log("nothing down".into()),
        ]
    );
    assert!(
        result
            .variables
            .contains(&("out".into(), "‹output›".into()))
    );
    assert!(result.variables.contains(&("found".into(), "[]".into())));
}

#[test]
fn simulation_takes_the_matching_branch_of_an_expect() {
    let result = simulation(
        "send: sudo -i\nexpect: /[Pp]assword/ timeout=3s on_timeout=continue\nif: _matched\nlog: asked for a password\nend\nconfirm: go on?\nsleep: 5s",
    );
    assert_eq!(result.error, None);
    assert_eq!(
        result.events,
        vec![
            SimEvent::Send("sudo -i".into()),
            SimEvent::Expect("/[Pp]assword/".into()),
            SimEvent::Log("asked for a password".into()),
            SimEvent::Confirm("go on?".into()),
            SimEvent::Sleep(Duration::from_secs(5)),
        ]
    );
}

#[test]
fn simulation_reports_the_error_and_keeps_what_ran_before_it() {
    let result = simulation("send: one\nsend: {{missing}}\nsend: three");
    assert_eq!(result.events, vec![SimEvent::Send("one".into())]);
    assert!(
        result
            .error
            .as_deref()
            .unwrap()
            .contains("missing variable")
    );

    let result = simulation("send: one\nfail: stop {{host|here}}");
    assert_eq!(result.events, vec![SimEvent::Send("one".into())]);
    assert_eq!(result.error.as_deref(), Some("stop here"));

    let result = simulation("send: one\nif: x");
    assert_eq!(result.events, vec![]);
    assert_eq!(
        result.error.as_deref(),
        Some("line 2: if block is never closed with end")
    );
}

#[test]
fn simulation_follows_run_and_seeds_the_declared_inputs_of_called_scripts() {
    let child = parse("param: mode default=safe\nsend: child {{mode}} {{extra}}").unwrap();
    let mut child_with_input = child.clone();
    child_with_input.params.push(ScriptVariable::Text {
        name: "extra".into(),
        label: String::new(),
        required: false,
        default: String::new(),
    });
    let library = HashMap::from([(String::from("child"), child_with_input)]);
    let result = simulate_source("send: before\nrun: child\nsend: after", &[], &library);
    assert_eq!(result.error, None, "{result:?}");
    assert_eq!(
        result.events,
        vec![
            SimEvent::Send("before".into()),
            SimEvent::Send("child safe ‹extra›".into()),
            SimEvent::Send("after".into()),
        ]
    );
}

#[test]
fn simulation_stops_runaway_scripts_like_a_real_run() {
    let result =
        simulation("foreach: a in range(1, 200)\nforeach: b in range(1, 200)\nsleep: 1s\nend\nend");
    assert!(
        result
            .error
            .as_deref()
            .unwrap()
            .contains("limit of 20000 steps")
    );
}

#[test]
fn variable_snapshots_are_sorted_masked_and_bounded() {
    let mut variables = Variables::default();
    variables.insert("zeta", "z");
    variables.insert("alpha", "a".repeat(200));
    variables.insert_value("list", Value::List(vec!["x".into(), "y".into()]));
    variables.insert("secret", "classified");
    variables.protect("secret");
    variables.insert("__post_login_nested.0.mode", "hidden");
    let snapshot = variables.snapshot();
    let names: Vec<&str> = snapshot.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["alpha", "list", "secret", "zeta"]);
    assert_eq!(snapshot[0].1.chars().count(), 161);
    assert!(snapshot[0].1.ends_with('…'));
    assert_eq!(snapshot[1].1, "[x, y]");
    assert_eq!(snapshot[2].1, "••••••");
}

// ---------------------------------------------------------------------------
// S4 (second stage): variables at the end of a run and a library in the simulation
// ---------------------------------------------------------------------------

#[test]
fn the_finished_hook_receives_the_variables_however_the_run_ends() {
    let mut variables = Variables::default();
    variables.insert("pw", "classified");
    variables.protect("pw");
    let (result, _, hook_events) = run_logged("set: a = '1'\nappend: l = 'x'", &mut variables);
    result.unwrap();
    assert_eq!(hook_events, ["finished:a=1,l=[x],pw=••••••"]);

    let mut variables = Variables::default();
    let (result, _, hook_events) =
        run_logged("set: a = '2'\nfail: stop\nset: a = '3'", &mut variables);
    assert!(result.is_err());
    assert_eq!(hook_events, ["finished:a=2"]);

    let mut variables = Variables::default();
    let (result, _, hook_events) = run_logged("set: n = missing", &mut variables);
    assert!(result.is_err());
    assert_eq!(hook_events, ["finished:"]);
}

#[test]
fn the_finished_hook_sees_a_cancelled_run() {
    let script = parse("set: a = '1'\nsend: x").unwrap();
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(true);
    let report = futures_block(run(
        &script,
        &mut session,
        &hooks,
        &mut variables,
        &cancelled,
    ))
    .unwrap();
    assert_eq!(report.steps, vec![StepStatus::Cancelled]);
    assert_eq!(hooks.events.lock().unwrap().as_slice(), ["finished:"]);
}

#[test]
fn simulation_seeds_the_metadata_inputs_of_called_scripts() {
    let child = LibraryScript {
        script: parse("send: child {{mode}} {{token}}").unwrap(),
        declarations: vec![
            ScriptVariable::Text {
                name: "mode".into(),
                label: String::new(),
                required: false,
                default: "safe".into(),
            },
            ScriptVariable::Secret {
                name: "token".into(),
                label: String::new(),
                required: true,
            },
        ],
    };
    let library = HashMap::from([(String::from("child"), child)]);
    let result = simulate_source_with_library("run: child\nsend: {{mode}}", &[], &library);
    assert_eq!(result.error, None, "{result:?}");
    assert_eq!(
        result.events,
        vec![
            SimEvent::Send("child safe ••••••".into()),
            SimEvent::Send("safe".into()),
        ]
    );
    // Without the library the call cannot be resolved.
    let result = simulate_source_with_library("run: child", &[], &HashMap::new());
    assert!(result.error.unwrap().contains("unknown script"));
}

// ---------------------------------------------------------------------------
// Capture independent of the terminal width
// ---------------------------------------------------------------------------

#[test]
fn the_echo_of_a_long_command_is_removed_even_when_the_terminal_wrapped_it() {
    let command = "show running-config | include a very long command tail";
    for before in [
        // Wrapped by the remote terminal.
        "show running-config | include a very\r\n long command tail\r\nline one\r\nhost",
        // Readline pads the margin with a blank and a carriage return.
        "show running-config | include a very lo \rng command tail\r\nline one\r\nhost",
        // Leftovers of an earlier step before the echo.
        " \r\nshow running-config | include\r\n a very long command tail\r\nline one\r\nhost",
    ] {
        let mut session = SimSession::with_outcomes([outcome(before, "#")]);
        let mut variables = Variables::default();
        run_with(
            &format!("prompt: /[#] *$/\ncapture: out = {command}"),
            &mut session,
            &mut variables,
        )
        .unwrap();
        assert_eq!(variables.get_text("out"), Some("line one"), "{before:?}");
    }
}

#[test]
fn output_that_merely_resembles_the_command_is_not_taken_for_its_echo() {
    // No echo at all: the first lines are real output and stay.
    let mut session = SimSession::with_outcomes([outcome("alpha\r\nbeta\r\ngamma\r\nhost", "#")]);
    let mut variables = Variables::default();
    run_with(
        "prompt: /[#] *$/\ncapture: out = ls",
        &mut session,
        &mut variables,
    )
    .unwrap();
    assert_eq!(variables.get_text("out"), Some("alpha\nbeta\ngamma"));
}

#[test]
fn parses_width() {
    assert_eq!(
        parse("width: 500\nwidth: default\nwidth: 20\nwidth: 2000")
            .unwrap()
            .steps,
        vec![
            Step::Width(Some(500)),
            Step::Width(None),
            Step::Width(Some(20)),
            Step::Width(Some(2000)),
        ]
    );
    for source in [
        "width:",
        "width: 19",
        "width: 2001",
        "width: wide",
        "width: -5",
        "width: 99999",
    ] {
        let error = parse(source).unwrap_err();
        assert!(
            error.0.starts_with("line 1:") && error.0.contains("width needs"),
            "{source} -> {error}"
        );
    }
    assert!(looks_like_script("width: 300"));
    assert_eq!(kinds("width: 300")[1], ("300", TokenKind::Number));
}

#[test]
fn width_is_restored_when_the_run_ends_however_it_ends() {
    let (result, events, _) = run_logged("width: 300\nsend: x", &mut Variables::default());
    result.unwrap();
    assert_eq!(events, ["width:Some(300)", "send:x", "width:None"]);

    let (result, events, _) = run_logged("width: 300\nfail: no", &mut Variables::default());
    assert!(result.is_err());
    assert_eq!(events, ["width:Some(300)", "width:None"]);

    // Given back early, it is not restored again.
    let (result, events, _) = run_logged(
        "width: 300\nwidth: default\nsend: x",
        &mut Variables::default(),
    );
    result.unwrap();
    assert_eq!(events, ["width:Some(300)", "width:None", "send:x"]);

    // A run that never pins the width never touches it.
    let (result, events, _) = run_logged("send: x", &mut Variables::default());
    result.unwrap();
    assert_eq!(events, ["send:x"]);

    let script = parse("width: 300\nsend: x").unwrap();
    let mut session = SimSession::with_expect_results([]);
    let hooks = SimHooks::new(None);
    let mut variables = Variables::default();
    let cancelled = AtomicBool::new(true);
    futures_block(run(
        &script,
        &mut session,
        &hooks,
        &mut variables,
        &cancelled,
    ))
    .unwrap();
    assert_eq!(
        session.events,
        Vec::<String>::new(),
        "cancelled before the first step"
    );
}

#[test]
fn simulation_reports_width() {
    let result = simulation("width: 500\nsend: ls\nwidth: default");
    assert_eq!(
        result.events,
        vec![
            SimEvent::Width(Some(500)),
            SimEvent::Send("ls".into()),
            SimEvent::Width(None),
        ]
    );
}
