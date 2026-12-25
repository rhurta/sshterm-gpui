//! Editor support for script drafts in the console: syntax colours, the
//! "Check" dialog (static diagnostics plus a dry run) and the run log dialog.
//!
//! The analysis itself lives in `sshterm_core::runner` (`highlight`,
//! `analyze`, `simulate_source`); this module only turns its results into
//! editor decorations and dialog lines.

use std::collections::HashMap;

use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::TextDecoration;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme, Sizable as _, Theme, WindowExt, v_flex};
use gpui_kit::{
    App, FontWeight, HighlightStyle, Hsla, IntoElement, ParentElement as _, Styled, Window, div, px,
};
use sshterm_core::runner::{
    self, AnalysisContext, Diagnostic, LibraryScript, Severity, SimEvent, Simulation, Span,
    TokenKind,
};
use sshterm_core::vault::scripts::ScriptVariable;

use crate::i18n;
use crate::theme;

/// What the last manual run wrote with `log:` (and how it ended).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunLog {
    pub script_name: String,
    pub target_name: String,
    pub lines: Vec<String>,
    /// Variables at the end of the run (secrets masked).
    pub variables: Vec<(String, String)>,
    pub error: Option<String>,
}

/// Colours for each token kind, taken from the active theme.
#[derive(Clone, Copy)]
pub struct SyntaxColors {
    comment: Hsla,
    operation: Hsla,
    control: Hsla,
    template: Hsla,
    string: Hsla,
    number: Hsla,
    regex: Hsla,
    operator: Hsla,
    function: Hsla,
    option: Hsla,
    error: Hsla,
}

impl SyntaxColors {
    pub fn from_theme(theme: &Theme) -> Self {
        Self {
            comment: theme.muted_foreground,
            operation: theme.primary,
            control: theme.magenta,
            template: theme.cyan,
            string: theme.green,
            number: theme.yellow,
            regex: theme.link,
            operator: theme.info,
            function: theme.blue,
            option: theme.warning,
            error: theme.danger,
        }
    }

    /// One colour for every kind; handy to check the mapping without a theme.
    #[cfg(test)]
    fn uniform(color: Hsla) -> Self {
        Self {
            comment: color,
            operation: color,
            control: color,
            template: color,
            string: color,
            number: color,
            regex: color,
            operator: color,
            function: color,
            option: color,
            error: color,
        }
    }

    fn style(&self, kind: TokenKind) -> Option<HighlightStyle> {
        let (color, bold) = match kind {
            TokenKind::Comment => (self.comment, false),
            TokenKind::Operation => (self.operation, true),
            TokenKind::Control => (self.control, true),
            // Names keep the editor's own text colour.
            TokenKind::Name => return None,
            TokenKind::Template => (self.template, false),
            TokenKind::String => (self.string, false),
            TokenKind::Number => (self.number, false),
            TokenKind::Regex => (self.regex, false),
            TokenKind::Operator => (self.operator, false),
            TokenKind::Function => (self.function, false),
            TokenKind::Option => (self.option, false),
            TokenKind::Error => (self.error, false),
        };
        Some(HighlightStyle {
            color: Some(color),
            font_weight: bold.then_some(FontWeight::BOLD),
            ..HighlightStyle::default()
        })
    }
}

/// Editor decorations for `text`, or none when it is plain command text.
pub fn decorations(text: &str, loaded: bool, colors: &SyntaxColors) -> Vec<TextDecoration> {
    if !loaded && !runner::looks_like_script(text) {
        return Vec::new();
    }
    spans_to_decorations(&runner::highlight(text), colors)
}

fn spans_to_decorations(spans: &[Span], colors: &SyntaxColors) -> Vec<TextDecoration> {
    spans
        .iter()
        .filter_map(|span| {
            colors
                .style(span.kind)
                .map(|style| TextDecoration::new(span.start..span.end, style))
        })
        .collect()
}

/// Static diagnostics and a dry run of a script draft.
#[derive(Clone, Debug)]
pub struct CheckReport {
    pub diagnostics: Vec<Diagnostic>,
    /// Absent when the script has a syntax error.
    pub simulation: Option<Simulation>,
}

