//! Transport layer (M2).
//!
//! The session code only knows this trait. In M2 there is one implementation
//! (`openssh` over ConPTY); in M10 `russh` will be added without touching the
//! interface.

pub mod openssh;

use std::path::PathBuf;

use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::mpsc::Receiver;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

/// Maximum queued PTY output: 64 chunks × 8 KiB = 512 KiB per transport.
pub const OUTPUT_CHANNEL_CAPACITY: usize = 64;
pub type OutputReceiver = Receiver<Vec<u8>>;

/// A local interactive shell launched inside the same ConPTY used by SSH.
#[derive(Debug, Clone)]
pub struct LocalShellConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug)]
pub struct TransportError {
    /// Short, stable code; the frontend translates it.
    pub code: &'static str,
    pub detail: String,
}

impl TransportError {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// One saved connection used as a ProxyJump hop. No credentials are passed
/// to the process arguments; authentication is selected by the askpass prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JumpHost {
    pub user: String,
    pub host: String,
    pub port: u16,
    /// The hop's saved connection uses password authentication. The generated
    /// ssh config then stops ssh from offering agent keys to that hop first,
    /// which could exhaust the server's MaxAuthTries before the password.
    pub password_auth: bool,
}

impl JumpHost {
    /// OpenSSH ProxyJump syntax: [user@]host[:port]. Bracket IPv6 literals so
    /// their colons cannot be mistaken for the port separator.
    pub fn proxy_spec(&self) -> String {
        let host = if self.host.contains(':')
            && !(self.host.starts_with('[') && self.host.ends_with(']'))
        {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{}@{}:{}", self.user, host, self.port)
    }
}

/// A saved TCP port forward supplied to OpenSSH as a single argv value.
/// Credentials and user-controlled text are never interpolated into a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortForward {
    Local {
        bind: String,
        destination: String,
    },
    Remote {
        bind: String,
        destination: String,
    },
    /// Dynamic SOCKS proxy (`-D`): listens locally, no fixed destination.
    Dynamic {
        bind: String,
    },
}

impl PortForward {
    pub fn option(&self) -> &'static str {
        match self {
            Self::Local { .. } => "-L",
            Self::Remote { .. } => "-R",
            Self::Dynamic { .. } => "-D",
        }
    }

    pub fn argument(&self) -> String {
        match self {
            Self::Local { bind, destination } | Self::Remote { bind, destination } => {
                format!("{bind}:{destination}")
            }
            Self::Dynamic { bind } => bind.clone(),
        }
    }
}

/// Everything an engine needs to open the connection. Contains no secrets:
/// the password travels via the askpass pipe, not through here.
#[derive(Debug, Clone)]
pub struct SshConfig {
    pub program: PathBuf,
    pub askpass_program: PathBuf,
    pub known_hosts: PathBuf,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub keepalive_secs: u32,
    /// Optional private key file (M4, `auth.type = key`). Only the path is
    /// stored in the vault; the file itself is read in place by ssh.exe.
    pub key_path: Option<PathBuf>,
    /// True when the destination uses a saved login password rather than a key or agent.
    pub password_auth: bool,
    /// Ordered ProxyJump chain, outermost hop first.
    pub jump_hosts: Vec<JumpHost>,
    /// Local (-L), remote (-R) and dynamic (-D) forwards for this SSH process.
    pub forwards: Vec<PortForward>,
}

#[async_trait]
pub trait Transport: Send {
    async fn open(&mut self, cfg: &SshConfig, size: PtySize) -> Result<(), TransportError>;
    async fn open_local(
        &mut self,
        _cfg: &LocalShellConfig,
        _size: PtySize,
    ) -> Result<(), TransportError> {
        Err(TransportError::new(
            "local_shell_unsupported",
            "local shells are not supported by this transport",
        ))
    }
    async fn write(&mut self, data: &[u8]) -> Result<(), TransportError>;
    async fn resize(&mut self, size: PtySize) -> Result<(), TransportError>;
    async fn close(&mut self) -> Result<(), TransportError>;
    /// The receiver cannot be cloned, so it is handed out once via `&mut self`
    /// (the plan showed `&self`; adjusted to the actual channel used).
    fn output(&mut self) -> Option<OutputReceiver>;
}
