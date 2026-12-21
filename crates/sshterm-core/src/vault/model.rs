//! Typed vault payload (M4).
//!
//! Until M3 `tree` and `connections` were free-form JSON. M4 gives them real
//! types while keeping payload `version: 1` and the on-disk file format (and
//! therefore the encryption header) unchanged. Old vaults are migrated in
//! memory by `store::migrate()` when they are unlocked.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

pub const DATA_VERSION: u32 = 1;

/// Maximum length of a single connection tag, in Unicode characters.
pub const MAX_TAG_CHARS: usize = 32;
/// Maximum number of tags stored on one connection.
pub const MAX_TAGS: usize = 20;
/// Maximum size of a plain-text connection note, in UTF-8 bytes (10 KB).
pub const MAX_NOTE_BYTES: usize = 10 * 1024;

/// Stable id of the folder that old flat vaults are wrapped into.
pub const DEFAULT_FOLDER_ID: &str = "f_connections";

/// A node of the sidebar tree. Folder nodes own their children; connection
/// nodes only reference an id in `VaultData::connections`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TreeNode {
    Folder {
        id: String,
        name: String,
        #[serde(default)]
        children: Vec<TreeNode>,
        /// Rule sets inherited by descendants unless a connection overrides them.
        #[serde(default)]
        highlight: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    Connection {
        id: String,
    },
}

impl TreeNode {
    pub fn id(&self) -> &str {
        match self {
            TreeNode::Folder { id, .. } | TreeNode::Connection { id } => id,
        }
    }

    pub fn is_folder(&self) -> bool {
        matches!(self, TreeNode::Folder { .. })
    }
}

/// How a connection authenticates. `key` stores only the path to the key file;
/// the key itself always stays outside the vault (spec §12).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Auth {
    Password {
        #[serde(default)]
        password: String,
    },
    Key {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passphrase: Option<String>,
    },
    Agent,
}

impl Default for Auth {
    fn default() -> Self {
        Auth::Agent
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Colors {
    pub fg: String,
    pub bg: String,
}

/// Existing vault tunnel entries without an explicit enabled field remain
/// enabled when deserialized, preserving the behavior of older vaults.
fn default_enabled() -> bool {
    true
}

/// Forward declaration for M7. Kept in the payload now so no further vault
/// migration is needed when tunnels are implemented.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Tunnel {
    Local {
        bind: String,
        dest: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
        #[serde(default = "default_enabled")]
        enabled: bool,
    },
    Remote {
        bind: String,
        dest: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
        #[serde(default = "default_enabled")]
        enabled: bool,
    },
    Dynamic {
        bind: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
        #[serde(default = "default_enabled")]
        enabled: bool,
    },
}

/// Forward declaration for M8.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SftpOptions {
    /// Optional target SSH port override. None inherits Connection::port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub start_dir: String,
}

impl Default for SftpOptions {
    fn default() -> Self {
        Self {
            port: None,
            start_dir: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: Auth,
    pub keepalive_secs: u32,
    /// Do not create a session log for this connection, even when global logging is enabled.
    #[serde(default)]
    pub disable_session_logging: bool,
    /// Allow remote programs to write to the local clipboard via OSC 52.
    #[serde(default)]
    pub allow_remote_clipboard: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colors: Option<Colors>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_color: Option<String>,
    /// User tags for grouping and `#tag` filtering. Stored only in the encrypted vault.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Plain-text note (at most [`MAX_NOTE_BYTES`] bytes). Stored only in the encrypted vault.
    #[serde(default)]
    pub notes: String,
    pub protected: bool,
    /// Ordered jump chain (M5).
    pub jump: Vec<String>,
    /// IDs in jump that are configured but currently disabled.
    #[serde(default)]
    pub jump_disabled: Vec<String>,
    pub tunnels: Vec<Tunnel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sftp: Option<SftpOptions>,
    /// Rule-set names for M6b. A folder may pass them down to its children.
    pub highlight: Vec<String>,
    /// Plain-text commands sent after login (never contains credential metadata).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub post_login: String,
    /// Stable PD5 script id to run after the configured expect pattern matches.
    /// Empty means no script is selected.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub post_login_script: String,
    /// Explicit terminal text expected before the initial post-login script.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub post_login_expect: String,
    #[serde(default)]
    pub post_login_enabled: bool,
    #[serde(default)]
    pub post_login_reconnect: bool,
    /// Legacy M1-M3 field named `password` in JSON. It is consumed by
    /// `migrate_legacy()` and never written back after migration.
    #[serde(rename = "password", default, skip_serializing_if = "Option::is_none")]
    pub legacy_password: Option<String>,
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: Auth::Agent,
            keepalive_secs: 30,
            disable_session_logging: false,
            allow_remote_clipboard: false,
            colors: None,
            identity_color: None,
            tags: Vec::new(),
            notes: String::new(),
            protected: false,
            jump: Vec::new(),
            jump_disabled: Vec::new(),
            tunnels: Vec::new(),
            sftp: None,
            highlight: Vec::new(),
            post_login: String::new(),
            post_login_script: String::new(),
            post_login_expect: String::new(),
            post_login_enabled: false,
            post_login_reconnect: false,
            legacy_password: None,
        }
    }
}

