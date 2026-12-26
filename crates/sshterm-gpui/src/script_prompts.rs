//! Dialogs for the questions a script asks while it runs from the console:
//! `confirm:` (a yes/no question) and `secret:` (a masked value).
//!
//! The runner lives on another thread, so `ManualScriptHooks` sends a
//! [`ScriptPrompt`] through a channel and waits for the reply; the console shows the
//! dialog here. A dialog that is dismissed any way (Cancel, Escape, the close
//! button) answers "no" or "no value", which stops the run with the usual error.
//! A prompt that is dropped without a dialog (the window is gone) makes the
//! hook fail instead.

use std::cell::RefCell;
use std::rc::Rc;

use futures::channel::oneshot;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, WindowExt};
use gpui_kit::{App, AppContext as _, ParentElement as _, Styled, Window, div, px};

use crate::i18n;
use crate::theme;

/// A question from a running script, with where to send the answer.
pub enum ScriptPrompt {
    Confirm {
        prompt: String,
        reply: oneshot::Sender<bool>,
    },
    Secret {
        name: String,
        prompt: String,
        reply: oneshot::Sender<Option<String>>,
    },
}

/// The reply channel, shared by the buttons of one dialog. The first answer wins;
/// when the dialog goes away without one, the default is sent.
struct Reply<T> {
    sender: Rc<RefCell<Option<oneshot::Sender<T>>>>,
}

impl<T> Clone for Reply<T> {
    fn clone(&self) -> Self {
        Self {
            sender: Rc::clone(&self.sender),
        }
    }
}

impl<T> Reply<T> {
    fn new(sender: oneshot::Sender<T>) -> Self {
        Self {
            sender: Rc::new(RefCell::new(Some(sender))),
        }
    }

    fn send(&self, value: T) {
        if let Some(sender) = self.sender.borrow_mut().take() {
            let _ = sender.send(value);
        }
    }
}

pub fn open(prompt: ScriptPrompt, window: &mut Window, cx: &mut App) {
    match prompt {
        ScriptPrompt::Confirm { prompt, reply } => open_confirm(prompt, reply, window, cx),
        ScriptPrompt::Secret {
            name,
            prompt,
            reply,
        } => open_secret(name, prompt, reply, window, cx),
    }
}

fn open_confirm(prompt: String, reply: oneshot::Sender<bool>, window: &mut Window, cx: &mut App) {
    let reply = Reply::new(reply);
    let ok_focus = cx.focus_handle();
    let focused_once = Rc::new(std::cell::Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.get() {
            focused_once.set(true);
            ok_focus.focus(window, cx);
        }
        let (width, _) = theme::dialog_size(window.viewport_size());
        let (on_ok, on_cancel, on_close) = (reply.clone(), reply.clone(), reply.clone());
        dialog
            .title(i18n::tr("console.prompt.confirm_title"))
            .bg(theme::opaque_surface(cx.theme().popover))
            .centered()
            .width(width)
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().trigger(|button| button.label(i18n::tr("tree.cancel"))),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("script-confirm-ok")
                                .label(i18n::tr("console.prompt.confirm_ok"))
                                .primary()
                                .track_focus(&ok_focus),
                        ),
                    ),
            )
            .child(div().text_size(px(theme::text::BODY)).child(prompt.clone()))
            .on_ok(move |_, _, _| {
                on_ok.send(true);
                true
            })
            .on_cancel(move |_, _, _| {
                on_cancel.send(false);
                true
            })
            .on_close(move |_, _, _| on_close.send(false))
    });
}

fn open_secret(
    name: String,
    prompt: String,
    reply: oneshot::Sender<Option<String>>,
    window: &mut Window,
    cx: &mut App,
) {
    let reply = Reply::new(reply);
    let input = cx.new(|cx| InputState::new(window, cx).masked(true));
    let focused_once = Rc::new(std::cell::Cell::new(false));
    let question = if prompt.trim().is_empty() {
        i18n::tr_with("console.prompt.secret_default", "name", &name)
    } else {
        prompt
    };
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.get() {
            focused_once.set(true);
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        let (width, _) = theme::dialog_size(window.viewport_size());
        let (on_cancel, on_close) = (reply.clone(), reply.clone());
        let on_ok = reply.clone();
        let value = input.clone();
        dialog
            .title(i18n::tr("console.prompt.secret_title"))
            .bg(theme::opaque_surface(cx.theme().popover))
            .centered()
            .width(width)
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().trigger(|button| button.label(i18n::tr("tree.cancel"))),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("script-secret-ok")
                                .label(i18n::tr("console.prompt.secret_ok"))
                                .primary(),
                        ),
                    ),
            )
            .child(
                gpui_kit::component::v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(theme::text::BODY))
                            .child(question.clone()),
                    )
                    .child(Input::new(&input)),
            )
            .on_ok(move |_, _, cx| {
                // The value goes straight to the runner; it is not kept here.
                on_ok.send(Some(value.read(cx).value().to_string()));
                true
            })
            .on_cancel(move |_, _, _| {
                on_cancel.send(None);
                true
            })
            .on_close(move |_, _, _| on_close.send(None))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_answer_wins_and_later_ones_are_ignored() {
        let (sender, mut receiver) = oneshot::channel();
        let reply = Reply::new(sender);
        let other = reply.clone();
        reply.send(true);
        other.send(false);
        assert_eq!(receiver.try_recv().unwrap(), Some(true));
    }

    #[test]
    fn a_reply_that_is_never_sent_closes_the_channel() {
        let (sender, mut receiver) = oneshot::channel::<bool>();
        drop(Reply::new(sender));
        assert!(receiver.try_recv().is_err());
    }
}
