//! SSH and local-shell sessions.
//!
//! Each session owns a `Transport`. PTY bytes are published on a per-session
//! channel as raw `Vec<u8>` (no base64: there is no JSON bridge anymore);
//! an empty chunk from the transport is the EOF sentinel, after which
//! `SessionEvent::Closed` is sent.

use std::collections::HashMap;
use std::sync::Arc;

use rand::{RngCore, rngs::OsRng};
use tokio::sync::{Mutex, mpsc};

use crate::askpass::{AskpassCredential, AskpassServer};
use crate::config::Config;
use crate::logger::{DebugEvent, SessionLogger, append_debug_event};
use crate::paths;
use crate::store;
use crate::transport::{
    JumpHost, LocalShellConfig, PtySize, SshConfig, Transport, openssh::OpenSshTransport,
};
use crate::vault::Vault;

#[derive(Default)]
pub struct SessionManager {
    transports: Mutex<HashMap<String, Box<dyn Transport>>>,
    loggers: Mutex<HashMap<String, Arc<Mutex<SessionLogger>>>>,
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        // On app exit, each Transport kills its ssh.exe in its Drop.
        self.transports.get_mut().clear();
    }
}

/// What the owner of a session receives. `Data` is remote terminal output;
/// `LocalData` is locally generated status/banner text that is displayed in
/// the terminal but is not remote output (post-login readiness ignores it);
/// `Error` is a diagnostic for the pane status; `Closed` ends the session.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Data(Vec<u8>),
    LocalData(Vec<u8>),
    Error(String),
    Closed,
}

/// Bound queued terminal output to 64 PTY chunks per session.
pub const SESSION_CHANNEL_CAPACITY: usize = 64;
/// Keep repeated or adversarial SSH diagnostic output from growing per-session state forever.
const MAX_SSH_DIAGNOSTICS_PER_SESSION: usize = 32;
pub type SessionReceiver = mpsc::Receiver<SessionEvent>;

/// Returns a useful SSH diagnostic line for connection, jump-host, or
/// forwarding setup failures. PTY output is still sent unchanged to the
/// terminal; this second channel makes early failures visible in the pane.
fn should_emit_ssh_diagnostic(seen: &mut std::collections::HashSet<String>, message: &str) -> bool {
    let key = message.to_ascii_lowercase();
    if seen.contains(&key) || seen.len() >= MAX_SSH_DIAGNOSTICS_PER_SESSION {
        return false;
    }
    seen.insert(key)
}

pub fn ssh_failure_message(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let patterns = [
        "stdio forwarding failed",
        "could not request local forwarding",
        "remote port forwarding failed",
        "channel_setup_fwd_listener_tcpip",
        "cannot listen to port",
        "address already in use",
        "open failed: administratively prohibited",
        "connect failed",
        "could not resolve hostname",
        "connection timed out",
        "operation timed out",
        "connection refused",
        "no route to host",
        "permission denied",
        "connection closed by",
        "host key verification failed",
        "remote host identification has changed",
        "failed to add the host to the list of known hosts",
        "could not add host to known hosts",
    ];
    if patterns.iter().any(|pattern| lower.contains(pattern)) {
        let message = line
            .chars()
            .filter(|ch| !ch.is_control())
            .take(500)
            .collect::<String>();
        let message = message.trim().to_string();
        if !message.is_empty() {
            return Some(message);
        }
    }
    None
}

fn new_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Normalize the same identity representation used by the askpass prompt
/// matcher, which omits IPv6 brackets and does not include the port.
fn prompt_identity(user: &str, host: &str) -> (String, String) {
    (
        user.to_ascii_lowercase(),
        host.trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase(),
    )
}

/// Appends one diagnostic line to logs/sshterm.log next to the executable.
/// Only metadata and byte counts are recorded, never terminal contents or
/// credentials. Failures to write are ignored: logging must not break a session.
fn log_line(message: &str) {
    use std::io::Write as _;
    let dir = paths::logs_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("sshterm.log"))
    {
        let _ = writeln!(f, "{secs} {message}");
    }
}

fn log_debug_event(event: DebugEvent) {
    if let Err(error) = append_debug_event(event) {
        log_line(&format!("debug log write failed: {error}"));
    }
}

