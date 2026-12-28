//! Wiring between sshterm-core sessions and the vendored terminal view.
//!
//! Input: `SessionIo` forwards keystrokes and resizes to the transport.
//! Output: a tokio task parses session bytes into the shared `Term` (off the
//! UI thread, like upstream zzy's PTY thread) and wakes the view; diagnostics
//! are routed back to the UI thread to be shown above the terminal content.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use gpui_kit::{App, WeakEntity};

use crate::script_prompts::ScriptPrompt;
use sshterm_core::runner::{
    self, ExpectOutcome, ExpectPattern, OutputBuffer, RunReport, RunnerError, RunnerHooks, Script,
    Variables,
};
use sshterm_core::script_store::{self, ScriptsState};
use sshterm_core::session::{SessionEvent, SessionManager, SessionReceiver};
use sshterm_core::vault::scripts::{ScriptSummary, ScriptVariable};
use sshterm_terminal::{OutputSink, TerminalIo, TerminalView, WindowSize};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc as tokio_mpsc, oneshot};

pub struct SessionIo {
    log_queue: Arc<Mutex<ScreenLogQueue>>,
    log_notify: Arc<Notify>,
    write_tx: tokio_mpsc::UnboundedSender<SessionOutput>,
    /// Write failures for `watch_write_errors`, taken once by the view wiring.
    notice_rx: Mutex<Option<futures::channel::mpsc::UnboundedReceiver<WriteNotice>>>,
    output: SessionOutputTap,
    remote_session: bool,
    /// Size the terminal view asked for last, and the width a script pinned
    /// with `width:`. The remote side gets the view's size with the pinned
    /// number of columns while one is set.
    view_size: Mutex<Option<WindowSize>>,
    pinned_columns: Mutex<Option<u16>>,
}

/// What the input writer tells the user about the health of the connection.
enum WriteNotice {
    Show(String),
    Clear,
}

/// Error codes meaning the session no longer exists, so no later write can
/// succeed. Anything else (an OS write error) may be momentary.
fn is_session_gone(code: &str) -> bool {
    matches!(code, "session_not_found" | "session_closed")
}

/// Turns write results into at most one visible notice per failure streak:
/// typed input that is silently discarded is the worst outcome for a terminal.
#[derive(Default)]
struct WriteHealth {
    reported: bool,
}

impl WriteHealth {
    fn on_failure(&mut self, code: &str) -> Option<WriteNotice> {
        if self.reported {
            return None;
        }
        self.reported = true;
        Some(WriteNotice::Show(if is_session_gone(code) {
            "sshterm: the session is closed; typed input is not being sent".to_string()
        } else {
            format!("sshterm: typed input could not be sent ({code}); some text was lost")
        }))
    }

    fn on_success(&mut self) -> Option<WriteNotice> {
        std::mem::take(&mut self.reported).then_some(WriteNotice::Clear)
    }
}

/// Coordinates error notices for one terminal view.
///
/// Post-login failures are sticky: once set, unrelated transient notices
/// (write-health and pump diagnostics) neither replace nor clear them.
#[derive(Clone, Default)]
pub struct ViewNotices {
    sticky: Arc<Mutex<Option<String>>>,
}

impl ViewNotices {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_sticky(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.sticky
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_sticky(&self) -> bool {
        self.lock_sticky().is_some()
    }

    pub fn allows_transient_notice(&self) -> bool {
        !self.is_sticky()
    }

    /// Record a sticky error before updating the view (for async UI tasks that
    /// hold an `AsyncApp` context rather than `&mut App`).
    pub fn mark_sticky(&self, message: &str) {
        *self.lock_sticky() = Some(message.to_string());
    }

    #[cfg(test)]
    fn sticky_message(&self) -> Option<String> {
        self.lock_sticky().clone()
    }

    /// Show a sticky post-login error that transient notices cannot clear or
    /// overwrite.
    pub fn set_sticky(&self, view: &WeakEntity<TerminalView>, message: String, cx: &mut App) {
        self.mark_sticky(&message);
        let _ = view.update(cx, |view, cx| view.set_error(Some(message), cx));
    }
}

enum SessionOutput {
    Write(Vec<u8>),
    /// Post-login script write with an acknowledgement. It shares the same
    /// FIFO queue as typed input so script and user writes never race.
    ScriptWrite {
        bytes: Vec<u8>,
        done: oneshot::Sender<Result<(), String>>,
    },
    Resize(WindowSize),
}

enum ScreenLogMessage {
    Text(String),
    Finish,
}

const MAX_PENDING_SCREEN_LOG_BYTES: usize = 1024 * 1024;
/// Largest slice parsed in one go by the session pump before yielding.
const OUTPUT_PUMP_SLICE_BYTES: usize = 16 * 1024;
const SCREEN_LOG_DROPPED_MARKER: &str =
    "[... screen log messages dropped due to backpressure ...]\n";

#[derive(Default)]
struct ScreenLogQueue {
    messages: VecDeque<ScreenLogMessage>,
    pending_bytes: usize,
    truncated: bool,
    finished: bool,
}

impl ScreenLogQueue {
    fn push_text(&mut self, text: String) {
        if text.is_empty() || self.finished {
            return;
        }
        if !self.truncated
            && self.pending_bytes.saturating_add(text.len()) <= MAX_PENDING_SCREEN_LOG_BYTES
        {
            self.pending_bytes += text.len();
            self.messages.push_back(ScreenLogMessage::Text(text));
        } else {
            self.truncated = true;
        }
    }

    fn finish(&mut self, text: String) {
        if self.finished {
            return;
        }
        self.push_text(text);
        if self.truncated {
            self.messages.push_back(ScreenLogMessage::Text(
                SCREEN_LOG_DROPPED_MARKER.to_string(),
            ));
            self.pending_bytes += SCREEN_LOG_DROPPED_MARKER.len();
            self.truncated = false;
        }
        self.finished = true;
        self.messages.push_back(ScreenLogMessage::Finish);
    }

