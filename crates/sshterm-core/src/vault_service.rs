//! Vault lifecycle: create, unlock, lock, change password.
//!
//! The open vault lives in a `Mutex<Option<Vault>>`; locking drops it (the key
//! is cleared from memory on drop). The scripts library opens with the same
//! master password in the same background task.

use std::sync::{Mutex, MutexGuard};

use crate::paths;
use crate::script_store::{self, ScriptsLibrary, ScriptsState};
use crate::store;
use crate::vault::{Vault, VaultError};

#[derive(Default)]
pub struct VaultState(pub Mutex<Option<Vault>>);

pub fn lock_state(state: &VaultState) -> MutexGuard<'_, Option<Vault>> {
    state.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// Errors travel to the UI as a short code ("wrong_password"...).
fn code(e: VaultError) -> String {
    e.code().to_string()
}

/// "missing" (no vault), "locked" (exists but closed) or "unlocked".
pub fn status(state: &VaultState) -> &'static str {
    if lock_state(state).is_some() {
        "unlocked"
    } else if paths::vault_path().exists() {
        "locked"
    } else {
        "missing"
    }
}

/// Argon2 uses 64 MiB and takes a fraction of a second: it runs on a separate
/// thread (`spawn_blocking`) so the window does not freeze.
pub async fn create(
    state: &VaultState,
    scripts: &ScriptsState,
    password: &str,
) -> Result<(), String> {
    let path = paths::vault_path();
    let password = password.to_string();
    let (created, library) = tokio::task::spawn_blocking(move || {
        let created = Vault::create(&path, &password);
        let library = if created.is_ok() {
            script_store::open_with_master(&password)
        } else {
            ScriptsLibrary::Closed
        };
        (created, library)
    })
    .await
    .map_err(|e| e.to_string())?;
    let mut vault = created.map_err(code)?;
    *scripts.0.lock().unwrap_or_else(|e| e.into_inner()) = library;
    // A new vault already has a typed payload, but run the same migration
    // path as unlock so both are always in a consistent shape.
    if store::migrate(&mut vault) {
        vault.save().map_err(code)?;
    }
    *lock_state(state) = Some(vault);
    Ok(())
}

pub async fn unlock(
    state: &VaultState,
    scripts: &ScriptsState,
    password: &str,
) -> Result<(), String> {
    let path = paths::vault_path();
    let password = password.to_string();
    // The scripts library opens with the same password in the same background task.
    let (unlocked, library) = tokio::task::spawn_blocking(move || {
        let unlocked = Vault::unlock(&path, &password);
        let library = if unlocked.is_ok() {
            script_store::open_with_master(&password)
        } else {
            ScriptsLibrary::Closed
        };
        (unlocked, library)
    })
    .await
    .map_err(|e| e.to_string())?;
    let mut vault = unlocked.map_err(code)?;
    *scripts.0.lock().unwrap_or_else(|e| e.into_inner()) = library;
    // Older vaults have a flat connection list and a plain `password` field.
    // Wrap them in one folder and move the password into `auth` before the UI
    // sees the data. Payload version and file format stay unchanged.
    if store::migrate(&mut vault) {
        vault.save().map_err(code)?;
    }
    *lock_state(state) = Some(vault);
    Ok(())
}

/// Locking = dropping the vault. The caller closes sessions (and tunnels,
/// per the user's preference) first; SFTP credentials live only in the vault.
pub fn lock(state: &VaultState, scripts: &ScriptsState) {
    *lock_state(state) = None;
    script_store::close(scripts);
}

pub async fn change_password(
    state: &VaultState,
    scripts: &ScriptsState,
    current: &str,
    new_password: &str,
) -> Result<(), String> {
    // 1) verify the current password against the file
    let path = paths::vault_path();
    let current = current.to_string();
    tokio::task::spawn_blocking(move || Vault::unlock(&path, &current).map(drop))
        .await
        .map_err(|e| e.to_string())?
        .map_err(code)?;

    // 2) take the vault out of state, change the password, and put it back
    let mut vault = lock_state(state)
        .take()
        .ok_or_else(|| "locked".to_string())?;
    let new_password = new_password.to_string();
    let new_password_for_scripts = new_password.clone();
    let (vault, result) = tokio::task::spawn_blocking(move || {
        let r = vault.change_password(&new_password);
        (vault, r)
    })
    .await
    .map_err(|e| e.to_string())?;
    *lock_state(state) = Some(vault);
    result.map_err(code)?;
    // Keep the scripts library on the same password (when it was opened with it).
    script_store::change_master_password(scripts, &new_password_for_scripts);
    Ok(())
}
