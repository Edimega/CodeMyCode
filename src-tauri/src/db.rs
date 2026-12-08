use crate::runtime_config::{ExecutionMode, ModelRoute};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Result, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

mod supervisor;
pub use supervisor::*;

pub const CHAT_SETTINGS_REVISION_CONFLICT: &str = "chat runtime settings revision conflict";
const LEGACY_PERMISSION_SCOPE: &str = "__legacy_unscoped__";
pub const DB_SCHEMA_VERSION: i64 = 10;
const LEGACY_RECOVERY_CHAT_ID: &str = "chat_recovery_legacy";
const LEGACY_RECOVERY_CHAT_TITLE: &str = "Recovered legacy records";
const LEGACY_RECOVERY_TIMESTAMP: &str = "1970-01-01 00:00:00";
const TURN_FINALIZATION_CONFLICT: &str = "turn finalization conflict";

fn validate_new_chat_id(chat_id: &str) -> Result<()> {
    let valid = !chat_id.is_empty()
        && chat_id.len() <= 128
        && chat_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(rusqlite::Error::InvalidParameterName(
            "invalid chat identifier".to_string(),
        ))
    }
}

#[cfg(unix)]
fn stable_db_identity(path: &Path) -> Result<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        rusqlite::Error::InvalidParameterName(format!(
            "project database metadata could not be read: {error}"
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.nlink() != 1 {
        return Err(rusqlite::Error::InvalidParameterName(
            "CapabilityUnavailable: project database identity is not a single regular file"
                .to_string(),
        ));
    }
    Ok((metadata.dev(), metadata.ino(), metadata.nlink()))
}

#[cfg(not(unix))]
fn stable_db_identity(path: &Path) -> Result<(u64, u64, u64)> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        rusqlite::Error::InvalidParameterName(format!(
            "project database metadata could not be read: {error}"
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(rusqlite::Error::InvalidParameterName(
            "CapabilityUnavailable: project database is not a regular file".to_string(),
        ));
    }
    let _ = metadata;
    Err(rusqlite::Error::InvalidParameterName(
        "CapabilityUnavailable: stable database identity is unavailable on this platform"
            .to_string(),
    ))
}

fn ensure_project_db_file(path: &Path) -> Result<()> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(rusqlite::Error::InvalidParameterName(format!(
            "project database could not be created safely: {error}"
        ))),
    }
}

fn capability_error(message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName(message.into())
}