    fn pop(&mut self) -> Option<ScreenLogMessage> {
        let message = self.messages.pop_front()?;
        if let ScreenLogMessage::Text(text) = &message {
            self.pending_bytes = self.pending_bytes.saturating_sub(text.len());
        }
        if self.truncated
            && !self.finished
            && self
                .pending_bytes
                .saturating_add(SCREEN_LOG_DROPPED_MARKER.len())
                <= MAX_PENDING_SCREEN_LOG_BYTES
        {
            self.messages.push_back(ScreenLogMessage::Text(
                SCREEN_LOG_DROPPED_MARKER.to_string(),
            ));
            self.pending_bytes += SCREEN_LOG_DROPPED_MARKER.len();
            self.truncated = false;
        }
        Some(message)
    }
}

impl SessionIo {
    pub fn new(
        sessions: Arc<SessionManager>,
        id: String,
        rt: Handle,
        remote_session: bool,
    ) -> Self {
        let (write_tx, mut write_rx) = tokio_mpsc::unbounded_channel();
        let writer_sessions = Arc::clone(&sessions);
        let writer_id = id.clone();
        let (notice_tx, notice_rx) = futures::channel::mpsc::unbounded();
        rt.spawn(async move {
            let mut pending = None;
            let mut health = WriteHealth::default();
            loop {
                let message = match pending.take() {
                    Some(message) => Some(message),
                    None => write_rx.recv().await,
                };
                let Some(message) = message else { break };
                match message {
                    SessionOutput::Write(bytes) => {
                        // Preserve FIFO ordering and split large pastes without
                        // allowing independent Tokio tasks to reorder chunks.
                        let mut gone = false;
                        for chunk in bytes.chunks(8 * 1024) {
                            match writer_sessions.write(&writer_id, chunk).await {
                                Ok(()) => {
                                    if let Some(notice) = health.on_success() {
                                        let _ = notice_tx.unbounded_send(notice);
                                    }
                                }
                                Err(code) => {
                                    if let Some(notice) = health.on_failure(&code) {
                                        let _ = notice_tx.unbounded_send(notice);
                                    }
                                    gone = is_session_gone(&code);
                                    // The rest of this message follows the lost
                                    // chunk; sending it would deliver garbled input.
                                    break;
                                }
                            }
                        }
                        if gone {
                            // The session is gone; stop draining queued input
                            // rather than repeatedly issuing doomed writes.
                            break;
                        }
                    }
                    SessionOutput::ScriptWrite { bytes, done } => {
                        let mut result = Ok(());
                        let mut gone = false;
                        for chunk in bytes.chunks(8 * 1024) {
                            if let Err(code) = writer_sessions.write(&writer_id, chunk).await {
                                gone = is_session_gone(&code);
                                result = Err(code);
                                break;
                            }
                        }
                        let _ = done.send(result);
                        if gone {
                            break;
                        }
                    }
                    SessionOutput::Resize(mut size) => {
                        // Collapse adjacent resize events from a drag, but never
                        // move a resize across a write in the session's FIFO.
                        while let Ok(message) = write_rx.try_recv() {
                            match message {
                                SessionOutput::Resize(next) => size = next,
                                other => {
                                    pending = Some(other);
                                    break;
                                }
                            }
                        }
                        if let Err(code) = writer_sessions
                            .resize(&writer_id, size.num_cols, size.num_lines)
                            .await
                        {
                            // A failed resize must not stop typing: only a
                            // vanished session ends the writer.
                            if is_session_gone(&code) {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let logger_sessions = Arc::clone(&sessions);
        let logger_id = id.clone();
        let log_queue = Arc::new(Mutex::new(ScreenLogQueue::default()));
        let log_notify = Arc::new(Notify::new());
        let writer_queue = Arc::clone(&log_queue);
        let writer_notify = Arc::clone(&log_notify);
        rt.spawn(async move {
            loop {
                writer_notify.notified().await;
                loop {
                    let message = writer_queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .pop();
                    match message {
                        Some(ScreenLogMessage::Text(text)) => {
                            logger_sessions.log_append(&logger_id, &text).await;
                        }
                        Some(ScreenLogMessage::Finish) => {
                            logger_sessions.log_close(&logger_id).await;
                            return;
                        }
                        None => break,
                    }
                }
            }
        });
        Self {
            log_queue,
            log_notify,
            write_tx,
            notice_rx: Mutex::new(Some(notice_rx)),
            output: SessionOutputTap::new(),
            remote_session,
            view_size: Mutex::new(None),
            pinned_columns: Mutex::new(None),
        }
    }

    /// The size to send to the remote side for the view's `size`.
    fn effective_size(&self, size: WindowSize) -> WindowSize {
        match *self
            .pinned_columns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            Some(columns) => WindowSize {
                num_cols: columns,
                ..size
            },
            None => size,
        }
    }

    /// Pins the remote terminal to `columns` (or gives it back with `None`).
    /// The change travels in the same queue as typed input, so it takes effect
    /// before whatever a script sends next.
    pub fn pin_width(&self, columns: Option<u16>) {
        *self
            .pinned_columns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = columns;
        let view = *self
            .view_size
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(size) = view {
            let _ = self
                .write_tx
                .send(SessionOutput::Resize(self.effective_size(size)));
        }
    }

    /// Shared output fan-out for observers such as post-login readiness and
    /// manual script runs. It never consumes bytes destined for the terminal.
    pub fn output(&self) -> SessionOutputTap {
        self.output.clone()
    }

    /// Show input-write failures on `view` (and clear the message once input
    /// flows again). Call once, after the view is wired to the session.
    pub fn watch_write_errors(
        &self,
        view: WeakEntity<TerminalView>,
        notices: ViewNotices,
        cx: &mut App,
    ) {
        let Some(mut notices_rx) = self
            .notice_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        else {
            return;
        };
        cx.spawn(async move |cx| {
            // The notice this task put on screen, so it never replaces or
            // clears a different message (e.g. the ssh failure text).
            let mut ours: Option<String> = None;
            while let Some(notice) = notices_rx.next().await {
                // A sticky post-login failure owns the error slot; write-health
                // notices must never replace or clear it.
                if !notices.allows_transient_notice() {
                    continue;
                }
                let updated = view.update(cx, |view, cx| match notice {
                    WriteNotice::Show(message) => {
                        if view.error().is_none() || view.error() == ours.as_deref() {
                            view.set_error(Some(message.clone()), cx);
                            ours = Some(message);
                        }
                    }
                    WriteNotice::Clear => {
                        if ours.is_some() && view.error() == ours.as_deref() {
                            view.set_error(None, cx);
                        }
                        ours = None;
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Writes post-login script bytes through the same FIFO queue as terminal
    /// input, returning once the queue has attempted the write.
    pub async fn write_ordered(&self, bytes: &[u8]) -> Result<(), String> {
        let (done, rx) = oneshot::channel();
        self.write_tx
            .send(SessionOutput::ScriptWrite {
                bytes: bytes.to_vec(),
                done,
            })
            .map_err(|_| "session_closed".to_string())?;
        rx.await
            .unwrap_or_else(|_| Err("session_closed".to_string()))
    }

    pub fn finish_log(&self, text: &str) {
        self.log_queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .finish(text.to_string());
        self.log_notify.notify_one();
    }
}

impl TerminalIo for SessionIo {
    fn write(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.write_tx.send(SessionOutput::Write(bytes.to_vec()));
        }
    }

    fn resize(&self, size: WindowSize) {
        *self
            .view_size
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(size);
        let _ = self
            .write_tx
            .send(SessionOutput::Resize(self.effective_size(size)));
    }

    fn is_remote_session(&self) -> bool {
        self.remote_session
    }

    fn log_text(&self, text: &str) {
        self.log_queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_text(text.to_string());
        self.log_notify.notify_one();
    }

    fn finish_log(&self, text: &str) {
        SessionIo::finish_log(self, text);
    }
}

/// Validated post-login configuration for an initial connection attempt.
///
/// `expect` is required: there is no heuristic shell-readiness detection. A
/// disabled connection produces `None`, even if stale fields remain saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostLoginConfig {
    /// Stable PD5 script id (`Connection::post_login_script`), never a name.
    pub script_id: String,
    /// Explicit terminal text that must appear before the script starts.
    pub expect: String,
}

impl PostLoginConfig {
    pub fn from_fields(
        enabled: bool,
        script_id: impl AsRef<str>,
        expect: impl AsRef<str>,
    ) -> Result<Option<Self>, String> {
        if !enabled {
            return Ok(None);
        }
        let script_id = script_id.as_ref().trim();
        if script_id.is_empty() {
            return Err("post-login script is required".into());
        }
        let expect = expect.as_ref();
        if expect.trim().is_empty() {
            return Err("post-login readiness expect is required".into());
        }
        Ok(Some(Self {
            script_id: script_id.to_string(),
            expect: expect.to_string(),
        }))
    }
}

/// Time budget for the configured post-login readiness text.
pub const POST_LOGIN_READINESS_TIMEOUT: Duration = Duration::from_secs(30);

fn collect_script_summaries(nodes: &[ScriptSummary], out: &mut Vec<(String, String)>) {
    for node in nodes {
        match node {
            ScriptSummary::Folder { children, .. } => collect_script_summaries(children, out),
            ScriptSummary::Script { id, name, .. } => out.push((id.clone(), name.clone())),
        }
    }
}

/// A nested `run:` target together with its declared variables. Declarations
/// are resolved only when the target is actually reachable from the selected
/// script, so an unrelated script's missing required variable does not break
/// an otherwise valid post-login flow.
#[derive(Debug)]
struct PostLoginLibraryScript {
    script: Script,
    declarations: Vec<ScriptVariable>,
}

/// A post-login script loaded from the PD5 library.
///
/// The selected script is kept separate from the nested-`run:` lookup map:
/// selection uses the connection's stable script id, while `run:` steps keep
/// resolving sibling scripts by display name. Declared variables are resolved
/// from each executed script's `ScriptDetail` declarations.
#[derive(Debug)]
pub struct LoadedPostLoginScript {
    script_id: String,
    name: String,
    script: Script,
    library: HashMap<String, PostLoginLibraryScript>,
    variables: Variables,
}

impl LoadedPostLoginScript {
    pub fn script_name(&self) -> &str {
        &self.name
    }

    /// Resolve reachable nested scripts' declarations and rewrite their
    /// interpolation tokens into per-script scopes before execution.
    fn prepare_execution(
        &self,
        label: &str,
    ) -> Result<(HashMap<String, Script>, Variables), String> {
        let mut variables = self.variables.clone();
        let mut reachable = HashSet::new();
        let mut order = Vec::new();
        let mut stack = vec![&self.script];
        while let Some(script) = stack.pop() {
            for step in &script.steps {
                if let runner::Step::Run(name) = step {
                    if reachable.insert(name.clone()) {
                        order.push(name.clone());
                        if let Some(child) = self.library.get(name) {
                            stack.push(&child.script);
                        }
                    }
                }
            }
        }

        let mut library: HashMap<String, Script> = self
            .library
            .iter()
            .map(|(name, entry)| (name.clone(), entry.script.clone()))
            .collect();
        for (scope_index, name) in order.into_iter().enumerate() {
            let Some(entry) = self.library.get(&name) else {
                continue;
            };
            if entry.declarations.is_empty() {
                continue;
            }
            let scope = format!("__post_login_nested.{scope_index}.");
            let scoped =
                scope_script_variables(&entry.script, &entry.declarations, &scope, &mut variables)
                    .map_err(|error| format!("{label} \"{name}\" variables failed: {error}"))?;
            library.insert(name, scoped);
        }
        Ok((library, variables))
    }
}

/// Resolves the selected PD5 script by its stable id from the scripts library.
///
/// The selected script is loaded by id; nested `run:` steps resolve other
/// library scripts by display name. Each executed script's own declared
/// variables are resolved with their defaults, and missing required variables
/// fail without echoing values. Nested declarations are rewritten to a
/// per-script scope so they shadow parent declarations inside that child
/// without leaking back into the parent or between siblings.
/// Library access is short and synchronous; no mutex is held across async
/// execution.
pub fn load_post_login_scripts(
    state: &ScriptsState,
    script_id: &str,
) -> Result<LoadedPostLoginScript, String> {
    load_library_scripts(state, script_id, "post-login script")
}

/// Resolves a saved PD5 script for a manual console run using the same stable
/// id, nested `run:` name lookup and declared-variable rules as post-login.
pub fn load_manual_script(
    state: &ScriptsState,
    script_id: &str,
) -> Result<LoadedPostLoginScript, String> {
    load_library_scripts(state, script_id, "script")
}

/// Every saved script by display name, parsed, with its declared inputs (metadata
/// merged with `param:` lines). Scripts that do not parse are left out.
fn saved_scripts(
    state: &ScriptsState,
    exclude_id: Option<&str>,
) -> HashMap<String, PostLoginLibraryScript> {
    let mut library = HashMap::new();
    let mut summaries = Vec::new();
    if let Ok(tree) = script_store::tree(state) {
        collect_script_summaries(&tree, &mut summaries);
    }
    for (id, name) in summaries {
        if exclude_id == Some(id.as_str()) {
            continue;
        }
        if let Ok(detail) = script_store::get(state, &id) {
            let Ok(script) = runner::parse(&detail.body) else {
                continue;
            };
            let (declarations, _) = runner::merge_declarations(&detail.variables, &script);
            library.insert(
                name,
                PostLoginLibraryScript {
                    script,
                    declarations,
                },
            );
        }
    }
    library
}

/// The saved scripts a `run:` step can call, for the console's dry run.
pub fn simulation_library(
    state: &ScriptsState,
    exclude_id: Option<&str>,
) -> HashMap<String, runner::LibraryScript> {
    saved_scripts(state, exclude_id)
        .into_iter()
        .map(|(name, entry)| {
            (
                name,
                runner::LibraryScript {
                    script: entry.script,
                    declarations: entry.declarations,
                },
            )
        })
        .collect()
}

fn load_library_scripts(
    state: &ScriptsState,
    script_id: &str,
    label: &str,
) -> Result<LoadedPostLoginScript, String> {
    let detail = script_store::get(state, script_id).map_err(|code| match code.as_str() {
        "not_found" => format!("{label} not found: {script_id}"),
        "locked" => format!("{label} library is locked"),
        "needs_password" => format!("{label} library needs its password"),
        other => format!("{label} unavailable: {other}"),
    })?;
    let selected = runner::parse(&detail.body)
        .map_err(|error| format!("{label} \"{}\" is invalid: {error}", detail.name))?;
    let (selected_declarations, _) = runner::merge_declarations(&detail.variables, &selected);
    let variables = runner::resolve_variables(
        &selected_declarations,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    )
    .map_err(|error| format!("{label} \"{}\" variables failed: {error}", detail.name))?;

    let mut library = saved_scripts(state, Some(script_id));
    // Keep the selected script available to nested `run:` steps by its display
    // name, but never expose its stable id as a name lookup. Its declarations
    // are already resolved into `variables`, so the alias stays unscoped.
    library.insert(
        detail.name.clone(),
        PostLoginLibraryScript {
            script: selected.clone(),
            declarations: Vec::new(),
        },
    );
    Ok(LoadedPostLoginScript {
        script_id: script_id.to_string(),
        name: detail.name,
        script: selected,
        library,
        variables,
    })
}

fn script_variable_name(variable: &ScriptVariable) -> &str {
    match variable {
        ScriptVariable::Text { name, .. }
        | ScriptVariable::Choice { name, .. }
        | ScriptVariable::Secret { name, .. } => name,
    }
}

/// Resolves a child script's declarations in its own scope and rewrites the
/// script's interpolation tokens to refer to those scoped names.
fn scope_script_variables(
    script: &Script,
    declarations: &[ScriptVariable],
    scope: &str,
    variables: &mut Variables,
) -> Result<Script, RunnerError> {
    runner::resolve_variables(
        declarations,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    )?;
    let mut declared = HashSet::new();
    for declaration in declarations {
        let name = script_variable_name(declaration);
        declared.insert(name);
        let scoped_name = format!("{scope}{name}");
        match declaration {
            ScriptVariable::Text { default, .. } | ScriptVariable::Choice { default, .. } => {
                variables.insert(scoped_name, default.clone());
            }
            ScriptVariable::Secret { .. } => variables.protect(scoped_name),
        }
    }
    Ok(runner::scope_script(script, &declared, scope))
}

/// Hooks for post-login scripts: interactive confirm/secret prompts need a UI
/// owner, so they fail with a displayable error instead of hanging.
pub struct PostLoginHooks;

impl RunnerHooks for PostLoginHooks {
    fn confirm<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _prompt: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            Err(RunnerError(
                "post-login script requested confirmation, which is not available".into(),
            ))
        })
    }

    fn secret<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        name: &'life1 str,
        _prompt: &'life2 str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            Err(RunnerError(format!(
                "post-login script requested secret {name}, which is not available"
            )))
        })
    }
}

/// Shared output tap for a single post-login attempt. The caller tees the
/// session pump's bytes here (see [`pump_with_tap`]); matching never consumes
/// or changes the bytes forwarded to the terminal.
#[derive(Clone)]
pub struct PostLoginTap {
    inner: Arc<PostLoginTapInner>,
}

struct PostLoginTapInner {
    output: Mutex<PostLoginOutput>,
    notify: Notify,
}

struct PostLoginOutput {
    buffer: OutputBuffer,
    decoder: Utf8StreamDecoder,
    closed: bool,
    close_reason: Option<String>,
}

impl PostLoginTap {
    fn new() -> Self {
        Self {
            inner: Arc::new(PostLoginTapInner {
                output: Mutex::new(PostLoginOutput {
                    buffer: OutputBuffer::new(TAP_BUFFER_CAPACITY),
                    decoder: Utf8StreamDecoder::default(),
                    closed: false,
                    close_reason: None,
                }),
                notify: Notify::new(),
            }),
        }
    }

    fn from_inner(inner: Arc<PostLoginTapInner>) -> Self {
        Self { inner }
    }

    /// Feed one raw session output chunk. ANSI stripping and bounded retention
    /// are handled by the PD5 [`OutputBuffer`].
    pub fn feed_bytes(&self, bytes: &[u8]) {
        {
            let mut output = self
                .inner
                .output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if output.closed {
                return;
            }
            let text = output.decoder.push(bytes);
            output.buffer.push(&text);
        }
        self.inner.notify.notify_one();
    }

    /// Record an actionable session error (for example an SSH auth or connect
    /// failure) so a subsequent closure reports it instead of a generic
    /// "session closed" message. Diagnostics never feed readiness matching.
    pub fn record_error(&self, message: impl Into<String>) {
        let message = message.into();
        if message.is_empty() {
            return;
        }
        let mut output = self
            .inner
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !output.closed && output.close_reason.is_none() {
            output.close_reason = Some(message);
        }
    }

    /// Mark the session output as ended. Pending readiness/expect waits wake
    /// and report closure (including any recorded error reason) instead of
    /// hanging until their timeout.
    pub fn close(&self) {
        self.close_with_reason(None);
    }

    fn close_with_reason(&self, reason: Option<String>) {
        {
            let mut output = self
                .inner
                .output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if output.closed {
                return;
            }
            if output.close_reason.is_none() {
                output.close_reason = reason;
            }
            let tail = output.decoder.finish();
            if !tail.is_empty() {
                output.buffer.push(&tail);
            }
            output.closed = true;
        }
        self.inner.notify.notify_one();
    }

    /// The recorded SSH/session error that caused closure, when known.
    pub fn close_reason(&self) -> Option<String> {
        self.inner
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .close_reason
            .clone()
    }

    async fn wait_for(
        &self,
        pattern: &ExpectPattern,
        timeout: Duration,
    ) -> Result<WaitOutcome, String> {
        Ok(
            match self
                .wait_for_outcome(pattern, timeout, Duration::ZERO)
                .await?
            {
                TapWait::Matched(_) => WaitOutcome::Matched,
                TapWait::TimedOut => WaitOutcome::TimedOut,
                TapWait::Closed => WaitOutcome::Closed,
            },
        )
    }

    /// Waits for `pattern` and consumes the output up to the end of the match,
    /// returning what came before it. With a non-zero `settle`, a match only
    /// counts once no further output has arrived for that long, so a prompt
    /// pattern cannot fire on a chunk that happens to end in `#` or `>`.
    async fn wait_for_outcome(
        &self,
        pattern: &ExpectPattern,
        timeout: Duration,
        settle: Duration,
    ) -> Result<TapWait, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let found = {
                let mut output = self
                    .inner
                    .output
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match output
                    .buffer
                    .find_span(pattern)
                    .map_err(|e| e.to_string())?
                {
                    Some(span) if settle.is_zero() => {
                        return Ok(TapWait::Matched(take_match(&mut output.buffer, span)));
                    }
                    Some(_) => true,
                    None if output.closed => return Ok(TapWait::Closed),
                    None => false,
                }
            };
            if found {
                // Quiet for `settle` (or out of time): the match stands.
                let quiet = tokio::select! {
                    _ = self.inner.notify.notified() => false,
                    _ = tokio::time::sleep(settle) => true,
                    _ = tokio::time::sleep_until(deadline) => true,
                };
                if quiet {
                    let mut output = self
                        .inner
                        .output
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(span) = output
                        .buffer
                        .find_span(pattern)
                        .map_err(|e| e.to_string())?
                    {
                        return Ok(TapWait::Matched(take_match(&mut output.buffer, span)));
                    }
                }
                continue;
            }
            tokio::select! {
                _ = self.inner.notify.notified() => {}
                _ = tokio::time::sleep_until(deadline) => return Ok(TapWait::TimedOut),
            }
        }
    }
}

/// Consumes the output up to the end of the match and splits it at the match start.
fn take_match(buffer: &mut OutputBuffer, (start, end): (usize, usize)) -> ExpectOutcome {
    let (consumed, truncated) = buffer.take_prefix(end);
    ExpectOutcome {
        matched: true,
        before: consumed[..start].to_string(),
        matched_text: consumed[start..].to_string(),
        truncated,
    }
}

/// Retained output per tap. Large enough for a long `show running-config`
/// capture; a capture that outgrows it fails instead of being cut silently.
const TAP_BUFFER_CAPACITY: usize = 1024 * 1024;

enum TapWait {
    Matched(ExpectOutcome),
    TimedOut,
    Closed,
}

/// Fan-out of remote session output to independent taps.
///
/// The session pump feeds every output chunk and closure here. Each subscriber
/// has its own bounded buffer, so a manual script run never consumes or alters
/// what post-login readiness or the terminal itself sees. Subscribers created
/// after closure still observe the recorded reason and wake immediately.
#[derive(Clone)]
pub struct SessionOutputTap {
    inner: Arc<SessionOutputTapInner>,
}

struct SessionOutputTapInner {
    state: Mutex<SessionOutputTapState>,
}

struct SessionOutputTapState {
    taps: Vec<std::sync::Weak<PostLoginTapInner>>,
    closed: bool,
    close_reason: Option<String>,
}

impl Default for SessionOutputTap {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionOutputTap {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SessionOutputTapInner {
                state: Mutex::new(SessionOutputTapState {
                    taps: Vec::new(),
                    closed: false,
                    close_reason: None,
                }),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SessionOutputTapState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn live_taps(state: &mut SessionOutputTapState) -> Vec<PostLoginTap> {
        state.taps.retain(|tap| tap.strong_count() > 0);
        state
            .taps
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .map(PostLoginTap::from_inner)
            .collect()
    }