pub fn check(
    body: &str,
    metadata: &[ScriptVariable],
    library: &HashMap<String, LibraryScript>,
) -> CheckReport {
    let context = AnalysisContext {
        declared: metadata.to_vec(),
        library: Some(library.keys().cloned().collect()),
        ..AnalysisContext::default()
    };
    let diagnostics = runner::analyze(body, &context);
    let has_error = diagnostics.iter().any(|d| d.severity == Severity::Error);
    let simulation =
        (!has_error).then(|| runner::simulate_source_with_library(body, metadata, library));
    CheckReport {
        diagnostics,
        simulation,
    }
}

/// One line of the simulation, as it would read in a script.
pub fn event_line(event: &SimEvent) -> String {
    match event {
        SimEvent::Send(text) => format!("send: {text}"),
        SimEvent::SendRaw(text) => format!("send_raw: {text}"),
        SimEvent::Expect(pattern) => format!("expect: {pattern}"),
        SimEvent::Sleep(duration) => format!("sleep: {}ms", duration.as_millis()),
        SimEvent::Confirm(prompt) => format!("confirm: {prompt}"),
        SimEvent::Secret(name) => format!("secret: {name}"),
        SimEvent::Log(text) => format!("log: {text}"),
    }
}

fn section(title: String, color: Hsla) -> impl IntoElement {
    div()
        .mt_2()
        .text_size(px(theme::text::META))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(title)
}

fn line(text: String, color: Hsla) -> impl IntoElement {
    let text = if text.trim().is_empty() {
        " ".to_string()
    } else {
        text
    };
    div()
        .text_size(px(theme::text::BODY))
        .text_color(color)
        .child(text)
}

/// Dialog with the problems of the draft and what a run would do.
pub fn open_check_dialog(
    window: &mut Window,
    cx: &mut App,
    body: String,
    metadata: Vec<ScriptVariable>,
    library: HashMap<String, LibraryScript>,
) {
    let report = check(&body, &metadata, &library);
    window.open_dialog(cx, move |dialog, window, cx| {
        let (_, height) = theme::dialog_size(window.viewport_size());
        let colors = cx.theme().clone();
        let mut content = v_flex()
            .flex_1()
            .min_h_0()
            .gap_1()
            .overflow_y_scrollbar()
            .child(section(
                i18n::tr("console.check.problems"),
                colors.muted_foreground,
            ));
        if report.diagnostics.is_empty() {
            content = content.child(line(i18n::tr("console.check.none"), colors.foreground));
        }
        for diagnostic in &report.diagnostics {
            let color = match diagnostic.severity {
                Severity::Error => colors.danger,
                Severity::Warning => colors.warning,
            };
            content = content.child(line(diagnostic.to_string(), color));
        }
        if let Some(simulation) = &report.simulation {
            content = content
                .child(section(
                    i18n::tr("console.check.simulation"),
                    colors.muted_foreground,
                ))
                .child(
                    div()
                        .text_size(px(theme::text::META))
                        .text_color(colors.muted_foreground)
                        .child(i18n::tr("console.check.simulation_note")),
                );
            if simulation.events.is_empty() {
                content = content.child(line(
                    i18n::tr("console.check.nothing_sent"),
                    colors.foreground,
                ));
            }
            for event in &simulation.events {
                content = content.child(line(event_line(event), colors.foreground));
            }
            if let Some(error) = &simulation.error {
                content = content.child(line(
                    i18n::tr_with("console.check.stopped", "message", error),
                    colors.danger,
                ));
            }
            if !simulation.variables.is_empty() {
                content = content.child(section(
                    i18n::tr("console.check.variables"),
                    colors.muted_foreground,
                ));
                for (name, value) in &simulation.variables {
                    content = content.child(line(format!("{name} = {value}"), colors.foreground));
                }
            }
        }
        dialog
            .title(i18n::tr("console.check.title"))
            .bg(theme::opaque_surface(cx.theme().popover))
            .width(px(640.))
            .h(height)
            .centered()
            .footer(
                DialogFooter::new().child(
                    DialogClose::new()
                        .trigger(|button| button.small().label(i18n::tr("console.help.close"))),
                ),
            )
            .child(content)
    });
}

