//! The "Log" tab: what manual script runs wrote (their `log:` lines, the error
//! if there was one and the variables at the end), newest run first, as text
//! that can be selected and copied.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled,
    Subscription, Window, div, px,
};

use crate::i18n;
use crate::script_check::RunLog;
use crate::theme;

/// The log keeps about this much text; older runs are dropped first.
const MAX_CHARS: usize = 200_000;

pub struct ScriptLogPanel {
    focus_handle: FocusHandle,
    text: Entity<TextareaState>,
    /// What the text area shows. The area is only a viewer: an edit is undone.
    content: String,
    /// `content` has to be written to the text area, which needs a window.
    dirty: bool,
    _subscription: Subscription,
}

impl ScriptLogPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let text =
            cx.new(|cx| TextareaState::new(window, cx).placeholder(i18n::tr("script_log.empty")));
        let subscription = cx.subscribe(&text, |this, text, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && text.read(cx).value().as_ref() != this.content
            {
                this.dirty = true;
                cx.notify();
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            text,
            content: String::new(),
            dirty: false,
            _subscription: subscription,
        }
    }

    /// Adds a finished run at the top of the log.
    pub fn push_run(&mut self, run: &RunLog, cx: &mut Context<Self>) {
        let block = format_run(run);
        self.content = if self.content.is_empty() {
            block
        } else {
            format!("{block}\n{}", self.content)
        };
        trim_old_runs(&mut self.content);
        self.dirty = true;
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.content.clear();
        self.dirty = true;
        cx.notify();
    }
}

/// One run as text: a header, the `log:` lines, the error and the variables.
pub fn format_run(run: &RunLog) -> String {
    let mut block = format!("── {} → {} ──\n", run.script_name, run.target_name);
    for line in &run.lines {
        block.push_str(line);
        block.push('\n');
    }
    if let Some(error) = &run.error {
        block.push_str(&i18n::tr_with("console.run_log.failed", "message", error));
        block.push('\n');
    }
    if !run.variables.is_empty() {
        block.push_str(&format!("{}\n", i18n::tr("console.check.variables")));
        for (name, value) in &run.variables {
            block.push_str(&format!("{name} = {value}\n"));
        }
    }
    block
}

/// Drops whole runs, oldest first, until the text fits.
fn trim_old_runs(content: &mut String) {
    while content.chars().count() > MAX_CHARS {
        // Runs start with their header line; keep at least the newest one.
        let Some(next) = content[1..].find("\n── ") else {
            break;
        };
        content.drain(..next + 2);
    }
}

impl EventEmitter<PanelEvent> for ScriptLogPanel {}

impl Focusable for ScriptLogPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.text.read(cx).focus_handle(cx)
    }
}

impl BasePanel for ScriptLogPanel {
    fn panel_name(&self) -> &'static str {
        "ScriptLog"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }

    fn zoomable(&self, _: &App) -> bool {
        true
    }
}

impl Panel for ScriptLogPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(i18n::tr("script_log.tab").into())
    }

    fn title_bar(&self, _: &App) -> bool {
        false
    }
}

impl Render for ScriptLogPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.dirty {
            self.dirty = false;
            let content = self.content.clone();
            self.text
                .update(cx, |text, cx| text.set_value(content, window, cx));
        }
        let theme = cx.theme();
        let has_content = !self.content.is_empty();
        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("script-log-copy")
                            .ghost()
                            .xsmall()
                            .label(i18n::tr("script_log.copy"))
                            .disabled(!has_content)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    this.content.clone(),
                                ));
                            })),
                    )
                    .child(
                        Button::new("script-log-clear")
                            .ghost()
                            .xsmall()
                            .label(i18n::tr("script_log.clear"))
                            .disabled(!has_content)
                            .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                    ),
            )
            .child(
                div().flex_1().min_h_0().px_2().child(
                    Textarea::new(&self.text)
                        .size_full()
                        .text_size(px(theme::text::CONTROL)),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, lines: &[&str]) -> RunLog {
        RunLog {
            script_name: name.into(),
            target_name: "srv".into(),
            lines: lines.iter().map(|line| line.to_string()).collect(),
            variables: Vec::new(),
            error: None,
        }
    }

    #[test]
    fn a_run_reads_as_a_header_its_lines_the_error_and_the_variables() {
        let mut log = run("check", &["one", "two"]);
        log.error = Some("boom".into());
        log.variables = vec![("n".into(), "3".into())];
        let text = format_run(&log);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "── check → srv ──");
        assert_eq!(lines[1..3], ["one", "two"]);
        assert!(lines[3].contains("boom"));
        assert_eq!(lines.last(), Some(&"n = 3"));
    }

    #[test]
    fn old_runs_are_dropped_whole_when_the_log_grows_too_large() {
        let mut content = String::new();
        for index in 0..30 {
            let block = format_run(&run(&format!("run{index}"), &["x".repeat(20_000).as_str()]));
            content = if content.is_empty() {
                block
            } else {
                format!("{block}\n{content}")
            };
        }
        trim_old_runs(&mut content);
        assert!(content.chars().count() <= MAX_CHARS);
        assert!(content.starts_with("── run29"));
        assert!(content.contains("── run20"));
        assert!(!content.contains("── run0 "));
        // Every remaining run still starts with its header.
        assert!(content.lines().filter(|l| l.starts_with("── ")).count() >= 9);
    }

    #[test]
    fn a_single_huge_run_is_kept_rather_than_emptied() {
        let mut content = format_run(&run("big", &["y".repeat(MAX_CHARS + 10).as_str()]));
        trim_old_runs(&mut content);
        assert!(content.starts_with("── big"));
    }
}