    /// Create an independent tap that receives output arriving after this
    /// call, or the already-recorded closure/error when the session has ended.
    pub fn subscribe(&self) -> PostLoginTap {
        let mut state = self.lock_state();
        state.taps.retain(|tap| tap.strong_count() > 0);
        let tap = PostLoginTap::new();
        if state.closed {
            tap.close_with_reason(state.close_reason.clone());
        } else if let Some(reason) = &state.close_reason {
            tap.record_error(reason.clone());
        }
        if !state.closed {
            state.taps.push(Arc::downgrade(&tap.inner));
        }
        tap
    }

    pub fn feed_bytes(&self, bytes: &[u8]) {
        let taps = {
            let mut state = self.lock_state();
            if state.closed {
                return;
            }
            Self::live_taps(&mut state)
        };
        for tap in taps {
            tap.feed_bytes(bytes);
        }
    }

    pub fn record_error(&self, message: impl Into<String>) {
        let message = message.into();
        if message.is_empty() {
            return;
        }
        let taps = {
            let mut state = self.lock_state();
            if state.closed || state.close_reason.is_some() {
                return;
            }
            state.close_reason = Some(message.clone());
            Self::live_taps(&mut state)
        };
        for tap in taps {
            tap.record_error(message.clone());
        }
    }

