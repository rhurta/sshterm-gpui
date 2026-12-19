//! Application-owned independent SSH tunnel processes.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::askpass::{AskpassCredential, AskpassServer};
use crate::paths;
use crate::store;
use crate::transport::openssh::spawn_tunnel_process;
use crate::transport::{JumpHost, PortForward, SshConfig};
use crate::vault::Vault;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelLifecycle {
    Starting,
    Active,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardLifecycle {
    Starting,
    Active,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct TunnelForwardInfo {
    pub index: usize,
    pub kind: String,
    pub bind: String,
    pub destination: Option<String>,
    pub description: String,
    pub status: ForwardLifecycle,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TunnelInfo {
    pub connection_id: String,
    pub connection_name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub jump_names: Vec<String>,
    pub status: TunnelLifecycle,
    pub forwards: Vec<TunnelForwardInfo>,
    pub error: Option<String>,
    pub started_at: u64,
}

struct TunnelRuntime {
    info: Arc<Mutex<TunnelInfo>>,
    stop_requested: Arc<AtomicBool>,
    stop_completed: Arc<AtomicBool>,
    stop_lock: Arc<Mutex<()>>,
    child: Arc<Mutex<Option<Child>>>,
    askpass: Arc<Mutex<Option<AskpassServer>>>,
}

#[derive(Default)]
pub struct TunnelManager {
    // Prevent concurrent start requests from both passing the existing-entry
    // check and spawning duplicate SSH processes for the same connection.
    start_lock: Mutex<()>,
    entries: Mutex<HashMap<String, Arc<TunnelRuntime>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

const TUNNEL_STDERR_CHANNEL_CAPACITY: usize = 128;
const MAX_TUNNEL_STDERR_LINE_BYTES: usize = 4 * 1024;

// Consume the entire input line while retaining only a bounded prefix. This
// keeps malformed or unexpectedly large stderr lines from growing memory.
fn read_bounded_stderr_line<R: BufRead>(reader: &mut R) -> std::io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut read_any = false;
    loop {
        let (consumed, finished, eof) = {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                (0, false, true)
            } else {
                let newline = available.iter().position(|byte| *byte == b'\n');
                let consumed = newline.map_or(available.len(), |index| index + 1);
                let remaining = MAX_TUNNEL_STDERR_LINE_BYTES.saturating_sub(line.len());
                let retained = consumed.min(remaining);
                line.extend_from_slice(&available[..retained]);
                read_any = true;
                (consumed, newline.is_some(), false)
            }
        };
        if eof {
            break;
        }
        reader.consume(consumed);
        if finished {
            break;
        }
    }
    if !read_any {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

fn prompt_identity(user: &str, host: &str) -> (String, String) {
    (
        user.to_ascii_lowercase(),
        host.trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase(),
    )
}

fn forward_info(index: usize, forward: &PortForward, description: &str) -> TunnelForwardInfo {
    match forward {
        PortForward::Local { bind, destination } => TunnelForwardInfo {
            index,
            kind: "local".into(),
            bind: bind.clone(),
            destination: Some(destination.clone()),
            description: description.to_string(),
            status: ForwardLifecycle::Starting,
            error: None,
        },
        PortForward::Remote { bind, destination } => TunnelForwardInfo {
            index,
            kind: "remote".into(),
            bind: bind.clone(),
            destination: Some(destination.clone()),
            description: description.to_string(),
            status: ForwardLifecycle::Starting,
            error: None,
        },
        PortForward::Dynamic { bind } => TunnelForwardInfo {
            index,
            kind: "dynamic".into(),
            bind: bind.clone(),
            destination: None,
            description: description.to_string(),
            status: ForwardLifecycle::Starting,
            error: None,
        },
    }
}

fn tunnel_is_enabled(tunnel: &crate::vault::Tunnel) -> bool {
    match tunnel {
        crate::vault::Tunnel::Local { enabled, .. }
        | crate::vault::Tunnel::Remote { enabled, .. }
        | crate::vault::Tunnel::Dynamic { enabled, .. } => *enabled,
    }
}

fn tunnel_description(tunnel: &crate::vault::Tunnel) -> &str {
    match tunnel {
        crate::vault::Tunnel::Local { description, .. }
        | crate::vault::Tunnel::Remote { description, .. }
        | crate::vault::Tunnel::Dynamic { description, .. } => description,
    }
}

fn prepare_tunnel(
    vault: &Vault,
    connection_id: &str,
) -> Result<(SshConfig, Vec<AskpassCredential>, TunnelInfo), String> {
    let conn =
        store::find(vault, connection_id).ok_or_else(|| "connection_not_found".to_string())?;
    if !store::valid_address(&conn.user, &conn.host) || conn.port == 0 {
        return Err("bad_address".to_string());
    }
    let forwards = store::resolve_forwards(&conn.tunnels).map_err(str::to_string)?;
    if forwards.is_empty() {
        return Err("tunnel_no_forwards".to_string());
    }
    let hops = store::resolve_jump_chain(&vault.data.connections, connection_id)
        .map_err(str::to_string)?;

    let mut credentials = Vec::new();
    let mut prompt_targets = HashSet::new();
    for hop in &hops {
        if !prompt_targets.insert(prompt_identity(&hop.user, &hop.host)) {
            return Err("jump_ambiguous_credentials".to_string());
        }
        if hop.key_path().is_some() {
            return Err("jump_key_auth_unsupported".to_string());
        }
        if hop.uses_password_auth() && hop.password().is_none() {
            return Err("tunnel_credentials_required".to_string());
        }
        if let Some(password) = hop.password() {
            credentials.push(AskpassCredential {
                user: hop.user.clone(),
                host: hop.host.clone(),
                key_path: None,
                password,
            });
        }
    }
    if !prompt_targets.insert(prompt_identity(&conn.user, &conn.host)) {
        return Err("jump_ambiguous_credentials".to_string());
    }
    if conn.uses_password_auth() && conn.password().is_none() {
        return Err("tunnel_credentials_required".to_string());
    }
    if let Some(password) = conn.password() {
        credentials.push(AskpassCredential {
            user: conn.user.clone(),
            host: conn.host.clone(),
            key_path: conn.key_path(),
            password,
        });
    }

    let cfg = SshConfig {
        program: paths::ssh_program().map_err(str::to_string)?,
        askpass_program: paths::askpass_program(),
        known_hosts: paths::known_hosts_path(),
        host: conn.host.clone(),
        port: conn.port,
        user: conn.user.clone(),
        keepalive_secs: conn.keepalive_secs,
        key_path: conn.key_path().map(PathBuf::from),
        password_auth: conn.uses_password_auth(),
        jump_hosts: hops
            .iter()
            .map(|hop| JumpHost {
                user: hop.user.clone(),
                host: hop.host.clone(),
                port: hop.port,
                password_auth: hop.uses_password_auth(),
            })
            .collect(),
        forwards: forwards.clone(),
    };
    let jump_names = hops.iter().map(|hop| hop.name.clone()).collect();
    let info = TunnelInfo {
        connection_id: conn.id,
        connection_name: conn.name,
        host: conn.host,
        port: conn.port,
        user: conn.user,
        jump_names,
        status: TunnelLifecycle::Starting,
        forwards: conn
            .tunnels
            .iter()
            .enumerate()
            .filter(|(_, tunnel)| tunnel_is_enabled(tunnel))
            .zip(forwards.iter())
            .map(|((index, tunnel), forward)| {
                forward_info(index, forward, tunnel_description(tunnel))
            })
            .collect(),
        error: None,
        started_at: now_seconds(),
    };
    Ok((cfg, credentials, info))
}

#[cfg(windows)]
fn terminate_process_tree(child: &mut Child) {
    use std::os::windows::process::CommandExt;
    let taskkill = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("taskkill.exe"))
        .unwrap_or_else(|| PathBuf::from("taskkill.exe"));
    let _ = Command::new(taskkill)
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(windows))]
fn terminate_process_tree(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn set_failed(info: &Arc<Mutex<TunnelInfo>>, message: String) {
    let mut current = lock(info);
    current.status = TunnelLifecycle::Failed;
    current.error = Some(message.clone());
    for forward in &mut current.forwards {
        forward.status = ForwardLifecycle::Failed;
        forward.error = Some(message.clone());
    }
}

fn set_stopped(info: &Arc<Mutex<TunnelInfo>>) {
    let mut current = lock(info);
    current.status = TunnelLifecycle::Stopped;
    current.error = None;
    for forward in &mut current.forwards {
        forward.status = ForwardLifecycle::Stopped;
        forward.error = None;
    }
}

fn monitor_process(
    info: Arc<Mutex<TunnelInfo>>,
    child: Arc<Mutex<Option<Child>>>,
    stop_requested: Arc<AtomicBool>,
    stop_completed: Arc<AtomicBool>,
    stop_lock: Arc<Mutex<()>>,
    askpass: Arc<Mutex<Option<AskpassServer>>>,
    stderr: Option<ChildStderr>,
    config_file: Option<PathBuf>,
) {
    let (sender, receiver) =
        std::sync::mpsc::sync_channel::<String>(TUNNEL_STDERR_CHANNEL_CAPACITY);
    let _stderr_thread = stderr.map(|stderr| {
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            loop {
                match read_bounded_stderr_line(&mut reader) {
                    Ok(Some(line)) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        })
    });
    'monitor: loop {
        for line in receiver.try_iter() {
            let lower = line.to_ascii_lowercase();
            if lower.contains("local forwarding listening on")
                || lower.contains("remote forward success for")
                || lower.contains("authenticated to ")
            {
                let mut current = lock(&info);
                if matches!(current.status, TunnelLifecycle::Starting) {
                    current.status = TunnelLifecycle::Active;
                }
                for forward in &mut current.forwards {
                    if forward.status == ForwardLifecycle::Starting {
                        forward.status = ForwardLifecycle::Active;
                    }
                }
            }
            let failure = [
                "could not request local forwarding",
                "remote port forwarding failed",
                "cannot listen to port",
                "address already in use",
                "permission denied",
                "host key verification failed",
                "remote host identification has changed",
                "connection refused",
                "no route to host",
            ]
            .iter()
            .any(|pattern| lower.contains(pattern));
            if failure {
                // Serialize terminal state changes with an explicit stop. If
                // stop won the race, preserve its Stopped result instead of
                // publishing a late diagnostic as Failed.
                let _stop_guard = lock(&stop_lock);
                if stop_requested.load(Ordering::Acquire) {
                    set_stopped(&info);
                } else {
                    set_failed(&info, line.trim().chars().take(500).collect());
                    // A fatal SSH diagnostic leaves this process unusable.
                    // Reap it before allowing a subsequent start to replace it.
                    if let Some(mut process) = lock(&child).take() {
                        terminate_process_tree(&mut process);
                    }
                }
                lock(&askpass).take();
                if let Some(path) = config_file {
                    let _ = std::fs::remove_file(path);
                }
                break 'monitor;
            }
        }
        let exit = {
            let mut child = lock(&child);
            match child.as_mut() {
                Some(process) => process.try_wait().map(|status| status.map(Some)),
                None if stop_requested.load(Ordering::Acquire)
                    && stop_completed.load(Ordering::Acquire) =>
                {
                    Ok(Some(None))
                }
                None => Ok(None),
            }
        };
        match exit {
            Ok(Some(status)) => {
                let _stop_guard = lock(&stop_lock);
                if stop_requested.load(Ordering::Acquire) {
                    set_stopped(&info);
                } else if !matches!(lock(&info).status, TunnelLifecycle::Failed) {
                    set_failed(
                        &info,
                        match status {
                            Some(status) => {
                                format!(
                                    "ssh_tunnel_exited: OpenSSH exited unexpectedly ({status:?})."
                                )
                            }
                            None => "ssh_tunnel_exited: OpenSSH stopped unexpectedly.".into(),
                        },
                    );
                }
                lock(&child).take();
                lock(&askpass).take();
                if let Some(path) = config_file {
                    let _ = std::fs::remove_file(path);
                }
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(error) => {
                let _stop_guard = lock(&stop_lock);
                if stop_requested.load(Ordering::Acquire) {
                    set_stopped(&info);
                } else {
                    set_failed(&info, format!("tunnel_process_monitor: {error}"));
                    if let Some(mut process) = lock(&child).take() {
                        terminate_process_tree(&mut process);
                    }
                }
                lock(&askpass).take();
                if let Some(path) = config_file {
                    let _ = std::fs::remove_file(path);
                }
                break;
            }
        }
    }
}

impl TunnelManager {
    pub fn list(&self) -> Vec<TunnelInfo> {
        let entries = lock(&self.entries);
        let mut out = entries
            .values()
            .map(|runtime| lock(&runtime.info).clone())
            .collect::<Vec<_>>();
        out.sort_by(|left, right| left.connection_name.cmp(&right.connection_name));
        out
    }

    pub fn start(&self, vault: &Vault, connection_id: &str) -> Result<TunnelInfo, String> {
        // Serialize starts so two callers cannot both observe an absent entry
        // and launch duplicate processes for the same connection.
        let _start_guard = lock(&self.start_lock);
        if let Some(runtime) = lock(&self.entries).get(connection_id) {
            if matches!(
                lock(&runtime.info).status,
                TunnelLifecycle::Starting | TunnelLifecycle::Active | TunnelLifecycle::Stopping
            ) {
                return Ok(lock(&runtime.info).clone());
            }
        }
        let (cfg, credentials, info) = prepare_tunnel(vault, connection_id)?;
        let askpass = if credentials.is_empty() {
            None
        } else {
            Some(AskpassServer::start(credentials).map_err(str::to_string)?)
        };
        let (mut child, config_file) = spawn_tunnel_process(&cfg, askpass.as_ref())
            .map_err(|error| format!("{}: {}", error.code, error.detail))?;
        let stderr = child.stderr.take();
        let runtime = Arc::new(TunnelRuntime {
            info: Arc::new(Mutex::new(info.clone())),
            stop_requested: Arc::new(AtomicBool::new(false)),
            stop_completed: Arc::new(AtomicBool::new(false)),
            stop_lock: Arc::new(Mutex::new(())),
            child: Arc::new(Mutex::new(Some(child))),
            askpass: Arc::new(Mutex::new(askpass)),
        });
        lock(&self.entries).insert(connection_id.to_string(), Arc::clone(&runtime));

        let monitor_info = Arc::clone(&runtime.info);
        let monitor_child = Arc::clone(&runtime.child);
        let monitor_stop = Arc::clone(&runtime.stop_requested);
        let monitor_stop_completed = Arc::clone(&runtime.stop_completed);
        let monitor_stop_lock = Arc::clone(&runtime.stop_lock);
        let monitor_askpass = Arc::clone(&runtime.askpass);
        thread::spawn(move || {
            monitor_process(
                monitor_info,
                monitor_child,
                monitor_stop,
                monitor_stop_completed,
                monitor_stop_lock,
                monitor_askpass,
                stderr,
                config_file,
            )
        });
        Ok(info)
    }

    pub fn stop(&self, connection_id: &str) -> Result<(), String> {
        // Serialize stop with start so a restart cannot replace the runtime
        // after this request has selected it but before termination completes.
        let _start_guard = lock(&self.start_lock);
        self.stop_runtime(connection_id)
    }

    fn stop_runtime(&self, connection_id: &str) -> Result<(), String> {
        let runtime = lock(&self.entries)
            .get(connection_id)
            .cloned()
            .ok_or_else(|| "tunnel_not_running".to_string())?;
        // Only one caller may own process termination and publish completion.
        let _stop_guard = lock(&runtime.stop_lock);
        runtime.stop_requested.store(true, Ordering::Release);
        {
            let mut info = lock(&runtime.info);
            if matches!(
                info.status,
                TunnelLifecycle::Starting | TunnelLifecycle::Active
            ) {
                info.status = TunnelLifecycle::Stopping;
                for forward in &mut info.forwards {
                    if matches!(
                        forward.status,
                        ForwardLifecycle::Starting | ForwardLifecycle::Active
                    ) {
                        forward.status = ForwardLifecycle::Stopping;
                    }
                }
            }
        }
        if let Some(mut child) = lock(&runtime.child).take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => terminate_process_tree(&mut child),
            }
        }
        runtime.stop_completed.store(true, Ordering::Release);
        lock(&runtime.askpass).take();
        Ok(())
    }

    pub fn stop_all(&self) -> Result<(), String> {
        // Wait for any in-flight start to publish its runtime, then prevent new
        // starts until every currently tracked tunnel has been stopped.
        let _start_guard = lock(&self.start_lock);
        let ids = lock(&self.entries).keys().cloned().collect::<Vec<_>>();
        let mut first_error = None;
        for id in ids {
            if let Err(error) = self.stop_runtime(&id) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub fn close_all(&self) {
        let _ = self.stop_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_reader_caps_lines_and_consumes_the_remainder() {
        let input = format!(
            "{}\nnext line\n",
            "x".repeat(MAX_TUNNEL_STDERR_LINE_BYTES * 3)
        );
        let mut reader = std::io::Cursor::new(input.into_bytes());

        let first = read_bounded_stderr_line(&mut reader).unwrap().unwrap();
        assert_eq!(first.len(), MAX_TUNNEL_STDERR_LINE_BYTES);
        assert_eq!(
            read_bounded_stderr_line(&mut reader).unwrap().as_deref(),
            Some("next line")
        );
        assert_eq!(read_bounded_stderr_line(&mut reader).unwrap(), None);
    }

    #[test]
    fn monitor_finishes_stop_after_the_child_is_taken() {
        let info = Arc::new(Mutex::new(TunnelInfo {
            connection_id: "db".into(),
            connection_name: "Database".into(),
            host: "db.example".into(),
            port: 22,
            user: "admin".into(),
            jump_names: Vec::new(),
            status: TunnelLifecycle::Stopping,
            forwards: vec![TunnelForwardInfo {
                index: 0,
                kind: "local".into(),
                bind: "127.0.0.1:15432".into(),
                destination: Some("db:5432".into()),
                description: "Database access".into(),
                status: ForwardLifecycle::Stopping,
                error: None,
            }],
            error: None,
            started_at: 0,
        }));
        monitor_process(
            Arc::clone(&info),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(None)),
            None,
            None,
        );

        let stopped = lock(&info);
        assert_eq!(stopped.status, TunnelLifecycle::Stopped);
        assert_eq!(stopped.forwards[0].status, ForwardLifecycle::Stopped);
    }
}