#[cfg(unix)]
mod secure_control {
    use super::*;
    use std::ffi::{CString, OsStr};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    fn c_name(name: &OsStr) -> Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|_| capability_error("CapabilityUnavailable: path component contains NUL"))
    }

    fn open_root() -> Result<OwnedFd> {
        let root = CString::new("/").expect("root path has no NUL");
        let fd = unsafe {
            libc::open(
                root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(capability_error(format!(
                "CapabilityUnavailable: cannot open filesystem root: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn stat_fd(fd: &OwnedFd) -> Result<libc::stat> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(capability_error(format!(
                "CapabilityUnavailable: fstat failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(unsafe { stat.assume_init() })
    }

    fn validate_directory(fd: &OwnedFd, private: bool) -> Result<()> {
        let stat = stat_fd(fd)?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(capability_error(
                "CapabilityUnavailable: control path component is not a directory",
            ));
        }
        if private
            && (stat.st_uid != unsafe { libc::geteuid() }
                || stat.st_mode & 0o777 != 0o700)
        {
            return Err(capability_error(
                "CapabilityUnavailable: control directory ownership or mode drift",
            ));
        }
        Ok(())
    }

    fn open_child_directory(
        parent: &OwnedFd,
        name: &OsStr,
        create: bool,
        private: bool,
    ) -> Result<OwnedFd> {
        let name = c_name(name)?;
        let mut created = false;
        if create {
            let result = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
            if result == 0 {
                created = true;
            } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists {
                return Err(capability_error(format!(
                    "CapabilityUnavailable: cannot create control directory: {}",
                    std::io::Error::last_os_error()
                )));
            }
        }
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(capability_error(format!(
                "CapabilityUnavailable: cannot open control directory: {}",
                std::io::Error::last_os_error()
            )));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if created && unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
            return Err(capability_error(
                "CapabilityUnavailable: cannot set private control directory mode",
            ));
        }
        validate_directory(&fd, private)?;
        Ok(fd)
    }

    pub(super) fn open_directory_tree(path: &Path, private_final: bool) -> Result<OwnedFd> {
        if !path.is_absolute() {
            return Err(capability_error(
                "CapabilityUnavailable: trusted control root must be absolute",
            ));
        }
        let mut components = Vec::new();
        for component in path.components() {
            match component {
                std::path::Component::RootDir => {}
                std::path::Component::Normal(name) => components.push(name.to_owned()),
                _ => {
                    return Err(capability_error(
                        "CapabilityUnavailable: control root must be an absolute normalized path",
                    ));
                }
            }
        }
        if components.is_empty() {
            return Err(capability_error(
                "CapabilityUnavailable: filesystem root cannot be a control root",
            ));
        }
        let mut current = open_root()?;
        for (index, component) in components.iter().enumerate() {
            let is_final = index + 1 == components.len();
            let candidate = open_child_directory(&current, component, false, false);
            current = match candidate {
                Ok(fd) => fd,
                Err(_) => open_child_directory(
                    &current,
                    component,
                    true,
                    private_final && is_final,
                )?,
            };
            validate_directory(&current, private_final && is_final)?;
        }
        Ok(current)
    }

    pub(super) fn open_private_child(parent: &OwnedFd, name: &OsStr) -> Result<OwnedFd> {
        open_child_directory(parent, name, true, true)
    }

    fn validate_regular_file(fd: &OwnedFd, private: bool) -> Result<(u64, u64)> {
        let stat = stat_fd(fd)?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_nlink != 1 {
            return Err(capability_error(
                "CapabilityUnavailable: database must be one regular non-hardlinked file",
            ));
        }
        if private
            && (stat.st_uid != unsafe { libc::geteuid() }
                || stat.st_mode & 0o777 != 0o600)
        {
            return Err(capability_error(
                "CapabilityUnavailable: database ownership or mode drift",
            ));
        }
        Ok((stat.st_dev as u64, stat.st_ino as u64))
    }

    pub(super) fn create_private_file(parent: &OwnedFd, name: &OsStr) -> Result<File> {
        let name = c_name(name)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR
                    | libc::O_CREAT
                    | libc::O_EXCL
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(capability_error(format!(
                "CapabilityUnavailable: cannot create private database file: {}",
                std::io::Error::last_os_error()
            )));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o600) } != 0 {
            return Err(capability_error(
                "CapabilityUnavailable: cannot set private database mode",
            ));
        }
        validate_regular_file(&fd, true)?;
        Ok(File::from(fd))
    }

    pub(super) fn open_private_file(parent: &OwnedFd, name: &OsStr) -> Result<Option<File>> {
        let name = c_name(name)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(capability_error(format!(
                "CapabilityUnavailable: cannot open private database: {error}"
            )));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        validate_regular_file(&fd, true)?;
        Ok(Some(File::from(fd)))
    }

    pub(super) fn private_file_identity(file: &File) -> Result<(u64, u64, u64)> {
        let borrowed = unsafe { libc::dup(file.as_raw_fd()) };
        if borrowed < 0 {
            return Err(capability_error(format!(
                "CapabilityUnavailable: cannot duplicate database descriptor: {}",
                std::io::Error::last_os_error()
            )));
        }
        let duplicated = unsafe { OwnedFd::from_raw_fd(borrowed) };
        let (device, inode) = validate_regular_file(&duplicated, true)?;
        Ok((device, inode, 1))
    }

    fn sidecar_exists(parent: &OwnedFd, name: &str) -> Result<bool> {
        let name = CString::new(name).expect("sidecar names have no NUL");
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        let result = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(capability_error(format!(
                "RecoveryRequired: legacy sidecar inspection failed: {error}"
            )))
        }
    }

    pub(super) fn reject_sqlite_sidecars(
        parent: &OwnedFd,
        database_name: &str,
        legacy: bool,
    ) -> Result<()> {
        for suffix in ["-wal", "-shm", "-journal"] {
            if sidecar_exists(parent, &format!("{database_name}{suffix}"))? {
                let prefix = if legacy {
                    "RecoveryRequired: legacy"
                } else {
                    "RecoveryRequired: control-plane"
                };
                return Err(capability_error(format!(
                    "{prefix} SQLite sidecar requires explicit recovery"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn open_legacy_database(workspace: &Path) -> Result<Option<File>> {
        let workspace_fd = open_directory_tree(workspace, false)?;
        let legacy_dir = match open_child_directory(
            &workspace_fd,
            OsStr::new(".codemycode"),
            false,
            false,
        ) {
            Ok(fd) => fd,
            Err(_) => return Ok(None),
        };
        reject_sqlite_sidecars(&legacy_dir, "project.db", true)?;
        let name = CString::new("project.db").expect("database name has no NUL");
        let fd = unsafe {
            libc::openat(
                legacy_dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(capability_error(format!(
                "RecoveryRequired: legacy database cannot be opened safely: {error}"
            )));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let stat = stat_fd(&fd)?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG
            || stat.st_nlink != 1
            || stat.st_uid != unsafe { libc::geteuid() }
        {
            return Err(capability_error(
                "RecoveryRequired: legacy database is not a trusted regular file",
            ));
        }
        Ok(Some(File::from(fd)))
    }

    pub(super) fn rename_in_directory(
        directory: &OwnedFd,
        from: &OsStr,
        to: &OsStr,
    ) -> Result<()> {
        let from = c_name(from)?;
        let to = c_name(to)?;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let result = unsafe {
            libc::renameatx_np(
                directory.as_raw_fd(),
                from.as_ptr(),
                directory.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                directory.as_raw_fd(),
                from.as_ptr(),
                directory.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            ) as libc::c_int
        };
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "android"
        )))]
        let result = -1;
        if result != 0 {
            return Err(capability_error(format!(
                "RecoveryRequired: atomic control-plane publication failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        if unsafe { libc::fsync(directory.as_raw_fd()) } != 0 {
            return Err(capability_error(
                "RecoveryRequired: control directory fsync failed",
            ));
        }
        Ok(())
    }

    pub(super) fn remove_file_if_exists(directory: &OwnedFd, name: &OsStr) -> Result<()> {
        let name = c_name(name)?;
        if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(capability_error(format!(
                "RecoveryRequired: private temporary file cleanup failed: {error}"
            )))
        }
    }

    pub(super) fn sync_directory(directory: &OwnedFd) -> Result<()> {
        if unsafe { libc::fsync(directory.as_raw_fd()) } != 0 {
            return Err(capability_error(
                "RecoveryRequired: control directory fsync failed",
            ));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum CapabilityDecision {
    Deny,
    Ask,
    Allow,
}

impl Default for CapabilityDecision {
    fn default() -> Self {
        Self::Ask
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChatSafetyPolicy {
    pub mode: ExecutionMode,
    pub filesystem: CapabilityDecision,
    pub shell: CapabilityDecision,
    pub network: CapabilityDecision,
}

impl Default for ChatSafetyPolicy {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::Controlled,
            filesystem: CapabilityDecision::Ask,
            shell: CapabilityDecision::Ask,
            network: CapabilityDecision::Ask,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChatRuntimeSettings {
    pub chat_id: String,
    pub route: ModelRoute,
    pub policy: ChatSafetyPolicy,
    pub language: String,
    pub revision: i64,
    pub updated_at: String,
}

impl ChatRuntimeSettings {
    pub fn default_for_chat(chat_id: &str) -> Self {
        Self {
            chat_id: chat_id.to_string(),
            route: ModelRoute {
                connection_id: "openrouter".to_string(),
                model: "google/gemini-2.5-flash".to_string(),
            },
            policy: ChatSafetyPolicy::default(),
            language: "es".to_string(),
            revision: 0,
            updated_at: String::new(),
        }
    }

    fn validate(&self, expected_chat_id: &str) -> Result<()> {
        if self.chat_id != expected_chat_id
            || self.chat_id.trim().is_empty()
            || self.route.connection_id.trim().is_empty()
            || self.route.model.trim().is_empty()
            || self.route.connection_id != self.route.connection_id.trim()
            || self.route.model != self.route.model.trim()
            || !matches!(self.language.as_str(), "es" | "en")
            || self.revision < 0
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "invalid chat runtime settings".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatSession {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub active_branch_id: Option<String>,
    pub active_turn_id: Option<i64>,
    pub runtime_settings: ChatRuntimeSettings,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatMessage {
    pub id: Option<i64>,
    pub chat_id: String,
    pub turn_id: Option<i64>,
    pub sender: String, // "user", "ceo", or specific agent ID
    pub content: String,
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatBranch {
    pub id: String,
    pub chat_id: String,
    pub name: String,
    pub created_from_turn_id: Option<i64>,
    pub head_turn_id: Option<i64>,
    pub is_active: bool,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatTurn {
    pub id: i64,
    pub chat_id: String,
    pub branch_id: String,
    pub parent_turn_id: Option<i64>,
    pub ordinal: i64,
    pub user_prompt: String,
    pub assistant_response: String,
    pub status: String,
    pub checkpoint_before_id: Option<String>,
    pub checkpoint_after_id: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub route_connection_id: String,
    pub route_model: String,
    pub policy_revision: i64,
    pub snapshot_mode: String,
    pub snapshot_filesystem: String,
    pub snapshot_shell: String,
    pub snapshot_network: String,
    pub snapshot_language: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CheckpointRecord {
    pub id: String,
    pub chat_id: String,
    pub branch_id: String,
    pub turn_id: i64,
    pub kind: String,
    pub path: String,
    pub file_count: i64,
    pub byte_count: i64,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatState {
    pub chat_id: String,
    pub active_branch_id: Option<String>,
    pub active_turn_id: Option<i64>,
    pub branches: Vec<ChatBranch>,
    pub turns: Vec<ChatTurn>,
    pub messages: Vec<ChatMessage>,
    pub runtime_settings: ChatRuntimeSettings,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentActivation {
    pub id: Option<i64>,
    pub chat_id: String,
    pub turn_id: Option<i64>,
    pub agent_id: String,
    pub activated_by: String,
    pub input_task: String,
    pub output_response: String,
    pub status: String, // "running", "done", "failed", "cancelled", "blocked", "needs_review"
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DurableMemory {
    pub id: Option<i64>,
    pub agent_id: String,
    pub key: String,
    pub observation: String,
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolCallRecord {
    pub id: Option<i64>,
    pub chat_id: String,
    pub turn_id: Option<i64>,
    pub agent_id: String,
    pub tool_name: String,
    pub input: String,
    pub output: String,
    pub status: String,
    #[serde(default)]
    pub evidence_json: Option<String>,
    pub timestamp: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationTerminalStatus {
    Done,
    Failed,
    Cancelled,
    Blocked,
    NeedsReview,
    Interrupted,
}

impl ActivationTerminalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Blocked => "blocked",
            Self::NeedsReview => "needs_review",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "done" => Some(Self::Done),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "blocked" => Some(Self::Blocked),
            "needs_review" => Some(Self::NeedsReview),
            "interrupted" => Some(Self::Interrupted),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolPermissionRule {
    pub id: Option<i64>,
    pub chat_id: String,
    pub tool_name: String,
    pub input: String,
    pub scope: String,
    pub pattern: String,
    pub decision: String,
    pub created_at: String,
}

fn capability_to_db(value: &CapabilityDecision) -> &'static str {
    match value {
        CapabilityDecision::Deny => "deny",
        CapabilityDecision::Ask => "ask",
        CapabilityDecision::Allow => "allow",
    }
}

fn capability_from_db(value: &str) -> CapabilityDecision {
    match value.to_ascii_lowercase().as_str() {
        "deny" => CapabilityDecision::Deny,
        "allow" => CapabilityDecision::Allow,
        _ => CapabilityDecision::Ask,
    }
}

fn execution_mode_to_db(value: &ExecutionMode) -> &'static str {
    match value {
        ExecutionMode::Restrictive => "restrictive",
        ExecutionMode::Controlled => "controlled",
        ExecutionMode::Autonomous => "autonomous",
    }
}

fn execution_mode_from_db(value: &str) -> ExecutionMode {
    match value.to_ascii_lowercase().as_str() {
        "restrictive" => ExecutionMode::Restrictive,
        "autonomous" => ExecutionMode::Autonomous,
        _ => ExecutionMode::Controlled,
    }
}

fn is_valid_tool_call_terminal_status(status: &str) -> bool {
    matches!(
        status,
        "done"
            | "failed"
            | "blocked"
            | "denied"
            | "rejected"
            | "needs_review"
            | "capability_unavailable"
            | "succeeded"
            | "failed_exit"
            | "failed_signal"
            | "timed_out"
            | "cancelled"
            | "spawn_failed"
            | "sandbox_failed"
            | "invalid_evidence"
            | "succeeded_cleanup_unconfirmed"
            | "succeeded_cleanup_failed"
            | "failed_cleanup_unconfirmed"
            | "failed_cleanup_failed"
            | "failed_exit_cleanup_unconfirmed"
            | "failed_exit_cleanup_failed"
            | "failed_signal_cleanup_unconfirmed"
            | "failed_signal_cleanup_failed"
            | "timed_out_cleanup_unconfirmed"
            | "timed_out_cleanup_failed"
            | "cancelled_cleanup_unconfirmed"
            | "cancelled_cleanup_failed"
    )
}

fn validate_evidence_json(evidence_json: &str) -> Result<()> {
    let value: Value = serde_json::from_str(evidence_json).map_err(|_| {
        rusqlite::Error::InvalidParameterName("invalid tool execution evidence".to_string())
    })?;
    let kind = value.get("kind").and_then(Value::as_str);
    if !value.is_object()
        || value.get("version").and_then(Value::as_u64) != Some(1)
        || !matches!(kind, Some("process" | "filesystem" | "non_process"))
    {
        return Err(rusqlite::Error::InvalidParameterName(
            "unsupported tool execution evidence version".to_string(),
        ));
    }
    Ok(())
}

fn revision_conflict_error() -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName(CHAT_SETTINGS_REVISION_CONFLICT.to_string())
}

fn turn_finalization_conflict_error() -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName(TURN_FINALIZATION_CONFLICT.to_string())
}

pub fn is_chat_settings_revision_conflict(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::InvalidParameterName(message) if message == CHAT_SETTINGS_REVISION_CONFLICT)
}

#[derive(Clone, Copy)]
struct ForeignKeyRequirement {
    from: &'static str,
    parent_table: &'static str,
    parent_column: &'static str,
    on_delete: &'static str,
}

struct RelationshipTableSpec {
    name: &'static str,
    target_columns: &'static [&'static str],
    source_required_columns: &'static [&'static str],
    foreign_keys: &'static [ForeignKeyRequirement],
}

struct TableColumnInfo {
    name: String,
    declared_type: String,
    not_null: bool,
    default_value: Option<String>,
    primary_key: i64,
}

struct ForeignKeyInfo {
    parent_table: String,
    from: String,
    parent_column: String,
    on_delete: String,
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn quote_sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn source_column_reference(columns: &[TableColumnInfo], column: &str) -> Option<String> {
    columns
        .iter()
        .any(|actual| actual.name == column)
        .then(|| format!("legacy_row.{}", quote_identifier(column)))
}

fn extra_column_definition(column: &TableColumnInfo) -> String {
    let mut definition = format!(
        "{} {}",
        quote_identifier(&column.name),
        column.declared_type
    );
    if column.not_null {
        definition.push_str(" NOT NULL");
    }
    if let Some(default_value) = &column.default_value {
        definition.push_str(" DEFAULT ");
        definition.push_str(default_value);
    }
    // A legacy secondary primary key cannot be reproduced alongside the canonical id key, but
    // retaining it as an ordinary column preserves its values rather than silently dropping data.
    let _ = column.primary_key;
    definition
}

fn canonical_relationship_table_sql(table: &str, extra_definitions: &str) -> String {
    let extras = if extra_definitions.is_empty() {
        String::new()
    } else {
        format!(", {extra_definitions}")
    };
    match table {
        "messages" => format!(
            "CREATE TABLE {} (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                turn_id INTEGER,
                sender TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP{extras},
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            quote_identifier(table)
        ),
        "activations" => format!(
            "CREATE TABLE {} (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                turn_id INTEGER,
                agent_id TEXT NOT NULL,
                activated_by TEXT NOT NULL,
                input_task TEXT NOT NULL,
                output_response TEXT NOT NULL,
                status TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP{extras},
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            quote_identifier(table)
        ),
        "tool_calls" => format!(
            "CREATE TABLE {} (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT,
                turn_id INTEGER,
                agent_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                input TEXT NOT NULL,
                output TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL,
                evidence_json TEXT,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP{extras},
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE SET NULL,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            quote_identifier(table)
        ),
        _ => unreachable!("relationship table spec is exhaustive"),
    }
}

pub struct DbManager {
    conn: Mutex<Connection>,
}

impl DbManager {
    pub fn open_secure<P: AsRef<Path>, Q: AsRef<Path>>(
        canonical_workspace: P,
        trusted_control_root: Q,
    ) -> Result<Self> {
        Self::open_secure_with_runtime_settings_seed(
            canonical_workspace,
            trusted_control_root,
            None,
        )
    }

    pub fn open_secure_with_runtime_settings_seed<P: AsRef<Path>, Q: AsRef<Path>>(
        canonical_workspace: P,
        trusted_control_root: Q,
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::ffi::{OsStr, OsString};
            use std::os::unix::ffi::OsStrExt;

            let requested_workspace = canonical_workspace.as_ref();
            if !requested_workspace.is_absolute() {
                return Err(capability_error(
                    "CapabilityUnavailable: secure database requires a canonical workspace",
                ));
            }
            let requested_metadata = std::fs::symlink_metadata(requested_workspace).map_err(
                |error| {
                    capability_error(format!(
                        "CapabilityUnavailable: workspace metadata could not be read: {error}"
                    ))
                },
            )?;
            if requested_metadata.file_type().is_symlink() || !requested_metadata.is_dir() {
                return Err(capability_error(
                    "CapabilityUnavailable: workspace must be a regular directory",
                ));
            }
            let workspace = requested_workspace.canonicalize().map_err(|error| {
                capability_error(format!(
                    "CapabilityUnavailable: workspace could not be canonicalized: {error}"
                ))
            })?;
            if workspace != requested_workspace {
                return Err(capability_error(
                    "CapabilityUnavailable: secure database requires the canonical workspace path",
                ));
            }

            let workspace_identity = workspace.as_os_str().as_bytes().to_vec();
            let mut hasher = Sha256::new();
            hasher.update(b"codemycode-project-control-v1\0");
            hasher.update((workspace_identity.len() as u64).to_be_bytes());
            hasher.update(&workspace_identity);
            let project_hash = format!("{:x}", hasher.finalize());

            let control_root = trusted_control_root.as_ref();
            let control_fd = secure_control::open_directory_tree(control_root, true)?;
            let projects_fd = secure_control::open_private_child(&control_fd, OsStr::new("projects"))?;
            let project_fd =
                secure_control::open_private_child(&projects_fd, OsStr::new(&project_hash))?;
            let project_directory = control_root.join("projects").join(&project_hash);
            let database_name = OsStr::new("project.db");
            let database_path = project_directory.join(database_name);

            secure_control::reject_sqlite_sidecars(&project_fd, "project.db", false)?;
            if let Some(database_file) =
                secure_control::open_private_file(&project_fd, database_name)?
            {
                let expected_identity = secure_control::private_file_identity(&database_file)?;
                let db = Self::open_initialized_database(
                    &database_path,
                    expected_identity,
                    seed,
                )?;
                db.validate_or_bind_project_identity(
                    &workspace_identity,
                    &project_hash,
                    false,
                )?;
                return Ok(db);
            }

            let legacy = secure_control::open_legacy_database(&workspace)?;
            let mut nonce = [0_u8; 16];
            getrandom::fill(&mut nonce).map_err(|_| {
                capability_error(
                    "CapabilityUnavailable: randomness unavailable for private database import",
                )
            })?;
            let nonce = nonce
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let temporary_name = OsString::from(format!(".project.db-{nonce}.tmp"));
            let temporary_path = project_directory.join(&temporary_name);
            let temporary_name_string = temporary_name.to_string_lossy().into_owned();

            let initialize = (|| -> Result<Self> {
                let mut temporary_file =
                    secure_control::create_private_file(&project_fd, &temporary_name)?;
                if let Some(mut legacy_file) = legacy {
                    std::io::copy(&mut legacy_file, &mut temporary_file).map_err(|error| {
                        capability_error(format!(
                            "RecoveryRequired: legacy database copy failed: {error}"
                        ))
                    })?;
                }
                temporary_file.flush().map_err(|error| {
                    capability_error(format!(
                        "RecoveryRequired: private database flush failed: {error}"
                    ))
                })?;
                temporary_file.sync_all().map_err(|error| {
                    capability_error(format!(
                        "RecoveryRequired: private database fsync failed: {error}"
                    ))
                })?;
                let expected_identity =
                    secure_control::private_file_identity(&temporary_file)?;
                drop(temporary_file);

                let temporary_db = Self::open_initialized_database(
                    &temporary_path,
                    expected_identity,
                    seed,
                )?;
                temporary_db.validate_or_bind_project_identity(
                    &workspace_identity,
                    &project_hash,
                    true,
                )?;
                drop(temporary_db);
                secure_control::reject_sqlite_sidecars(
                    &project_fd,
                    &temporary_name_string,
                    false,
                )?;
                secure_control::rename_in_directory(
                    &project_fd,
                    &temporary_name,
                    database_name,
                )?;

                let published_file = secure_control::open_private_file(
                    &project_fd,
                    database_name,
                )?
                .ok_or_else(|| {
                    capability_error(
                        "RecoveryRequired: published control-plane database disappeared",
                    )
                })?;
                let published_identity =
                    secure_control::private_file_identity(&published_file)?;
                let published = Self::open_initialized_database(
                    &database_path,
                    published_identity,
                    seed,
                )?;
                published.validate_or_bind_project_identity(
                    &workspace_identity,
                    &project_hash,
                    false,
                )?;
                Ok(published)
            })();

            if initialize.is_err() {
                for suffix in ["", "-wal", "-shm", "-journal"] {
                    let cleanup = OsString::from(format!("{temporary_name_string}{suffix}"));
                    let _ = secure_control::remove_file_if_exists(&project_fd, &cleanup);
                }
                let _ = secure_control::sync_directory(&project_fd);
            }
            initialize
        }

        #[cfg(not(unix))]
        {
            let _ = (canonical_workspace, trusted_control_root, seed);
            Err(capability_error(
                "CapabilityUnavailable: secure control-plane file identity is unavailable on this platform",
            ))
        }
    }

    #[cfg(unix)]
    fn open_initialized_database(
        database_path: &Path,
        expected_identity: (u64, u64, u64),
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<Self> {
        if stable_db_identity(database_path)? != expected_identity {
            return Err(capability_error(
                "CapabilityUnavailable: private database identity changed before SQLite open",
            ));
        }
        let conn = Connection::open_with_flags(
            database_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        if stable_db_identity(database_path)? != expected_identity {
            return Err(capability_error(
                "CapabilityUnavailable: private database identity changed during SQLite open",
            ));
        }
        conn.busy_timeout(Duration::from_secs(supervisor::BUSY_TIMEOUT_SECONDS))?;
        conn.execute("PRAGMA foreign_keys = ON", [])?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.init_schema(seed)?;
        Ok(db)
    }

    fn validate_or_bind_project_identity(
        &self,
        workspace_identity: &[u8],
        project_hash: &str,
        allow_initial_bind: bool,
    ) -> Result<()> {
        let mut connection = self.conn.lock().unwrap();
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored: Option<(Vec<u8>, String)> = tx
            .query_row(
                "SELECT workspace_identity, project_hash
                 FROM project_control_identity WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match stored {
            Some((stored_workspace, stored_hash))
                if stored_workspace == workspace_identity && stored_hash == project_hash => {}
            Some(_) => {
                return Err(capability_error(
                    "CapabilityUnavailable: project control identity mismatch",
                ));
            }
            None if allow_initial_bind => {
                tx.execute(
                    "INSERT INTO project_control_identity
                     (singleton, workspace_identity, project_hash) VALUES (1, ?1, ?2)",
                    params![workspace_identity, project_hash],
                )?;
            }
            None => {
                return Err(capability_error(
                    "CapabilityUnavailable: published project control identity is missing",
                ));
            }
        }
        tx.commit()
    }

    #[cfg(test)]
    pub fn new<P: AsRef<Path>>(project_path: P) -> Result<Self> {
        Self::new_with_runtime_settings_seed(project_path, None)
    }

    #[cfg(test)]
    pub fn new_with_runtime_settings_seed<P: AsRef<Path>>(
        project_path: P,
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<Self> {
        let requested_metadata =
            std::fs::symlink_metadata(project_path.as_ref()).map_err(|error| {
                rusqlite::Error::InvalidParameterName(format!(
                    "workspace metadata could not be read: {}",
                    error
                ))
            })?;
        if requested_metadata.file_type().is_symlink() {
            return Err(rusqlite::Error::InvalidParameterName(
                "CapabilityUnavailable: workspace cannot be a symlink".to_string(),
            ));
        }
        let workspace = project_path.as_ref().canonicalize().map_err(|error| {
            rusqlite::Error::InvalidParameterName(format!(
                "workspace could not be canonicalized: {}",
                error
            ))
        })?;
        let workspace_metadata = std::fs::symlink_metadata(&workspace).map_err(|error| {
            rusqlite::Error::InvalidParameterName(format!(
                "workspace metadata could not be read: {}",
                error
            ))
        })?;
        if !workspace_metadata.is_dir() || workspace_metadata.file_type().is_symlink() {
            return Err(rusqlite::Error::InvalidParameterName(
                "CapabilityUnavailable: workspace must be a regular directory".to_string(),
            ));
        }

        let db_dir = workspace.join(".codemycode");
        match std::fs::symlink_metadata(&db_dir) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(rusqlite::Error::InvalidParameterName(
                    "CapabilityUnavailable: refusing a symlinked project store".to_string(),
                ));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(rusqlite::Error::InvalidParameterName(
                    "CapabilityUnavailable: project store is not a directory".to_string(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&db_dir).map_err(|error| {
                    rusqlite::Error::InvalidParameterName(format!(
                        "failed to create project store: {}",
                        error
                    ))
                })?;
            }
            Err(error) => {
                return Err(rusqlite::Error::InvalidParameterName(format!(
                    "failed to inspect project store: {}",
                    error
                )));
            }
        }
        let canonical_db_dir = db_dir.canonicalize().map_err(|error| {
            rusqlite::Error::InvalidParameterName(format!(
                "project store could not be canonicalized: {}",
                error
            ))
        })?;
        if !canonical_db_dir.starts_with(&workspace) {
            return Err(rusqlite::Error::InvalidParameterName(
                "CapabilityUnavailable: project store resolves outside the workspace".to_string(),
            ));
        }
        let db_path = db_dir.join("project.db");
        ensure_project_db_file(&db_path)?;
        let db_identity_before = stable_db_identity(&db_path)?;
        // Revalidate immediately before opening. Without an openat/no-follow primitive in the
        // current dependency set, a hostile replacement race is reported by the caller rather
        // than silently selecting an external store.
        if db_dir.canonicalize().ok().as_deref() != Some(canonical_db_dir.as_path()) {
            return Err(rusqlite::Error::InvalidParameterName(
                "CapabilityUnavailable: project store changed while it was being prepared"
                    .to_string(),
            ));
        }
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let db_identity_after = stable_db_identity(&db_path)?;
        if db_identity_after != db_identity_before
            || db_dir.canonicalize().ok().as_deref() != Some(canonical_db_dir.as_path())
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "CapabilityUnavailable: project database changed during open".to_string(),
            ));
        }
        conn.busy_timeout(Duration::from_secs(supervisor::BUSY_TIMEOUT_SECONDS))?;
        conn.execute("PRAGMA foreign_keys = ON", [])?;

        let db = DbManager {
            conn: Mutex::new(conn),
        };

        db.init_schema(seed)?;
        Ok(db)
    }

    fn init_schema(&self, seed: Option<&ChatRuntimeSettings>) -> Result<()> {
        let mut connection = self.conn.lock().unwrap();
        connection.execute("PRAGMA foreign_keys = ON", [])?;
        let current_version: i64 =
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if current_version == DB_SCHEMA_VERSION {
            Self::validate_current_schema(&connection)?;
            return Ok(());
        }
        if current_version > DB_SCHEMA_VERSION {
            return Err(rusqlite::Error::InvalidParameterName(
                "database schema version is newer than this runtime".to_string(),
            ));
        }
        // Older versions migrate in one IMMEDIATE transaction. `user_version` is deliberately
        // written last so any DDL/data validation failure rolls the complete step back.
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let conn = tx;

        // Table for Chat Sessions
        conn.execute(
            "CREATE TABLE IF NOT EXISTS chats (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                active_branch_id TEXT,
                active_turn_id INTEGER,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS chat_runtime_settings (
                chat_id TEXT PRIMARY KEY,
                route_connection_id TEXT NOT NULL,
                route_model TEXT NOT NULL,
                mode TEXT NOT NULL DEFAULT 'controlled',
                filesystem TEXT NOT NULL DEFAULT 'ask',
                shell TEXT NOT NULL DEFAULT 'ask',
                network TEXT NOT NULL DEFAULT 'ask',
                language TEXT NOT NULL DEFAULT 'es',
                revision INTEGER NOT NULL DEFAULT 0,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS branches (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                name TEXT NOT NULL,
                created_from_turn_id INTEGER,
                head_turn_id INTEGER,
                is_active INTEGER NOT NULL DEFAULT 0,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(created_from_turn_id) REFERENCES turns(id) ON DELETE SET NULL,
                FOREIGN KEY(head_turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS turns (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                branch_id TEXT NOT NULL,
                parent_turn_id INTEGER,
                ordinal INTEGER NOT NULL,
                user_prompt TEXT NOT NULL,
                assistant_response TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'running',
                checkpoint_before_id TEXT,
                checkpoint_after_id TEXT,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                completed_at DATETIME,
                route_connection_id TEXT NOT NULL DEFAULT '',
                route_model TEXT NOT NULL DEFAULT '',
                policy_revision INTEGER NOT NULL DEFAULT 0,
                snapshot_mode TEXT NOT NULL DEFAULT '',
                snapshot_filesystem TEXT NOT NULL DEFAULT '',
                snapshot_shell TEXT NOT NULL DEFAULT '',
                snapshot_network TEXT NOT NULL DEFAULT '',
                snapshot_language TEXT NOT NULL DEFAULT '',
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(branch_id) REFERENCES branches(id) ON DELETE CASCADE,
                FOREIGN KEY(parent_turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            [],
        )?;

        // Table for Messages
        conn.execute(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                turn_id INTEGER,
                sender TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            [],
        )?;

        // Table for Agent Activations (tracking logs and counters)
        conn.execute(
            "CREATE TABLE IF NOT EXISTS activations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                turn_id INTEGER,
                agent_id TEXT NOT NULL,
                activated_by TEXT NOT NULL,
                input_task TEXT NOT NULL,
                output_response TEXT NOT NULL,
                status TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS checkpoints (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                branch_id TEXT NOT NULL,
                turn_id INTEGER NOT NULL,
                kind TEXT NOT NULL,
                path TEXT NOT NULL,
                file_count INTEGER NOT NULL,
                byte_count INTEGER NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(branch_id) REFERENCES branches(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS tool_calls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT,
                turn_id INTEGER,
                agent_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                input TEXT NOT NULL,
                output TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL,
                evidence_json TEXT,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE SET NULL,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS tool_permission_rules (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                tool_name TEXT NOT NULL,
                input TEXT NOT NULL,
                scope TEXT NOT NULL DEFAULT 'exact',
                pattern TEXT NOT NULL DEFAULT '',
                decision TEXT NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(tool_name, input)
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS chat_tool_permission_rules (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                input TEXT NOT NULL,
                scope TEXT NOT NULL DEFAULT 'exact',
                pattern TEXT NOT NULL DEFAULT '',
                decision TEXT NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(chat_id, tool_name, input),
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE
            )",
            [],
        )?;
        Self::add_column_if_missing(
            &conn,
            "tool_permission_rules",
            "scope",
            "TEXT NOT NULL DEFAULT 'exact'",
        )?;
        Self::add_column_if_missing(
            &conn,
            "tool_permission_rules",
            "pattern",
            "TEXT NOT NULL DEFAULT ''",
        )?;

        // Table for Durable Memory (observations)
        conn.execute(
            "CREATE TABLE IF NOT EXISTS durable_memory (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent_id TEXT NOT NULL,
                key TEXT NOT NULL,
                observation TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
            [],
        )?;

        conn.execute(
            "CREATE VIRTUAL TABLE IF NOT EXISTS durable_memory_fts
             USING fts5(agent_id, key, observation, content='durable_memory', content_rowid='id')",
            [],
        )?;
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS durable_memory_ai AFTER INSERT ON durable_memory BEGIN
                INSERT INTO durable_memory_fts(rowid, agent_id, key, observation)
                VALUES (new.id, new.agent_id, new.key, new.observation);
             END",
            [],
        )?;
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS durable_memory_ad AFTER DELETE ON durable_memory BEGIN
                INSERT INTO durable_memory_fts(durable_memory_fts, rowid, agent_id, key, observation)
                VALUES ('delete', old.id, old.agent_id, old.key, old.observation);
             END",
            [],
        )?;
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS durable_memory_au AFTER UPDATE ON durable_memory BEGIN
                INSERT INTO durable_memory_fts(durable_memory_fts, rowid, agent_id, key, observation)
                VALUES ('delete', old.id, old.agent_id, old.key, old.observation);
                INSERT INTO durable_memory_fts(rowid, agent_id, key, observation)
                VALUES (new.id, new.agent_id, new.key, new.observation);
             END",
            [],
        )?;
        conn.execute(
            "INSERT INTO durable_memory_fts(rowid, agent_id, key, observation)
             SELECT id, agent_id, key, observation FROM durable_memory
             WHERE id NOT IN (SELECT rowid FROM durable_memory_fts)",
            [],
        )?;

        Self::add_column_if_missing(&conn, "chats", "active_branch_id", "TEXT")?;
        Self::add_column_if_missing(&conn, "chats", "active_turn_id", "INTEGER")?;
        Self::add_column_if_missing(&conn, "chats", "created_at", "TEXT NOT NULL DEFAULT ''")?;
        Self::add_column_if_missing(&conn, "messages", "turn_id", "INTEGER")?;
        Self::add_column_if_missing(&conn, "activations", "turn_id", "INTEGER")?;
        Self::add_column_if_missing(&conn, "tool_calls", "turn_id", "INTEGER")?;
        Self::add_column_if_missing(&conn, "tool_calls", "evidence_json", "TEXT")?;
        Self::add_column_if_missing(
            &conn,
            "turns",
            "route_connection_id",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        Self::add_column_if_missing(&conn, "turns", "route_model", "TEXT NOT NULL DEFAULT ''")?;
        Self::add_column_if_missing(
            &conn,
            "turns",
            "policy_revision",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::add_column_if_missing(&conn, "turns", "snapshot_mode", "TEXT NOT NULL DEFAULT ''")?;
        Self::add_column_if_missing(
            &conn,
            "turns",
            "snapshot_filesystem",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        Self::add_column_if_missing(&conn, "turns", "snapshot_shell", "TEXT NOT NULL DEFAULT ''")?;
        Self::add_column_if_missing(
            &conn,
            "turns",
            "snapshot_network",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        Self::add_column_if_missing(
            &conn,
            "turns",
            "snapshot_language",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        Self::add_column_if_missing(
            &conn,
            "chat_runtime_settings",
            "mode",
            "TEXT NOT NULL DEFAULT 'controlled'",
        )?;
        Self::add_column_if_missing(
            &conn,
            "chat_runtime_settings",
            "filesystem",
            "TEXT NOT NULL DEFAULT 'ask'",
        )?;
        Self::add_column_if_missing(
            &conn,
            "chat_runtime_settings",
            "shell",
            "TEXT NOT NULL DEFAULT 'ask'",
        )?;
        Self::add_column_if_missing(
            &conn,
            "chat_runtime_settings",
            "network",
            "TEXT NOT NULL DEFAULT 'ask'",
        )?;
        Self::add_column_if_missing(
            &conn,
            "chat_runtime_settings",
            "language",
            "TEXT NOT NULL DEFAULT 'es'",
        )?;
        Self::add_column_if_missing(
            &conn,
            "chat_runtime_settings",
            "revision",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::add_column_if_missing(
            &conn,
            "chat_runtime_settings",
            "updated_at",
            "TEXT NOT NULL DEFAULT ''",
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS project_control_identity (
                singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                workspace_identity BLOB NOT NULL,
                project_hash TEXT NOT NULL CHECK(length(project_hash) = 64)
            )",
            [],
        )?;

        // Schema inspection, rather than user_version, decides whether legacy child tables need
        // a create/copy/swap rebuild. This also repairs a database whose version marker was stale
        // or manually changed while keeping every DDL/data operation in this transaction.
        Self::migrate_legacy_relationship_tables(&conn)?;
        supervisor::init_supervisor_schema(&conn)?;
        supervisor::migrate_supervisor_v10(&conn)?;
        self.ensure_defaults_for_existing_chats(&conn, seed)?;
        Self::validate_foreign_key_integrity(&conn)?;
        Self::install_schema_manifest(&conn)?;
        conn.execute(&format!("PRAGMA user_version = {}", DB_SCHEMA_VERSION), [])?;
        conn.commit()
    }

    fn normalized_schema_rows(conn: &Connection) -> Result<Vec<String>> {
        let mut statement = conn.prepare(
            "SELECT type, name, tbl_name, COALESCE(sql, '')
             FROM sqlite_schema
             WHERE name NOT LIKE 'sqlite_%'
             ORDER BY type, name, tbl_name",
        )?;
        let rows = statement
            .query_map([], |row| {
                let object_type: String = row.get(0)?;
                let name: String = row.get(1)?;
                let table: String = row.get(2)?;
                let sql: String = row.get(3)?;
                let normalized_sql = sql
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase();
                Ok(format!(
                    "{}:{}|{}:{}|{}:{}|{}:{}",
                    object_type.len(),
                    object_type,
                    name.len(),
                    name,
                    table.len(),
                    table,
                    normalized_sql.len(),
                    normalized_sql
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn schema_manifest_hash(conn: &Connection) -> Result<String> {
        let rows = Self::normalized_schema_rows(conn)?;
        let mut hasher = Sha256::new();
        for row in rows {
            hasher.update((row.len() as u64).to_be_bytes());
            hasher.update(row.as_bytes());
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    fn install_schema_manifest(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE application_schema_manifest (
                singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                schema_hash TEXT NOT NULL CHECK(length(schema_hash) = 64),
                installed_version INTEGER NOT NULL
             );",
        )?;
        let hash = Self::schema_manifest_hash(conn)?;
        conn.execute(
            "INSERT INTO application_schema_manifest(singleton, schema_hash, installed_version)
             VALUES (1, ?1, ?2)",
            params![hash, DB_SCHEMA_VERSION],
        )?;
        Ok(())
    }

    fn validate_current_schema(conn: &Connection) -> Result<()> {
        let stored: (String, i64) = conn.query_row(
            "SELECT schema_hash, installed_version FROM application_schema_manifest
             WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if stored.1 != DB_SCHEMA_VERSION || stored.0 != Self::schema_manifest_hash(conn)? {
            return Err(rusqlite::Error::InvalidParameterName(
                "application schema drift detected".to_string(),
            ));
        }
        supervisor::validate_current_supervisor_schema(conn)?;
        Self::validate_foreign_key_integrity(conn)
    }

    fn relationship_table_specs() -> [RelationshipTableSpec; 3] {
        [
            RelationshipTableSpec {
                name: "messages",
                target_columns: &["id", "chat_id", "turn_id", "sender", "content", "timestamp"],
                source_required_columns: &["id", "chat_id", "sender", "content"],
                foreign_keys: &[
                    ForeignKeyRequirement {
                        from: "chat_id",
                        parent_table: "chats",
                        parent_column: "id",
                        on_delete: "CASCADE",
                    },
                    ForeignKeyRequirement {
                        from: "turn_id",
                        parent_table: "turns",
                        parent_column: "id",
                        on_delete: "SET NULL",
                    },
                ],
            },
            RelationshipTableSpec {
                name: "activations",
                target_columns: &[
                    "id",
                    "chat_id",
                    "turn_id",
                    "agent_id",
                    "activated_by",
                    "input_task",
                    "output_response",
                    "status",
                    "timestamp",
                ],
                source_required_columns: &[
                    "id",
                    "chat_id",
                    "agent_id",
                    "activated_by",
                    "input_task",
                    "output_response",
                    "status",
                ],
                foreign_keys: &[
                    ForeignKeyRequirement {
                        from: "chat_id",
                        parent_table: "chats",
                        parent_column: "id",
                        on_delete: "CASCADE",
                    },
                    ForeignKeyRequirement {
                        from: "turn_id",
                        parent_table: "turns",
                        parent_column: "id",
                        on_delete: "SET NULL",
                    },
                ],
            },
            RelationshipTableSpec {
                name: "tool_calls",
                target_columns: &[
                    "id",
                    "chat_id",
                    "turn_id",
                    "agent_id",
                    "tool_name",
                    "input",
                    "output",
                    "status",
                    "evidence_json",
                    "timestamp",
                ],
                source_required_columns: &[
                    "id",
                    "chat_id",
                    "agent_id",
                    "tool_name",
                    "input",
                    "output",
                    "status",
                ],
                foreign_keys: &[
                    ForeignKeyRequirement {
                        from: "chat_id",
                        parent_table: "chats",
                        parent_column: "id",
                        on_delete: "SET NULL",
                    },
                    ForeignKeyRequirement {
                        from: "turn_id",
                        parent_table: "turns",
                        parent_column: "id",
                        on_delete: "SET NULL",
                    },
                ],
            },
        ]
    }

    fn migrate_legacy_relationship_tables(conn: &Connection) -> Result<()> {
        let specs = Self::relationship_table_specs();
        let mut chat_orphans = [false; 3];
        let mut turn_orphans = [false; 3];

        for (index, spec) in specs.iter().enumerate() {
            if !Self::table_exists(conn, spec.name)? {
                continue;
            }
            chat_orphans[index] = Self::has_orphan_rows(conn, spec.name, "chat_id", false)?;
            turn_orphans[index] = Self::has_orphan_rows(conn, spec.name, "turn_id", true)?;
        }

        // A single stable chat keeps legacy rows queryable without inventing one chat per
        // malformed identifier. The original payload, timestamp, and row id remain untouched;
        // only the invalid relationship is redirected before the new FK can reject it.
        if chat_orphans.iter().any(|orphaned| *orphaned) {
            conn.execute(
                "INSERT OR IGNORE INTO chats (id, title, created_at)
                 VALUES (?1, ?2, ?3)",
                params![
                    LEGACY_RECOVERY_CHAT_ID,
                    LEGACY_RECOVERY_CHAT_TITLE,
                    LEGACY_RECOVERY_TIMESTAMP,
                ],
            )?;
        }

        for (index, spec) in specs.iter().enumerate() {
            if !Self::table_needs_relationship_rebuild(conn, spec)?
                && !chat_orphans[index]
                && !turn_orphans[index]
            {
                continue;
            }
            Self::rebuild_relationship_table(conn, spec)?;
        }
        Ok(())
    }

    fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |_| Ok(()),
        )
        .optional()
        .map(|value| value.is_some())
    }

    fn table_columns(conn: &Connection, table: &str) -> Result<Vec<TableColumnInfo>> {
        let sql = format!("PRAGMA table_info({})", quote_identifier(table));
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            Ok(TableColumnInfo {
                name: row.get(1)?,
                declared_type: row.get(2)?,
                not_null: row.get::<_, i64>(3)? != 0,
                default_value: row.get(4)?,
                primary_key: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    fn foreign_keys(conn: &Connection, table: &str) -> Result<Vec<ForeignKeyInfo>> {
        let sql = format!("PRAGMA foreign_key_list({})", quote_identifier(table));
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            Ok(ForeignKeyInfo {
                parent_table: row.get(2)?,
                from: row.get(3)?,
                parent_column: row.get(4)?,
                on_delete: row.get(6)?,
            })
        })?;
        rows.collect()
    }

    fn table_needs_relationship_rebuild(
        conn: &Connection,
        spec: &RelationshipTableSpec,
    ) -> Result<bool> {
        let columns = Self::table_columns(conn, spec.name)?;
        if !spec
            .target_columns
            .iter()
            .all(|column| columns.iter().any(|actual| actual.name == *column))
        {
            return Ok(true);
        }

        let foreign_keys = Self::foreign_keys(conn, spec.name)?;
        Ok(!spec.foreign_keys.iter().all(|required| {
            foreign_keys.iter().any(|actual| {
                actual.from == required.from
                    && actual.parent_table == required.parent_table
                    && actual.parent_column == required.parent_column
                    && actual.on_delete.eq_ignore_ascii_case(required.on_delete)
            })
        }))
    }

    fn has_orphan_rows(
        conn: &Connection,
        table: &str,
        column: &str,
        nullable: bool,
    ) -> Result<bool> {
        let columns = Self::table_columns(conn, table)?;
        if !columns.iter().any(|actual| actual.name == column) {
            return Ok(false);
        }
        let child_table = quote_identifier(table);
        let child_column = quote_identifier(column);
        let condition = if nullable {
            format!(
                "child.{child_column} IS NOT NULL AND NOT EXISTS (\
                 SELECT 1 FROM turns AS parent_turn WHERE parent_turn.id = child.{child_column})"
            )
        } else {
            format!(
                "child.{child_column} IS NULL OR NOT EXISTS (\
                 SELECT 1 FROM chats AS parent_chat WHERE parent_chat.id = child.{child_column})"
            )
        };
        let sql = format!("SELECT EXISTS(SELECT 1 FROM {child_table} AS child WHERE {condition})");
        conn.query_row(&sql, [], |row| row.get::<_, i64>(0))
            .map(|value| value != 0)
    }

    fn rebuild_relationship_table(conn: &Connection, spec: &RelationshipTableSpec) -> Result<()> {
        let columns = Self::table_columns(conn, spec.name)?;
        for required in spec.source_required_columns {
            if !columns.iter().any(|actual| actual.name == *required) {
                return Err(rusqlite::Error::InvalidParameterName(format!(
                    "legacy table {} is missing required column {}",
                    spec.name, required
                )));
            }
        }

        let legacy_name = match spec.name {
            "messages" => "__codemycode_messages_legacy",
            "activations" => "__codemycode_activations_legacy",
            "tool_calls" => "__codemycode_tool_calls_legacy",
            _ => unreachable!("relationship table spec is exhaustive"),
        };
        if Self::table_exists(conn, legacy_name)? {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "migration source table already exists: {legacy_name}"
            )));
        }

        conn.execute(
            &format!(
                "ALTER TABLE {} RENAME TO {}",
                quote_identifier(spec.name),
                quote_identifier(legacy_name)
            ),
            [],
        )?;

        let known_columns = spec.target_columns;
        let extra_columns: Vec<&TableColumnInfo> = columns
            .iter()
            .filter(|column| !known_columns.iter().any(|known| *known == column.name))
            .collect();
        let extra_definitions = extra_columns
            .iter()
            .map(|column| extra_column_definition(column))
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute(
            &canonical_relationship_table_sql(spec.name, &extra_definitions),
            [],
        )?;

        let destination_columns = spec
            .target_columns
            .iter()
            .map(|column| quote_identifier(column))
            .chain(
                extra_columns
                    .iter()
                    .map(|column| quote_identifier(&column.name)),
            )
            .collect::<Vec<_>>()
            .join(", ");
        let select_columns = spec
            .target_columns
            .iter()
            .map(|column| {
                let source = source_column_reference(&columns, column);
                match *column {
                    "chat_id" => source.map(|value| {
                        format!(
                            "CASE WHEN {value} IS NULL OR NOT EXISTS (\
                             SELECT 1 FROM chats AS parent_chat WHERE parent_chat.id = {value}) \
                             THEN {} ELSE {value} END",
                            quote_sql_literal(LEGACY_RECOVERY_CHAT_ID)
                        )
                    }),
                    "turn_id" => Some(source.map_or_else(
                        || "NULL".to_string(),
                        |value| {
                            format!(
                                "CASE WHEN {value} IS NULL OR EXISTS (\
                                 SELECT 1 FROM turns AS parent_turn WHERE parent_turn.id = {value}) \
                                 THEN {value} ELSE NULL END"
                            )
                        },
                    )),
                    "timestamp" => Some(source.unwrap_or_else(|| "CURRENT_TIMESTAMP".to_string())),
                    "evidence_json" => Some(source.unwrap_or_else(|| "NULL".to_string())),
                    _ => source,
                }
                .ok_or_else(|| {
                    rusqlite::Error::InvalidParameterName(format!(
                        "legacy table {} is missing required column {}",
                        spec.name, column
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .chain(
                extra_columns
                    .iter()
                    .map(|column| source_column_reference(&columns, &column.name).unwrap()),
            )
            .collect::<Vec<_>>()
            .join(", ");
        let copy_sql = format!(
            "INSERT INTO {} ({destination_columns}) SELECT {select_columns} FROM {} AS legacy_row",
            quote_identifier(spec.name),
            quote_identifier(legacy_name),
        );
        conn.execute(&copy_sql, [])?;
        conn.execute(&format!("DROP TABLE {}", quote_identifier(legacy_name)), [])?;
        Ok(())
    }

    fn validate_foreign_key_integrity(conn: &Connection) -> Result<()> {
        let mut statement = conn.prepare("PRAGMA foreign_key_check")?;
        let mut rows = statement.query([])?;
        if let Some(row) = rows.next()? {
            let table: String = row.get(0)?;
            let row_id: Option<i64> = row.get(1)?;
            let parent: String = row.get(2)?;
            let foreign_key_id: i64 = row.get(3)?;
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "foreign key check failed for {table} row {row_id:?}: parent {parent}, constraint {foreign_key_id}"
            )));
        }
        Ok(())
    }

    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        for row in rows {
            if row? == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn add_column_if_missing(
        conn: &Connection,
        table: &str,
        column: &str,
        definition: &str,
    ) -> Result<()> {
        if !Self::column_exists(conn, table, column)? {
            conn.execute(
                &format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, definition),
                [],
            )?;
        }
        Ok(())
    }

    fn timestamp_id(prefix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        format!("{}_{}", prefix, nanos)
    }

    fn ensure_defaults_for_existing_chats(
        &self,
        conn: &Connection,
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<()> {
        let mut stmt = conn.prepare("SELECT id FROM chats")?;
        let chat_ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;

        for chat_id in chat_ids {
            let effective_seed = seed.map(|settings| {
                let mut settings = settings.clone();
                settings.chat_id = chat_id.clone();
                settings
            });
            Self::ensure_chat_defaults_conn(conn, &chat_id, effective_seed.as_ref())?;
        }

        Ok(())
    }

    fn ensure_chat_defaults_conn(
        conn: &Connection,
        chat_id: &str,
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<String> {
        Self::ensure_chat_runtime_settings_conn(conn, chat_id, seed)?;
        let branch_id: Option<String> = conn
            .query_row(
                "SELECT active_branch_id FROM chats WHERE id = ?1",
                params![chat_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        if let Some(branch_id) = branch_id {
            let exists: Option<String> = conn
                .query_row(
                    "SELECT id FROM branches WHERE id = ?1",
                    params![branch_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                return Ok(branch_id);
            }
        }

        let main_branch_id = format!("branch_{}_main", chat_id);
        conn.execute(
            "INSERT OR IGNORE INTO branches (id, chat_id, name, is_active)
             VALUES (?1, ?2, 'main', 1)",
            params![main_branch_id, chat_id],
        )?;
        conn.execute(
            "UPDATE branches SET is_active = CASE WHEN id = ?1 THEN 1 ELSE 0 END WHERE chat_id = ?2",
            params![main_branch_id, chat_id],
        )?;
        conn.execute(
            "UPDATE chats SET active_branch_id = ?1 WHERE id = ?2",
            params![main_branch_id, chat_id],
        )?;

        Ok(main_branch_id)
    }

    fn ensure_chat_runtime_settings_conn(
        conn: &Connection,
        chat_id: &str,
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<()> {
        let settings = seed
            .cloned()
            .unwrap_or_else(|| ChatRuntimeSettings::default_for_chat(chat_id));
        settings.validate(chat_id)?;
        conn.execute(
            "INSERT OR IGNORE INTO chat_runtime_settings
             (chat_id, route_connection_id, route_model, mode, filesystem, shell, network, language, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                chat_id,
                settings.route.connection_id,
                settings.route.model,
                execution_mode_to_db(&settings.policy.mode),
                capability_to_db(&settings.policy.filesystem),
                capability_to_db(&settings.policy.shell),
                capability_to_db(&settings.policy.network),
                settings.language,
                settings.revision,
            ],
        )?;
        Ok(())
    }

    fn chat_runtime_settings_conn(conn: &Connection, chat_id: &str) -> Result<ChatRuntimeSettings> {
        conn.query_row(
            "SELECT chat_id, route_connection_id, route_model, mode, filesystem, shell, network,
                    language, revision, updated_at
             FROM chat_runtime_settings WHERE chat_id = ?1",
            params![chat_id],
            |row| {
                Ok(ChatRuntimeSettings {
                    chat_id: row.get(0)?,
                    route: ModelRoute {
                        connection_id: row.get(1)?,
                        model: row.get(2)?,
                    },
                    policy: ChatSafetyPolicy {
                        mode: execution_mode_from_db(&row.get::<_, String>(3)?),
                        filesystem: capability_from_db(&row.get::<_, String>(4)?),
                        shell: capability_from_db(&row.get::<_, String>(5)?),
                        network: capability_from_db(&row.get::<_, String>(6)?),
                    },
                    language: row.get(7)?,
                    revision: row.get(8)?,
                    updated_at: row.get(9)?,
                })
            },
        )
    }

    // --- Chat Session Ops ---
    pub fn create_chat(&self, id: &str, title: &str) -> Result<()> {
        self.create_chat_with_runtime_settings(id, title, None)
    }

    pub fn create_chat_with_runtime_settings(
        &self,
        id: &str,
        title: &str,
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<()> {
        validate_new_chat_id(id)?;
        if title.trim().is_empty() || title.len() > 256 || title.contains('\0') {
            return Err(rusqlite::Error::InvalidParameterName(
                "invalid chat title".to_string(),
            ));
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO chats (id, title) VALUES (?1, ?2)",
            params![id, title],
        )?;
        Self::ensure_chat_runtime_settings_conn(&tx, id, seed)?;
        Self::ensure_chat_defaults_conn(&tx, id, seed)?;
        tx.commit()
    }

    pub fn get_chat_runtime_settings(&self, chat_id: &str) -> Result<ChatRuntimeSettings> {
        let conn = self.conn.lock().unwrap();
        Self::chat_runtime_settings_conn(&conn, chat_id)
    }

    pub fn list_chat_routes(&self, connection_id: &str) -> Result<Vec<ModelRoute>> {
        let conn = self.conn.lock().unwrap();
        let mut statement = conn.prepare(
            "SELECT DISTINCT route_connection_id, route_model
             FROM chat_runtime_settings
             WHERE route_connection_id = ?1 AND route_model <> ''
             ORDER BY route_model ASC",
        )?;
        let routes = statement
            .query_map(params![connection_id], |row| {
                Ok(ModelRoute {
                    connection_id: row.get(0)?,
                    model: row.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>>>()?;
        Ok(routes)
    }

    pub fn update_chat_runtime_settings(
        &self,
        chat_id: &str,
        settings: &ChatRuntimeSettings,
        expected_revision: i64,
    ) -> Result<ChatRuntimeSettings> {
        settings.validate(chat_id)?;
        let conn = self.conn.lock().unwrap();
        let next_revision = expected_revision.checked_add(1).ok_or_else(|| {
            rusqlite::Error::InvalidParameterName("revision overflow".to_string())
        })?;
        let changed = conn.execute(
            "UPDATE chat_runtime_settings
             SET route_connection_id = ?1, route_model = ?2, mode = ?3, filesystem = ?4,
                 shell = ?5, network = ?6, language = ?7, revision = ?8,
                 updated_at = CURRENT_TIMESTAMP
             WHERE chat_id = ?9 AND revision = ?10",
            params![
                settings.route.connection_id,
                settings.route.model,
                execution_mode_to_db(&settings.policy.mode),
                capability_to_db(&settings.policy.filesystem),
                capability_to_db(&settings.policy.shell),
                capability_to_db(&settings.policy.network),
                settings.language,
                next_revision,
                chat_id,
                expected_revision,
            ],
        )?;
        if changed != 1 {
            return Err(revision_conflict_error());
        }
        Self::chat_runtime_settings_conn(&conn, chat_id)
    }

    pub fn rename_chat(&self, id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chats SET title = ?1 WHERE id = ?2",
            params![title, id],
        )?;
        Ok(())
    }

    pub fn ensure_default_chat(&self) -> Result<String> {
        self.ensure_default_chat_with_runtime_settings(None)
    }

    pub fn ensure_default_chat_with_runtime_settings(
        &self,
        seed: Option<&ChatRuntimeSettings>,
    ) -> Result<String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM chats ORDER BY created_at DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(chat_id) = existing {
            let effective_seed = seed.map(|settings| {
                let mut settings = settings.clone();
                settings.chat_id = chat_id.clone();
                settings
            });
            Self::ensure_chat_runtime_settings_conn(&tx, &chat_id, effective_seed.as_ref())?;
            Self::ensure_chat_defaults_conn(&tx, &chat_id, effective_seed.as_ref())?;
            tx.commit()?;
            return Ok(chat_id);
        }

        let chat_id = "chat_default".to_string();
        tx.execute(
            "INSERT INTO chats (id, title) VALUES (?1, 'Main session')",
            params![chat_id],
        )?;
        let effective_seed = seed.map(|settings| {
            let mut settings = settings.clone();
            settings.chat_id = chat_id.clone();
            settings
        });
        Self::ensure_chat_runtime_settings_conn(&tx, &chat_id, effective_seed.as_ref())?;
        Self::ensure_chat_defaults_conn(&tx, &chat_id, effective_seed.as_ref())?;
        tx.commit()?;
        Ok(chat_id)
    }

    pub fn get_chats(&self) -> Result<Vec<ChatSession>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, created_at, active_branch_id, active_turn_id
             FROM chats ORDER BY created_at DESC",
        )?;
        let chat_iter = stmt.query_map([], |row| {
            Ok(ChatSession {
                id: row.get(0)?,
                title: row.get(1)?,
                created_at: row.get(2)?,
                active_branch_id: row.get(3)?,
                active_turn_id: row.get(4)?,
                runtime_settings: Self::chat_runtime_settings_conn(
                    &conn,
                    &row.get::<_, String>(0)?,
                )?,
            })
        })?;

        let mut chats = Vec::new();
        for chat in chat_iter {
            chats.push(chat?);
        }
        Ok(chats)
    }

    pub fn delete_chat(&self, id: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live_root: Option<String> = tx
            .query_row(
                "SELECT root_run_id FROM orchestrator_runs
                 WHERE chat_id = ?1 AND status IN ('starting', 'running', 'cancelling')
                 LIMIT 1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if live_root.is_some() {
            return Err(rusqlite::Error::InvalidParameterName(
                "OpenRunConflict: chat has a live Supervisor root".to_string(),
            ));
        }
        tx.execute("DELETE FROM chats WHERE id = ?1", params![id])?;
        tx.commit()
    }

    // --- Message Ops ---
    pub fn add_message(&self, chat_id: &str, sender: &str, content: &str) -> Result<i64> {
        self.add_message_for_turn(chat_id, None, sender, content)
    }

    pub fn add_message_for_turn(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
        sender: &str,
        content: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content) VALUES (?1, ?2, ?3, ?4)",
            params![chat_id, turn_id, sender, content],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_messages(&self, chat_id: &str) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_id, sender, content, timestamp FROM messages WHERE chat_id = ?1 ORDER BY id ASC"
        )?;
        let msg_iter = stmt.query_map(params![chat_id], |row| {
            Ok(ChatMessage {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                turn_id: row.get(2)?,
                sender: row.get(3)?,
                content: row.get(4)?,
                timestamp: row.get(5)?,
            })
        })?;

        let mut msgs = Vec::new();
        for msg in msg_iter {
            msgs.push(msg?);
        }
        Ok(msgs)
    }

    pub fn get_messages_until_turn(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
    ) -> Result<Vec<ChatMessage>> {
        let Some(turn_id) = turn_id else {
            return Ok(Vec::new());
        };

        let turn_ids = self.collect_turn_path_ids(turn_id)?;
        if turn_ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.conn.lock().unwrap();
        Self::messages_for_turn_ids_conn(&conn, chat_id, &turn_ids)
    }

    // --- Branch and Turn Ops ---
    pub fn create_turn(
        &self,
        chat_id: &str,
        user_prompt: &str,
        history_mode: &str,
    ) -> Result<ChatTurn> {
        let settings = self.get_chat_runtime_settings(chat_id)?;
        self.create_turn_with_runtime_settings(chat_id, user_prompt, history_mode, &settings)
    }

    pub fn create_turn_with_runtime_settings(
        &self,
        chat_id: &str,
        user_prompt: &str,
        history_mode: &str,
        settings: &ChatRuntimeSettings,
    ) -> Result<ChatTurn> {
        settings.validate(chat_id)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut branch_id = Self::ensure_chat_defaults_conn(&tx, chat_id, Some(settings))?;
        let active_turn_id: Option<i64> = tx
            .query_row(
                "SELECT active_turn_id FROM chats WHERE id = ?1",
                params![chat_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        if history_mode == "fork" {
            if let Some(parent_id) = active_turn_id {
                branch_id = Self::timestamp_id("branch");
                let branch_name = format!(
                    "Fork from #{}",
                    Self::turn_ordinal_conn(&tx, parent_id)?.unwrap_or(parent_id)
                );
                tx.execute(
                    "UPDATE branches SET is_active = 0 WHERE chat_id = ?1",
                    params![chat_id],
                )?;
                tx.execute(
                    "INSERT INTO branches (id, chat_id, name, created_from_turn_id, head_turn_id, is_active)
                     VALUES (?1, ?2, ?3, ?4, ?4, 1)",
                    params![branch_id, chat_id, branch_name, parent_id],
                )?;
                tx.execute(
                    "UPDATE chats SET active_branch_id = ?1 WHERE id = ?2",
                    params![branch_id, chat_id],
                )?;
            }
        } else {
            Self::prune_future_turns_conn(&tx, chat_id, &branch_id, active_turn_id)?;
        }

        let parent_ordinal = match active_turn_id {
            Some(parent_id) => Self::turn_ordinal_conn(&tx, parent_id)?.unwrap_or(0),
            None => 0,
        };
        let ordinal = parent_ordinal + 1;

        tx.execute(
            "INSERT INTO turns
             (chat_id, branch_id, parent_turn_id, ordinal, user_prompt, status,
              route_connection_id, route_model, policy_revision, snapshot_mode,
              snapshot_filesystem, snapshot_shell, snapshot_network, snapshot_language)
             VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                chat_id,
                branch_id,
                active_turn_id,
                ordinal,
                user_prompt,
                settings.route.connection_id,
                settings.route.model,
                settings.revision,
                execution_mode_to_db(&settings.policy.mode),
                capability_to_db(&settings.policy.filesystem),
                capability_to_db(&settings.policy.shell),
                capability_to_db(&settings.policy.network),
                settings.language,
            ],
        )?;
        let turn_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content) VALUES (?1, ?2, 'user', ?3)",
            params![chat_id, turn_id, user_prompt],
        )?;
        tx.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        tx.execute(
            "UPDATE branches SET head_turn_id = ?1, is_active = 1 WHERE id = ?2",
            params![turn_id, branch_id],
        )?;

        tx.commit()?;
        drop(conn);
        self.get_turn(turn_id)
    }

    pub fn complete_turn(
        &self,
        turn_id: i64,
        assistant_response: &str,
        checkpoint_after_id: Option<&str>,
    ) -> Result<()> {
        self.finish_turn(turn_id, assistant_response, "done", checkpoint_after_id)
    }

    pub fn finish_turn(
        &self,
        turn_id: i64,
        assistant_response: &str,
        status: &str,
        checkpoint_after_id: Option<&str>,
    ) -> Result<()> {
        if !matches!(status, "done" | "blocked" | "needs_review") {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "unsupported terminal turn status: {status}"
            )));
        }
        self.finalize_turn_atomically(
            turn_id,
            assistant_response,
            status,
            checkpoint_after_id,
            "ceo",
        )
    }

    pub fn fail_turn(
        &self,
        turn_id: i64,
        error_message: &str,
        checkpoint_after_id: Option<&str>,
    ) -> Result<()> {
        self.finalize_turn_atomically(
            turn_id,
            error_message,
            "failed",
            checkpoint_after_id,
            "system",
        )
    }

    fn finalize_turn_atomically(
        &self,
        turn_id: i64,
        response: &str,
        terminal_status: &str,
        checkpoint_after_id: Option<&str>,
        message_sender: &str,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let current: Option<(String, String, String, String, Option<String>)> = tx
            .query_row(
                "SELECT chat_id, branch_id, status, assistant_response, checkpoint_after_id
                 FROM turns WHERE id = ?1",
                params![turn_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((chat_id, branch_id, current_status, current_response, current_checkpoint)) =
            current
        else {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        };

        if current_status != "running" {
            let terminal_message_total: i64 = tx.query_row(
                "SELECT COUNT(*) FROM messages WHERE turn_id = ?1 AND sender = ?2",
                params![turn_id, message_sender],
                |row| row.get(0),
            )?;
            let terminal_message_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE turn_id = ?1 AND sender = ?2 AND content = ?3",
                params![turn_id, message_sender, response],
                |row| row.get(0),
            )?;
            if current_status == terminal_status
                && current_response == response
                && current_checkpoint.as_deref() == checkpoint_after_id
                && terminal_message_total == 1
                && terminal_message_count == 1
            {
                tx.commit()?;
                return Ok(());
            }
            return Err(turn_finalization_conflict_error());
        }

        let changed = tx.execute(
            "UPDATE turns
             SET assistant_response = ?1, status = ?2, checkpoint_after_id = ?3,
                 completed_at = CURRENT_TIMESTAMP
             WHERE id = ?4 AND status = 'running'",
            params![response, terminal_status, checkpoint_after_id, turn_id],
        )?;
        if changed != 1 {
            return Err(turn_finalization_conflict_error());
        }
        tx.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content)
             VALUES (?1, ?2, ?3, ?4)",
            params![chat_id, turn_id, message_sender, response],
        )?;
        if tx.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )? != 1
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        if tx.execute(
            "UPDATE branches SET head_turn_id = ?1 WHERE id = ?2 AND chat_id = ?3",
            params![turn_id, branch_id, chat_id],
        )? != 1
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.commit()
    }

    pub fn set_turn_checkpoint_before(&self, turn_id: i64, checkpoint_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE turns SET checkpoint_before_id = ?1 WHERE id = ?2",
            params![checkpoint_id, turn_id],
        )?;
        Ok(())
    }

    pub fn restore_turn_pointer(&self, chat_id: &str, turn_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let branch_id: String = conn.query_row(
            "SELECT branch_id FROM turns WHERE id = ?1 AND chat_id = ?2",
            params![turn_id, chat_id],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE branches SET is_active = CASE WHEN id = ?1 THEN 1 ELSE 0 END WHERE chat_id = ?2",
            params![branch_id, chat_id],
        )?;
        conn.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        Ok(())
    }

    pub fn rewind_before_turn(&self, chat_id: &str, turn_id: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let (branch_id, parent_turn_id, ordinal): (String, Option<i64>, i64) = tx.query_row(
            "SELECT branch_id, parent_turn_id, ordinal FROM turns WHERE id = ?1 AND chat_id = ?2",
            params![turn_id, chat_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        tx.execute(
            "DELETE FROM turns WHERE chat_id = ?1 AND branch_id = ?2 AND ordinal >= ?3",
            params![chat_id, branch_id, ordinal],
        )?;
        tx.execute(
            "UPDATE branches SET head_turn_id = ?1, is_active = CASE WHEN id = ?2 THEN 1 ELSE 0 END WHERE chat_id = ?3",
            params![parent_turn_id, branch_id, chat_id],
        )?;
        tx.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, parent_turn_id, chat_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn fork_at_turn(&self, chat_id: &str, turn_id: i64) -> Result<String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let ordinal: i64 = tx.query_row(
            "SELECT ordinal FROM turns WHERE id = ?1 AND chat_id = ?2",
            params![turn_id, chat_id],
            |row| row.get(0),
        )?;
        let branch_id = Self::timestamp_id("branch");
        let branch_name = format!("Fork from #{}", ordinal);
        tx.execute(
            "UPDATE branches SET is_active = 0 WHERE chat_id = ?1",
            params![chat_id],
        )?;
        tx.execute(
            "INSERT INTO branches (id, chat_id, name, created_from_turn_id, head_turn_id, is_active)
             VALUES (?1, ?2, ?3, ?4, ?4, 1)",
            params![branch_id, chat_id, branch_name, turn_id],
        )?;
        tx.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        tx.commit()?;
        Ok(branch_id)
    }

    pub fn add_checkpoint(&self, record: &CheckpointRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO checkpoints (id, chat_id, branch_id, turn_id, kind, path, file_count, byte_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.id,
                record.chat_id,
                record.branch_id,
                record.turn_id,
                record.kind,
                record.path,
                record.file_count,
                record.byte_count,
            ],
        )?;
        Ok(())
    }

    pub fn checkpoint_after_for_turn(&self, turn_id: i64) -> Result<Option<CheckpointRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT c.id, c.chat_id, c.branch_id, c.turn_id, c.kind, c.path, c.file_count, c.byte_count, c.created_at
             FROM checkpoints c
             INNER JOIN turns t ON t.checkpoint_after_id = c.id
             WHERE t.id = ?1",
            params![turn_id],
            |row| {
                Ok(CheckpointRecord {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    branch_id: row.get(2)?,
                    turn_id: row.get(3)?,
                    kind: row.get(4)?,
                    path: row.get(5)?,
                    file_count: row.get(6)?,
                    byte_count: row.get(7)?,
                    created_at: row.get(8)?,
                })
            },
        ).optional()
    }

    pub fn checkpoint_before_for_turn(&self, turn_id: i64) -> Result<Option<CheckpointRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT c.id, c.chat_id, c.branch_id, c.turn_id, c.kind, c.path, c.file_count, c.byte_count, c.created_at
             FROM checkpoints c
             INNER JOIN turns t ON t.checkpoint_before_id = c.id
             WHERE t.id = ?1",
            params![turn_id],
            |row| {
                Ok(CheckpointRecord {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    branch_id: row.get(2)?,
                    turn_id: row.get(3)?,
                    kind: row.get(4)?,
                    path: row.get(5)?,
                    file_count: row.get(6)?,
                    byte_count: row.get(7)?,
                    created_at: row.get(8)?,
                })
            },
        ).optional()
    }

    pub fn get_chat_state(&self, chat_id: &str) -> Result<ChatState> {
        let conn = self.conn.lock().unwrap();
        let (active_branch_id, active_turn_id): (Option<String>, Option<i64>) = conn.query_row(
            "SELECT active_branch_id, active_turn_id FROM chats WHERE id = ?1",
            params![chat_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        let branches = Self::branches_conn(&conn, chat_id)?;
        let turns = match active_turn_id {
            Some(turn_id) => {
                let turn_ids = Self::collect_turn_path_ids_conn(&conn, turn_id)?;
                Self::turns_for_ids_conn(&conn, &turn_ids)?
            }
            None => Vec::new(),
        };
        let turn_ids: Vec<i64> = turns.iter().map(|turn| turn.id).collect();
        let messages = Self::messages_for_turn_ids_conn(&conn, chat_id, &turn_ids)?;

        Ok(ChatState {
            chat_id: chat_id.to_string(),
            active_branch_id,
            active_turn_id,
            branches,
            turns,
            messages,
            runtime_settings: Self::chat_runtime_settings_conn(&conn, chat_id)?,
        })
    }

    fn get_turn(&self, turn_id: i64) -> Result<ChatTurn> {
        let conn = self.conn.lock().unwrap();
        Self::turn_conn(&conn, turn_id)
    }

    fn turn_conn(conn: &Connection, turn_id: i64) -> Result<ChatTurn> {
        conn.query_row(
            "SELECT id, chat_id, branch_id, parent_turn_id, ordinal, user_prompt, assistant_response,
                    status, checkpoint_before_id, checkpoint_after_id, created_at, completed_at,
                    route_connection_id, route_model, policy_revision, snapshot_mode,
                    snapshot_filesystem, snapshot_shell, snapshot_network, snapshot_language
             FROM turns WHERE id = ?1",
            params![turn_id],
            |row| {
                Ok(ChatTurn {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    branch_id: row.get(2)?,
                    parent_turn_id: row.get(3)?,
                    ordinal: row.get(4)?,
                    user_prompt: row.get(5)?,
                    assistant_response: row.get(6)?,
                    status: row.get(7)?,
                    checkpoint_before_id: row.get(8)?,
                    checkpoint_after_id: row.get(9)?,
                    created_at: row.get(10)?,
                    completed_at: row.get(11)?,
                    route_connection_id: row.get(12)?,
                    route_model: row.get(13)?,
                    policy_revision: row.get(14)?,
                    snapshot_mode: row.get(15)?,
                    snapshot_filesystem: row.get(16)?,
                    snapshot_shell: row.get(17)?,
                    snapshot_network: row.get(18)?,
                    snapshot_language: row.get(19)?,
                })
            },
        )
    }

    fn turn_ordinal_conn(conn: &Connection, turn_id: i64) -> Result<Option<i64>> {
        conn.query_row(
            "SELECT ordinal FROM turns WHERE id = ?1",
            params![turn_id],
            |row| row.get(0),
        )
        .optional()
    }

    fn prune_future_turns_conn(
        conn: &Connection,
        chat_id: &str,
        branch_id: &str,
        active_turn_id: Option<i64>,
    ) -> Result<()> {
        match active_turn_id {
            Some(turn_id) => {
                let ordinal = Self::turn_ordinal_conn(conn, turn_id)?.unwrap_or(0);
                conn.execute(
                    "DELETE FROM turns WHERE chat_id = ?1 AND branch_id = ?2 AND ordinal > ?3",
                    params![chat_id, branch_id, ordinal],
                )?;
            }
            None => {
                conn.execute(
                    "DELETE FROM turns WHERE chat_id = ?1 AND branch_id = ?2",
                    params![chat_id, branch_id],
                )?;
            }
        }
        Ok(())
    }

    fn branches_conn(conn: &Connection, chat_id: &str) -> Result<Vec<ChatBranch>> {
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, name, created_from_turn_id, head_turn_id, is_active, created_at
             FROM branches WHERE chat_id = ?1 ORDER BY created_at ASC",
        )?;
        let iter = stmt.query_map(params![chat_id], |row| {
            let is_active: i64 = row.get(5)?;
            Ok(ChatBranch {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                name: row.get(2)?,
                created_from_turn_id: row.get(3)?,
                head_turn_id: row.get(4)?,
                is_active: is_active == 1,
                created_at: row.get(6)?,
            })
        })?;

        let mut branches = Vec::new();
        for item in iter {
            branches.push(item?);
        }
        Ok(branches)
    }

    fn collect_turn_path_ids(&self, turn_id: i64) -> Result<Vec<i64>> {
        let conn = self.conn.lock().unwrap();
        Self::collect_turn_path_ids_conn(&conn, turn_id)
    }

    fn collect_turn_path_ids_conn(conn: &Connection, turn_id: i64) -> Result<Vec<i64>> {
        let mut ids = Vec::new();
        let mut current = Some(turn_id);
        while let Some(id) = current {
            ids.push(id);
            current = conn
                .query_row(
                    "SELECT parent_turn_id FROM turns WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
        }
        ids.reverse();
        Ok(ids)
    }

    fn turns_for_ids_conn(conn: &Connection, turn_ids: &[i64]) -> Result<Vec<ChatTurn>> {
        let mut turns = Vec::new();
        for turn_id in turn_ids {
            turns.push(Self::turn_conn(conn, *turn_id)?);
        }
        Ok(turns)
    }

    fn messages_for_turn_ids_conn(
        conn: &Connection,
        chat_id: &str,
        turn_ids: &[i64],
    ) -> Result<Vec<ChatMessage>> {
        if turn_ids.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT id, chat_id, turn_id, sender, content, timestamp
                 FROM messages WHERE chat_id = ?1 AND turn_id IS NULL ORDER BY id ASC",
            )?;
            let iter = stmt.query_map(params![chat_id], |row| {
                Ok(ChatMessage {
                    id: Some(row.get(0)?),
                    chat_id: row.get(1)?,
                    turn_id: row.get(2)?,
                    sender: row.get(3)?,
                    content: row.get(4)?,
                    timestamp: row.get(5)?,
                })
            })?;
            let mut messages = Vec::new();
            for item in iter {
                messages.push(item?);
            }
            return Ok(messages);
        }

        let mut messages = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_id, sender, content, timestamp
             FROM messages WHERE chat_id = ?1 AND turn_id = ?2 ORDER BY id ASC",
        )?;
        for turn_id in turn_ids {
            let iter = stmt.query_map(params![chat_id, turn_id], |row| {
                Ok(ChatMessage {
                    id: Some(row.get(0)?),
                    chat_id: row.get(1)?,
                    turn_id: row.get(2)?,
                    sender: row.get(3)?,
                    content: row.get(4)?,
                    timestamp: row.get(5)?,
                })
            })?;
            for item in iter {
                messages.push(item?);
            }
        }
        Ok(messages)
    }

    // --- Agent Activation Ops ---
    pub fn add_activation(
        &self,
        chat_id: &str,
        agent_id: &str,
        activated_by: &str,
        input_task: &str,
        status: &str,
    ) -> Result<i64> {
        self.add_activation_for_turn(chat_id, None, agent_id, activated_by, input_task, status)
    }

    pub fn add_activation_for_turn(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
        agent_id: &str,
        activated_by: &str,
        input_task: &str,
        status: &str,
    ) -> Result<i64> {
        if status != "running" {
            return Err(rusqlite::Error::InvalidParameterName(
                "activation intent must start in running state".to_string(),
            ));
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO activations (chat_id, turn_id, agent_id, activated_by, input_task, output_response, status)
             VALUES (?1, ?2, ?3, ?4, ?5, '', ?6)",
            params![chat_id, turn_id, agent_id, activated_by, input_task, status],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn finish_activation(
        &self,
        id: i64,
        response: &str,
        status: ActivationTerminalStatus,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let affected = conn.execute(
            "UPDATE activations
             SET output_response = ?1, status = ?2
             WHERE id = ?3 AND status = 'running'",
            params![response, status.as_str(), id],
        )?;
        if affected == 1 {
            Ok(())
        } else {
            Err(rusqlite::Error::QueryReturnedNoRows)
        }
    }

    pub fn update_activation_response(&self, id: i64, response: &str, status: &str) -> Result<()> {
        let status = ActivationTerminalStatus::parse(status).ok_or_else(|| {
            rusqlite::Error::InvalidParameterName("invalid activation terminal status".to_string())
        })?;
        self.finish_activation(id, response, status)
    }

    pub fn reconcile_running_activations(&self) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let affected = Self::reconcile_running_activations_tx(&tx)?;
        tx.commit()?;
        Ok(affected)
    }

    fn reconcile_running_activations_tx(conn: &Connection) -> Result<usize> {
        conn.execute(
            "UPDATE activations
             SET output_response = CASE
                 WHEN output_response IS NULL OR output_response = '' THEN ?1
                 WHEN instr(output_response, ?1) > 0 THEN output_response
                 ELSE output_response || char(10) || ?1
             END,
             status = 'blocked'
             WHERE status = 'running'
               AND NOT EXISTS (
                   SELECT 1 FROM orchestrator_runs
                   WHERE orchestrator_runs.turn_id = activations.turn_id
               )",
            [],
        )
    }

    pub fn block_running_activations_for_turn(&self, turn_id: i64, reason: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE activations
             SET output_response = CASE
                 WHEN output_response IS NULL OR output_response = '' THEN ?1
                 ELSE output_response
             END,
             status = 'blocked'
             WHERE turn_id = ?2 AND status = 'running'",
            params![reason, turn_id],
        )?;
        Ok(())
    }

    pub fn get_activations(&self, chat_id: &str) -> Result<Vec<AgentActivation>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_id, agent_id, activated_by, input_task, output_response, status, timestamp
             FROM activations WHERE chat_id = ?1 ORDER BY id ASC"
        )?;
        let act_iter = stmt.query_map(params![chat_id], |row| {
            Ok(AgentActivation {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                turn_id: row.get(2)?,
                agent_id: row.get(3)?,
                activated_by: row.get(4)?,
                input_task: row.get(5)?,
                output_response: row.get(6)?,
                status: row.get(7)?,
                timestamp: row.get(8)?,
            })
        })?;

        let mut acts = Vec::new();
        for act in act_iter {
            acts.push(act?);
        }
        Ok(acts)
    }

    pub fn turn_has_write_tool_call(&self, turn_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM tool_calls
             WHERE turn_id = ?1
               AND status = 'done'
               AND tool_name IN ('create_dir', 'create_file', 'write_file', 'append_file', 'edit_file')",
            params![turn_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn turn_agent_has_context_tool_call(&self, turn_id: i64, agent_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM tool_calls
             WHERE turn_id = ?1
               AND agent_id = ?2
               AND status = 'done'
               AND tool_name IN ('read_file', 'list_files', 'grep', 'glob')",
            params![turn_id, agent_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    // --- Tool Call Ops ---
    pub fn add_tool_call(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
        agent_id: &str,
        tool_name: &str,
        input: &str,
        status: &str,
    ) -> Result<i64> {
        if status != "running" {
            return Err(rusqlite::Error::InvalidParameterName(
                "tool call intent must start in running state".to_string(),
            ));
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tool_calls (chat_id, turn_id, agent_id, tool_name, input, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![chat_id, turn_id, agent_id, tool_name, input, status],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn update_tool_call_output(&self, id: i64, output: &str, status: &str) -> Result<()> {
        self.finish_tool_call(id, output, status, None)
    }

    pub fn finish_tool_call(
        &self,
        id: i64,
        output: &str,
        status: &str,
        evidence_json: Option<&str>,
    ) -> Result<()> {
        if !is_valid_tool_call_terminal_status(status) {
            return Err(rusqlite::Error::InvalidParameterName(
                "invalid tool call terminal status".to_string(),
            ));
        }
        if let Some(evidence_json) = evidence_json {
            validate_evidence_json(evidence_json)?;
        }
        let conn = self.conn.lock().unwrap();
        let affected = conn.execute(
            "UPDATE tool_calls
             SET output = ?1, status = ?2, evidence_json = ?3
             WHERE id = ?4 AND status = 'running'",
            params![output, status, evidence_json, id],
        )?;
        if affected == 1 {
            Ok(())
        } else {
            Err(rusqlite::Error::QueryReturnedNoRows)
        }
    }

    pub fn get_tool_calls(&self, chat_id: &str) -> Result<Vec<ToolCallRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_id, agent_id, tool_name, input, output, status, evidence_json, timestamp
             FROM tool_calls WHERE chat_id = ?1 ORDER BY id ASC",
        )?;
        let iter = stmt.query_map(params![chat_id], |row| {
            Ok(ToolCallRecord {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                turn_id: row.get(2)?,
                agent_id: row.get(3)?,
                tool_name: row.get(4)?,
                input: row.get(5)?,
                output: row.get(6)?,
                status: row.get(7)?,
                evidence_json: row.get(8)?,
                timestamp: row.get(9)?,
            })
        })?;

        let mut calls = Vec::new();
        for item in iter {
            calls.push(item?);
        }
        Ok(calls)
    }

    pub fn add_tool_permission_rule(
        &self,
        tool_name: &str,
        input: &str,
        scope: &str,
        pattern: &str,
        decision: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tool_permission_rules (tool_name, input, scope, pattern, decision)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(tool_name, input) DO UPDATE SET
                scope = excluded.scope,
                pattern = excluded.pattern,
                decision = excluded.decision",
            params![tool_name, input, scope, pattern, decision],
        )?;
        Ok(())
    }

    pub fn exact_tool_permission_decision(
        &self,
        tool_name: &str,
        input: &str,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT decision FROM tool_permission_rules
             WHERE tool_name = ?1 AND input = ?2 AND scope = 'exact'",
            params![tool_name, input],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn scoped_tool_permission_rules(&self, tool_name: &str) -> Result<Vec<ToolPermissionRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, tool_name, input, scope, pattern, decision, created_at
             FROM tool_permission_rules
             WHERE tool_name = ?1 AND scope != 'exact'
             ORDER BY created_at DESC, id DESC",
        )?;
        let iter = stmt.query_map(params![tool_name], |row| {
            Ok(ToolPermissionRule {
                id: Some(row.get(0)?),
                chat_id: LEGACY_PERMISSION_SCOPE.to_string(),
                tool_name: row.get(1)?,
                input: row.get(2)?,
                scope: row.get(3)?,
                pattern: row.get(4)?,
                decision: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;

        let mut rules = Vec::new();
        for item in iter {
            rules.push(item?);
        }
        Ok(rules)
    }

    pub fn get_tool_permission_rules(&self) -> Result<Vec<ToolPermissionRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, tool_name, input, scope, pattern, decision, created_at
             FROM tool_permission_rules ORDER BY created_at DESC, id DESC",
        )?;
        let iter = stmt.query_map([], |row| {
            Ok(ToolPermissionRule {
                id: Some(row.get(0)?),
                chat_id: LEGACY_PERMISSION_SCOPE.to_string(),
                tool_name: row.get(1)?,
                input: row.get(2)?,
                scope: row.get(3)?,
                pattern: row.get(4)?,
                decision: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;

        let mut rules = Vec::new();
        for item in iter {
            rules.push(item?);
        }
        Ok(rules)
    }

    pub fn delete_tool_permission_rule(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM tool_permission_rules WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn add_chat_tool_permission_rule(
        &self,
        chat_id: &str,
        tool_name: &str,
        input: &str,
        scope: &str,
        pattern: &str,
        decision: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chat_tool_permission_rules
             (chat_id, tool_name, input, scope, pattern, decision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(chat_id, tool_name, input) DO UPDATE SET
                scope = excluded.scope,
                pattern = excluded.pattern,
                decision = excluded.decision",
            params![chat_id, tool_name, input, scope, pattern, decision],
        )?;
        Ok(())
    }

    pub fn exact_chat_tool_permission_decision(
        &self,
        chat_id: &str,
        tool_name: &str,
        input: &str,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT decision FROM chat_tool_permission_rules
             WHERE chat_id = ?1 AND tool_name = ?2 AND input = ?3 AND scope = 'exact'",
            params![chat_id, tool_name, input],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn scoped_chat_tool_permission_rules(
        &self,
        chat_id: &str,
        tool_name: &str,
    ) -> Result<Vec<ToolPermissionRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, tool_name, input, scope, pattern, decision, created_at
             FROM chat_tool_permission_rules
             WHERE chat_id = ?1 AND tool_name = ?2 AND scope != 'exact'
             ORDER BY created_at DESC, id DESC",
        )?;
        let iter = stmt.query_map(params![chat_id, tool_name], |row| {
            Ok(ToolPermissionRule {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                tool_name: row.get(2)?,
                input: row.get(3)?,
                scope: row.get(4)?,
                pattern: row.get(5)?,
                decision: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?;
        iter.collect()
    }

    pub fn get_chat_tool_permission_rules(&self, chat_id: &str) -> Result<Vec<ToolPermissionRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, tool_name, input, scope, pattern, decision, created_at
             FROM chat_tool_permission_rules WHERE chat_id = ?1
             ORDER BY created_at DESC, id DESC",
        )?;
        let iter = stmt.query_map(params![chat_id], |row| {
            Ok(ToolPermissionRule {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                tool_name: row.get(2)?,
                input: row.get(3)?,
                scope: row.get(4)?,
                pattern: row.get(5)?,
                decision: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?;
        iter.collect()
    }

    pub fn delete_chat_tool_permission_rule(&self, chat_id: &str, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM chat_tool_permission_rules WHERE chat_id = ?1 AND id = ?2",
            params![chat_id, id],
        )?;
        Ok(())
    }

    // --- Durable Memory Ops ---
    pub fn add_durable_memory(&self, agent_id: &str, key: &str, observation: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO durable_memory (agent_id, key, observation) VALUES (?1, ?2, ?3)",
            params![agent_id, key, observation],
        )?;
        Ok(())
    }

    pub fn get_durable_memories(&self) -> Result<Vec<DurableMemory>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, agent_id, key, observation, timestamp
             FROM durable_memory ORDER BY timestamp DESC, id DESC",
        )?;
        let iter = stmt.query_map([], |row| {
            Ok(DurableMemory {
                id: Some(row.get(0)?),
                agent_id: row.get(1)?,
                key: row.get(2)?,
                observation: row.get(3)?,
                timestamp: row.get(4)?,
            })
        })?;

        let mut memories = Vec::new();
        for item in iter {
            memories.push(item?);
        }
        Ok(memories)
    }

    pub fn update_durable_memory(
        &self,
        id: i64,
        agent_id: &str,
        key: &str,
        observation: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE durable_memory SET agent_id = ?1, key = ?2, observation = ?3 WHERE id = ?4",
            params![agent_id, key, observation, id],
        )?;
        Ok(())
    }

    pub fn delete_durable_memory(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM durable_memory WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn search_durable_memory(&self, query: &str) -> Result<Vec<DurableMemory>> {
        let conn = self.conn.lock().unwrap();
        if let Some(fts_query) = Self::memory_fts_query(query) {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.agent_id, m.key, m.observation, m.timestamp
                 FROM durable_memory_fts f
                 INNER JOIN durable_memory m ON m.id = f.rowid
                 WHERE durable_memory_fts MATCH ?1
                 ORDER BY bm25(durable_memory_fts), m.timestamp DESC
                 LIMIT 5",
            )?;
            let mem_iter = stmt.query_map(params![fts_query], |row| {
                Ok(DurableMemory {
                    id: Some(row.get(0)?),
                    agent_id: row.get(1)?,
                    key: row.get(2)?,
                    observation: row.get(3)?,
                    timestamp: row.get(4)?,
                })
            });

            if let Ok(iter) = mem_iter {
                let mut memory = Vec::new();
                for mem in iter {
                    memory.push(mem?);
                }
                if !memory.is_empty() {
                    return Ok(memory);
                }
            }
        }

        let pattern = format!("%{}%", query.trim());
        let mut stmt = conn.prepare(
            "SELECT id, agent_id, key, observation, timestamp 
             FROM durable_memory 
             WHERE key LIKE ?1 OR observation LIKE ?1 
             ORDER BY timestamp DESC LIMIT 5",
        )?;
        let mem_iter = stmt.query_map(params![pattern], |row| {
            Ok(DurableMemory {
                id: Some(row.get(0)?),
                agent_id: row.get(1)?,
                key: row.get(2)?,
                observation: row.get(3)?,
                timestamp: row.get(4)?,
            })
        })?;

        let mut memory = Vec::new();
        for mem in mem_iter {
            memory.push(mem?);
        }
        Ok(memory)
    }

    fn memory_fts_query(query: &str) -> Option<String> {
        let tokens = query
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .map(str::trim)
            .filter(|token| token.len() >= 3)
            .take(8)
            .map(|token| format!("{}*", token))
            .collect::<Vec<_>>();

        if tokens.is_empty() {
            None
        } else {
            Some(tokens.join(" OR "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_chat_settings_revision_conflict, ActivationTerminalStatus, CapabilityDecision,
        ChatRuntimeSettings, ChatSafetyPolicy, DbManager, DB_SCHEMA_VERSION,
        LEGACY_RECOVERY_CHAT_ID,
    };
    use crate::runtime_config::{ExecutionMode, ModelRoute};
    use rusqlite::{params, Connection, OptionalExtension};
    use std::fs;
    use std::sync::Arc;

    fn temp_project_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "codemycode-db-{}-{}",
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn has_cascade_fk(
        connection: &Connection,
        table: &str,
        child_column: &str,
        parent_table: &str,
    ) -> bool {
        let sql = format!("PRAGMA foreign_key_list({table})");
        let mut statement = connection.prepare(&sql).unwrap();
        let matches = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(6)?,
                ))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .any(|(parent, child, referenced, on_delete)| {
                parent == parent_table
                    && child == child_column
                    && referenced == "id"
                    && on_delete.eq_ignore_ascii_case("CASCADE")
            });
        matches
    }

    fn has_set_null_fk(
        connection: &Connection,
        table: &str,
        child_column: &str,
        parent_table: &str,
    ) -> bool {
        let sql = format!("PRAGMA foreign_key_list({table})");
        let mut statement = connection.prepare(&sql).unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(6)?,
                ))
            })
            .unwrap();
        let matches = rows
            .map(|row| row.unwrap())
            .any(|(parent, child, referenced, on_delete)| {
                parent == parent_table
                    && child == child_column
                    && referenced == "id"
                    && on_delete.eq_ignore_ascii_case("SET NULL")
            });
        matches
    }

    fn create_legacy_parent_schema(connection: &Connection) {
        connection
            .execute_batch(
                "CREATE TABLE chats (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    active_branch_id TEXT,
                    active_turn_id INTEGER,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE branches (
                    id TEXT PRIMARY KEY,
                    chat_id TEXT NOT NULL,
                    name TEXT NOT NULL,
                    created_from_turn_id INTEGER,
                    head_turn_id INTEGER,
                    is_active INTEGER NOT NULL,
                    created_at TEXT NOT NULL,
                    FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                    FOREIGN KEY(created_from_turn_id) REFERENCES turns(id) ON DELETE SET NULL,
                    FOREIGN KEY(head_turn_id) REFERENCES turns(id) ON DELETE SET NULL
                );
                CREATE TABLE turns (
                    id INTEGER PRIMARY KEY,
                    chat_id TEXT NOT NULL,
                    branch_id TEXT NOT NULL,
                    parent_turn_id INTEGER,
                    ordinal INTEGER NOT NULL,
                    user_prompt TEXT NOT NULL,
                    assistant_response TEXT NOT NULL,
                    status TEXT NOT NULL,
                    checkpoint_before_id TEXT,
                    checkpoint_after_id TEXT,
                    created_at TEXT NOT NULL,
                    completed_at TEXT,
                    FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                    FOREIGN KEY(branch_id) REFERENCES branches(id) ON DELETE CASCADE,
                    FOREIGN KEY(parent_turn_id) REFERENCES turns(id) ON DELETE SET NULL
                );
                INSERT INTO chats (id, title, created_at)
                    VALUES ('legacy-chat', 'Legacy', '2026-01-01 00:00:00');
                INSERT INTO branches (id, chat_id, name, is_active, created_at)
                    VALUES ('legacy-branch', 'legacy-chat', 'main', 1, '2026-01-01 00:00:01');
                INSERT INTO turns (
                    id, chat_id, branch_id, ordinal, user_prompt, assistant_response,
                    status, created_at, completed_at
                ) VALUES (
                    42, 'legacy-chat', 'legacy-branch', 1, 'legacy prompt',
                    'legacy response', 'done', '2026-01-01 00:00:02',
                    '2026-01-01 00:00:03'
                );
                UPDATE branches SET head_turn_id = 42 WHERE id = 'legacy-branch';
                UPDATE chats SET active_branch_id = 'legacy-branch', active_turn_id = 42
                    WHERE id = 'legacy-chat';",
            )
            .unwrap();
    }

    fn create_legacy_relationship_tables(
        connection: &Connection,
        include_turn_columns: bool,
        include_tool_evidence: bool,
    ) {
        let message_turn = if include_turn_columns {
            ", turn_id INTEGER"
        } else {
            ""
        };
        let activation_turn = if include_turn_columns {
            ", turn_id INTEGER"
        } else {
            ""
        };
        let tool_turn = if include_turn_columns {
            ", turn_id INTEGER"
        } else {
            ""
        };
        let tool_evidence = if include_tool_evidence {
            ", evidence_json TEXT"
        } else {
            ""
        };
        let schema = format!(
            "CREATE TABLE messages (
                 id INTEGER PRIMARY KEY,
                 chat_id TEXT NOT NULL{message_turn},
                 sender TEXT NOT NULL,
                 content TEXT NOT NULL,
                 timestamp TEXT NOT NULL
             );
             CREATE TABLE activations (
                 id INTEGER PRIMARY KEY,
                 chat_id TEXT NOT NULL{activation_turn},
                 agent_id TEXT NOT NULL,
                 activated_by TEXT NOT NULL,
                 input_task TEXT NOT NULL,
                 output_response TEXT NOT NULL,
                 status TEXT NOT NULL,
                 timestamp TEXT NOT NULL
             );
             CREATE TABLE tool_calls (
                 id INTEGER PRIMARY KEY,
                 chat_id TEXT NOT NULL{tool_turn},
                 agent_id TEXT NOT NULL,
                 tool_name TEXT NOT NULL,
                 input TEXT NOT NULL,
                 output TEXT NOT NULL,
                 status TEXT NOT NULL{tool_evidence},
                 timestamp TEXT NOT NULL
             );",
        );
        connection.execute_batch(&schema).unwrap();

        if include_turn_columns {
            connection
                .execute(
                    "INSERT INTO messages
                     (id, chat_id, turn_id, sender, content, timestamp)
                     VALUES (11, 'legacy-chat', 42, 'user', 'legacy message', '2026-01-01 00:00:04')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO activations
                     (id, chat_id, turn_id, agent_id, activated_by, input_task,
                      output_response, status, timestamp)
                     VALUES (12, 'legacy-chat', 42, 'cto', 'ceo', 'legacy task',
                             'legacy activation', 'done', '2026-01-01 00:00:05')",
                    [],
                )
                .unwrap();
            if include_tool_evidence {
                connection
                    .execute(
                        "INSERT INTO tool_calls
                         (id, chat_id, turn_id, agent_id, tool_name, input, output,
                          status, evidence_json, timestamp)
                         VALUES (13, 'legacy-chat', 42, 'cto', 'read_file', '{}',
                                 'legacy tool', 'done', ?1, '2026-01-01 00:00:06')",
                        params![r#"{"version":1,"kind":"non_process"}"#],
                    )
                    .unwrap();
            } else {
                connection
                    .execute(
                        "INSERT INTO tool_calls
                         (id, chat_id, turn_id, agent_id, tool_name, input, output,
                          status, timestamp)
                         VALUES (13, 'legacy-chat', 42, 'cto', 'read_file', '{}',
                                 'legacy tool', 'done', '2026-01-01 00:00:06')",
                        [],
                    )
                    .unwrap();
            }
        } else {
            connection
                .execute(
                    "INSERT INTO messages
                     (id, chat_id, sender, content, timestamp)
                     VALUES (11, 'legacy-chat', 'user', 'legacy message', '2026-01-01 00:00:04')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO activations
                     (id, chat_id, agent_id, activated_by, input_task,
                      output_response, status, timestamp)
                     VALUES (12, 'legacy-chat', 'cto', 'ceo', 'legacy task',
                             'legacy activation', 'done', '2026-01-01 00:00:05')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO tool_calls
                     (id, chat_id, agent_id, tool_name, input, output,
                      status, timestamp)
                     VALUES (13, 'legacy-chat', 'cto', 'read_file', '{}',
                             'legacy tool', 'done', '2026-01-01 00:00:06')",
                    [],
                )
                .unwrap();
        }
    }

    fn relationship_snapshot(db: &DbManager, chat_id: &str) -> String {
        format!(
            "messages={:?};activations={:?};tools={:?}",
            db.get_messages(chat_id).unwrap(),
            db.get_activations(chat_id).unwrap(),
            db.get_tool_calls(chat_id).unwrap()
        )
    }

    #[test]
    fn v1_messages_without_foreign_keys_are_rebuilt_with_cascades() {
        let root = temp_project_path("migration-v1-real");
        let db_dir = root.join(".codemycode");
        fs::create_dir_all(&db_dir).unwrap();
        let database_path = db_dir.join("project.db");
        {
            let connection = Connection::open(&database_path).unwrap();
            create_legacy_parent_schema(&connection);
            connection
                .execute(
                    "CREATE TABLE messages (
                         id INTEGER PRIMARY KEY,
                         chat_id TEXT NOT NULL,
                         sender TEXT NOT NULL,
                         content TEXT NOT NULL,
                         timestamp TEXT NOT NULL
                     )",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages (id, chat_id, sender, content, timestamp)
                     VALUES (11, 'legacy-chat', 'user', 'preserve v1', '2026-01-01 00:00:04')",
                    [],
                )
                .unwrap();
            connection.execute("PRAGMA user_version = 1", []).unwrap();
        }

        let db = DbManager::new(&root).unwrap();
        let connection = Connection::open(&database_path).unwrap();
        assert!(has_cascade_fk(&connection, "messages", "chat_id", "chats"));
        assert!(has_set_null_fk(&connection, "messages", "turn_id", "turns"));
        assert_eq!(
            db.get_messages("legacy-chat").unwrap()[0].content,
            "preserve v1"
        );
        drop(connection);

        db.delete_chat("legacy-chat").unwrap();
        assert!(db.get_messages("legacy-chat").unwrap().is_empty());
        drop(db);
        let connection = Connection::open(&database_path).unwrap();
        let remaining: i64 = connection
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, DB_SCHEMA_VERSION);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn representative_v2_to_v4_relationship_rows_keep_values_and_are_idempotent() {
        for (version, include_turn_columns, include_tool_evidence) in
            [(2, false, false), (3, true, false), (4, true, true)]
        {
            let root = temp_project_path(&format!("migration-v{version}-values"));
            let db_dir = root.join(".codemycode");
            fs::create_dir_all(&db_dir).unwrap();
            let database_path = db_dir.join("project.db");
            {
                let connection = Connection::open(&database_path).unwrap();
                create_legacy_parent_schema(&connection);
                create_legacy_relationship_tables(
                    &connection,
                    include_turn_columns,
                    include_tool_evidence,
                );
                connection
                    .execute(&format!("PRAGMA user_version = {version}"), [])
                    .unwrap();
            }

            let db = DbManager::new(&root).unwrap();
            let message = &db.get_messages("legacy-chat").unwrap()[0];
            assert_eq!(message.id, Some(11));
            assert_eq!(message.turn_id, include_turn_columns.then_some(42));
            assert_eq!(message.content, "legacy message");
            assert_eq!(message.timestamp, "2026-01-01 00:00:04");
            let activation = &db.get_activations("legacy-chat").unwrap()[0];
            assert_eq!(activation.id, Some(12));
            assert_eq!(activation.turn_id, include_turn_columns.then_some(42));
            assert_eq!(activation.output_response, "legacy activation");
            assert_eq!(activation.status, "done");
            let tool = &db.get_tool_calls("legacy-chat").unwrap()[0];
            assert_eq!(tool.id, Some(13));
            assert_eq!(tool.turn_id, include_turn_columns.then_some(42));
            assert_eq!(tool.output, "legacy tool");
            assert_eq!(
                tool.evidence_json.as_deref(),
                include_tool_evidence.then_some(r#"{"version":1,"kind":"non_process"}"#)
            );
            let first = relationship_snapshot(&db, "legacy-chat");
            drop(db);

            let db = DbManager::new(&root).unwrap();
            assert_eq!(relationship_snapshot(&db, "legacy-chat"), first);
            let connection = Connection::open(&database_path).unwrap();
            for table in ["messages", "activations", "tool_calls"] {
                if table == "tool_calls" {
                    assert!(has_set_null_fk(&connection, table, "chat_id", "chats"));
                } else {
                    assert!(has_cascade_fk(&connection, table, "chat_id", "chats"));
                }
                assert!(has_set_null_fk(&connection, table, "turn_id", "turns"));
            }
            let version_after: i64 = connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version_after, DB_SCHEMA_VERSION);
            drop(connection);
            drop(db);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn legacy_orphan_chat_is_recovered_and_dangling_turns_become_null() {
        let root = temp_project_path("migration-orphans");
        let db_dir = root.join(".codemycode");
        fs::create_dir_all(&db_dir).unwrap();
        let database_path = db_dir.join("project.db");
        {
            let connection = Connection::open(&database_path).unwrap();
            create_legacy_parent_schema(&connection);
            create_legacy_relationship_tables(&connection, true, true);
            connection
                .execute_batch(
                    "UPDATE messages SET chat_id = 'missing-chat', turn_id = 999 WHERE id = 11;
                     UPDATE activations SET chat_id = 'missing-chat', turn_id = 999 WHERE id = 12;
                     UPDATE tool_calls SET chat_id = 'missing-chat', turn_id = 999 WHERE id = 13;",
                )
                .unwrap();
            connection.execute("PRAGMA user_version = 4", []).unwrap();
        }

        let db = DbManager::new(&root).unwrap();
        let messages = db.get_messages(LEGACY_RECOVERY_CHAT_ID).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, Some(11));
        assert_eq!(messages[0].chat_id, LEGACY_RECOVERY_CHAT_ID);
        assert_eq!(messages[0].turn_id, None);
        assert_eq!(messages[0].content, "legacy message");
        let activations = db.get_activations(LEGACY_RECOVERY_CHAT_ID).unwrap();
        assert_eq!(activations.len(), 1);
        assert_eq!(activations[0].id, Some(12));
        assert_eq!(activations[0].chat_id, LEGACY_RECOVERY_CHAT_ID);
        assert_eq!(activations[0].turn_id, None);
        assert_eq!(activations[0].input_task, "legacy task");
        let tools = db.get_tool_calls(LEGACY_RECOVERY_CHAT_ID).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].id, Some(13));
        assert_eq!(tools[0].chat_id, LEGACY_RECOVERY_CHAT_ID);
        assert_eq!(tools[0].turn_id, None);
        assert_eq!(tools[0].input, "{}");
        assert_eq!(
            tools[0].evidence_json.as_deref(),
            Some(r#"{"version":1,"kind":"non_process"}"#)
        );
        assert!(db
            .get_chats()
            .unwrap()
            .iter()
            .any(|chat| chat.id == LEGACY_RECOVERY_CHAT_ID));
        let first = relationship_snapshot(&db, LEGACY_RECOVERY_CHAT_ID);
        drop(db);

        let db = DbManager::new(&root).unwrap();
        assert_eq!(relationship_snapshot(&db, LEGACY_RECOVERY_CHAT_ID), first);
        assert_eq!(db.get_messages(LEGACY_RECOVERY_CHAT_ID).unwrap().len(), 1);
        assert_eq!(
            db.get_activations(LEGACY_RECOVERY_CHAT_ID).unwrap().len(),
            1
        );
        assert_eq!(db.get_tool_calls(LEGACY_RECOVERY_CHAT_ID).unwrap().len(), 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_relationship_copy_rolls_back_schema_rows_and_version() {
        let root = temp_project_path("migration-copy-rollback");
        let db_dir = root.join(".codemycode");
        fs::create_dir_all(&db_dir).unwrap();
        let database_path = db_dir.join("project.db");
        {
            let connection = Connection::open(&database_path).unwrap();
            create_legacy_parent_schema(&connection);
            connection
                .execute(
                    "CREATE TABLE messages (
                         id INTEGER PRIMARY KEY,
                         chat_id TEXT,
                         sender TEXT,
                         content TEXT,
                         timestamp TEXT
                     )",
                    [],
                )
                .unwrap();
            // Null sender/content deliberately inject a failure at the canonical copy's NOT NULL
            // boundary. The old table and its data must survive the transaction unchanged.
            connection
                .execute(
                    "INSERT INTO messages (id, chat_id, sender, content, timestamp)
                     VALUES (99, 'legacy-chat', NULL, NULL, '2026-01-01 00:00:09')",
                    [],
                )
                .unwrap();
            connection.execute("PRAGMA user_version = 4", []).unwrap();
        }

        assert!(DbManager::new(&root).is_err());
        let connection = Connection::open(&database_path).unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 4);
        let columns: Vec<String> = connection
            .prepare("PRAGMA table_info(messages)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(
            columns,
            vec!["id", "chat_id", "sender", "content", "timestamp"]
        );
        assert!(!has_cascade_fk(&connection, "messages", "chat_id", "chats"));
        let row: (Option<String>, Option<String>) = connection
            .query_row(
                "SELECT sender, content FROM messages WHERE id = 99",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (None, None));
        let settings_table: Option<String> = connection
            .query_row(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name = 'chat_runtime_settings'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(settings_table, None);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleting_chat_removes_messages_and_activations() {
        let root = temp_project_path("cascade");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        db.create_chat("chat-a", "Audit").unwrap();
        db.add_message("chat-a", "user", "hello").unwrap();
        db.add_activation("chat-a", "ceo", "user", "task", "running")
            .unwrap();

        db.delete_chat("chat-a").unwrap();

        assert!(db.get_messages("chat-a").unwrap().is_empty());
        assert!(db.get_activations("chat-a").unwrap().is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_chat_rejects_identifiers_that_are_not_safe_opaque_ids() {
        let root = temp_project_path("chat-id-validation");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        for invalid in ["", "../outside", "nested/chat", "chat with spaces", "💥"] {
            assert!(db.create_chat(invalid, "Unsafe").is_err(), "{invalid}");
        }
        db.create_chat("chat-safe_01", "Safe").unwrap();

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tool_call_finalization_is_a_single_running_state_cas() {
        let root = temp_project_path("tool-call-cas");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("tool-cas-chat", "Tool CAS").unwrap();
        assert!(db
            .add_tool_call("missing-chat", None, "agent", "write_file", "{}", "running",)
            .is_err());
        let id = db
            .add_tool_call("tool-cas-chat", None, "agent", "read_file", "{}", "running")
            .unwrap();

        db.update_tool_call_output(id, "first", "done").unwrap();
        assert!(db.update_tool_call_output(id, "second", "done").is_err());
        let call = db
            .get_tool_calls("tool-cas-chat")
            .unwrap()
            .into_iter()
            .find(|call| call.id == Some(id))
            .unwrap();
        assert_eq!(call.status, "done");
        assert_eq!(call.output, "first");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn activation_terminal_cas_is_first_wins_and_turn_id_round_trips() {
        let root = temp_project_path("activation-terminal-cas");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("activation-chat", "Activation").unwrap();
        let turn = db
            .create_turn("activation-chat", "task", "replace")
            .unwrap();
        let id = db
            .add_activation_for_turn(
                "activation-chat",
                Some(turn.id),
                "cto",
                "ceo",
                "task",
                "running",
            )
            .unwrap();

        assert!(db
            .finish_activation(id, "done once", ActivationTerminalStatus::Done)
            .is_ok());
        assert!(db
            .finish_activation(id, "late", ActivationTerminalStatus::Failed)
            .is_err());
        assert!(db
            .update_activation_response(id, "invalid", "not_terminal")
            .is_err());

        let activation = db
            .get_activations("activation-chat")
            .unwrap()
            .into_iter()
            .find(|activation| activation.id == Some(id))
            .unwrap();
        assert_eq!(activation.turn_id, Some(turn.id));
        assert_eq!(activation.status, "done");
        assert_eq!(activation.output_response, "done once");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn activation_terminal_cas_allows_only_one_concurrent_winner() {
        let root = temp_project_path("activation-concurrent-cas");
        fs::create_dir_all(&root).unwrap();
        let db = Arc::new(DbManager::new(&root).unwrap());
        db.create_chat("activation-concurrent", "Activation")
            .unwrap();
        let id = db
            .add_activation("activation-concurrent", "cto", "ceo", "task", "running")
            .unwrap();

        let first_db = Arc::clone(&db);
        let second_db = Arc::clone(&db);
        let first = std::thread::spawn(move || {
            first_db.finish_activation(id, "first", ActivationTerminalStatus::Done)
        });
        let second = std::thread::spawn(move || {
            second_db.finish_activation(id, "second", ActivationTerminalStatus::Failed)
        });
        let first = first.join().unwrap().is_ok();
        let second = second.join().unwrap().is_ok();
        assert_ne!(first, second);
        let response = db
            .get_activations("activation-concurrent")
            .unwrap()
            .into_iter()
            .find(|activation| activation.id == Some(id))
            .unwrap();
        assert!(matches!(
            response.output_response.as_str(),
            "first" | "second"
        ));
        assert!(matches!(response.status.as_str(), "done" | "failed"));

        drop(db);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opening_does_not_reconcile_legacy_activations() {
        let root = temp_project_path("activation-reconcile");
        fs::create_dir_all(&root).unwrap();
        {
            let db = DbManager::new(&root).unwrap();
            db.create_chat("reconcile-chat", "Activation").unwrap();
            db.add_activation("reconcile-chat", "cto", "ceo", "effect", "running")
                .unwrap();
        }
        let db = DbManager::new(&root).unwrap();
        let activation = db.get_activations("reconcile-chat").unwrap().pop().unwrap();
        assert_eq!(activation.status, "running");
        assert!(activation.output_response.is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tool_evidence_round_trips_and_invalid_terminal_values_are_rejected() {
        let root = temp_project_path("tool-evidence");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("evidence-chat", "Evidence").unwrap();
        let id = db
            .add_tool_call("evidence-chat", None, "agent", "read_file", "{}", "running")
            .unwrap();
        assert!(db
            .update_tool_call_output(id, "bad", "unknown_status")
            .is_err());
        assert!(db
            .finish_tool_call(
                id,
                "bad evidence",
                "done",
                Some(r#"{"version":2,"kind":"non_process"}"#),
            )
            .is_err());
        let evidence = r#"{"version":1,"kind":"non_process","capability":"best_effort","outcome":"succeeded"}"#;
        db.finish_tool_call(id, "ok", "done", Some(evidence))
            .unwrap();
        let record = db
            .get_tool_calls("evidence-chat")
            .unwrap()
            .into_iter()
            .find(|record| record.id == Some(id))
            .unwrap();
        assert_eq!(record.status, "done");
        assert_eq!(record.evidence_json.as_deref(), Some(evidence));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn durable_memory_search_uses_token_relevance() {
        let root = temp_project_path("memory-fts");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        db.add_durable_memory(
            "cto",
            "architecture",
            "Project uses Tauri commands for backend IPC and SQLite for local state.",
        )
        .unwrap();

        let results = db
            .search_durable_memory("How does backend IPC work?")
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].agent_id, "cto");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finish_turn_preserves_unresolved_terminal_status() {
        let root = temp_project_path("turn-status");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Review").unwrap();

        let turn = db.create_turn("chat-a", "task", "replace").unwrap();
        db.finish_turn(turn.id, "review still required", "needs_review", None)
            .unwrap();

        let state = db.get_chat_state("chat-a").unwrap();
        assert_eq!(state.turns[0].status, "needs_review");
        assert_eq!(state.turns[0].assistant_response, "review still required");
        assert!(db.finish_turn(turn.id, "invalid", "running", None).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn turn_finalization_is_atomic_idempotent_and_conflict_safe_with_rollback() {
        let root = temp_project_path("turn-finalization");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Turn finalization").unwrap();

        let turn = db.create_turn("chat-a", "finish me", "replace").unwrap();
        db.finish_turn(turn.id, "finished response", "done", Some("after-1"))
            .unwrap();
        let state = db.get_chat_state("chat-a").unwrap();
        let finished = state.turns.iter().find(|item| item.id == turn.id).unwrap();
        assert_eq!(finished.status, "done");
        assert_eq!(finished.assistant_response, "finished response");
        assert_eq!(finished.checkpoint_after_id.as_deref(), Some("after-1"));
        assert_eq!(
            state.active_branch_id.as_deref(),
            Some(turn.branch_id.as_str())
        );
        assert_eq!(state.active_turn_id, Some(turn.id));
        let branch = state
            .branches
            .iter()
            .find(|item| item.id == turn.branch_id)
            .unwrap();
        assert_eq!(branch.head_turn_id, Some(turn.id));
        let messages = db.get_messages("chat-a").unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].sender, "ceo");
        assert_eq!(messages[1].content, "finished response");

        db.finish_turn(turn.id, "finished response", "done", Some("after-1"))
            .unwrap();
        assert_eq!(db.get_messages("chat-a").unwrap().len(), 2);
        let conflict = db.finish_turn(turn.id, "changed response", "done", Some("after-1"));
        assert!(conflict.is_err());
        let conflict_state = db.get_chat_state("chat-a").unwrap();
        let unchanged = conflict_state
            .turns
            .iter()
            .find(|item| item.id == turn.id)
            .unwrap();
        assert_eq!(unchanged.status, "done");
        assert_eq!(unchanged.assistant_response, "finished response");
        assert_eq!(unchanged.checkpoint_after_id.as_deref(), Some("after-1"));
        assert_eq!(conflict_state.active_turn_id, Some(turn.id));

        let failed_turn = db.create_turn("chat-a", "fail me", "replace").unwrap();
        db.fail_turn(failed_turn.id, "failed response", Some("after-2"))
            .unwrap();
        let failed_state = db.get_chat_state("chat-a").unwrap();
        let failed = failed_state
            .turns
            .iter()
            .find(|item| item.id == failed_turn.id)
            .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.assistant_response, "failed response");
        assert_eq!(failed.checkpoint_after_id.as_deref(), Some("after-2"));
        assert_eq!(
            failed_state.active_branch_id.as_deref(),
            Some(failed_turn.branch_id.as_str())
        );
        assert_eq!(failed_state.active_turn_id, Some(failed_turn.id));
        let failed_branch = failed_state
            .branches
            .iter()
            .find(|item| item.id == failed_turn.branch_id)
            .unwrap();
        assert_eq!(failed_branch.head_turn_id, Some(failed_turn.id));
        let failed_messages = db.get_messages("chat-a").unwrap();
        assert_eq!(failed_messages.len(), 4);
        assert_eq!(failed_messages[3].sender, "system");
        assert_eq!(failed_messages[3].content, "failed response");
        db.fail_turn(failed_turn.id, "failed response", Some("after-2"))
            .unwrap();
        assert_eq!(db.get_messages("chat-a").unwrap().len(), 4);
        assert!(db
            .fail_turn(failed_turn.id, "different failure", Some("after-2"))
            .is_err());

        let rollback_turn = db.create_turn("chat-a", "rollback me", "replace").unwrap();
        {
            let connection = db.conn.lock().unwrap();
            connection
                .execute_batch(
                    "CREATE TRIGGER fail_terminal_message
                     BEFORE INSERT ON messages
                     WHEN NEW.sender = 'ceo'
                     BEGIN SELECT RAISE(ABORT, 'injected terminal message failure'); END;",
                )
                .unwrap();
        }
        assert!(db
            .finish_turn(
                rollback_turn.id,
                "must rollback",
                "needs_review",
                Some("after-3")
            )
            .is_err());
        let rolled_back = db.get_chat_state("chat-a").unwrap();
        let rollback_turn_state = rolled_back
            .turns
            .iter()
            .find(|item| item.id == rollback_turn.id)
            .unwrap();
        assert_eq!(rollback_turn_state.status, "running");
        assert_eq!(rollback_turn_state.assistant_response, "");
        assert_eq!(rollback_turn_state.checkpoint_after_id, None);
        assert_eq!(rolled_back.active_turn_id, Some(rollback_turn.id));
        assert_eq!(db.get_messages("chat-a").unwrap().len(), 5);
        {
            let connection = db.conn.lock().unwrap();
            connection
                .execute("DROP TRIGGER fail_terminal_message", [])
                .unwrap();
        }
        db.finish_turn(
            rollback_turn.id,
            "must rollback",
            "needs_review",
            Some("after-3"),
        )
        .unwrap();
        let recovered = db.get_chat_state("chat-a").unwrap();
        let recovered_turn = recovered
            .turns
            .iter()
            .find(|item| item.id == rollback_turn.id)
            .unwrap();
        assert_eq!(recovered_turn.status, "needs_review");
        assert_eq!(recovered_turn.assistant_response, "must rollback");
        assert_eq!(
            recovered_turn.checkpoint_after_id.as_deref(),
            Some("after-3")
        );
        assert_eq!(db.get_messages("chat-a").unwrap().len(), 6);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opening_does_not_recover_legacy_in_flight_entities() {
        let root = temp_project_path("recovery-all-entities");
        fs::create_dir_all(&root).unwrap();
        let (turn_id, activation_id, tool_id) = {
            let db = DbManager::new(&root).unwrap();
            db.create_chat("recovery-chat", "Recovery").unwrap();
            let turn = db
                .create_turn("recovery-chat", "crashed task", "replace")
                .unwrap();
            let activation = db
                .add_activation_for_turn(
                    "recovery-chat",
                    Some(turn.id),
                    "cto",
                    "ceo",
                    "external effect",
                    "running",
                )
                .unwrap();
            let tool = db
                .add_tool_call(
                    "recovery-chat",
                    Some(turn.id),
                    "cto",
                    "run_command",
                    "sleep 30",
                    "running",
                )
                .unwrap();
            {
                let connection = db.conn.lock().unwrap();
                connection
                    .execute(
                        "UPDATE activations SET output_response = 'existing evidence'
                         WHERE id = ?1",
                        params![activation],
                    )
                    .unwrap();
                connection
                    .execute(
                        "UPDATE tool_calls SET output = 'partial output', status = 'waiting'
                         WHERE id = ?1",
                        params![tool],
                    )
                    .unwrap();
            }
            (turn.id, activation, tool)
        };

        let db = DbManager::new(&root).unwrap();
        let state = db.get_chat_state("recovery-chat").unwrap();
        let turn = state.turns.iter().find(|item| item.id == turn_id).unwrap();
        assert_eq!(turn.status, "running");
        assert!(turn.assistant_response.is_empty());
        assert_eq!(state.active_turn_id, Some(turn_id));
        assert_eq!(
            state
                .messages
                .iter()
                .filter(|message| {
                    message.turn_id == Some(turn_id) && message.sender == "system"
                })
                .count(),
            0
        );
        let activation = db
            .get_activations("recovery-chat")
            .unwrap()
            .into_iter()
            .find(|item| item.id == Some(activation_id))
            .unwrap();
        assert_eq!(activation.status, "running");
        assert_eq!(activation.output_response, "existing evidence");
        let tool = db
            .get_tool_calls("recovery-chat")
            .unwrap()
            .into_iter()
            .find(|item| item.id == Some(tool_id))
            .unwrap();
        assert_eq!(tool.status, "waiting");
        assert_eq!(tool.output, "partial output");
        assert_eq!(tool.status, "waiting");
        let first_turn_count = state.turns.len();
        let first_message_count = state.messages.len();
        let first_activation = activation.output_response.clone();
        let first_tool = tool.output.clone();
        drop(db);

        let db = DbManager::new(&root).unwrap();
        let second_state = db.get_chat_state("recovery-chat").unwrap();
        assert_eq!(second_state.turns.len(), first_turn_count);
        assert_eq!(second_state.messages.len(), first_message_count);
        assert_eq!(
            second_state
                .messages
                .iter()
                .filter(|message| {
                    message.turn_id == Some(turn_id) && message.sender == "system"
                })
                .count(),
            0
        );
        let second_activation = db
            .get_activations("recovery-chat")
            .unwrap()
            .into_iter()
            .find(|item| item.id == Some(activation_id))
            .unwrap();
        let second_tool = db
            .get_tool_calls("recovery-chat")
            .unwrap()
            .into_iter()
            .find(|item| item.id == Some(tool_id))
            .unwrap();
        assert_eq!(second_activation.status, "running");
        assert_eq!(second_activation.output_response, first_activation);
        assert_eq!(second_tool.status, "waiting");
        assert_eq!(second_tool.output, first_tool);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permission_rules_support_exact_and_scoped_entries() {
        let root = temp_project_path("permission-rules");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        db.create_chat("chat-a", "Permissions").unwrap();
        db.add_chat_tool_permission_rule(
            "chat-a",
            "write_file",
            r#"{"path":"src/app.rs","content":"one"}"#,
            "exact",
            "",
            "allow",
        )
        .unwrap();
        db.add_chat_tool_permission_rule(
            "chat-a",
            "write_file",
            "scope:path_prefix:src",
            "path_prefix",
            "src",
            "deny",
        )
        .unwrap();

        assert_eq!(
            db.exact_chat_tool_permission_decision(
                "chat-a",
                "write_file",
                r#"{"path":"src/app.rs","content":"one"}"#
            )
            .unwrap(),
            Some("allow".to_string())
        );
        let scoped = db
            .scoped_chat_tool_permission_rules("chat-a", "write_file")
            .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].scope, "path_prefix");
        assert_eq!(scoped[0].pattern, "src");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chat_runtime_settings_use_cas_and_turn_snapshots() {
        let root = temp_project_path("runtime-settings");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        db.create_chat("chat-a", "A").unwrap();
        db.create_chat("chat-b", "B").unwrap();
        assert_eq!(db.get_chats().unwrap().len(), 2);
        let mut settings_a = db.get_chat_runtime_settings("chat-a").unwrap();
        let settings_b = db.get_chat_runtime_settings("chat-b").unwrap();
        assert_ne!(settings_a.chat_id, settings_b.chat_id);
        assert_eq!(settings_a.language, "es");
        assert_eq!(settings_b.language, "es");

        settings_a.route = ModelRoute {
            connection_id: "anthropic".to_string(),
            model: "claude-test".to_string(),
        };
        settings_a.policy = ChatSafetyPolicy {
            mode: ExecutionMode::Restrictive,
            filesystem: CapabilityDecision::Deny,
            shell: CapabilityDecision::Allow,
            network: CapabilityDecision::Ask,
        };
        settings_a.language = "en".to_string();
        let updated = db
            .update_chat_runtime_settings("chat-a", &settings_a, 0)
            .unwrap();
        assert_eq!(updated.revision, 1);
        assert_eq!(updated.route.model, "claude-test");
        assert_eq!(updated.language, "en");
        assert_eq!(updated.policy.filesystem, CapabilityDecision::Deny);
        assert_eq!(db.get_chat_runtime_settings("chat-b").unwrap(), settings_b);

        let conflict = db.update_chat_runtime_settings("chat-a", &settings_a, 0);
        assert!(is_chat_settings_revision_conflict(&conflict.unwrap_err()));

        let turn = db
            .create_turn_with_runtime_settings("chat-a", "snapshot", "replace", &updated)
            .unwrap();
        assert_eq!(turn.route_model, "claude-test");
        let mut changed = updated.clone();
        changed.route.model = "new-model".to_string();
        changed.policy.filesystem = CapabilityDecision::Allow;
        let changed = db
            .update_chat_runtime_settings("chat-a", &changed, updated.revision)
            .unwrap();
        let state = db.get_chat_state("chat-a").unwrap();
        assert_eq!(state.runtime_settings.revision, changed.revision);
        assert_eq!(state.turns[0].route_model, "claude-test");
        assert_eq!(state.turns[0].route_connection_id, "anthropic");
        assert_eq!(state.turns[0].policy_revision, updated.revision);
        assert_eq!(state.turns[0].snapshot_mode, "restrictive");
        assert_eq!(state.turns[0].snapshot_filesystem, "deny");
        assert_eq!(state.turns[0].snapshot_shell, "allow");
        assert_eq!(state.turns[0].snapshot_network, "ask");
        assert_eq!(state.turns[0].snapshot_language, "en");

        db.add_chat_tool_permission_rule(
            "chat-a",
            "write_file",
            "same-input",
            "exact",
            "",
            "allow",
        )
        .unwrap();
        db.delete_chat("chat-a").unwrap();
        assert!(db
            .get_chat_tool_permission_rules("chat-a")
            .unwrap()
            .is_empty());
        assert!(db.get_chat_runtime_settings("chat-a").is_err());
        assert_eq!(
            db.get_chat_runtime_settings("chat-b").unwrap().chat_id,
            "chat-b"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn list_chat_routes_keeps_all_distinct_models_deterministically() {
        let root = temp_project_path("chat-route-discovery");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        for (index, model) in (0..80).map(|index| (index, format!("model-{index:03}"))) {
            let chat_id = format!("chat-{index:03}");
            let mut settings = ChatRuntimeSettings::default_for_chat(&chat_id);
            settings.route = ModelRoute {
                connection_id: "openrouter".to_string(),
                model,
            };
            db.create_chat_with_runtime_settings(&chat_id, &chat_id, Some(&settings))
                .unwrap();
        }
        let routes = db.list_chat_routes("openrouter").unwrap();
        assert_eq!(routes.len(), 80);
        assert_eq!(routes[0].connection_id, "openrouter");
        assert_eq!(routes[0].model, "model-000");
        assert_eq!(routes[79].model, "model-079");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_chat_with_runtime_settings_rolls_back_chat_when_settings_write_fails() {
        let root = temp_project_path("chat-transaction-fault");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        {
            let connection = db.conn.lock().unwrap();
            connection
                .execute_batch(
                "CREATE TRIGGER fail_chat_settings BEFORE INSERT ON chat_runtime_settings
                 BEGIN SELECT RAISE(ABORT, 'injected settings failure'); END;",
                )
                .unwrap();
        }

        let seed = ChatRuntimeSettings::default_for_chat("chat-fault");
        assert!(db
            .create_chat_with_runtime_settings("chat-fault", "Fault", Some(&seed))
            .is_err());
        assert!(db.get_chats().unwrap().is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ensure_default_chat_with_runtime_settings_rolls_back_on_branch_failure() {
        let root = temp_project_path("default-chat-transaction-fault");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        {
            let connection = db.conn.lock().unwrap();
            connection
                .execute_batch(
                "CREATE TRIGGER fail_default_branch BEFORE INSERT ON branches
                 BEGIN SELECT RAISE(ABORT, 'injected branch failure'); END;",
                )
                .unwrap();
        }

        let seed = ChatRuntimeSettings::default_for_chat("chat_default");
        assert!(db
            .ensure_default_chat_with_runtime_settings(Some(&seed))
            .is_err());
        assert!(db.get_chats().unwrap().is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn project_store_and_database_symlinks_are_rejected_without_touching_target() {
        use std::os::unix::fs::symlink;

        let root = temp_project_path("symlink-boundary");
        let outside = temp_project_path("symlink-boundary-outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        symlink(&outside, root.join(".codemycode")).unwrap();
        assert!(DbManager::new(&root).is_err());
        assert!(!outside.join("project.db").exists());
        fs::remove_file(root.join(".codemycode")).unwrap();

        fs::create_dir(root.join(".codemycode")).unwrap();
        let outside_db = outside.join("external.db");
        fs::write(&outside_db, b"external database").unwrap();
        symlink(&outside_db, root.join(".codemycode/project.db")).unwrap();
        assert!(DbManager::new(&root).is_err());
        assert_eq!(fs::read(&outside_db).unwrap(), b"external database");

        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn database_hardlink_identity_is_rejected_before_sqlite_open() {
        let root = temp_project_path("hardlink-boundary");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        drop(db);
        let database_path = root.join(".codemycode/project.db");
        let alias = root.join(".codemycode/project-alias.db");
        fs::hard_link(&database_path, &alias).unwrap();
        assert!(DbManager::new(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn existing_v1_database_gets_host_seeded_idempotent_migration() {
        let root = temp_project_path("migration");
        let db_dir = root.join(".codemycode");
        fs::create_dir_all(&db_dir).unwrap();
        let database_path = db_dir.join("project.db");
        {
            let connection = rusqlite::Connection::open(&database_path).unwrap();
            connection
                .execute(
                    "CREATE TABLE chats (
                        id TEXT PRIMARY KEY,
                        title TEXT NOT NULL,
                        active_branch_id TEXT,
                        active_turn_id INTEGER,
                        created_at DATETIME DEFAULT CURRENT_TIMESTAMP
                    )",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "CREATE TABLE messages (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        chat_id TEXT NOT NULL,
                        sender TEXT NOT NULL,
                        content TEXT NOT NULL,
                        timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
                    )",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO chats (id, title) VALUES ('legacy-chat', 'Legacy')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages (chat_id, sender, content) VALUES ('legacy-chat', 'user', 'preserve me')",
                    [],
                )
                .unwrap();
        }

        let mut seed = ChatRuntimeSettings::default_for_chat("chat_default");
        seed.route = ModelRoute {
            connection_id: "anthropic".to_string(),
            model: "claude-seed".to_string(),
        };
        seed.language = "en".to_string();
        let db = DbManager::new_with_runtime_settings_seed(&root, Some(&seed)).unwrap();
        let first = db.get_chat_runtime_settings("legacy-chat").unwrap();
        assert_eq!(first.route.connection_id, "anthropic");
        assert_eq!(first.route.model, "claude-seed");
        assert_eq!(first.language, "en");
        assert_eq!(
            db.get_messages("legacy-chat").unwrap()[0].content,
            "preserve me"
        );
        drop(db);
        let db = DbManager::new_with_runtime_settings_seed(&root, Some(&seed)).unwrap();
        assert_eq!(db.get_chat_runtime_settings("legacy-chat").unwrap(), first);
        let version: i64 = rusqlite::Connection::open(&database_path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, DB_SCHEMA_VERSION);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_relationship_tables_rebuild_preserves_values_and_cascades() {
        let root = temp_project_path("legacy-relationships");
        let db_dir = root.join(".codemycode");
        fs::create_dir_all(&db_dir).unwrap();
        let database_path = db_dir.join("project.db");
        {
            let connection = Connection::open(&database_path).unwrap();
            connection
                .execute_batch(
                    "PRAGMA user_version = 1;
                     CREATE TABLE chats (
                         id TEXT PRIMARY KEY,
                         title TEXT NOT NULL,
                         active_branch_id TEXT,
                         active_turn_id INTEGER,
                         created_at TEXT NOT NULL
                     );
                     CREATE TABLE branches (
                         id TEXT PRIMARY KEY,
                         chat_id TEXT NOT NULL,
                         name TEXT NOT NULL,
                         created_from_turn_id INTEGER,
                         head_turn_id INTEGER,
                         is_active INTEGER NOT NULL DEFAULT 0,
                         created_at TEXT NOT NULL
                     );
                     CREATE TABLE turns (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         branch_id TEXT NOT NULL,
                         parent_turn_id INTEGER,
                         ordinal INTEGER NOT NULL,
                         user_prompt TEXT NOT NULL,
                         assistant_response TEXT NOT NULL DEFAULT '',
                         status TEXT NOT NULL,
                         checkpoint_before_id TEXT,
                         checkpoint_after_id TEXT,
                         created_at TEXT NOT NULL,
                         completed_at TEXT
                     );
                     CREATE TABLE messages (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT,
                         turn_id INTEGER,
                         sender TEXT NOT NULL,
                         content TEXT NOT NULL,
                         timestamp TEXT
                     );
                     CREATE TABLE activations (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT,
                         turn_id INTEGER,
                         agent_id TEXT NOT NULL,
                         activated_by TEXT NOT NULL,
                         input_task TEXT NOT NULL,
                         output_response TEXT NOT NULL,
                         status TEXT NOT NULL,
                         timestamp TEXT
                     );
                     CREATE TABLE tool_calls (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT,
                         turn_id INTEGER,
                         agent_id TEXT NOT NULL,
                         tool_name TEXT NOT NULL,
                         input TEXT NOT NULL,
                         output TEXT NOT NULL,
                         status TEXT NOT NULL,
                         timestamp TEXT
                     );",
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO chats (id, title, created_at)
                     VALUES ('known-chat', 'Known', '2024-01-01 00:00:00')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO branches
                     (id, chat_id, name, head_turn_id, is_active, created_at)
                     VALUES ('legacy-branch', 'known-chat', 'main', 7, 1, '2024-01-01 00:00:01')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO turns
                     (id, chat_id, branch_id, ordinal, user_prompt, assistant_response,
                      status, created_at, completed_at)
                     VALUES (7, 'known-chat', 'legacy-branch', 1, 'legacy prompt',
                             'legacy response', 'done', '2024-01-01 00:00:02',
                             '2024-01-01 00:00:03')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages
                     (id, chat_id, turn_id, sender, content, timestamp)
                     VALUES (11, 'known-chat', 7, 'user', 'preserve message',
                             '2024-01-01 00:00:04')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages
                     (id, chat_id, turn_id, sender, content, timestamp)
                     VALUES (12, 'orphan-chat', 999, 'user', 'orphan message',
                             '2024-01-01 00:00:05')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO activations
                     (id, chat_id, turn_id, agent_id, activated_by, input_task,
                      output_response, status, timestamp)
                     VALUES (21, 'known-chat', 7, 'cto', 'ceo', 'legacy task',
                             'legacy activation', 'done', '2024-01-01 00:00:06')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO activations
                     (id, chat_id, turn_id, agent_id, activated_by, input_task,
                      output_response, status, timestamp)
                     VALUES (22, 'orphan-chat', 999, 'cto', 'ceo', 'orphan task',
                             'orphan activation', 'done', '2024-01-01 00:00:07')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO tool_calls
                     (id, chat_id, turn_id, agent_id, tool_name, input, output,
                      status, timestamp)
                     VALUES (31, 'known-chat', 7, 'cto', 'read_file', '{}',
                             'legacy tool', 'done', '2024-01-01 00:00:08')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO tool_calls
                     (id, chat_id, turn_id, agent_id, tool_name, input, output,
                      status, timestamp)
                     VALUES (32, 'orphan-chat', 999, 'cto', 'read_file', '{}',
                             'orphan tool', 'done', '2024-01-01 00:00:09')",
                    [],
                )
                .unwrap();
        }

        let db = DbManager::new(&root).unwrap();
        let known_messages = db.get_messages("known-chat").unwrap();
        assert_eq!(known_messages.len(), 1);
        assert_eq!(known_messages[0].id, Some(11));
        assert_eq!(known_messages[0].timestamp, "2024-01-01 00:00:04");
        assert_eq!(known_messages[0].content, "preserve message");
        let recovered_messages = db.get_messages(LEGACY_RECOVERY_CHAT_ID).unwrap();
        assert_eq!(recovered_messages.len(), 1);
        assert_eq!(recovered_messages[0].id, Some(12));
        assert_eq!(recovered_messages[0].turn_id, None);
        assert_eq!(recovered_messages[0].content, "orphan message");

        let recovered_activation = db
            .get_activations(LEGACY_RECOVERY_CHAT_ID)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(recovered_activation.id, Some(22));
        assert_eq!(recovered_activation.turn_id, None);
        assert_eq!(recovered_activation.timestamp, "2024-01-01 00:00:07");
        let recovered_tool = db
            .get_tool_calls(LEGACY_RECOVERY_CHAT_ID)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(recovered_tool.id, Some(32));
        assert_eq!(recovered_tool.turn_id, None);
        assert_eq!(recovered_tool.timestamp, "2024-01-01 00:00:09");
        assert_eq!(recovered_tool.output, "orphan tool");

        let known_counts = (
            db.get_messages("known-chat").unwrap().len(),
            db.get_activations("known-chat").unwrap().len(),
            db.get_tool_calls("known-chat").unwrap().len(),
        );
        let recovered_counts = (
            recovered_messages.len(),
            db.get_activations(LEGACY_RECOVERY_CHAT_ID).unwrap().len(),
            db.get_tool_calls(LEGACY_RECOVERY_CHAT_ID).unwrap().len(),
        );
        drop(db);

        let db = DbManager::new(&root).unwrap();
        assert_eq!(
            (
                db.get_messages("known-chat").unwrap().len(),
                db.get_activations("known-chat").unwrap().len(),
                db.get_tool_calls("known-chat").unwrap().len(),
            ),
            known_counts
        );
        assert_eq!(
            (
                db.get_messages(LEGACY_RECOVERY_CHAT_ID).unwrap().len(),
                db.get_activations(LEGACY_RECOVERY_CHAT_ID).unwrap().len(),
                db.get_tool_calls(LEGACY_RECOVERY_CHAT_ID).unwrap().len(),
            ),
            recovered_counts
        );
        let connection = Connection::open(&database_path).unwrap();
        assert!(has_cascade_fk(&connection, "messages", "chat_id", "chats"));
        assert!(has_set_null_fk(&connection, "messages", "turn_id", "turns"));
        assert!(has_cascade_fk(
            &connection,
            "activations",
            "chat_id",
            "chats"
        ));
        assert!(has_set_null_fk(
            &connection,
            "activations",
            "turn_id",
            "turns"
        ));
        assert!(has_set_null_fk(
            &connection,
            "tool_calls",
            "chat_id",
            "chats"
        ));
        assert!(has_set_null_fk(
            &connection,
            "tool_calls",
            "turn_id",
            "turns"
        ));
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, DB_SCHEMA_VERSION);

        db.delete_chat("known-chat").unwrap();
        assert!(db.get_messages("known-chat").unwrap().is_empty());
        assert!(db.get_activations("known-chat").unwrap().is_empty());
        assert!(db.get_tool_calls("known-chat").unwrap().is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn representative_v2_v4_fixtures_preserve_exact_values_without_version_trust() {
        for version in [2_i64, 3, 4] {
            let root = temp_project_path(&format!("fixture-v{version}"));
            let db_dir = root.join(".codemycode");
            fs::create_dir_all(&db_dir).unwrap();
            let database_path = db_dir.join("project.db");
            let target_tables = match version {
                2 => {
                    "CREATE TABLE messages (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         sender TEXT NOT NULL,
                         content TEXT NOT NULL,
                         timestamp TEXT NOT NULL
                     );
                     CREATE TABLE activations (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         agent_id TEXT NOT NULL,
                         activated_by TEXT NOT NULL,
                         input_task TEXT NOT NULL,
                         output_response TEXT NOT NULL,
                         status TEXT NOT NULL,
                         timestamp TEXT NOT NULL
                     );
                     CREATE TABLE tool_calls (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         agent_id TEXT NOT NULL,
                         tool_name TEXT NOT NULL,
                         input TEXT NOT NULL,
                         output TEXT NOT NULL,
                         status TEXT NOT NULL,
                         timestamp TEXT NOT NULL
                     );"
                }
                3 => {
                    "CREATE TABLE messages (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         turn_id INTEGER,
                         sender TEXT NOT NULL,
                         content TEXT NOT NULL,
                         timestamp TEXT NOT NULL,
                         FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE SET NULL,
                         FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
                     );
                     CREATE TABLE activations (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         turn_id INTEGER,
                         agent_id TEXT NOT NULL,
                         activated_by TEXT NOT NULL,
                         input_task TEXT NOT NULL,
                         output_response TEXT NOT NULL,
                         status TEXT NOT NULL,
                         timestamp TEXT NOT NULL,
                         FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE SET NULL,
                         FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
                     );
                     CREATE TABLE tool_calls (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         turn_id INTEGER,
                         agent_id TEXT NOT NULL,
                         tool_name TEXT NOT NULL,
                         input TEXT NOT NULL,
                         output TEXT NOT NULL,
                         status TEXT NOT NULL,
                         timestamp TEXT NOT NULL,
                         FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE SET NULL,
                         FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL
                     );"
                }
                4 => {
                    "CREATE TABLE messages (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         turn_id INTEGER,
                         sender TEXT NOT NULL,
                         content TEXT NOT NULL,
                         timestamp TEXT NOT NULL,
                         FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                         FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
                     );
                     CREATE TABLE activations (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         turn_id INTEGER,
                         agent_id TEXT NOT NULL,
                         activated_by TEXT NOT NULL,
                         input_task TEXT NOT NULL,
                         output_response TEXT NOT NULL,
                         status TEXT NOT NULL,
                         timestamp TEXT NOT NULL,
                         FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                         FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
                     );
                     CREATE TABLE tool_calls (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT NOT NULL,
                         turn_id INTEGER,
                         agent_id TEXT NOT NULL,
                         tool_name TEXT NOT NULL,
                         input TEXT NOT NULL,
                         output TEXT NOT NULL,
                         status TEXT NOT NULL,
                         evidence_json TEXT,
                         timestamp TEXT NOT NULL,
                         FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                         FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
                     );"
                }
                _ => unreachable!(),
            };
            let fixture_sql = format!(
                "PRAGMA user_version = {version};
                 CREATE TABLE chats (
                     id TEXT PRIMARY KEY,
                     title TEXT NOT NULL,
                     active_branch_id TEXT,
                     active_turn_id INTEGER,
                     created_at TEXT NOT NULL
                 );
                 CREATE TABLE branches (
                     id TEXT PRIMARY KEY,
                     chat_id TEXT NOT NULL,
                     name TEXT NOT NULL,
                     created_from_turn_id INTEGER,
                     head_turn_id INTEGER,
                     is_active INTEGER NOT NULL DEFAULT 0,
                     created_at TEXT NOT NULL
                 );
                 CREATE TABLE turns (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     chat_id TEXT NOT NULL,
                     branch_id TEXT NOT NULL,
                     parent_turn_id INTEGER,
                     ordinal INTEGER NOT NULL,
                     user_prompt TEXT NOT NULL,
                     assistant_response TEXT NOT NULL DEFAULT '',
                     status TEXT NOT NULL,
                     checkpoint_before_id TEXT,
                     checkpoint_after_id TEXT,
                     created_at TEXT NOT NULL,
                     completed_at TEXT
                 );
                 {target_tables}
                 INSERT INTO chats (id, title, created_at)
                 VALUES ('fixture-chat', 'Fixture', '2025-01-01 00:00:00');
                 INSERT INTO branches
                 (id, chat_id, name, head_turn_id, is_active, created_at)
                 VALUES ('fixture-branch', 'fixture-chat', 'main', 101, 1,
                         '2025-01-01 00:00:01');
                 INSERT INTO turns
                 (id, chat_id, branch_id, ordinal, user_prompt, assistant_response,
                  status, created_at, completed_at)
                 VALUES (101, 'fixture-chat', 'fixture-branch', 1, 'fixture prompt',
                         'fixture response', 'done', '2025-01-01 00:00:02',
                         '2025-01-01 00:00:03');",
            );
            let connection = Connection::open(&database_path).unwrap();
            connection.execute_batch(&fixture_sql).unwrap();
            connection
                .execute(
                    match version {
                        2 => {
                            "INSERT INTO messages (id, chat_id, sender, content, timestamp)
                             VALUES (201, 'fixture-chat', 'user', 'v2 message', '2025-01-01 00:00:04')"
                        }
                        _ => {
                            "INSERT INTO messages
                             (id, chat_id, turn_id, sender, content, timestamp)
                             VALUES (201, 'fixture-chat', 101, 'user', 'v message', '2025-01-01 00:00:04')"
                        }
                    },
                    [],
                )
                .unwrap();
            connection
                .execute(
                    match version {
                        2 => {
                            "INSERT INTO activations
                             (id, chat_id, agent_id, activated_by, input_task,
                              output_response, status, timestamp)
                             VALUES (202, 'fixture-chat', 'cto', 'ceo', 'v2 task',
                                     'v2 activation', 'done', '2025-01-01 00:00:05')"
                        }
                        _ => {
                            "INSERT INTO activations
                             (id, chat_id, turn_id, agent_id, activated_by, input_task,
                              output_response, status, timestamp)
                             VALUES (202, 'fixture-chat', 101, 'cto', 'ceo', 'v task',
                                     'v activation', 'done', '2025-01-01 00:00:05')"
                        }
                    },
                    [],
                )
                .unwrap();
            connection
                .execute(
                    match version {
                        2 => {
                            "INSERT INTO tool_calls
                             (id, chat_id, agent_id, tool_name, input, output, status, timestamp)
                             VALUES (203, 'fixture-chat', 'cto', 'read_file', '{}',
                                     'v2 tool', 'done', '2025-01-01 00:00:06')"
                        }
                        3 => {
                            "INSERT INTO tool_calls
                             (id, chat_id, turn_id, agent_id, tool_name, input, output,
                              status, timestamp)
                             VALUES (203, 'fixture-chat', 101, 'cto', 'read_file', '{}',
                                     'v3 tool', 'done', '2025-01-01 00:00:06')"
                        }
                        4 => {
                            "INSERT INTO tool_calls
                             (id, chat_id, turn_id, agent_id, tool_name, input, output,
                              status, evidence_json, timestamp)
                             VALUES (203, 'fixture-chat', 101, 'cto', 'read_file', '{}',
                                     'v4 tool', 'done', '{\"version\":1}',
                                     '2025-01-01 00:00:06')"
                        }
                        _ => unreachable!(),
                    },
                    [],
                )
                .unwrap();
            drop(connection);

            let db = DbManager::new(&root).unwrap();
            let message = db.get_messages("fixture-chat").unwrap().pop().unwrap();
            assert_eq!(message.id, Some(201));
            assert_eq!(message.timestamp, "2025-01-01 00:00:04");
            assert_eq!(
                message.content,
                if version == 2 {
                    "v2 message"
                } else {
                    "v message"
                }
            );
            assert_eq!(message.turn_id, if version == 2 { None } else { Some(101) });
            let activation = db.get_activations("fixture-chat").unwrap().pop().unwrap();
            assert_eq!(activation.id, Some(202));
            assert_eq!(activation.timestamp, "2025-01-01 00:00:05");
            assert_eq!(
                activation.turn_id,
                if version == 2 { None } else { Some(101) }
            );
            let tool = db.get_tool_calls("fixture-chat").unwrap().pop().unwrap();
            assert_eq!(tool.id, Some(203));
            assert_eq!(tool.timestamp, "2025-01-01 00:00:06");
            assert_eq!(tool.output, format!("v{version} tool"));
            assert_eq!(tool.turn_id, if version == 2 { None } else { Some(101) });
            let first_values = (
                message.id,
                message.turn_id,
                message.content,
                activation.id,
                activation.turn_id,
                activation.output_response,
                tool.id,
                tool.turn_id,
                tool.output,
            );
            drop(db);

            let db = DbManager::new(&root).unwrap();
            let message = db.get_messages("fixture-chat").unwrap().pop().unwrap();
            let activation = db.get_activations("fixture-chat").unwrap().pop().unwrap();
            let tool = db.get_tool_calls("fixture-chat").unwrap().pop().unwrap();
            assert_eq!(
                (
                    message.id,
                    message.turn_id,
                    message.content,
                    activation.id,
                    activation.turn_id,
                    activation.output_response,
                    tool.id,
                    tool.turn_id,
                    tool.output,
                ),
                first_values
            );
            let connection = Connection::open(&database_path).unwrap();
            assert!(has_cascade_fk(&connection, "messages", "chat_id", "chats"));
            assert!(has_set_null_fk(&connection, "messages", "turn_id", "turns"));
            assert!(has_cascade_fk(
                &connection,
                "activations",
                "chat_id",
                "chats"
            ));
            assert!(has_set_null_fk(
                &connection,
                "activations",
                "turn_id",
                "turns"
            ));
            assert!(has_set_null_fk(
                &connection,
                "tool_calls",
                "chat_id",
                "chats"
            ));
            assert!(has_set_null_fk(
                &connection,
                "tool_calls",
                "turn_id",
                "turns"
            ));
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn schema_v3_preserves_existing_revision_zero_routes_without_provenance() {
        let root = temp_project_path("migration-v3-route-repair");
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join(".codemycode/project.db");
        {
            let db = DbManager::new(&root).unwrap();
            db.create_chat("chat-a", "Untouched").unwrap();
            db.create_chat("chat-b", "Explicit").unwrap();
        }
        {
            let connection = rusqlite::Connection::open(&database_path).unwrap();
            connection
                .execute(
                    "UPDATE chat_runtime_settings
                     SET route_connection_id = 'openrouter',
                         route_model = 'google/gemini-2.5-flash', revision = 0",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE chat_runtime_settings SET revision = 1 WHERE chat_id = 'chat-b'",
                    [],
                )
                .unwrap();
            connection
                .execute("DROP TABLE application_schema_manifest", [])
                .unwrap();
            connection.execute("PRAGMA user_version = 3", []).unwrap();
        }

        let mut seed = ChatRuntimeSettings::default_for_chat("chat_default");
        seed.route = ModelRoute {
            connection_id: "anthropic".to_string(),
            model: "claude-seed".to_string(),
        };
        seed.language = "en".to_string();
        let db = DbManager::new_with_runtime_settings_seed(&root, Some(&seed)).unwrap();

        let repaired = db.get_chat_runtime_settings("chat-a").unwrap();
        assert_eq!(repaired.route.connection_id, "openrouter");
        assert_eq!(repaired.route.model, "google/gemini-2.5-flash");
        assert_eq!(repaired.language, "es");
        let preserved = db.get_chat_runtime_settings("chat-b").unwrap();
        assert_eq!(preserved.route.connection_id, "openrouter");
        assert_eq!(preserved.route.model, "google/gemini-2.5-flash");
        assert_eq!(preserved.revision, 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_copy_failure_rolls_back_schema_data_and_version() {
        let root = temp_project_path("migration-copy-rollback");
        let db_dir = root.join(".codemycode");
        fs::create_dir_all(&db_dir).unwrap();
        let database_path = db_dir.join("project.db");
        {
            let connection = Connection::open(&database_path).unwrap();
            connection
                .execute_batch(
                    "PRAGMA user_version = 1;
                     CREATE TABLE chats (
                         id TEXT PRIMARY KEY,
                         title TEXT NOT NULL,
                         created_at TEXT NOT NULL
                     );
                     CREATE TABLE messages (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id TEXT,
                         sender TEXT,
                         content TEXT,
                         timestamp TEXT
                     );",
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO chats (id, title, created_at)
                     VALUES ('rollback-chat', 'Rollback', '2024-02-01')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages (id, chat_id, sender, content, timestamp)
                     VALUES (41, 'rollback-chat', NULL, 'must remain', '2024-02-02')",
                    [],
                )
                .unwrap();
        }

        assert!(DbManager::new(&root).is_err());
        let connection = Connection::open(&database_path).unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        let sender: Option<String> = connection
            .query_row("SELECT sender FROM messages WHERE id = 41", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(sender, None);
        let content: String = connection
            .query_row("SELECT content FROM messages WHERE id = 41", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(content, "must remain");
        assert!(!has_cascade_fk(&connection, "messages", "chat_id", "chats"));
        let settings_table: Option<String> = connection
            .query_row(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name = 'chat_runtime_settings'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(settings_table, None);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn schema_migration_rolls_back_ddl_and_version_on_failure() {
        let root = temp_project_path("migration-rollback");
        let db_dir = root.join(".codemycode");
        fs::create_dir_all(&db_dir).unwrap();
        let database_path = db_dir.join("project.db");
        {
            let connection = rusqlite::Connection::open(&database_path).unwrap();
            connection
                .execute(
                    "CREATE TABLE chats (id TEXT PRIMARY KEY, title TEXT NOT NULL)",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "CREATE TABLE durable_memory_fts (rowid INTEGER PRIMARY KEY)",
                    [],
                )
                .unwrap();
        }

        assert!(DbManager::new(&root).is_err());
        let connection = rusqlite::Connection::open(&database_path).unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 0);
        let settings_table: Option<String> = connection
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'chat_runtime_settings'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert!(settings_table.is_none());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn turn_finalization_is_atomic_idempotent_and_conflict_safe() {
        let root = temp_project_path("turn-finalization");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("finalization-chat", "Finalization").unwrap();

        let turn = db
            .create_turn("finalization-chat", "prompt", "replace")
            .unwrap();
        db.finish_turn(turn.id, "completed response", "done", Some("cp-done"))
            .unwrap();
        let state = db.get_chat_state("finalization-chat").unwrap();
        assert_eq!(state.active_branch_id, Some(turn.branch_id.clone()));
        assert_eq!(state.active_turn_id, Some(turn.id));
        assert_eq!(state.turns[0].status, "done");
        assert_eq!(state.turns[0].assistant_response, "completed response");
        assert_eq!(
            state.turns[0].checkpoint_after_id.as_deref(),
            Some("cp-done")
        );
        assert_eq!(
            state
                .branches
                .iter()
                .find(|branch| branch.id == turn.branch_id)
                .and_then(|branch| branch.head_turn_id),
            Some(turn.id)
        );
        let messages = db.get_messages("finalization-chat").unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].sender, "ceo");
        assert_eq!(messages[1].turn_id, Some(turn.id));
        assert_eq!(messages[1].content, "completed response");

        db.finish_turn(turn.id, "completed response", "done", Some("cp-done"))
            .unwrap();
        assert_eq!(db.get_messages("finalization-chat").unwrap().len(), 2);
        assert!(db
            .finish_turn(turn.id, "different response", "done", Some("cp-done"))
            .is_err());
        assert!(db
            .finish_turn(turn.id, "completed response", "blocked", Some("cp-done"))
            .is_err());
        assert_eq!(db.get_messages("finalization-chat").unwrap().len(), 2);
        let state_after_conflicts = db.get_chat_state("finalization-chat").unwrap();
        assert_eq!(state_after_conflicts.turns[0].status, "done");
        assert_eq!(
            state_after_conflicts.turns[0]
                .checkpoint_after_id
                .as_deref(),
            Some("cp-done")
        );

        let failed_turn = db
            .create_turn("finalization-chat", "failure prompt", "replace")
            .unwrap();
        db.fail_turn(failed_turn.id, "failure response", Some("cp-failed"))
            .unwrap();
        let state = db.get_chat_state("finalization-chat").unwrap();
        let failed = state
            .turns
            .iter()
            .find(|item| item.id == failed_turn.id)
            .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.assistant_response, "failure response");
        assert_eq!(failed.checkpoint_after_id.as_deref(), Some("cp-failed"));
        let messages = db.get_messages("finalization-chat").unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[3].sender, "system");
        assert_eq!(messages[3].content, "failure response");
        db.fail_turn(failed_turn.id, "failure response", Some("cp-failed"))
            .unwrap();
        assert_eq!(db.get_messages("finalization-chat").unwrap().len(), 4);
        assert!(db
            .fail_turn(failed_turn.id, "other failure", Some("cp-failed"))
            .is_err());
        assert_eq!(db.get_messages("finalization-chat").unwrap().len(), 4);

        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_terminal_message
                 BEFORE INSERT ON messages
                 WHEN NEW.sender = 'ceo' AND NEW.content = 'injected response'
                 BEGIN SELECT RAISE(ABORT, 'injected terminal message failure'); END;",
            )
            .unwrap();
        let fault_turn = db
            .create_turn("finalization-chat", "fault prompt", "replace")
            .unwrap();
        let message_count_before = db.get_messages("finalization-chat").unwrap().len();
        assert!(db
            .finish_turn(fault_turn.id, "injected response", "done", Some("cp-fault"))
            .is_err());
        let state = db.get_chat_state("finalization-chat").unwrap();
        let fault = state
            .turns
            .iter()
            .find(|item| item.id == fault_turn.id)
            .unwrap();
        assert_eq!(fault.status, "running");
        assert_eq!(fault.assistant_response, "");
        assert_eq!(fault.checkpoint_after_id, None);
        assert_eq!(
            db.get_messages("finalization-chat").unwrap().len(),
            message_count_before
        );
        assert_eq!(state.active_turn_id, Some(fault_turn.id));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chat_permission_rules_do_not_cross_chat_boundaries() {
        let root = temp_project_path("permission-isolation");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "A").unwrap();
        db.create_chat("chat-b", "B").unwrap();

        db.add_chat_tool_permission_rule(
            "chat-a",
            "write_file",
            "same-input",
            "exact",
            "",
            "allow",
        )
        .unwrap();
        db.add_chat_tool_permission_rule("chat-b", "write_file", "same-input", "exact", "", "deny")
            .unwrap();

        assert_eq!(
            db.exact_chat_tool_permission_decision("chat-a", "write_file", "same-input")
                .unwrap(),
            Some("allow".to_string())
        );
        assert_eq!(
            db.exact_chat_tool_permission_decision("chat-b", "write_file", "same-input")
                .unwrap(),
            Some("deny".to_string())
        );
        assert!(db
            .get_chat_tool_permission_rules("chat-a")
            .unwrap()
            .iter()
            .all(|rule| rule.chat_id == "chat-a"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replace_mode_prunes_future_turns_on_active_branch() {
        let root = temp_project_path("replace");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Build").unwrap();

        let turn_1 = db.create_turn("chat-a", "one", "replace").unwrap();
        db.complete_turn(turn_1.id, "done one", None).unwrap();
        let turn_2 = db.create_turn("chat-a", "two", "replace").unwrap();
        db.complete_turn(turn_2.id, "done two", None).unwrap();
        let turn_3 = db.create_turn("chat-a", "three", "replace").unwrap();
        db.complete_turn(turn_3.id, "done three", None).unwrap();

        db.restore_turn_pointer("chat-a", turn_1.id).unwrap();
        let replacement = db.create_turn("chat-a", "new two", "replace").unwrap();
        db.complete_turn(replacement.id, "done new two", None)
            .unwrap();

        let state = db.get_chat_state("chat-a").unwrap();
        let prompts: Vec<String> = state
            .turns
            .iter()
            .map(|turn| turn.user_prompt.clone())
            .collect();
        assert_eq!(prompts, vec!["one".to_string(), "new two".to_string()]);
        assert_eq!(state.active_turn_id, Some(replacement.id));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rewind_before_turn_removes_selected_and_later_turns() {
        let root = temp_project_path("rewind-before-turn");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Retry").unwrap();

        let turn_1 = db.create_turn("chat-a", "one", "replace").unwrap();
        db.complete_turn(turn_1.id, "done one", None).unwrap();
        let turn_2 = db.create_turn("chat-a", "two", "replace").unwrap();
        db.complete_turn(turn_2.id, "done two", None).unwrap();
        let turn_3 = db.create_turn("chat-a", "three", "replace").unwrap();
        db.complete_turn(turn_3.id, "done three", None).unwrap();

        db.rewind_before_turn("chat-a", turn_2.id).unwrap();

        let state = db.get_chat_state("chat-a").unwrap();
        let prompts: Vec<String> = state
            .turns
            .iter()
            .map(|turn| turn.user_prompt.clone())
            .collect();
        let message_texts: Vec<String> = state
            .messages
            .iter()
            .map(|message| message.content.clone())
            .collect();

        assert_eq!(prompts, vec!["one".to_string()]);
        assert_eq!(
            message_texts,
            vec!["one".to_string(), "done one".to_string()]
        );
        assert_eq!(state.active_turn_id, Some(turn_1.id));
        assert!(!state.turns.iter().any(|turn| turn.id == turn_3.id));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn second_open_does_not_change_legacy_in_flight_entities() {
        let root = temp_project_path("recovery-all-entities");
        fs::create_dir_all(&root).unwrap();
        let (turn_id, activation_id, running_tool_id, waiting_tool_id);
        {
            let db = DbManager::new(&root).unwrap();
            db.create_chat("recovery-chat", "Recovery").unwrap();
            let turn = db
                .create_turn("recovery-chat", "in-flight prompt", "replace")
                .unwrap();
            turn_id = turn.id;
            activation_id = db
                .add_activation_for_turn(
                    "recovery-chat",
                    Some(turn.id),
                    "cto",
                    "ceo",
                    "in-flight activation",
                    "running",
                )
                .unwrap();
            running_tool_id = db
                .add_tool_call(
                    "recovery-chat",
                    Some(turn.id),
                    "cto",
                    "write_file",
                    "{}",
                    "running",
                )
                .unwrap();
            waiting_tool_id = db
                .add_tool_call(
                    "recovery-chat",
                    Some(turn.id),
                    "cto",
                    "shell",
                    "{}",
                    "running",
                )
                .unwrap();
        }
        {
            let connection = Connection::open(root.join(".codemycode/project.db")).unwrap();
            connection
                .execute(
                    "UPDATE activations SET output_response = ?1 WHERE id = ?2",
                    params!["partial activation evidence", activation_id],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE tool_calls SET output = ?1 WHERE id = ?2",
                    params!["partial tool output", running_tool_id],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE tool_calls SET status = 'waiting' WHERE id = ?1",
                    params![waiting_tool_id],
                )
                .unwrap();
        }

        let db = DbManager::new(&root).unwrap();
        let state = db.get_chat_state("recovery-chat").unwrap();
        let recovered_turn = state.turns.iter().find(|turn| turn.id == turn_id).unwrap();
        assert_eq!(recovered_turn.status, "running");
        assert!(recovered_turn.assistant_response.is_empty());
        let recovery_messages: Vec<_> = state
            .messages
            .iter()
            .filter(|message| message.sender == "system" && message.turn_id == Some(turn_id))
            .collect();
        assert_eq!(recovery_messages.len(), 0);

        let activation = db.get_activations("recovery-chat").unwrap().pop().unwrap();
        assert_eq!(activation.id, Some(activation_id));
        assert_eq!(activation.status, "running");
        assert_eq!(activation.output_response, "partial activation evidence");
        let tools = db.get_tool_calls("recovery-chat").unwrap();
        assert_eq!(tools.len(), 2);
        let running_tool = tools
            .iter()
            .find(|tool| tool.id == Some(running_tool_id))
            .unwrap();
        let waiting_tool = tools
            .iter()
            .find(|tool| tool.id == Some(waiting_tool_id))
            .unwrap();
        assert_eq!(running_tool.status, "running");
        assert_eq!(waiting_tool.status, "waiting");
        assert_eq!(running_tool.output, "partial tool output");
        assert_eq!(waiting_tool.output, "");
        let first_snapshot = (
            recovered_turn.status.clone(),
            state.messages.len(),
            activation.status.clone(),
            activation.output_response.clone(),
            tools
                .iter()
                .map(|tool| (tool.id, tool.status.clone(), tool.output.clone()))
                .collect::<Vec<_>>(),
        );
        drop(db);

        let db = DbManager::new(&root).unwrap();
        let state = db.get_chat_state("recovery-chat").unwrap();
        let recovered_turn = state.turns.iter().find(|turn| turn.id == turn_id).unwrap();
        let activation = db.get_activations("recovery-chat").unwrap().pop().unwrap();
        let tools = db.get_tool_calls("recovery-chat").unwrap();
        let second_snapshot = (
            recovered_turn.status.clone(),
            state.messages.len(),
            activation.status.clone(),
            activation.output_response.clone(),
            tools
                .iter()
                .map(|tool| (tool.id, tool.status.clone(), tool.output.clone()))
                .collect::<Vec<_>>(),
        );
        assert_eq!(second_snapshot, first_snapshot);
        assert_eq!(
            state
                .messages
                .iter()
                .filter(|message| message.sender == "system" && message.turn_id == Some(turn_id))
                .count(),
            0
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn block_running_activations_marks_incomplete_turn_agents() {
        let root = temp_project_path("block-running-activations");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Chat").unwrap();
        let turn = db.create_turn("chat-a", "task", "replace").unwrap();
        db.add_activation_for_turn("chat-a", Some(turn.id), "cto", "ceo", "task", "running")
            .unwrap();

        db.block_running_activations_for_turn(turn.id, "stream failed")
            .unwrap();

        let activations = db.get_activations("chat-a").unwrap();
        assert_eq!(activations[0].status, "blocked");
        assert_eq!(activations[0].output_response, "stream failed");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fork_at_turn_rejects_turns_from_another_chat_without_side_effects() {
        let root = temp_project_path("fork-chat-boundary");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "A").unwrap();
        db.create_chat("chat-b", "B").unwrap();

        let turn_a = db.create_turn("chat-a", "one", "replace").unwrap();
        db.complete_turn(turn_a.id, "done", None).unwrap();
        let before = db.get_chat_state("chat-b").unwrap();

        assert!(db.fork_at_turn("chat-b", turn_a.id).is_err());

        let after = db.get_chat_state("chat-b").unwrap();
        assert_eq!(after.active_branch_id, before.active_branch_id);
        assert_eq!(after.active_turn_id, before.active_turn_id);
        assert_eq!(after.branches.len(), before.branches.len());
        assert!(after
            .branches
            .iter()
            .all(|branch| branch.chat_id == "chat-b"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fork_mode_preserves_original_branch() {
        let root = temp_project_path("fork");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Explore").unwrap();

        let turn_1 = db.create_turn("chat-a", "one", "replace").unwrap();
        db.complete_turn(turn_1.id, "done one", None).unwrap();
        let turn_2 = db.create_turn("chat-a", "two", "replace").unwrap();
        db.complete_turn(turn_2.id, "done two", None).unwrap();

        db.restore_turn_pointer("chat-a", turn_1.id).unwrap();
        let forked_turn = db.create_turn("chat-a", "alternate two", "fork").unwrap();
        db.complete_turn(forked_turn.id, "done alternate", None)
            .unwrap();

        let state = db.get_chat_state("chat-a").unwrap();
        let prompts: Vec<String> = state
            .turns
            .iter()
            .map(|turn| turn.user_prompt.clone())
            .collect();
        assert_eq!(
            prompts,
            vec!["one".to_string(), "alternate two".to_string()]
        );
        assert_eq!(state.branches.len(), 2);

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    fn secure_test_paths(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let sandbox = temp_project_path(name);
        fs::create_dir_all(&sandbox).unwrap();
        let sandbox = sandbox.canonicalize().unwrap();
        let workspace = sandbox.join("workspace");
        let control_root = sandbox.join("host").join("control");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(sandbox.join("host")).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        (sandbox, workspace, control_root)
    }

    #[cfg(unix)]
    fn only_secure_project_directory(control_root: &std::path::Path) -> std::path::PathBuf {
        let entries = fs::read_dir(control_root.join("projects"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        entries[0].clone()
    }

    #[cfg(unix)]
    #[test]
    fn secure_control_database_is_stable_and_never_created_in_the_workspace() {
        let (sandbox, workspace, control_root) = secure_test_paths("secure-stable");
        {
            let db = DbManager::open_secure(&workspace, &control_root).unwrap();
            db.create_chat("secure-chat", "Secure").unwrap();
        }
        assert!(!workspace.join(".codemycode").exists());
        let project_directory = only_secure_project_directory(&control_root);
        assert!(project_directory.join("project.db").is_file());

        let reopened = DbManager::open_secure(&workspace, &control_root).unwrap();
        assert_eq!(reopened.get_chats().unwrap()[0].id, "secure-chat");
        drop(reopened);
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secure_control_components_and_database_have_exact_private_modes() {
        use std::os::unix::fs::MetadataExt;

        let (sandbox, workspace, control_root) = secure_test_paths("secure-modes");
        let db = DbManager::open_secure(&workspace, &control_root).unwrap();
        drop(db);
        let project_directory = only_secure_project_directory(&control_root);
        for directory in [
            control_root.clone(),
            control_root.join("projects"),
            project_directory.clone(),
        ] {
            let metadata = fs::symlink_metadata(directory).unwrap();
            assert_eq!(metadata.mode() & 0o777, 0o700);
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        }
        let database = fs::symlink_metadata(project_directory.join("project.db")).unwrap();
        assert_eq!(database.mode() & 0o777, 0o600);
        assert_eq!(database.uid(), unsafe { libc::geteuid() });
        assert_eq!(database.nlink(), 1);
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secure_project_hashes_separate_distinct_canonical_workspaces() {
        let sandbox = temp_project_path("secure-separation");
        fs::create_dir_all(&sandbox).unwrap();
        let sandbox = sandbox.canonicalize().unwrap();
        let first = sandbox.join("first");
        let second = sandbox.join("second");
        let control_root = sandbox.join("host/control");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::create_dir_all(sandbox.join("host")).unwrap();
        let first = first.canonicalize().unwrap();
        let second = second.canonicalize().unwrap();
        DbManager::open_secure(&first, &control_root)
            .unwrap()
            .create_chat("first-chat", "First")
            .unwrap();
        DbManager::open_secure(&second, &control_root)
            .unwrap()
            .create_chat("second-chat", "Second")
            .unwrap();
        let projects = fs::read_dir(control_root.join("projects"))
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(
            DbManager::open_secure(&first, &control_root)
                .unwrap()
                .get_chats()
                .unwrap()[0]
                .id,
            "first-chat"
        );
        assert_eq!(
            DbManager::open_secure(&second, &control_root)
                .unwrap()
                .get_chats()
                .unwrap()[0]
                .id,
            "second-chat"
        );
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secure_open_imports_legacy_read_only_and_preserves_the_source_bytes() {
        let (sandbox, workspace, control_root) = secure_test_paths("secure-legacy-import");
        {
            let legacy = DbManager::new(&workspace).unwrap();
            legacy.create_chat("legacy-chat", "Legacy").unwrap();
        }
        let legacy_path = workspace.join(".codemycode/project.db");
        let before = fs::read(&legacy_path).unwrap();
        let secure = DbManager::open_secure(&workspace, &control_root).unwrap();
        assert_eq!(secure.get_chats().unwrap()[0].id, "legacy-chat");
        drop(secure);
        assert_eq!(fs::read(&legacy_path).unwrap(), before);
        assert_ne!(
            only_secure_project_directory(&control_root).join("project.db"),
            legacy_path
        );
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secure_import_rejects_all_legacy_sidecars_without_publishing_a_database() {
        for suffix in ["-wal", "-shm", "-journal"] {
            let (sandbox, workspace, control_root) =
                secure_test_paths(&format!("secure-sidecar-{suffix}"));
            {
                let legacy = DbManager::new(&workspace).unwrap();
                legacy.create_chat("legacy-chat", "Legacy").unwrap();
            }
            let sidecar = workspace.join(format!(".codemycode/project.db{suffix}"));
            fs::write(&sidecar, b"legacy sidecar marker").unwrap();
            let error = match DbManager::open_secure(&workspace, &control_root) {
                Ok(_) => panic!("legacy sidecar must prevent secure publication"),
                Err(error) => error,
            };
            assert!(error.to_string().contains("RecoveryRequired"));
            let project_directory = only_secure_project_directory(&control_root);
            assert!(!project_directory.join("project.db").exists());
            assert_eq!(fs::read(&sidecar).unwrap(), b"legacy sidecar marker");
            fs::remove_dir_all(sandbox).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn secure_import_failure_removes_private_temps_and_leaves_legacy_untouched() {
        let (sandbox, workspace, control_root) = secure_test_paths("secure-import-rollback");
        let legacy_directory = workspace.join(".codemycode");
        fs::create_dir(&legacy_directory).unwrap();
        let legacy_path = legacy_directory.join("project.db");
        fs::write(&legacy_path, b"not a sqlite database").unwrap();
        let error = match DbManager::open_secure(&workspace, &control_root) {
            Ok(_) => panic!("corrupt legacy database must not publish"),
            Err(error) => error,
        };
        assert!(!error.to_string().is_empty());
        assert_eq!(fs::read(&legacy_path).unwrap(), b"not a sqlite database");
        let project_directory = only_secure_project_directory(&control_root);
        assert!(fs::read_dir(&project_directory)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap()
            .is_empty());
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secure_control_rejects_symlinked_components_and_permission_drift() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let sandbox = temp_project_path("secure-control-boundaries");
        fs::create_dir_all(&sandbox).unwrap();
        let sandbox = sandbox.canonicalize().unwrap();
        let workspace = sandbox.join("workspace");
        let host = sandbox.join("host");
        let outside = sandbox.join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&host).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        symlink(&outside, host.join("linked")).unwrap();
        assert!(DbManager::open_secure(&workspace, host.join("linked/control")).is_err());
        assert!(!outside.join("control").exists());

        let drifted = host.join("drifted");
        fs::create_dir(&drifted).unwrap();
        fs::set_permissions(&drifted, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(DbManager::open_secure(&workspace, &drifted).is_err());
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secure_control_rejects_hardlinked_database_and_parent_or_file_swaps() {
        use std::os::unix::fs::symlink;

        let (sandbox, workspace, control_root) = secure_test_paths("secure-swaps");
        let db = DbManager::open_secure(&workspace, &control_root).unwrap();
        drop(db);
        let project_directory = only_secure_project_directory(&control_root);
        let database = project_directory.join("project.db");
        fs::hard_link(&database, project_directory.join("database-alias")).unwrap();
        assert!(DbManager::open_secure(&workspace, &control_root).is_err());
        fs::remove_file(project_directory.join("database-alias")).unwrap();

        let moved_database = project_directory.join("project-original.db");
        fs::rename(&database, &moved_database).unwrap();
        symlink(&moved_database, &database).unwrap();
        assert!(DbManager::open_secure(&workspace, &control_root).is_err());
        fs::remove_file(&database).unwrap();
        fs::rename(&moved_database, &database).unwrap();

        let moved_directory = project_directory.with_extension("moved");
        fs::rename(&project_directory, &moved_directory).unwrap();
        symlink(&moved_directory, &project_directory).unwrap();
        assert!(DbManager::open_secure(&workspace, &control_root).is_err());
        assert!(moved_directory.join("project.db").is_file());
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn secure_control_validates_the_project_identity_mapping_and_clean_sidecar_state() {
        let (sandbox, workspace, control_root) = secure_test_paths("secure-identity-map");
        let db = DbManager::open_secure(&workspace, &control_root).unwrap();
        drop(db);
        let project_directory = only_secure_project_directory(&control_root);
        let database = project_directory.join("project.db");
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "UPDATE project_control_identity SET project_hash = ?1 WHERE singleton = 1",
                params!["0".repeat(64)],
            )
            .unwrap();
        drop(connection);
        assert!(DbManager::open_secure(&workspace, &control_root).is_err());

        fs::write(project_directory.join("project.db-wal"), b"stale").unwrap();
        let error = match DbManager::open_secure(&workspace, &control_root) {
            Ok(_) => panic!("control-plane sidecar must prevent reopen"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("RecoveryRequired"));
        fs::remove_dir_all(sandbox).unwrap();
    }
}