    pub fn close(&self) {
        let taps = {
            let mut state = self.lock_state();
            if state.closed {
                return;
            }
            state.closed = true;
            let taps = Self::live_taps(&mut state);
            state.taps.clear();
            taps
        };
        for tap in taps {
            tap.close();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitOutcome {
    Matched,
    TimedOut,
    Closed,
}

/// Incremental UTF-8 decoder so a multi-byte character split across PTY
/// chunks is still matched as one character.
#[derive(Default)]
struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    text.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        text.push_str(
                            std::str::from_utf8(&self.pending[..valid])
                                .expect("valid_up_to names a valid UTF-8 prefix"),
                        );
                    }
                    match error.error_len() {
                        Some(invalid_len) => {
                            text.push('\u{FFFD}');
                            self.pending.drain(..valid + invalid_len);
                        }
                        None => {
                            self.pending.drain(..valid);
                            break;
                        }
                    }
                }
            }
        }
        text
    }

    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let tail = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        tail
    }
}

trait PostLoginWriter: Send + Sync {
    fn write<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

    /// Pins the remote terminal width for a script (`width:`); the default
    /// writer has no terminal to resize.
    fn set_width(&self, _columns: Option<u16>) {}
}

struct SessionIoWriter {
    io: Arc<SessionIo>,
}

impl PostLoginWriter for SessionIoWriter {
    fn write<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move { self.io.write_ordered(bytes).await })
    }

    fn set_width(&self, columns: Option<u16>) {
        self.io.pin_width(columns);
    }
}

struct PostLoginSession {
    writer: Arc<dyn PostLoginWriter>,
    tap: PostLoginTap,
    label: &'static str,
}

// `async-trait` is a dependency of sshterm-core, not sshterm-gpui, so these
// impls use the trait's expanded boxed-future signatures directly.
impl runner::Session for PostLoginSession {
    fn send<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        text: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<(), RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let payload = format!("{text}\n");
            self.writer
                .write(payload.as_bytes())
                .await
                .map_err(|code| RunnerError(format!("{} write failed: {code}", self.label)))
        })
    }

    fn send_raw<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        text: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<(), RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.writer
                .write(text.as_bytes())
                .await
                .map_err(|code| RunnerError(format!("{} write failed: {code}", self.label)))
        })
    }

    fn expect<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        pattern: &'life1 ExpectPattern,
        timeout: Duration,
        settle: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<ExpectOutcome, RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            match self
                .tap
                .wait_for_outcome(pattern, timeout, settle)
                .await
                .map_err(RunnerError)?
            {
                TapWait::Matched(outcome) => Ok(outcome),
                TapWait::TimedOut => Ok(ExpectOutcome::timed_out()),
                TapWait::Closed => Err(RunnerError(match self.tap.close_reason() {
                    Some(reason) => format!("session closed while waiting for expect: {reason}"),
                    None => "session closed while waiting for expect".into(),
                })),
            }
        })
    }

    fn set_width<'life0, 'async_trait>(
        &'life0 mut self,
        columns: Option<u16>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.writer.set_width(columns);
            Ok(())
        })
    }

    fn sleep<'life0, 'async_trait>(
        &'life0 mut self,
        duration: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<(), RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
            Ok(())
        })
    }
}

/// Runs a configured PD5 script once, only after its explicit readiness text is
/// observed on the tapped output. The runtime is single-shot: calling
/// [`Self::run_initial_connect`] again returns `Ok(None)` and sends nothing, so
/// a reconnect cannot replay the post-login script through the same runtime.
pub struct PostLoginRuntime {
    config: PostLoginConfig,
    tap: PostLoginTap,
    writer: Arc<dyn PostLoginWriter>,
    used: bool,
}

impl PostLoginRuntime {
    /// Workspace hookup for the initial connection open (never on reconnect).
    /// Writes go through the session's ordered input queue, and readiness
    /// observes the session's shared output tap from this point onward.
    pub fn new_initial_connect(io: Arc<SessionIo>, config: PostLoginConfig) -> Self {
        let tap = io.output().subscribe();
        Self::with_writer_and_tap(config, Arc::new(SessionIoWriter { io }), tap)
    }

    fn with_writer(config: PostLoginConfig, writer: Arc<dyn PostLoginWriter>) -> Self {
        Self::with_writer_and_tap(config, writer, PostLoginTap::new())
    }

    fn with_writer_and_tap(
        config: PostLoginConfig,
        writer: Arc<dyn PostLoginWriter>,
        tap: PostLoginTap,
    ) -> Self {
        Self {
            config,
            tap,
            writer,
            used: false,
        }
    }

    /// Tap to feed session output into, typically via [`pump_with_tap`].
    pub fn output_tap(&self) -> PostLoginTap {
        self.tap.clone()
    }

    /// Wait for the configured readiness expect, then execute the loaded PD5
    /// script against the live session.
    ///
    /// `Ok(None)` means this runtime was already consumed by an earlier call.
    /// All configuration, readiness, lookup, and runner failures are returned
    /// as displayable error strings; nothing is written before readiness.
    pub async fn run_initial_connect<H: RunnerHooks>(
        &mut self,
        loaded: &LoadedPostLoginScript,
        hooks: &H,
        readiness_timeout: Duration,
    ) -> Result<Option<RunReport>, String> {
        if self.used {
            return Ok(None);
        }
        self.used = true;

        let readiness = ExpectPattern::Literal(self.config.expect.clone());
        match self.tap.wait_for(&readiness, readiness_timeout).await {
            Ok(WaitOutcome::Matched) => {}
            Ok(WaitOutcome::TimedOut) => {
                return Err("post-login readiness timed out before expected text appeared".into());
            }
            Ok(WaitOutcome::Closed) => {
                return Err(match self.tap.close_reason() {
                    Some(reason) => {
                        format!(
                            "post-login readiness failed before expected text appeared: {reason}"
                        )
                    }
                    None => {
                        "post-login readiness failed: session closed before expected text appeared"
                            .into()
                    }
                });
            }
            Err(error) => return Err(format!("post-login readiness failed: {error}")),
        }

        if loaded.script_id != self.config.script_id {
            return Err(format!(
                "post-login script not found: {}",
                self.config.script_id
            ));
        }
        let mut session = PostLoginSession {
            writer: Arc::clone(&self.writer),
            tap: self.tap.clone(),
            label: "post-login",
        };
        let cancelled = AtomicBool::new(false);
        let (library, mut variables) = loaded.prepare_execution("post-login script")?;
        runner::execute(
            &loaded.script,
            &library,
            &mut variables,
            &mut session,
            hooks,
            &cancelled,
        )
        .await
        .map(Some)
        .map_err(|error| format!("post-login script failed: {error}"))
    }
}

/// Hooks for manual script runs: interactive confirm/secret prompts are not
/// available in the console yet and fail visibly instead of hanging.
/// What a manual run reports besides its result: the `log:` lines and the
/// variables at the end. Filled while the run goes on, complete once it ends.
#[derive(Clone, Debug, Default)]
pub struct ManualRunInfo {
    pub logs: Vec<String>,
    pub variables: Vec<(String, String)>,
}

#[derive(Default)]
pub struct ManualScriptHooks {
    info: Option<Arc<Mutex<ManualRunInfo>>>,
    /// Where `confirm:` and `secret:` questions go to be shown to the user.
    prompts: Option<futures::channel::mpsc::UnboundedSender<ScriptPrompt>>,
}

impl ManualScriptHooks {
    /// Collects the `log:` lines and the final variables of the run in `info`.
    pub fn with_info(info: Arc<Mutex<ManualRunInfo>>) -> Self {
        Self {
            info: Some(info),
            prompts: None,
        }
    }

    /// Lets the script ask `confirm:` and `secret:` questions through `prompts`.
    pub fn with_prompts(
        mut self,
        prompts: futures::channel::mpsc::UnboundedSender<ScriptPrompt>,
    ) -> Self {
        self.prompts = Some(prompts);
        self
    }

    fn update(&self, change: impl FnOnce(&mut ManualRunInfo)) {
        if let Some(info) = &self.info {
            change(&mut info.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        }
    }
}

impl RunnerHooks for ManualScriptHooks {
    fn confirm<'life0, 'life1, 'async_trait>(
        &'life0 self,
        prompt: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let Some(prompts) = &self.prompts else {
                return Err(RunnerError(
                    "script requested confirmation, which is not available".into(),
                ));
            };
            let (reply, answer) = futures::channel::oneshot::channel();
            prompts
                .unbounded_send(ScriptPrompt::Confirm {
                    prompt: prompt.to_string(),
                    reply,
                })
                .map_err(|_| RunnerError("the confirmation could not be shown".into()))?;
            answer
                .await
                .map_err(|_| RunnerError("the confirmation was closed without an answer".into()))
        })
    }

    fn secret<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        name: &'life1 str,
        prompt: &'life2 str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, RunnerError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let Some(prompts) = &self.prompts else {
                return Err(RunnerError(format!(
                    "script requested secret {name}, which is not available"
                )));
            };
            let (reply, answer) = futures::channel::oneshot::channel();
            prompts
                .unbounded_send(ScriptPrompt::Secret {
                    name: name.to_string(),
                    prompt: prompt.to_string(),
                    reply,
                })
                .map_err(|_| RunnerError(format!("secret {name} could not be requested")))?;
            answer
                .await
                .map_err(|_| RunnerError(format!("secret {name} was not entered")))
        })
    }

    fn log<'life0, 'life1, 'async_trait>(
        &'life0 self,
        message: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.update(|info| info.logs.push(message.to_string()));
        })
    }

    fn finished<'life0, 'life1, 'async_trait>(
        &'life0 self,
        variables: &'life1 [(String, String)],
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.update(|info| info.variables = variables.to_vec());
        })
    }
}

/// Runs one saved PD5 script against a live session from the console. Output
/// matching comes from an independent subscription on the session's shared
/// output tap, while writes go through the session's ordered input queue.
pub struct ManualScriptRuntime {
    writer: Arc<dyn PostLoginWriter>,
    tap: PostLoginTap,
}

impl ManualScriptRuntime {
    pub fn new(io: Arc<SessionIo>) -> Self {
        let tap = io.output().subscribe();
        Self {
            writer: Arc::new(SessionIoWriter { io }),
            tap,
        }
    }

    #[cfg(test)]
    fn with_writer(writer: Arc<dyn PostLoginWriter>) -> (Self, PostLoginTap) {
        let tap = PostLoginTap::new();
        (
            Self {
                writer,
                tap: tap.clone(),
            },
            tap,
        )
    }