impl Connection {
    /// Effective SSH port for SFTP. Jump hosts keep their own saved ports;
    /// only the target can override its port for the SFTP connection.
    pub fn effective_sftp_port(&self) -> u16 {
        self.sftp
            .as_ref()
            .and_then(|options| options.port)
            .unwrap_or(self.port)
    }

    /// Whether this connection is configured for password authentication.
    /// This is independent of whether a password is saved: an empty field can
    /// still mean that the user will type the password into the terminal.
    pub fn uses_password_auth(&self) -> bool {
        matches!(&self.auth, Auth::Password { .. })
            || self
                .legacy_password
                .as_ref()
                .is_some_and(|password| !password.is_empty())
    }

    /// Secret delivered to the askpass helper: a login password for password
    /// auth, or the stored passphrase of a key file. Key/agent auth without a
    /// passphrase returns None. Legacy M1-M3 passwords are still honoured.
    pub fn password(&self) -> Option<String> {
        match &self.auth {
            Auth::Password { password } if !password.is_empty() => Some(password.clone()),
            Auth::Key {
                passphrase: Some(p),
                ..
            } if !p.is_empty() => Some(p.clone()),
            _ => self.legacy_password.clone().filter(|p| !p.is_empty()),
        }
    }

    /// Path passed to `ssh.exe -i` when the connection uses a key file.
    pub fn key_path(&self) -> Option<String> {
        match &self.auth {
            Auth::Key { path, .. } if !path.trim().is_empty() => Some(path.trim().to_string()),
            _ => None,
        }
    }

    /// Moves an M1-M3 `password` field into `auth`. Returns true when the
    /// payload changed and must be saved again.
    pub fn migrate_legacy(&mut self) -> bool {
        let legacy = self.legacy_password.take();
        match legacy {
            Some(p) if !p.is_empty() => {
                self.auth = Auth::Password { password: p };
                true
            }
            Some(_) => true, // an empty password meant "key or agent"
            None => false,
        }
    }

    /// Case-insensitive check for one tag. A leading `#` is ignored.
    pub fn has_tag(&self, tag: &str) -> bool {
        let wanted = tag.trim().trim_start_matches('#').to_lowercase();
        !wanted.is_empty()
            && self
                .tags
                .iter()
                .any(|existing| existing.to_lowercase() == wanted)
    }

    /// First non-empty note line, trimmed, for compact tree previews.
    pub fn note_preview(&self) -> Option<&str> {
        self.notes
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
    }

    /// Match free text and required `#tag` filters for the tree and palette.
    pub fn matches_metadata_query(&self, query: &str) -> bool {
        let query = MetadataQuery::parse(query);
        query.is_empty() || query.matches(self)
    }

    /// Parse the comma-separated property-panel value into validated tags.
    pub fn parse_tag_text(input: &str) -> Result<Vec<String>, &'static str> {
        parse_tags(input).map_err(TagError::code)
    }

    pub fn format_tag_text(tags: &[String]) -> String {
        format_tags(tags)
    }

    /// Validate note text and return a stable error code on failure.
    pub fn validate_note_text(note: &str) -> Result<(), &'static str> {
        validate_note(note).map_err(|error| match error {
            NoteError::TooLong => "too_long",
        })
    }

    pub const fn note_limit_bytes() -> usize {
        MAX_NOTE_BYTES
    }
}