/// Everything `open` reads from the vault, gathered up front so the caller
/// only holds the vault lock for a pure read. The vault key is never cloned,
/// so the async spawn cannot borrow the vault itself.
pub struct PreparedSession {
    cfg: SshConfig,
    credentials: Vec<AskpassCredential>,
    name: String,
    jump_names: Vec<String>,
    disable_session_logging: bool,
}

/// Validates the connection and resolves jump chain, forwards and askpass
/// credentials. Pure: no I/O beyond locating the ssh program.
pub fn prepare(vault: &Vault, conn_id: &str) -> Result<PreparedSession, String> {
    let conn = store::find(vault, conn_id).ok_or_else(|| "connection_not_found".to_string())?;
    // Connections saved by older versions were not validated on write.
    if !store::valid_address(&conn.user, &conn.host) || conn.port == 0 {
        return Err("bad_address".to_string());
    }
    let hops =
        store::resolve_jump_chain(&vault.data.connections, conn_id).map_err(str::to_string)?;
    let forwards = store::resolve_forwards(&conn.tunnels).map_err(str::to_string)?;

    let mut credentials = Vec::new();
    let mut prompt_targets = std::collections::HashSet::new();
    for hop in &hops {
        // Prompts omit the SSH port, so even agent-authenticated hops must
        // have distinct user@host identities from every other route member.
        let key = prompt_identity(&hop.user, &hop.host);
        if !prompt_targets.insert(key) {
            return Err("jump_ambiguous_credentials".to_string());
        }
        // ProxyJump does not accept a separate -i value per hop. Password
        // and agent authentication work; a saved per-hop key path will be
        // supported when the native transport can configure each hop.
        if hop.key_path().is_some() {
            return Err("jump_key_auth_unsupported".to_string());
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
    let target_key = prompt_identity(&conn.user, &conn.host);
    if !prompt_targets.insert(target_key) {
        return Err("jump_ambiguous_credentials".to_string());
    }
    if let Some(password) = conn.password() {
        credentials.push(AskpassCredential {
            user: conn.user.clone(),
            host: conn.host.clone(),
            key_path: conn.key_path(),
            password,
        });
    }

    let program = paths::ssh_program().map_err(|e| e.to_string())?;
    let cfg = SshConfig {
        program,
        askpass_program: paths::askpass_program(),
        known_hosts: paths::known_hosts_path(),
        host: conn.host.clone(),
        port: conn.port,
        user: conn.user.clone(),
        keepalive_secs: conn.keepalive_secs,
        key_path: conn.key_path().map(std::path::PathBuf::from),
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
        forwards,
    };
    let jump_names = hops.iter().map(|hop| hop.name.clone()).collect::<Vec<_>>();
    Ok(PreparedSession {
        cfg,
        credentials,
        name: conn.name.clone(),
        jump_names,
        disable_session_logging: conn.disable_session_logging,
    })
}

impl SessionManager {
    /// Opens a connection saved in the vault. The password is never shown on
    /// the command line: it is delivered via askpass. Returns the session id
    /// and the channel its output arrives on.
    pub async fn open(
        &self,
        vault: &Vault,
        conn_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(String, SessionReceiver), String> {
        let prepared = prepare(vault, conn_id)?;
        self.open_prepared(prepared, cols, rows).await
    }

    /// Spawns ssh for an already-prepared connection. Runs on the tokio
    /// runtime without holding any vault lock.
    pub async fn open_prepared(
        &self,
        prepared: PreparedSession,
        cols: u16,
        rows: u16,
    ) -> Result<(String, SessionReceiver), String> {
        let PreparedSession {
            cfg,
            credentials,
            name,
            jump_names,
            disable_session_logging,
        } = prepared;
        let has_password = !credentials.is_empty();
        let askpass = if credentials.is_empty() {
            None
        } else {
            Some(AskpassServer::start(credentials).map_err(|e| e.to_string())?)
        };

        let id = new_id();

        let mut transport = OpenSshTransport::new(askpass);
        transport
            .open(&cfg, PtySize { cols, rows })
            .await
            .map_err(|e| format!("{}: {}", e.code, e.detail))?;
        let mut rx = transport.output().ok_or_else(|| "no_output".to_string())?;

        // Per-session log file, created only once ssh has really started so a
        // failed start leaves no empty file behind. In the default mode the text
        // comes from the UI (`log_append`); the PTY bytes are only written in
        // `raw` mode. Typed input and passwords are never logged.
        let mut app_cfg = Config::load(&paths::config_path());
        app_cfg.log_output &= !disable_session_logging;
        let logger = Arc::new(Mutex::new(SessionLogger::open(
            &name, &cfg.host, &cfg.user, &app_cfg,
        )));
        self.loggers
            .lock()
            .await
            .insert(id.clone(), Arc::clone(&logger));
        self.transports
            .lock()
            .await
            .insert(id.clone(), Box::new(transport));
        log_debug_event(DebugEvent::SessionStarted { local: false });

        log_line(&format!(
            "open id={id} host={} port={} user={} via={} program={} askpass={has_password}",
            cfg.host,
            cfg.port,
            cfg.user,
            jump_names.join(","),
            cfg.program.display()
        ));

        let (tx, session_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);

        // Immediate feedback in the terminal, even before ssh.exe emits anything.
        let route = if jump_names.is_empty() {
            String::new()
        } else {
            format!(" via {}", jump_names.join(" → "))
        };
        let banner = format!(
            "sshterm: connecting{} to {}@{}:{} ...\r\n",
            route, cfg.user, cfg.host, cfg.port
        );
        let _ = tx.send(SessionEvent::LocalData(banner.into_bytes())).await;

        let event_id = id.clone();
        tokio::spawn(async move {
            let mut chunks = 0u64;
            let mut total = 0u64;
            let mut diagnostic_buffer = String::new();
            let mut emitted_errors = std::collections::HashSet::new();
            while let Some(bytes) = rx.recv().await {
                // Empty chunk = EOF sentinel from the transport's child watchdog.
                // ConPTY does not always close the output pipe when ssh.exe exits.
                if bytes.is_empty() {
                    if let Some(message) = ssh_failure_message(&diagnostic_buffer) {
                        if should_emit_ssh_diagnostic(&mut emitted_errors, &message) {
                            let _ = tx.send(SessionEvent::Error(message)).await;
                        }
                    }
                    log_line(&format!(
                        "ssh exited id={event_id} chunks={chunks} bytes={total}"
                    ));
                    break;
                }
                diagnostic_buffer.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(newline) = diagnostic_buffer.find('\n') {
                    let line = diagnostic_buffer.drain(..=newline).collect::<String>();
                    if let Some(message) = ssh_failure_message(line.trim()) {
                        if should_emit_ssh_diagnostic(&mut emitted_errors, &message) {
                            let _ = tx.send(SessionEvent::Error(message)).await;
                        }
                    }
                }
                // Keep partial output bounded while retaining incomplete final lines.
                if diagnostic_buffer.len() > 4096 {
                    let keep_from = diagnostic_buffer.len().saturating_sub(2048);
                    let boundary = diagnostic_buffer
                        .char_indices()
                        .find(|(index, _)| *index >= keep_from)
                        .map(|(index, _)| index)
                        .unwrap_or(0);
                    diagnostic_buffer.drain(..boundary);
                }
                chunks += 1;
                total += bytes.len() as u64;
                if chunks <= 3 {
                    log_line(&format!(
                        "data id={event_id} chunk={chunks} bytes={}",
                        bytes.len()
                    ));
                }
                logger.lock().await.write_raw(&bytes);
                if tx.send(SessionEvent::Data(bytes)).await.is_err() {
                    log_line(&format!("receiver dropped id={event_id}"));
                    break;
                }
            }
            log_line(&format!(
                "reader ended id={event_id} chunks={chunks} bytes={total}"
            ));
            log_debug_event(DebugEvent::SessionEnded { local: false });
            let _ = tx.send(SessionEvent::Closed).await;
        });

        Ok((id, session_rx))
    }

    /// Opens PowerShell or WSL in a normal workspace terminal tab.
    pub async fn open_local(
        &self,
        shell: &str,
        distro: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<(String, SessionReceiver), String> {
        #[cfg(windows)]
        let (config, name) = {
            let (program, args, name) = match shell {
                "powershell" => {
                    let path_dirs = std::env::var_os("PATH").unwrap_or_default();
                    let pwsh = std::env::split_paths(&path_dirs)
                        .map(|dir| dir.join("pwsh.exe"))
                        .find(|path| path.is_file());
                    let powershell = std::env::split_paths(&path_dirs)
                        .map(|dir| dir.join("powershell.exe"))
                        .find(|path| path.is_file());
                    let program = pwsh
                        .or(powershell)
                        .unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
                    let name = if program
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .eq_ignore_ascii_case("pwsh")
                    {
                        "PowerShell 7"
                    } else {
                        "Windows PowerShell"
                    };
                    (program, vec!["-NoLogo".to_string()], name.to_string())
                }
                "wsl" => {
                    let mut args = Vec::new();
                    let selected = distro.map(str::trim).filter(|s| !s.is_empty());
                    if let Some(name) = selected {
                        if name.chars().any(|ch| ch.is_control()) {
                            return Err("wsl_bad_distro".into());
                        }
                        args.push("--distribution".to_string());
                        args.push(name.to_string());
                    }
                    let label = selected
                        .map(|name| format!("WSL · {name}"))
                        .unwrap_or_else(|| "WSL".into());
                    (std::path::PathBuf::from("wsl.exe"), args, label)
                }
                _ => return Err("local_shell_unknown".into()),
            };
            (
                LocalShellConfig {
                    program,
                    args,
                    cwd: None,
                },
                name,
            )
        };
        #[cfg(not(windows))]
        let (config, name): (LocalShellConfig, String) = {
            let _ = (shell, distro, cols, rows);
            return Err("local_terminals_windows_only".into());
        };

        let id = new_id();
        let mut transport = OpenSshTransport::new(None);
        transport
            .open_local(&config, PtySize { cols, rows })
            .await
            .map_err(|e| format!("{}: {}", e.code, e.detail))?;
        let mut rx = transport.output().ok_or_else(|| "no_output".to_string())?;
        let app_cfg = Config::load(&paths::config_path());
        let logger = Arc::new(Mutex::new(SessionLogger::open(
            &name, "local", &name, &app_cfg,
        )));
        self.loggers
            .lock()
            .await
            .insert(id.clone(), Arc::clone(&logger));
        self.transports
            .lock()
            .await
            .insert(id.clone(), Box::new(transport));
        log_debug_event(DebugEvent::SessionStarted { local: true });

        let (tx, session_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
        let banner = format!("sshterm: starting {name} ...\r\n");
        let _ = tx.send(SessionEvent::LocalData(banner.into_bytes())).await;
        let event_id = id.clone();
        tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                if bytes.is_empty() {
                    break;
                }
                logger.lock().await.write_raw(&bytes);
                if tx.send(SessionEvent::Data(bytes)).await.is_err() {
                    break;
                }
            }
            log_debug_event(DebugEvent::SessionEnded { local: true });
            let _ = tx.send(SessionEvent::Closed).await;
            log_line(&format!("local reader ended id={event_id}"));
        });
        Ok((id, session_rx))
    }

    pub async fn write(&self, id: &str, bytes: &[u8]) -> Result<(), String> {
        let mut sessions = self.transports.lock().await;
        let transport = sessions
            .get_mut(id)
            .ok_or_else(|| "session_not_found".to_string())?;
        transport.write(bytes).await.map_err(|e| e.code.to_string())
    }

    pub async fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<(), String> {
        let mut sessions = self.transports.lock().await;
        let transport = sessions
            .get_mut(id)
            .ok_or_else(|| "session_not_found".to_string())?;
        log_debug_event(DebugEvent::TerminalResizeRequested { cols, rows });
        let result = transport
            .resize(PtySize { cols, rows })
            .await
            .map_err(|e| e.code.to_string());
        drop(sessions);
        log_debug_event(if result.is_ok() {
            DebugEvent::TerminalResizeCompleted { cols, rows }
        } else {
            DebugEvent::TerminalResizeFailed { cols, rows }
        });
        result
    }

    pub async fn close(&self, id: &str) -> Result<(), String> {
        // Remove under the map lock, but perform transport shutdown after
        // releasing it. A slow close must not stall writes/resizes for other tabs.
        let transport = self.transports.lock().await.remove(id);
        if let Some(mut transport) = transport {
            transport.close().await.map_err(|e| e.code.to_string())?;
        }
        // The logger stays registered: the terminal sends the last lines of the
        // screen after the session ends, and then calls `log_close`.
        Ok(())
    }

    /// When the vault is locked the UI goes away: sessions must be closed so no
    /// ssh.exe processes are left running without a window to control them.
    pub async fn close_all(&self) -> Result<(), String> {
        // Drain all transports atomically, then shut them down without holding
        // the shared map lock across awaits.
        let transports = self
            .transports
            .lock()
            .await
            .drain()
            .map(|(_, transport)| transport)
            .collect::<Vec<_>>();
        for mut transport in transports {
            let _ = transport.close().await;
        }
        Ok(())
    }

    /// Appends plain text that the terminal built from its screen. Ignored in
    /// `raw` mode or when logging is off.
    pub async fn log_append(&self, id: &str, text: &str) {
        let logger = self.loggers.lock().await.get(id).cloned();
        if let Some(logger) = logger {
            logger.lock().await.write_text(text);
        }
    }

    /// Writes the closing line of the log and releases the file.
    pub async fn log_close(&self, id: &str) {
        let logger = self.loggers.lock().await.remove(id);
        if let Some(logger) = logger {
            logger.lock().await.finish();
        }
    }
}

/// Lists installed WSL distributions. WSL may emit UTF-16LE when stdout is piped,
/// so accept both UTF-16LE and UTF-8 output.
pub fn wsl_distros() -> Result<Vec<String>, String> {
    #[cfg(windows)]
    {
        let output = std::process::Command::new("wsl.exe")
            .args(["--list", "--quiet"])
            .output()
            .map_err(|e| format!("wsl_unavailable: {e}"))?;
        if !output.status.success() {
            return Err("wsl_list_failed".into());
        }
        let bytes = output.stdout;
        let text = if bytes.len() >= 2
            && bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count() > bytes.len() / 8
        {
            let words = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
            String::from_utf16_lossy(&words.collect::<Vec<_>>())
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let distros = text
            .lines()
            .map(|line| {
                line.trim()
                    .trim_matches('\0')
                    .trim_start_matches('\u{feff}')
                    .to_string()
            })
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        if distros.is_empty() {
            return Err("wsl_no_distros".into());
        }
        Ok(distros)
    }
    #[cfg(not(windows))]
    {
        Err("local_terminals_windows_only".into())
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_SSH_DIAGNOSTICS_PER_SESSION, should_emit_ssh_diagnostic, ssh_failure_message};

    #[test]
    fn recognizes_jump_host_connection_failures() {
        let line = "stdio forwarding failed";
        assert_eq!(ssh_failure_message(line).as_deref(), Some(line));
        assert!(
            ssh_failure_message("ssh: connect to host bastion port 22: Connection timed out")
                .is_some()
        );
    }

    #[test]
    fn recognizes_local_and_reverse_forward_failures() {
        assert!(ssh_failure_message("bind: Address already in use").is_some());
        assert!(
            ssh_failure_message("Warning: remote port forwarding failed for listen port 18080")
                .is_some()
        );
        assert!(ssh_failure_message("Could not request local forwarding.").is_some());
        assert!(ssh_failure_message("Failed to add the host to the list of known hosts").is_some());
    }

    #[test]
    fn bounds_unique_ssh_diagnostics_per_session() {
        let mut seen = std::collections::HashSet::new();
        assert!(should_emit_ssh_diagnostic(&mut seen, "Connection refused"));
        assert!(!should_emit_ssh_diagnostic(&mut seen, "connection refused"));

        for index in 1..MAX_SSH_DIAGNOSTICS_PER_SESSION {
            assert!(should_emit_ssh_diagnostic(
                &mut seen,
                &format!("Connection refused {index}"),
            ));
        }
        assert_eq!(seen.len(), MAX_SSH_DIAGNOSTICS_PER_SESSION);
        assert!(!should_emit_ssh_diagnostic(&mut seen, "A new diagnostic"));
        assert_eq!(seen.len(), MAX_SSH_DIAGNOSTICS_PER_SESSION);
    }

    #[test]
    fn ignores_non_error_terminal_output() {
        assert!(ssh_failure_message("Welcome to Ubuntu 24.04").is_none());
        assert!(ssh_failure_message("Last login: Mon Nov 16 09:00:00").is_none());
    }
}