    /// Execute the loaded script exactly once, returning its step report or a
    /// displayable error. No bytes are written before a `send` step runs.
    pub async fn run<H: RunnerHooks>(
        &mut self,
        loaded: &LoadedPostLoginScript,
        hooks: &H,
    ) -> Result<RunReport, String> {
        let mut session = PostLoginSession {
            writer: Arc::clone(&self.writer),
            tap: self.tap.clone(),
            label: "script",
        };
        let cancelled = AtomicBool::new(false);
        let (library, mut variables) = loaded.prepare_execution("script")?;
        runner::execute(
            &loaded.script,
            &library,
            &mut variables,
            &mut session,
            hooks,
            &cancelled,
        )
        .await
        .map_err(|error| format!("script failed: {error}"))
    }
}

/// Feeds a session's output into the terminal until it ends. `TerminalExited`
/// is emitted by the view itself (the sink sends alacritty's `Event::Exit`).
pub fn pump(
    view: WeakEntity<TerminalView>,
    rx: SessionReceiver,
    sink: OutputSink,
    rt: &Handle,
    cx: &mut App,
    notices: ViewNotices,
) {
    pump_inner(view, rx, sink, rt, cx, None, notices);
}

/// Same byte forwarding as [`pump`], but also tees every output chunk and the
/// session close into `tap` for post-login readiness/expect matching.
pub fn pump_with_tap(
    view: WeakEntity<TerminalView>,
    rx: SessionReceiver,
    sink: OutputSink,
    rt: &Handle,
    cx: &mut App,
    tap: PostLoginTap,
    notices: ViewNotices,
) {
    pump_inner(
        view,
        rx,
        sink,
        rt,
        cx,
        Some(TapTarget::Direct(tap)),
        notices,
    );
}

/// Same byte forwarding as [`pump`], but feeds the session's shared output fan
/// out so post-login readiness and manual script runs can observe the stream
/// independently without consuming bytes from the terminal.
pub fn pump_with_output(
    view: WeakEntity<TerminalView>,
    rx: SessionReceiver,
    sink: OutputSink,
    rt: &Handle,
    cx: &mut App,
    output: SessionOutputTap,
    notices: ViewNotices,
) {
    pump_inner(
        view,
        rx,
        sink,
        rt,
        cx,
        Some(TapTarget::Hub(output)),
        notices,
    );
}

/// Forwards only what post-login readiness/expect may observe: remote `Data`
/// bytes and session closure. Locally generated `LocalData` banners are never
/// fed to the tap, so they cannot satisfy an explicit readiness expect.
/// `Error` diagnostics are recorded as the close reason without entering the
/// output buffer, so an SSH auth/connect error survives the following closure.
fn feed_post_login_tap(tap: &PostLoginTap, event: &SessionEvent) {
    match event {
        SessionEvent::Data(bytes) => tap.feed_bytes(bytes),
        SessionEvent::Error(message) => tap.record_error(message.clone()),
        SessionEvent::Closed => tap.close(),
        SessionEvent::LocalData(_) => {}
    }
}

fn feed_session_output_tap(hub: &SessionOutputTap, event: &SessionEvent) {
    match event {
        SessionEvent::Data(bytes) => hub.feed_bytes(bytes),
        SessionEvent::Error(message) => hub.record_error(message.clone()),
        SessionEvent::Closed => hub.close(),
        SessionEvent::LocalData(_) => {}
    }
}

enum TapTarget {
    Direct(PostLoginTap),
    Hub(SessionOutputTap),
}

impl TapTarget {
    fn feed(&self, event: &SessionEvent) {
        match self {
            TapTarget::Direct(tap) => feed_post_login_tap(tap, event),
            TapTarget::Hub(hub) => feed_session_output_tap(hub, event),
        }
    }

    fn close(&self) {
        match self {
            TapTarget::Direct(tap) => tap.close(),
            TapTarget::Hub(hub) => hub.close(),
        }
    }
}