/// Why a tag was rejected by [`normalize_tag`] / [`normalize_tags`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagError {
    Empty,
    TooLong,
    InvalidChars,
    TooMany,
}

impl TagError {
    /// Stable code used to build localized UI error messages.
    pub fn code(self) -> &'static str {
        match self {
            TagError::Empty => "empty",
            TagError::TooLong => "too_long",
            TagError::InvalidChars => "invalid_chars",
            TagError::TooMany => "too_many",
        }
    }
}

/// Normalize one tag: trim, drop a leading `#`, reject empty/whitespace/control
/// characters and enforce [`MAX_TAG_CHARS`]. Original casing is preserved;
/// comparisons elsewhere are case-insensitive.
pub fn normalize_tag(raw: &str) -> Result<String, TagError> {
    let tag = raw.trim().trim_start_matches('#').trim();
    if tag.is_empty() {
        return Err(TagError::Empty);
    }
    if tag.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(TagError::InvalidChars);
    }
    if tag.chars().count() > MAX_TAG_CHARS {
        return Err(TagError::TooLong);
    }
    Ok(tag.to_string())
}

/// Normalize and case-insensitively deduplicate a list of tags, enforcing
/// [`MAX_TAGS`]. Blank entries are ignored.
pub fn normalize_tags<I, S>(raw: I) -> Result<Vec<String>, TagError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut tags: Vec<String> = Vec::new();
    for item in raw {
        if item.as_ref().trim().is_empty() {
            continue;
        }
        let tag = normalize_tag(item.as_ref())?;
        let key = tag.to_lowercase();
        if tags.iter().any(|existing| existing.to_lowercase() == key) {
            continue;
        }
        if tags.len() >= MAX_TAGS {
            return Err(TagError::TooMany);
        }
        tags.push(tag);
    }
    Ok(tags)
}

/// Parse the comma/whitespace-separated tag text used by the properties panel.
pub fn parse_tags(input: &str) -> Result<Vec<String>, TagError> {
    normalize_tags(input.split(|c: char| c == ',' || c.is_whitespace()))
}

/// Format tags for editing in a single text field.
pub fn format_tags(tags: &[String]) -> String {
    tags.join(", ")
}

/// Why a note was rejected by [`validate_note`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteError {
    TooLong,
}

/// Validate a plain-text note against [`MAX_NOTE_BYTES`].
pub fn validate_note(note: &str) -> Result<(), NoteError> {
    if note.len() > MAX_NOTE_BYTES {
        Err(NoteError::TooLong)
    } else {
        Ok(())
    }
}

/// Search query with free terms and `#tag` filters.
///
/// All free terms and all required tags must match (AND). Free terms match
/// name, host, user, tags and notes (case-insensitive substring). Required
/// `#tag` tokens match tags case-insensitively by exact tag name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataQuery {
    pub terms: Vec<String>,
    pub required_tags: Vec<String>,
}

impl MetadataQuery {
    pub fn parse(query: &str) -> Self {
        let mut terms = Vec::new();
        let mut required_tags = Vec::new();
        for raw in query.split_whitespace() {
            if let Some(tag) = raw.strip_prefix('#') {
                let tag = tag.trim_start_matches('#').to_lowercase();
                if !tag.is_empty() {
                    required_tags.push(tag);
                }
                continue;
            }
            terms.push(raw.to_lowercase());
        }
        Self {
            terms,
            required_tags,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.required_tags.is_empty()
    }

    pub fn matches(&self, connection: &Connection) -> bool {
        let name = connection.name.to_lowercase();
        let host = connection.host.to_lowercase();
        let user = connection.user.to_lowercase();
        let notes = connection.notes.to_lowercase();
        let tags: Vec<String> = connection
            .tags
            .iter()
            .map(|tag| tag.to_lowercase())
            .collect();
        let terms_match = self.terms.iter().all(|term| {
            name.contains(term.as_str())
                || host.contains(term.as_str())
                || user.contains(term.as_str())
                || notes.contains(term.as_str())
                || tags.iter().any(|tag| tag.contains(term.as_str()))
        });
        if !terms_match {
            return false;
        }
        self.required_tags
            .iter()
            .all(|wanted| tags.iter().any(|tag| tag == wanted))
    }
}

/// Old vaults may contain a `tree` that is not in the M4 shape (it was never
/// written by M1-M3, but keep unlocking robust). An unreadable tree becomes
/// empty and is rebuilt by `store::tree::reconcile`.
fn lenient_tree<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<TreeNode>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn default_version() -> u32 {
    DATA_VERSION
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VaultData {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default, deserialize_with = "lenient_tree")]
    pub tree: Vec<TreeNode>,
    #[serde(default)]
    pub connections: BTreeMap<String, Connection>,
    #[serde(default)]
    pub known_hosts: BTreeMap<String, String>,
}

