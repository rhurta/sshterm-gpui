//! sshterm-core: the Tauri-free backend of SSH Term.
//!
//! Vault (Argon2id + ChaCha20Poly1305), connection store and tree, SSH/local
//! sessions over ConPTY, askpass credential handoff, scripts library, config
//! and logging. The GPUI app (and the Tauri app, until it is retired) drive
//! these modules directly.

pub mod askpass;
pub mod config;
pub mod crash;
pub mod highlight;
pub mod local_fs;
pub mod logger;
pub mod paths;
pub mod runner;
pub mod script_store;
pub mod session;
pub mod sftp;
pub mod store;
pub mod transport;
pub mod tunnel;
pub mod vault;
pub mod vault_service;
pub mod workspaces;