/// Dialog with the `log:` lines of the last manual run.
pub fn open_run_log_dialog(window: &mut Window, cx: &mut App, log: RunLog) {
    window.open_dialog(cx, move |dialog, window, cx| {
        let (_, height) = theme::dialog_size(window.viewport_size());
        let colors = cx.theme().clone();
        let mut content = v_flex().flex_1().min_h_0().gap_1().overflow_y_scrollbar();
        for text in &log.lines {
            content = content.child(line(text.clone(), colors.foreground));
        }
        if let Some(error) = &log.error {
            content = content.child(line(
                i18n::tr_with("console.run_log.failed", "message", error),
                colors.danger,
            ));
        }
        if !log.variables.is_empty() {
            content = content.child(section(
                i18n::tr("console.check.variables"),
                colors.muted_foreground,
            ));
            for (name, value) in &log.variables {
                content = content.child(line(format!("{name} = {value}"), colors.foreground));
            }
        }
        dialog
            .title(i18n::tr_with(
                "console.run_log.title",
                "name",
                format!("{} → {}", log.script_name, log.target_name),
            ))
            .bg(theme::opaque_surface(cx.theme().popover))
            .width(px(640.))
            .h(height)
            .centered()
            .footer(
                DialogFooter::new().child(
                    DialogClose::new()
                        .trigger(|button| button.small().label(i18n::tr("console.help.close"))),
                ),
            )
            .child(content)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::hsla;

    fn colors() -> SyntaxColors {
        SyntaxColors::uniform(hsla(0.5, 0.5, 0.5, 1.0))
    }

    #[test]
    fn plain_commands_get_no_decorations() {
        assert!(decorations("show version\nshow ip route", false, &colors()).is_empty());
    }

    #[test]
    fn scripts_get_decorations_that_skip_plain_names() {
        let text = "send: echo {{host}}\nset: n = 1";
        let found = decorations(text, false, &colors());
        // send, {{host}}, set, 1 — the variable name `n` keeps the text colour.
        let ranges: Vec<_> = found.iter().map(|d| &text[d.range.clone()]).collect();
        assert_eq!(ranges, ["send", "{{host}}", "set", "1"]);
    }

    #[test]
    fn a_loaded_script_is_highlighted_even_without_operations() {
        assert!(!decorations("# only a comment", true, &colors()).is_empty());
        assert!(decorations("# only a comment", false, &colors()).is_empty());
    }

    #[test]
    fn check_reports_problems_and_skips_the_simulation_on_errors() {
        let broken = check("send: ok\nif: x", &[], &HashMap::new());
        assert_eq!(broken.diagnostics.len(), 1);
        assert!(broken.simulation.is_none());

        let fine = check("param: n default=2\nsend: echo {{n}}", &[], &HashMap::new());
        assert!(fine.diagnostics.is_empty());
        let simulation = fine.simulation.unwrap();
        assert_eq!(
            simulation.events,
            vec![SimEvent::Send("echo 2".to_string())]
        );
    }

    #[test]
    fn warnings_do_not_block_the_simulation() {
        let report = check("send: {{somewhere}}", &[], &HashMap::new());
        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics[0].severity, Severity::Warning);
        assert!(report.simulation.is_some());
    }

    #[test]
    fn a_called_script_is_resolved_from_the_library() {
        let library = HashMap::from([(
            "Tools/no-paging".to_string(),
            LibraryScript {
                script: runner::parse("send: terminal length 0").unwrap(),
                declarations: Vec::new(),
            },
        )]);
        let report = check("run: Tools/no-paging\nrun: Tools/other", &[], &library);
        assert_eq!(report.diagnostics.len(), 1);
        assert!(report.diagnostics[0].message.contains("unknown script"));
    }

    #[test]
    fn event_lines_read_like_script_lines() {
        assert_eq!(event_line(&SimEvent::Send("ls".into())), "send: ls");
        assert_eq!(
            event_line(&SimEvent::Sleep(std::time::Duration::from_secs(2))),
            "sleep: 2000ms"
        );
        assert_eq!(event_line(&SimEvent::Expect("/#/".into())), "expect: /#/");
    }
}