impl Default for VaultData {
    fn default() -> Self {
        Self {
            version: DATA_VERSION,
            tree: Vec::new(),
            connections: BTreeMap::new(),
            known_hosts: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> VaultData {
        let mut connections = BTreeMap::new();
        connections.insert(
            "c1".into(),
            Connection {
                id: "c1".into(),
                name: "pgw-01".into(),
                host: "10.0.0.5".into(),
                user: "admin".into(),
                auth: Auth::Password {
                    password: "secret".into(),
                },
                ..Connection::default()
            },
        );
        VaultData {
            tree: vec![TreeNode::Folder {
                id: "f1".into(),
                name: "Production".into(),
                children: vec![TreeNode::Connection { id: "c1".into() }],
                highlight: Vec::new(),
                color: None,
            }],
            connections,
            ..VaultData::default()
        }
    }

    #[test]
    fn sftp_port_override_is_optional_and_inherits_connection_port() {
        let inherited = Connection {
            port: 2207,
            sftp: Some(SftpOptions::default()),
            ..Connection::default()
        };
        assert_eq!(inherited.effective_sftp_port(), 2207);

        let override_port = Connection {
            port: 2207,
            sftp: Some(SftpOptions {
                port: Some(2222),
                start_dir: String::new(),
            }),
            ..Connection::default()
        };
        assert_eq!(override_port.effective_sftp_port(), 2222);

        let no_sftp = Connection {
            port: 2022,
            ..Connection::default()
        };
        assert_eq!(no_sftp.effective_sftp_port(), 2022);
    }

    #[test]
    fn sftp_port_deserializes_legacy_numeric_values_and_missing_overrides() {
        let legacy: Connection = serde_json::from_str(
            r#"{ "id":"legacy", "host":"legacy.example", "user":"admin", "port":2200,
                "sftp": { "port": 2222, "start_dir": "/srv" } }"#,
        )
        .unwrap();
        assert_eq!(legacy.sftp.as_ref().unwrap().port, Some(2222));
        assert_eq!(legacy.effective_sftp_port(), 2222);

        let inherited: Connection = serde_json::from_str(
            r#"{ "id":"new", "host":"new.example", "user":"admin", "port":2200,
                "sftp": { "start_dir": "/srv" } }"#,
        )
        .unwrap();
        assert_eq!(inherited.sftp.as_ref().unwrap().port, None);
        assert_eq!(inherited.effective_sftp_port(), 2200);

        let serialized = serde_json::to_value(&inherited).unwrap();
        assert!(serialized["sftp"].get("port").is_none());
    }