fn pump_inner(
    view: WeakEntity<TerminalView>,
    mut rx: SessionReceiver,
    mut sink: OutputSink,
    rt: &Handle,
    cx: &mut App,
    tap: Option<TapTarget>,
    notices: ViewNotices,
) {
    let (error_tx, mut error_rx) = futures::channel::mpsc::unbounded::<String>();
    rt.spawn(async move {
        loop {
            // Alacritty buffers bytes during DECSET 2026 synchronized updates.
            // Its normal event loop calls stop_sync at this deadline; our
            // custom session pump must provide the equivalent timeout.
            // `sleep_until` is a fresh timer for every select: a pending
            // sync always keeps local output (keys, PtyWrite replies) flowing.
            let event = if let Some(deadline) = sink.sync_timeout() {
                tokio::select! {
                    event = rx.recv() => event,
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                        sink.stop_sync();
                        continue;
                    }
                }
            } else {
                rx.recv().await
            };

            let Some(event) = event else {
                // Receiver dropped without a Closed event (manager shut down).
                if let Some(tap) = &tap {
                    tap.close();
                }
                sink.stop_sync();
                sink.exit();
                return;
            };

            if let Some(tap) = &tap {
                tap.feed(&event);
            }

            match event {
                // Both remote output and local status/banner text are shown in
                // the terminal; only remote `Data` was tapped above. Feed in
                // bounded slices and let the UI thread render between them, so a
                // flood (`cat bigfile`) cannot starve input.
                SessionEvent::Data(bytes) | SessionEvent::LocalData(bytes) => {
                    for chunk in bytes.chunks(OUTPUT_PUMP_SLICE_BYTES) {
                        sink.feed(chunk);
                        tokio::task::yield_now().await;
                    }
                }
                SessionEvent::Error(message) => {
                    let _ = error_tx.unbounded_send(message);
                }
                SessionEvent::Closed => {
                    // Flush a partially completed synchronized update before
                    // notifying the view that the session has exited.
                    sink.stop_sync();
                    sink.exit();
                    return;
                }
            }
        }
    });
    cx.spawn(async move |cx| {
        while let Some(message) = error_rx.next().await {
            if !notices.allows_transient_notice() {
                continue;
            }
            if view
                .update(cx, |view, cx| view.set_error(Some(message), cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod screen_log_queue_tests {
    use super::{
        MAX_PENDING_SCREEN_LOG_BYTES, SCREEN_LOG_DROPPED_MARKER, ScreenLogMessage, ScreenLogQueue,
    };

    #[test]
    fn bounded_screen_log_queue_marks_overflow_and_resumes_in_order() {
        let mut queue = ScreenLogQueue::default();
        let first = "x".repeat(MAX_PENDING_SCREEN_LOG_BYTES);
        queue.push_text(first.clone());
        queue.push_text("dropped while full".into());

        assert!(matches!(queue.pop(), Some(ScreenLogMessage::Text(text)) if text == first));
        assert!(matches!(
            queue.pop(),
            Some(ScreenLogMessage::Text(text)) if text == SCREEN_LOG_DROPPED_MARKER
        ));

        queue.push_text("capture resumed".into());
        assert!(matches!(
            queue.pop(),
            Some(ScreenLogMessage::Text(text)) if text == "capture resumed"
        ));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn finish_is_ordered_after_final_text_and_overflow_marker() {
        let mut queue = ScreenLogQueue::default();
        queue.push_text("before".into());
        queue.finish("final".into());

        assert!(matches!(queue.pop(), Some(ScreenLogMessage::Text(text)) if text == "before"));
        assert!(matches!(queue.pop(), Some(ScreenLogMessage::Text(text)) if text == "final"));
        assert!(matches!(queue.pop(), Some(ScreenLogMessage::Finish)));
        assert!(queue.pop().is_none());

        queue.push_text("after finish".into());
        assert!(queue.pop().is_none());
    }
}

#[cfg(test)]
mod write_health_tests {
    use super::{WriteHealth, WriteNotice, is_session_gone};

    fn shown(notice: Option<WriteNotice>) -> String {
        match notice {
            Some(WriteNotice::Show(message)) => message,
            _ => panic!("expected a visible notice"),
        }
    }

    #[test]
    fn only_a_vanished_session_is_permanent() {
        assert!(is_session_gone("session_not_found"));
        assert!(is_session_gone("session_closed"));
        assert!(!is_session_gone("pty_write"));
    }

    #[test]
    fn a_failure_streak_is_reported_once_and_cleared_on_recovery() {
        let mut health = WriteHealth::default();
        assert!(health.on_success().is_none(), "nothing to clear yet");

        let first = shown(health.on_failure("pty_write"));
        assert!(first.contains("pty_write"), "{first}");
        assert!(
            health.on_failure("pty_write").is_none(),
            "no repeat while failing"
        );

        assert!(matches!(health.on_success(), Some(WriteNotice::Clear)));
        assert!(health.on_success().is_none(), "cleared only once");

        // A new streak is reported again.
        assert!(health.on_failure("pty_write").is_some());
    }

    #[test]
    fn a_closed_session_gets_its_own_message() {
        let mut health = WriteHealth::default();
        let message = shown(health.on_failure("session_closed"));
        assert!(message.contains("closed"), "{message}");
    }
}

#[cfg(test)]
mod post_login_tests {
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::script_prompts::ScriptPrompt;
    use futures::StreamExt as _;
    use sshterm_core::runner::{
        self, ExpectPattern, RunReport, RunnerError, RunnerHooks, Variables,
    };
    use sshterm_core::session::SessionEvent;

    use super::{
        LoadedPostLoginScript, ManualScriptHooks, PostLoginConfig, PostLoginLibraryScript,
        PostLoginRuntime, PostLoginTap, PostLoginWriter, TapWait, ViewNotices, WaitOutcome,
        feed_post_login_tap,
    };

    struct RecordingWriter {
        attempts: Arc<Mutex<Vec<String>>>,
        fail_all: bool,
    }

    impl PostLoginWriter for RecordingWriter {
        fn write<'a>(
            &'a self,
            bytes: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            Box::pin(async move {
                let text = String::from_utf8_lossy(bytes).into_owned();
                self.attempts.lock().unwrap().push(text);
                if self.fail_all {
                    Err("write_denied".into())
                } else {
                    Ok(())
                }
            })
        }
    }

    struct TestHooks;

    impl RunnerHooks for TestHooks {
        fn confirm<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _prompt: &'life1 str,
        ) -> Pin<Box<dyn Future<Output = Result<bool, RunnerError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move { Ok(true) })
        }

        fn secret<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _name: &'life1 str,
            _prompt: &'life2 str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<String>, RunnerError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move { Ok(None) })
        }
    }

    fn loaded(script_id: &str, source: &str) -> LoadedPostLoginScript {
        LoadedPostLoginScript {
            script_id: script_id.to_string(),
            name: script_id.to_string(),
            script: runner::parse(source).unwrap(),
            library: HashMap::new(),
            variables: Variables::default(),
        }
    }

    fn scripts(source: &str) -> LoadedPostLoginScript {
        loaded("main", source)
    }

    fn runtime(
        script_id: &str,
        expect: &str,
        fail_all: bool,
    ) -> (PostLoginRuntime, PostLoginTap, Arc<Mutex<Vec<String>>>) {
        let config = PostLoginConfig::from_fields(true, script_id, expect)
            .unwrap()
            .unwrap();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let writer = RecordingWriter {
            attempts: Arc::clone(&attempts),
            fail_all,
        };
        let runtime = PostLoginRuntime::with_writer(config, Arc::new(writer));
        let tap = runtime.output_tap();
        (runtime, tap, attempts)
    }

    async fn wait_for_attempts(attempts: &Arc<Mutex<Vec<String>>>, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if attempts.lock().unwrap().len() >= count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {count} write attempt(s)"
            );
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn disabled_or_incomplete_config_is_rejected() {
        assert!(
            PostLoginConfig::from_fields(false, "", "")
                .unwrap()
                .is_none()
        );
        assert!(
            PostLoginConfig::from_fields(false, "main", "ready")
                .unwrap()
                .is_none()
        );

        let no_script = PostLoginConfig::from_fields(true, "  ", "ready").unwrap_err();
        assert!(no_script.contains("script"), "{no_script}");
        let no_expect = PostLoginConfig::from_fields(true, "main", "").unwrap_err();
        assert!(no_expect.contains("expect"), "{no_expect}");
        let blank_expect = PostLoginConfig::from_fields(true, "main", " \t").unwrap_err();
        assert!(blank_expect.contains("expect"), "{blank_expect}");

        let config = PostLoginConfig::from_fields(true, " main ", "ready shell")
            .unwrap()
            .unwrap();
        assert_eq!(config.script_id, "main");
        assert_eq!(config.expect, "ready shell");
    }

    #[tokio::test]
    async fn selected_script_resolves_by_stable_id_separately_from_run_names() {
        // Even if a nested-run lookup has an entry keyed like the selected
        // stable id, execution uses the selected script field. Nested `run:`
        // still resolves sibling scripts by display name.
        let mut loaded = loaded("stable-id", "send: right\nrun: child");
        loaded.library = HashMap::from([
            (
                "stable-id".to_string(),
                PostLoginLibraryScript {
                    script: runner::parse("send: wrong-id-name").unwrap(),
                    declarations: Vec::new(),
                },
            ),
            (
                "display-name".to_string(),
                PostLoginLibraryScript {
                    script: runner::parse("send: wrong-display-name").unwrap(),
                    declarations: Vec::new(),
                },
            ),
            (
                "child".to_string(),
                PostLoginLibraryScript {
                    script: runner::parse("send: nested").unwrap(),
                    declarations: Vec::new(),
                },
            ),
        ]);
        let hooks = TestHooks;

        let (mut stable_runtime, tap, attempts) = runtime("stable-id", "ready", false);
        tap.feed_bytes(b"ready");
        let report = stable_runtime
            .run_initial_connect(&loaded, &hooks, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("script should run");
        assert_eq!(report.steps.len(), 3);
        assert_eq!(
            *attempts.lock().unwrap(),
            vec!["right\n".to_string(), "nested\n".to_string()]
        );

        let (mut missing, missing_tap, missing_attempts) = runtime("missing-id", "ready", false);
        missing_tap.feed_bytes(b"ready");
        let error = missing
            .run_initial_connect(&loaded, &hooks, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(
            error.contains("post-login script not found: missing-id"),
            "{error}"
        );
        assert!(missing_attempts.lock().unwrap().is_empty());
    }

    #[test]
    fn library_resolver_uses_stable_id_and_reports_missing_or_invalid_scripts() {
        use sshterm_core::script_store::{ScriptsLibrary, ScriptsState};
        use sshterm_core::vault::ScriptsVault;

        let path = std::env::temp_dir().join(format!(
            "sshterm-pd6-{}.vault",
            sshterm_core::vault::scripts::new_id()
        ));
        let mut vault = ScriptsVault::create(&path, "pw").unwrap();
        let id = vault
            .data
            .save_script(None, None, "Original", "send: first", false, 1, None)
            .unwrap();
        let child_id = vault
            .data
            .save_script(None, None, "Child", "send: nested", false, 1, None)
            .unwrap();
        vault.save().unwrap();
        let state = ScriptsState(Mutex::new(ScriptsLibrary::Ready {
            vault: Box::new(vault),
            with_master: true,
        }));

        let loaded = super::load_post_login_scripts(&state, &id).unwrap();
        assert_eq!(loaded.script_id, id);
        assert_eq!(loaded.script.steps.len(), 1);
        assert!(
            !loaded.library.contains_key(&id),
            "stable id must not become a nested-run name lookup"
        );
        assert!(loaded.library.contains_key("Original"));
        assert!(loaded.library.contains_key("Child"));
        assert!(!loaded.library.contains_key(&child_id));

        // Renaming keeps resolving through the same stable id.
        sshterm_core::script_store::rename(&state, &id, "Renamed").unwrap();
        let loaded = super::load_post_login_scripts(&state, &id).unwrap();
        assert_eq!(loaded.script_id, id);
        assert!(loaded.library.contains_key("Renamed"));
        assert!(!loaded.library.contains_key("Original"));
        assert!(!loaded.library.contains_key(&id));

        let missing = super::load_post_login_scripts(&state, "no-such-id").unwrap_err();
        assert!(
            missing.contains("post-login script not found: no-such-id"),
            "{missing}"
        );

        let bad_id = sshterm_core::script_store::save(
            &state,
            sshterm_core::script_store::SaveScript {
                id: None,
                folder_id: None,
                name: "Broken".into(),
                body: "not an operation".into(),
                overwrite: false,
                favorite: None,
            },
        )
        .unwrap();
        let invalid = super::load_post_login_scripts(&state, &bad_id).unwrap_err();
        assert!(invalid.contains("is invalid"), "{invalid}");
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn library_resolver_resolves_declared_defaults_and_required_variables() {
        use sshterm_core::script_store::{ScriptsLibrary, ScriptsState};
        use sshterm_core::vault::ScriptsVault;
        use sshterm_core::vault::scripts::ScriptVariable;

        let path = std::env::temp_dir().join(format!(
            "sshterm-pd6-vars-{}.vault",
            sshterm_core::vault::scripts::new_id()
        ));
        let mut vault = ScriptsVault::create(&path, "pw").unwrap();
        let id = vault
            .data
            .save_script_with_variables(
                None,
                None,
                "With defaults",
                "send_raw: {{GREETING}} {{MODE}}",
                false,
                1,
                None,
                Some(vec![
                    ScriptVariable::Text {
                        name: "GREETING".into(),
                        label: String::new(),
                        required: true,
                        default: "hello".into(),
                    },
                    ScriptVariable::Choice {
                        name: "MODE".into(),
                        label: String::new(),
                        required: true,
                        choices: vec!["safe".into(), "fast".into()],
                        default: "safe".into(),
                    },
                ]),
            )
            .unwrap();
        let missing_id = vault
            .data
            .save_script_with_variables(
                None,
                None,
                "Needs secret",
                "send_raw: {{TOKEN}}",
                false,
                1,
                None,
                Some(vec![ScriptVariable::Secret {
                    name: "TOKEN".into(),
                    label: "Token".into(),
                    required: true,
                }]),
            )
            .unwrap();
        vault.save().unwrap();
        let state = ScriptsState(Mutex::new(ScriptsLibrary::Ready {
            vault: Box::new(vault),
            with_master: true,
        }));

        let loaded = super::load_post_login_scripts(&state, &id).unwrap();
        let (mut runtime, tap, attempts) = runtime(&id, "ready", false);
        tap.feed_bytes(b"ready");
        let hooks = TestHooks;
        runtime
            .run_initial_connect(&loaded, &hooks, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("script should run");
        assert_eq!(*attempts.lock().unwrap(), vec!["hello safe".to_string()]);

        let error = super::load_post_login_scripts(&state, &missing_id).unwrap_err();
        assert!(
            error.contains("missing required variables: TOKEN"),
            "{error}"
        );
        assert!(
            !error.contains("classified"),
            "resolver failures must never echo secret values"
        );
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn nested_scripts_resolve_own_defaults_without_leaking_scope() {
        use sshterm_core::script_store::{ScriptsLibrary, ScriptsState};
        use sshterm_core::vault::ScriptsVault;
        use sshterm_core::vault::scripts::ScriptVariable;

        let path = std::env::temp_dir().join(format!(
            "sshterm-pd6-nested-vars-{}.vault",
            sshterm_core::vault::scripts::new_id()
        ));
        let mut vault = ScriptsVault::create(&path, "pw").unwrap();
        let _child_id = vault
            .data
            .save_script_with_variables(
                None,
                None,
                "Child",
                "send_raw: child={{MODE}}\n",
                false,
                1,
                None,
                Some(vec![ScriptVariable::Text {
                    name: "MODE".into(),
                    label: String::new(),
                    required: true,
                    default: "child-default".into(),
                }]),
            )
            .unwrap();
        let parent_id = vault
            .data
            .save_script_with_variables(
                None,
                None,
                "Parent",
                "send_raw: before={{MODE}}\nrun: Child\nsend_raw: after={{MODE}}",
                false,
                1,
                None,
                Some(vec![ScriptVariable::Text {
                    name: "MODE".into(),
                    label: String::new(),
                    required: true,
                    default: "parent-default".into(),
                }]),
            )
            .unwrap();
        let missing_id = vault
            .data
            .save_script(
                None,
                None,
                "Needs child secret",
                "run: NeedsSecret",
                false,
                1,
                None,
            )
            .unwrap();
        vault
            .data
            .save_script_with_variables(
                None,
                None,
                "NeedsSecret",
                "send_raw: {{TOKEN}}",
                false,
                1,
                None,
                Some(vec![ScriptVariable::Secret {
                    name: "TOKEN".into(),
                    label: "Token".into(),
                    required: true,
                }]),
            )
            .unwrap();
        vault.save().unwrap();
        let state = ScriptsState(Mutex::new(ScriptsLibrary::Ready {
            vault: Box::new(vault),
            with_master: true,
        }));

        let loaded = super::load_post_login_scripts(&state, &parent_id).unwrap();
        let (mut parent_runtime, tap, attempts) = runtime(&parent_id, "ready", false);
        tap.feed_bytes(b"ready");
        let hooks = TestHooks;
        parent_runtime
            .run_initial_connect(&loaded, &hooks, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("script should run");
        assert_eq!(
            *attempts.lock().unwrap(),
            vec![
                "before=parent-default".to_string(),
                "child=child-default".to_string(),
                "after=parent-default".to_string(),
            ]
        );

        let loaded_missing = super::load_post_login_scripts(&state, &missing_id)
            .expect("unreachable nested requirements must not block loading");
        let (mut missing_runtime, missing_tap, missing_attempts) =
            runtime(&missing_id, "ready", false);
        missing_tap.feed_bytes(b"ready");
        let error = missing_runtime
            .run_initial_connect(&loaded_missing, &hooks, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(
            error.contains("missing required variables: TOKEN"),
            "{error}"
        );
        assert!(error.contains("NeedsSecret"), "{error}");
        assert!(missing_attempts.lock().unwrap().is_empty());
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn readiness_closed_preserves_actionable_ssh_error_reason() {
        let scripts = scripts("send: must-not-send");
        let hooks = TestHooks;
        let (mut runtime, tap, attempts) = runtime("main", "ready", false);

        feed_post_login_tap(
            &tap,
            &SessionEvent::Error("Permission denied (publickey).".into()),
        );
        feed_post_login_tap(&tap, &SessionEvent::Closed);

        let error = runtime
            .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(
            error.contains("Permission denied (publickey)."),
            "readiness failure must keep the actionable SSH error: {error}"
        );
        assert!(attempts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn expect_closed_preserves_actionable_ssh_error_reason() {
        let scripts = scripts("expect: shell>\nsend: must-not-send");
        let hooks = TestHooks;
        let (mut runtime, tap, attempts) = runtime("main", "ready", false);
        tap.feed_bytes(b"ready");

        let task = tokio::spawn(async move {
            runtime
                .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
                .await
        });
        tokio::task::yield_now().await;
        feed_post_login_tap(
            &tap,
            &SessionEvent::Error("ssh: connect to host example port 22: Connection refused".into()),
        );
        feed_post_login_tap(&tap, &SessionEvent::Closed);

        let error = task.await.unwrap().unwrap_err();
        assert!(
            error.contains("Connection refused"),
            "expect closure must keep the actionable SSH error: {error}"
        );
        assert!(attempts.lock().unwrap().is_empty());
    }

    #[test]
    fn sticky_notice_is_not_replaced_or_cleared_by_transient_notices() {
        let notices = ViewNotices::new();
        assert!(!notices.is_sticky());
        assert_eq!(notices.sticky_message(), None);

        notices.mark_sticky("post-login script failed: boom");
        assert!(notices.is_sticky());
        assert_eq!(
            notices.sticky_message().as_deref(),
            Some("post-login script failed: boom")
        );

        // Write-health notices are gated by `is_sticky` before they can show
        // or clear the shared terminal error slot; later transient updates also
        // leave the sticky message untouched.
        assert!(!notices.allows_transient_notice());
        notices.mark_sticky("post-login script failed: boom");
        assert_eq!(
            notices.sticky_message().as_deref(),
            Some("post-login script failed: boom")
        );
    }

    #[tokio::test]
    async fn script_runs_only_after_readiness_match_and_in_script_order() {
        let (mut runtime, tap, attempts) = runtime("main", "ready", false);
        let scripts = scripts("send: first\nexpect: shell>\nsend_raw: tail");
        let hooks = TestHooks;

        let task = tokio::spawn(async move {
            runtime
                .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
                .await
        });

        tap.feed_bytes(b"login banner\r\n");
        tokio::task::yield_now().await;
        assert!(attempts.lock().unwrap().is_empty());

        tap.feed_bytes(b"rea");
        tokio::task::yield_now().await;
        assert!(
            attempts.lock().unwrap().is_empty(),
            "partial readiness text must not unlock the script"
        );

        tap.feed_bytes(b"dy\r\n$ ");
        wait_for_attempts(&attempts, 1).await;
        assert_eq!(*attempts.lock().unwrap(), vec!["first\n".to_string()]);
        assert!(
            !tap.inner
                .output
                .lock()
                .unwrap()
                .buffer
                .text()
                .contains("ready"),
            "readiness match is consumed before script expects"
        );

        tap.feed_bytes(b"shell>");
        wait_for_attempts(&attempts, 2).await;
        let report = task.await.unwrap().unwrap().expect("script should run");
        assert_eq!(report.steps.len(), 3);
        assert_eq!(
            *attempts.lock().unwrap(),
            vec!["first\n".to_string(), "tail".to_string()]
        );
    }

    #[tokio::test]
    async fn readiness_closed_and_timeout_fail_without_writing() {
        let scripts = scripts("send: must-not-send");
        let hooks = TestHooks;

        let (mut closed_runtime, closed_tap, closed_attempts) = runtime("main", "ready", false);
        closed_tap.feed_bytes(b"login banner");
        closed_tap.close();
        let error = closed_runtime
            .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(error.contains("closed"), "{error}");
        assert!(closed_attempts.lock().unwrap().is_empty());

        let (mut timeout_runtime, timeout_tap, timeout_attempts) = runtime("main", "ready", false);
        timeout_tap.feed_bytes(b"login banner");
        let error = timeout_runtime
            .run_initial_connect(&scripts, &hooks, Duration::from_millis(15))
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(timeout_attempts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_script_and_runner_failures_are_returned_to_the_caller() {
        let hooks = TestHooks;

        let (mut missing_runtime, missing_tap, missing_attempts) =
            runtime("missing", "ready", false);
        missing_tap.feed_bytes(b"ready");
        let error = missing_runtime
            .run_initial_connect(
                &scripts("send: must-not-send"),
                &hooks,
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert!(error.contains("not found"), "{error}");
        assert!(missing_attempts.lock().unwrap().is_empty());

        let (mut failing_runtime, failing_tap, failing_attempts) = runtime("main", "ready", true);
        failing_tap.feed_bytes(b"ready");
        let error = failing_runtime
            .run_initial_connect(
                &scripts("send: first\nsend: second"),
                &hooks,
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert!(error.contains("post-login write failed"), "{error}");
        assert!(error.contains("write_denied"), "{error}");
        assert_eq!(
            *failing_attempts.lock().unwrap(),
            vec!["first\n".to_string()],
            "execution stops at the failing step"
        );

        let (mut expect_runtime, expect_tap, expect_attempts) = runtime("main", "ready", false);
        expect_tap.feed_bytes(b"ready");
        let error = expect_runtime
            .run_initial_connect(
                &scripts("expect: prompt timeout=15ms\nsend: never"),
                &hooks,
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert!(error.contains("expect timed out"), "{error}");
        assert!(expect_attempts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn runtime_is_single_shot_and_never_replays() {
        let (mut runtime, tap, attempts) = runtime("main", "ready", false);
        let scripts = scripts("send: once");
        let hooks = TestHooks;

        tap.feed_bytes(b"ready");
        let first = runtime
            .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(matches!(first, Some(RunReport { .. })));
        assert_eq!(*attempts.lock().unwrap(), vec!["once\n".to_string()]);

        let second = runtime
            .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(second.is_none());
        assert_eq!(
            *attempts.lock().unwrap(),
            vec!["once\n".to_string()],
            "a second call must not replay the script"
        );
    }

    #[tokio::test]
    async fn split_utf8_output_still_matches_readiness() {
        let (mut runtime, tap, attempts) = runtime("main", "señal", false);
        let scripts = scripts("send_raw: ok");
        let hooks = TestHooks;
        let bytes = "señal".as_bytes();
        let split = bytes
            .iter()
            .position(|byte| *byte == 0xC3)
            .expect("ñ has a two-byte UTF-8 sequence")
            + 1;

        let task = tokio::spawn(async move {
            runtime
                .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
                .await
        });
        tap.feed_bytes(&bytes[..split]);
        tokio::task::yield_now().await;
        assert!(attempts.lock().unwrap().is_empty());
        tap.feed_bytes(&bytes[split..]);
        let result = task.await.unwrap().unwrap();
        assert!(result.is_some());
        assert_eq!(*attempts.lock().unwrap(), vec!["ok".to_string()]);
    }

    #[tokio::test]
    async fn local_banner_cannot_satisfy_readiness_but_remote_output_can() {
        let scripts = scripts("send: logged-in");
        let hooks = TestHooks;

        // The synthetic connecting banner contains the readiness text, but it
        // is LocalData, so readiness must time out without writing anything.
        let (mut banner_runtime, banner_tap, banner_attempts) = runtime("main", "ready", false);
        feed_post_login_tap(
            &banner_tap,
            &SessionEvent::LocalData(
                b"sshterm: connecting to user@host:22 ...\r\nready\r\n".to_vec(),
            ),
        );
        let error = banner_runtime
            .run_initial_connect(&scripts, &hooks, Duration::from_millis(15))
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(banner_attempts.lock().unwrap().is_empty());

        // Remote Data carrying the same text still satisfies readiness.
        let (mut remote_runtime, remote_tap, remote_attempts) = runtime("main", "ready", false);
        feed_post_login_tap(&remote_tap, &SessionEvent::LocalData(b"banner".to_vec()));
        feed_post_login_tap(&remote_tap, &SessionEvent::Data(b"rea".to_vec()));
        let task = tokio::spawn(async move {
            remote_runtime
                .run_initial_connect(&scripts, &hooks, Duration::from_secs(1))
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            remote_attempts.lock().unwrap().is_empty(),
            "partial remote readiness must not unlock the script"
        );
        feed_post_login_tap(&remote_tap, &SessionEvent::Data(b"dy".to_vec()));
        let report = task.await.unwrap().unwrap().expect("script should run");
        assert_eq!(report.steps.len(), 1);
        assert_eq!(
            *remote_attempts.lock().unwrap(),
            vec!["logged-in\n".to_string()]
        );
    }

    #[tokio::test]
    async fn manual_hooks_without_a_prompt_channel_refuse_questions() {
        let hooks = ManualScriptHooks::default();
        assert!(hooks.confirm("sure?").await.is_err());
        assert!(hooks.secret("pw", "Password").await.is_err());
    }

    #[tokio::test]
    async fn manual_hooks_forward_questions_and_return_the_answers() {
        let (prompts, mut incoming) = futures::channel::mpsc::unbounded();
        let hooks = ManualScriptHooks::default().with_prompts(prompts);
        let answering = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(prompt) = incoming.next().await {
                match prompt {
                    ScriptPrompt::Confirm { prompt, reply } => {
                        seen.push(format!("confirm:{prompt}"));
                        let _ = reply.send(prompt == "go?");
                    }
                    ScriptPrompt::Secret {
                        name,
                        prompt,
                        reply,
                    } => {
                        seen.push(format!("secret:{name}:{prompt}"));
                        let _ = reply.send(if name == "pw" {
                            Some("hunter2".to_string())
                        } else {
                            None
                        });
                    }
                }
            }
            seen
        });
        assert!(hooks.confirm("go?").await.unwrap());
        assert!(!hooks.confirm("stop?").await.unwrap());
        assert_eq!(
            hooks.secret("pw", "Password").await.unwrap().as_deref(),
            Some("hunter2")
        );
        assert_eq!(hooks.secret("other", "x").await.unwrap(), None);
        drop(hooks);
        assert_eq!(
            answering.await.unwrap(),
            [
                "confirm:go?",
                "confirm:stop?",
                "secret:pw:Password",
                "secret:other:x"
            ]
        );
    }

    #[tokio::test]
    async fn a_question_dropped_unanswered_fails_the_hook() {
        let (prompts, mut incoming) = futures::channel::mpsc::unbounded();
        let hooks = ManualScriptHooks::default().with_prompts(prompts);
        let dropper = tokio::spawn(async move {
            while let Some(prompt) = incoming.next().await {
                drop(prompt);
            }
        });
        assert!(hooks.confirm("go?").await.is_err());
        assert!(hooks.secret("pw", "x").await.is_err());
        drop(hooks);
        dropper.await.unwrap();

        // With the receiver gone, sending fails right away.
        let (prompts, incoming) = futures::channel::mpsc::unbounded();
        drop(incoming);
        let hooks = ManualScriptHooks::default().with_prompts(prompts);
        assert!(hooks.confirm("go?").await.is_err());
    }

    #[tokio::test]
    async fn wait_for_reports_closed_when_pattern_never_matches() {
        let tap = PostLoginTap::new();
        tap.close();
        let outcome = tap
            .wait_for(
                &ExpectPattern::Literal("ready".into()),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(outcome, WaitOutcome::Closed);
    }

    #[tokio::test]
    async fn wait_for_outcome_returns_the_output_before_and_the_match() {
        let tap = PostLoginTap::new();
        tap.feed_bytes(b"show version\r\nok\r\nrouter# tail");
        let TapWait::Matched(outcome) = tap
            .wait_for_outcome(
                &ExpectPattern::Regex("# ".into()),
                Duration::from_secs(1),
                Duration::ZERO,
            )
            .await
            .unwrap()
        else {
            panic!("expected a match");
        };
        assert!(outcome.matched && !outcome.truncated);
        assert_eq!(outcome.before, "show version\r\nok\r\nrouter");
        assert_eq!(outcome.matched_text, "# ");
        // Only the text after the match is left for the next wait.
        let TapWait::Matched(next) = tap
            .wait_for_outcome(
                &ExpectPattern::Literal("tail".into()),
                Duration::from_secs(1),
                Duration::ZERO,
            )
            .await
            .unwrap()
        else {
            panic!("expected a second match");
        };
        assert_eq!(next.before, "");
    }

    #[tokio::test]
    async fn wait_for_outcome_with_settle_ignores_a_prompt_that_more_output_follows() {
        let tap = PostLoginTap::new();
        tap.feed_bytes(b"line # comment");
        tap.feed_bytes(b"\nhost");
        let feeder = tap.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            feeder.feed_bytes(b"> ");
        });
        // `[>#] *$` matches only where the output currently ends.
        let TapWait::Matched(outcome) = tap
            .wait_for_outcome(
                &ExpectPattern::Regex("[>#] *$".into()),
                Duration::from_secs(2),
                Duration::from_millis(150),
            )
            .await
            .unwrap()
        else {
            panic!("expected a match");
        };
        assert_eq!(outcome.before, "line # comment\nhost");
        assert_eq!(outcome.matched_text, "> ");
    }

    #[tokio::test]
    async fn wait_for_outcome_settles_on_the_first_match_when_output_goes_quiet() {
        let tap = PostLoginTap::new();
        tap.feed_bytes(b"out\nhost# ");
        let started = std::time::Instant::now();
        let TapWait::Matched(outcome) = tap
            .wait_for_outcome(
                &ExpectPattern::Regex("[>#] *$".into()),
                Duration::from_secs(2),
                Duration::from_millis(100),
            )
            .await
            .unwrap()
        else {
            panic!("expected a match");
        };
        assert!(started.elapsed() >= Duration::from_millis(90));
        assert_eq!(outcome.before, "out\nhost");
    }

    #[tokio::test]
    async fn wait_for_outcome_reports_truncation_of_oversized_output() {
        let tap = PostLoginTap::new();
        tap.feed_bytes("x".repeat(1024 * 1024 + 10).as_bytes());
        tap.feed_bytes(b"\nhost# ");
        let TapWait::Matched(outcome) = tap
            .wait_for_outcome(
                &ExpectPattern::Regex("# $".into()),
                Duration::from_secs(2),
                Duration::ZERO,
            )
            .await
            .unwrap()
        else {
            panic!("expected a match");
        };
        assert!(outcome.truncated);
    }

    #[tokio::test]
    async fn output_hub_fans_out_independently_and_closes_late_subscribers() {
        let hub = super::SessionOutputTap::new();
        let primary = hub.subscribe();
        let manual = hub.subscribe();

        hub.feed_bytes(b"rea");
        hub.feed_bytes(b"dy");
        let pattern = ExpectPattern::Literal("ready".into());
        assert_eq!(
            manual
                .wait_for(&pattern, Duration::from_secs(1))
                .await
                .unwrap(),
            WaitOutcome::Matched
        );
        assert_eq!(
            primary
                .wait_for(&pattern, Duration::from_secs(1))
                .await
                .unwrap(),
            WaitOutcome::Matched,
            "one observer consuming a match must not hide it from another"
        );

        hub.record_error("Permission denied");
        hub.close();
        let late = hub.subscribe();
        assert_eq!(late.close_reason().as_deref(), Some("Permission denied"));
        assert_eq!(
            late.wait_for(&pattern, Duration::from_secs(1))
                .await
                .unwrap(),
            WaitOutcome::Closed
        );
    }

    #[tokio::test]
    async fn manual_runtime_dispatches_steps_in_order_after_expect_match() {
        let scripts = scripts("send: first\nexpect: prompt>\nsend_raw: tail");
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let writer = RecordingWriter {
            attempts: Arc::clone(&attempts),
            fail_all: false,
        };
        let (mut runtime, tap) = super::ManualScriptRuntime::with_writer(Arc::new(writer));

        let task = tokio::spawn(async move { runtime.run(&scripts, &TestHooks).await });
        wait_for_attempts(&attempts, 1).await;
        assert_eq!(*attempts.lock().unwrap(), vec!["first\n".to_string()]);
        tokio::task::yield_now().await;
        assert_eq!(
            attempts.lock().unwrap().len(),
            1,
            "expect must gate later script writes"
        );

        tap.feed_bytes(b"prompt>");
        let report = task.await.unwrap().unwrap();
        assert_eq!(report.steps.len(), 3);
        assert_eq!(
            *attempts.lock().unwrap(),
            vec!["first\n".to_string(), "tail".to_string()]
        );
    }

    #[tokio::test]
    async fn manual_runtime_reports_failures_with_manual_wording() {
        let scripts = scripts("send: first\nsend: second");
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let writer = RecordingWriter {
            attempts: Arc::clone(&attempts),
            fail_all: true,
        };
        let (mut runtime, _tap) = super::ManualScriptRuntime::with_writer(Arc::new(writer));
        let error = runtime.run(&scripts, &TestHooks).await.unwrap_err();
        assert!(error.contains("script failed"), "{error}");
        assert!(
            error.contains("script write failed: write_denied"),
            "{error}"
        );
        assert_eq!(*attempts.lock().unwrap(), vec!["first\n".to_string()]);
    }

    #[tokio::test]
    async fn manual_loader_resolves_stable_id_and_nested_display_name() {
        use sshterm_core::script_store::{ScriptsLibrary, ScriptsState};
        use sshterm_core::vault::ScriptsVault;

        let path = std::env::temp_dir().join(format!(
            "sshterm-pd5-manual-{}.vault",
            sshterm_core::vault::scripts::new_id()
        ));
        let mut vault = ScriptsVault::create(&path, "pw").unwrap();
        vault
            .data
            .save_script(None, None, "Nested", "send_raw: nested", false, 1, None)
            .unwrap();
        let parent_id = vault
            .data
            .save_script(
                None,
                None,
                "Entry",
                "send: entry\nrun: Nested",
                false,
                1,
                None,
            )
            .unwrap();
        vault.save().unwrap();
        let state = ScriptsState(Mutex::new(ScriptsLibrary::Ready {
            vault: Box::new(vault),
            with_master: true,
        }));

        let loaded = super::load_manual_script(&state, &parent_id).unwrap();
        assert_eq!(loaded.script_id, parent_id);
        assert_eq!(loaded.script_name(), "Entry");
        assert!(loaded.library.contains_key("Nested"));
        assert!(!loaded.library.contains_key(&parent_id));

        let attempts = Arc::new(Mutex::new(Vec::new()));
        let writer = RecordingWriter {
            attempts: Arc::clone(&attempts),
            fail_all: false,
        };
        let (mut runtime, _tap) = super::ManualScriptRuntime::with_writer(Arc::new(writer));
        runtime.run(&loaded, &TestHooks).await.unwrap();
        assert_eq!(
            *attempts.lock().unwrap(),
            vec!["entry\n".to_string(), "nested".to_string()]
        );

        let missing = super::load_manual_script(&state, "no-such-id").unwrap_err();
        assert!(
            missing.contains("script not found: no-such-id"),
            "{missing}"
        );
        drop(state);
        let _ = std::fs::remove_file(path);
    }
}
