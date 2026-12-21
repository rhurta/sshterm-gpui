use crate::vault::scripts::ScriptVariable;
use super::*;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

struct SimSession {
    events: Vec<String>,
    expect_results: VecDeque<Result<bool, RunnerError>>,
}

impl SimSession {
    fn with_expect_results(
        expect_results: impl IntoIterator<Item = Result<bool, RunnerError>>,
    ) -> Self {
        Self {
            events: Vec::new(),
            expect_results: expect_results.into_iter().collect(),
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
    ) -> Result<bool, RunnerError> {
        let description = match pattern {
            ExpectPattern::Literal(value) => format!("literal:{value}"),
            ExpectPattern::Regex(value) => format!("regex:{value}"),
        };
        self.events.push(format!("expect:{description}"));
        self.expect_results.pop_front().unwrap_or(Ok(false))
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
        } if s == "ready" && *timeout == Duration::from_secs(2)
    ));
    assert!(matches!(
        &script.steps[1],
        Step::Expect {
            pattern: ExpectPattern::Literal(s),
            timeout,
            on_timeout: TimeoutPolicy::Continue,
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
        } if s == "ready timeout=5" && *timeout == Duration::from_secs(2)
    ));
    assert!(matches!(
        &script.steps[1],
        Step::Expect {
            pattern: ExpectPattern::Regex(s),
            timeout,
            on_timeout: TimeoutPolicy::Continue,
        } if s == "ready timeout=5" && *timeout == Duration::from_secs(10)
    ));
}
#[test]
fn expect_plain_pattern_text_is_preserved() {
    let script =
        parse("expect: hello world\nexpect: user=name\nexpect: /a b/ timeout=1s").unwrap();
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
        v.interpolate("{{host}} {{missing|ok}} {{{{x").unwrap(),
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
    assert_eq!(vars.values.get("mode").map(String::as_str), Some("safe"));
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
    let vars =
        resolve_variables(&decl, &HashMap::new(), &HashMap::new(), &HashMap::new()).unwrap();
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
        steps: vec![
            Step::Send("login".into()),
            Step::Expect {
                pattern: ExpectPattern::Literal("ready".into()),
                timeout: Duration::from_secs(7),
                on_timeout: TimeoutPolicy::Abort,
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
        steps: vec![Step::Expect {
            pattern: ExpectPattern::Literal("ready".into()),
            timeout: Duration::from_secs(30),
            on_timeout: TimeoutPolicy::Abort,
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