    #[test]
    fn old_folder_nodes_default_to_no_highlight_rules() {
        let node: TreeNode =
            serde_json::from_str(r#"{"type":"folder","id":"f1","name":"Legacy","children":[]}"#)
                .unwrap();
        match node {
            TreeNode::Folder { highlight, .. } => assert!(highlight.is_empty()),
            _ => panic!("expected folder"),
        }
    }

    #[test]
    fn typed_payload_roundtrips() {
        let json = serde_json::to_string(&sample_payload()).unwrap();
        let back: VaultData = serde_json::from_str(&json).unwrap();
        assert_eq!(back, sample_payload());
        assert_eq!(back.version, DATA_VERSION);
    }

    #[test]
    fn tree_uses_the_spec_json_shape() {
        let json = serde_json::to_string(&sample_payload().tree).unwrap();
        assert!(json.contains("\"type\":\"folder\""));
        assert!(json.contains("\"type\":\"connection\""));
        assert!(json.contains("\"children\""));
    }

    #[test]
    fn legacy_flat_vault_deserializes_and_migrates() {
        let raw = r#"{
            "version": 1,
            "tree": [],
            "connections": {
                "c1": {
                    "id": "c1", "name": "old-box", "host": "10.0.0.5",
                    "port": 22, "user": "admin", "password": "legacy-secret",
                    "keepalive_secs": 30
                }
            },
            "known_hosts": {}
        }"#;
        let mut data: VaultData = serde_json::from_str(raw).unwrap();
        assert_eq!(
            data.connections["c1"].password().as_deref(),
            Some("legacy-secret")
        );
        assert!(data.connections.get_mut("c1").unwrap().migrate_legacy());
        assert_eq!(
            data.connections["c1"].auth,
            Auth::Password {
                password: "legacy-secret".into()
            }
        );
        let json = serde_json::to_string(&data.connections["c1"]).unwrap();
        assert!(json.contains("\"auth\":{\"type\":\"password\""));
        let back: Connection = serde_json::from_str(&json).unwrap();
        assert!(back.legacy_password.is_none());
        assert_eq!(
            back.auth,
            Auth::Password {
                password: "legacy-secret".into()
            }
        );
    }

    #[test]
    fn unknown_fields_and_missing_optionals_are_tolerated() {
        let raw = r#"{
            "version": 1,
            "tree": [{"unexpected": true}],
            "connections": {
                "c1": {
                    "id": "c1", "name": "n", "host": "h", "port": 22,
                    "user": "u", "auth": {"type": "key", "path": "C:/keys/id"},
                    "future_field": 42
                }
            }
        }"#;
        let data: VaultData = serde_json::from_str(raw).unwrap();
        assert!(data.tree.is_empty()); // unreadable tree ignored, rebuilt by reconcile
        let c = &data.connections["c1"];
        assert_eq!(c.keepalive_secs, 30);
        assert_eq!(c.key_path().as_deref(), Some("C:/keys/id"));
        assert!(c.password().is_none());
        assert!(c.jump.is_empty() && c.tunnels.is_empty() && c.highlight.is_empty());
    }

    #[test]
    fn password_authentication_mode_is_detected_without_a_saved_secret() {
        let password = Connection {
            auth: Auth::Password {
                password: String::new(),
            },
            ..Connection::default()
        };
        assert!(password.uses_password_auth());

        let legacy_password = Connection {
            legacy_password: Some("legacy-secret".into()),
            ..Connection::default()
        };
        assert!(legacy_password.uses_password_auth());

        let key = Connection {
            auth: Auth::Key {
                path: "C:/keys/id".into(),
                passphrase: Some("phrase".into()),
            },
            ..Connection::default()
        };
        assert!(!key.uses_password_auth());
        assert!(!Connection::default().uses_password_auth());
    }

    #[test]
    fn key_passphrase_is_delivered_to_askpass() {
        let key = Connection {
            auth: Auth::Key {
                path: "C:/keys/id".into(),
                passphrase: Some("phrase".into()),
            },
            ..Connection::default()
        };
        assert_eq!(key.password().as_deref(), Some("phrase"));
        assert_eq!(key.key_path().as_deref(), Some("C:/keys/id"));
        let bare = Connection {
            auth: Auth::Key {
                path: "C:/keys/id".into(),
                passphrase: None,
            },
            ..Connection::default()
        };
        assert!(bare.password().is_none());
    }

    #[test]
    fn pre_toggle_vault_entries_deserialize_as_enabled() {
        let raw = r#"{
            "id": "target",
            "name": "database",
            "host": "db.internal",
            "port": 22,
            "user": "admin",
            "jump": ["bastion"],
            "tunnels": [
                { "kind": "local", "bind": "127.0.0.1:15432", "dest": "db:5432" },
                { "kind": "remote", "bind": "18080", "dest": "web:8080", "description": "Web admin" }
            ]
        }"#;
        let connection: Connection = serde_json::from_str(raw).unwrap();
        assert!(connection.jump_disabled.is_empty());
        assert!(!connection.disable_session_logging);
        assert!(!connection.allow_remote_clipboard);
        assert_eq!(connection.jump, vec!["bastion"]);
        assert!(matches!(
            connection.tunnels.first(),
            Some(Tunnel::Local { enabled: true, .. })
        ));
        assert!(matches!(
            connection.tunnels.get(1),
            Some(Tunnel::Remote { enabled: true, description, .. }) if description == "Web admin"
        ));

        let saved = serde_json::to_value(&connection).unwrap();
        assert_eq!(saved["tunnels"][0]["enabled"], true);
        assert_eq!(saved["tunnels"][1]["description"], "Web admin");
        assert_eq!(saved["jump_disabled"], serde_json::json!([]));
    }

    #[test]
    fn per_connection_session_logging_opt_out_roundtrips() {
        let connection = Connection {
            disable_session_logging: true,
            ..Connection::default()
        };
        let saved = serde_json::to_string(&connection).unwrap();
        let restored: Connection = serde_json::from_str(&saved).unwrap();
        assert!(restored.disable_session_logging);
    }

    #[test]
    fn per_connection_remote_clipboard_opt_in_roundtrips() {
        let connection = Connection {
            allow_remote_clipboard: true,
            ..Connection::default()
        };
        let saved = serde_json::to_string(&connection).unwrap();
        let restored: Connection = serde_json::from_str(&saved).unwrap();
        assert!(restored.allow_remote_clipboard);
    }

    #[test]
    fn auth_variants_serialize_as_tagged_json() {
        let key = Auth::Key {
            path: "C:/keys/id".into(),
            passphrase: None,
        };
        assert_eq!(
            serde_json::to_string(&key).unwrap(),
            r#"{"type":"key","path":"C:/keys/id"}"#
        );
        assert_eq!(
            serde_json::to_string(&Auth::Agent).unwrap(),
            r#"{"type":"agent"}"#
        );
    }

    #[test]
    fn metadata_fields_default_empty_for_legacy_vaults_and_roundtrip() {
        let raw = r#"{
            "id": "c1", "name": "old", "host": "h", "port": 22, "user": "u"
        }"#;
        let legacy: Connection = serde_json::from_str(raw).unwrap();
        assert!(legacy.tags.is_empty());
        assert!(legacy.notes.is_empty());
        assert_eq!(legacy.note_preview(), None);

        let tagged = Connection {
            tags: vec!["prod".into(), "db-primary".into()],
            notes: "first line\nsecond line".into(),
            ..Connection::default()
        };
        let json = serde_json::to_string(&tagged).unwrap();
        let restored: Connection = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, tagged);
        assert_eq!(restored.note_preview(), Some("first line"));
        assert!(restored.has_tag("#PROD"));
        assert!(!restored.has_tag("staging"));
    }

    #[test]
    fn post_login_fields_default_for_legacy_connections_and_roundtrip() {
        let legacy: Connection =
            serde_json::from_str(r#"{"id":"c1","name":"old","host":"h","port":22,"user":"u"}"#)
                .unwrap();
        assert!(legacy.post_login.is_empty());
        assert!(legacy.post_login_script.is_empty());
        assert!(legacy.post_login_expect.is_empty());
        assert!(!legacy.post_login_enabled);
        assert!(!legacy.post_login_reconnect);

        let configured = Connection {
            post_login: "tmux attach -t work\necho ready".into(),
            post_login_enabled: true,
            post_login_reconnect: true,
            ..Connection::default()
        };
        let json = serde_json::to_string(&configured).unwrap();
        let restored: Connection = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, configured);
    }

    #[test]
    fn post_login_script_persists_stable_script_id_across_roundtrip() {
        let id = "0123456789abcdef0123456789abcdef";
        let configured = Connection {
            post_login_script: id.into(),
            ..Connection::default()
        };
        let json = serde_json::to_value(&configured).unwrap();
        assert_eq!(json["post_login_script"], id);

        let restored: Connection = serde_json::from_value(json).unwrap();
        assert_eq!(restored.post_login_script, id);

        let empty = serde_json::to_value(Connection::default()).unwrap();
        assert!(empty.get("post_login_script").is_none());
    }

    #[test]
    fn tag_validation_normalizes_dedupes_and_enforces_limits() {
        assert_eq!(normalize_tag("  #Prod  ").unwrap(), "Prod");
        assert_eq!(normalize_tag(""), Err(TagError::Empty));
        assert_eq!(normalize_tag("##"), Err(TagError::Empty));
        assert_eq!(normalize_tag("bad tag"), Err(TagError::InvalidChars));
        assert_eq!(
            normalize_tag(&"x".repeat(MAX_TAG_CHARS + 1)),
            Err(TagError::TooLong)
        );
        assert_eq!(
            normalize_tag(&"x".repeat(MAX_TAG_CHARS)).unwrap().len(),
            MAX_TAG_CHARS
        );

        let deduped = normalize_tags(["prod", "PROD", "#Prod", "db"]).unwrap();
        assert_eq!(deduped, vec!["prod", "db"]);

        let many: Vec<String> = (0..MAX_TAGS + 1).map(|i| format!("tag{i}")).collect();
        assert_eq!(normalize_tags(&many), Err(TagError::TooMany));
        assert_eq!(normalize_tags(&many[..MAX_TAGS]).unwrap().len(), MAX_TAGS);
        assert_eq!(parse_tags("").unwrap(), Vec::<String>::new());
        assert_eq!(parse_tags("a, b  #c").unwrap(), vec!["a", "b", "c"]);
        assert_eq!(format_tags(&deduped), "prod, db");
    }

    #[test]
    fn note_validation_enforces_utf8_byte_limit() {
        assert_eq!(validate_note(""), Ok(()));
        assert_eq!(validate_note(&"a".repeat(MAX_NOTE_BYTES)), Ok(()));
        assert_eq!(
            validate_note(&"a".repeat(MAX_NOTE_BYTES + 1)),
            Err(NoteError::TooLong)
        );
        // Multi-byte characters count by bytes, not characters.
        let multibyte = "é".repeat(MAX_NOTE_BYTES / 2 + 1);
        assert_eq!(validate_note(&multibyte), Err(NoteError::TooLong));
    }

    fn metadata_conn(name: &str, host: &str, user: &str, tags: &[&str]) -> Connection {
        Connection {
            name: name.into(),
            host: host.into(),
            user: user.into(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            ..Connection::default()
        }
    }

    #[test]
    fn metadata_query_requires_all_terms_and_all_hash_tags() {
        let mut conn = metadata_conn(
            "prod-db",
            "db.internal",
            "admin",
            &["Prod", "Database", "eu-west"],
        );
        let other = metadata_conn("prod-web", "web.internal", "deploy", &["Prod", "Web"]);

        let query = MetadataQuery::parse("#prod #database db");
        assert!(query.matches(&conn));
        assert!(!query.matches(&other));

        // Repeated #tag still requires both (dedup not needed for correctness).
        let missing = MetadataQuery::parse("#prod #missing");
        assert!(!missing.matches(&conn));
        assert!(!missing.matches(&other));

        // All required tags must be present: #prod and #web excludes conn.
        let both = MetadataQuery::parse("#prod #web");
        assert!(!both.matches(&conn));
        assert!(both.matches(&other));

        // Case-insensitive required tags.
        assert!(MetadataQuery::parse("#PROD").matches(&conn));
        assert!(!MetadataQuery::parse("#pro").matches(&conn));

        // Free terms AND across name/host/user/tags, and tags are searchable.
        assert!(MetadataQuery::parse("prod db").matches(&conn));
        assert!(!MetadataQuery::parse("prod web db").matches(&conn));
        assert!(MetadataQuery::parse("ADMIN").matches(&conn));
        conn.notes = "Primary database in Lima".into();
        assert!(MetadataQuery::parse("lima database").matches(&conn));
        assert!(MetadataQuery::parse("database").matches(&conn));
        assert!(MetadataQuery::parse("eu-west").matches(&conn));
        assert!(!MetadataQuery::parse("staging").matches(&conn));

        assert!(MetadataQuery::parse("  ").is_empty());
        assert!(MetadataQuery::parse("#").is_empty());
        assert_eq!(
            MetadataQuery::parse("#Prod #DB").required_tags,
            vec!["prod", "db"]
        );
    }
}
