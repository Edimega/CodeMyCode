mod db;
mod llm;
mod process_manager;
mod run_control;
mod runtime_config;
mod snapshot;
mod agent {
    pub mod engine;
    pub mod parser;
}

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_opener::OpenerExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{timeout, Duration};

use agent::engine::{run_agent_task, ExecutionContext, RunCancellation, ToolApprovalDecision};
use agent::parser::{find_agents_dir, parse_agents_index};
use db::DbManager;
use llm::{connection_api_key_for_discovery, LlmConfig, LlmProvider};
use runtime_config::{
    normalize_base_url, McpKeyValue, McpServerConfig, ModelRoute, ProviderConnection,
    RuntimeConfig, SECRET_PLACEHOLDER,
};

#[derive(Clone)]
pub struct SelectedProject {
    pub db: Arc<DbManager>,
    pub path: PathBuf,
    pub generation: u64,
}

pub struct ActiveRun {
    pub cancellation: RunCancellation,
    pub project_generation: u64,
    pub chat_id: String,
    pub run_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectSwitchReservation {
    lease_id: u64,
    expected_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ChatMutationKey {
    project_generation: u64,
    chat_id: String,
}

#[derive(Default)]
pub struct RuntimeState {
    pub selected_project: Option<SelectedProject>,
    pub next_generation: u64,
    pub active_runs: HashMap<String, ActiveRun>,
    discovery_catalogs: HashMap<(u64, u64, String, String), llm::ModelCatalog>,
    next_lease_id: u64,
    project_switch: Option<ProjectSwitchReservation>,
    project_operations: HashMap<u64, u64>,
    route_registry_exclusive: Option<u64>,
    chat_mutations: HashMap<ChatMutationKey, u64>,
    config_mutations: HashSet<u64>,
}

// Global App State. RuntimeState is the only owner of the selected DB, workspace path,
// generation, active runs, and chat mutation leases.
// Lock order for composed operations is: short RuntimeState reservation -> project/config
// logical lease -> ConfigTransactionLease (including the OS lock) -> short DB snapshot/CAS ->
// filesystem/Keychain/network I/O. Mutex guards and SQLite transactions never cross an I/O
// boundary; an operation skips levels it does not need and never acquires them in reverse order.
pub struct AppState {
    pub runtime: Arc<Mutex<RuntimeState>>,
    pub pending_tool_approvals: Mutex<HashMap<String, PendingToolApproval>>,
    config_coordinator: Arc<Mutex<ConfigCoordinatorState>>,
}

#[derive(Default)]
struct ConfigCoordinatorState {
    next_transaction_id: u64,
    active_transaction: Option<u64>,
    oauth_epoch: u64,
    oauth_nonce: Option<String>,
}

struct RunLease {
    runtime: Arc<Mutex<RuntimeState>>,
    project: SelectedProject,
    cancellation: RunCancellation,
    project_generation: u64,
    chat_id: String,
    run_id: String,
}

struct ChatMutationLease {
    runtime: Arc<Mutex<RuntimeState>>,
    project: SelectedProject,
    key: ChatMutationKey,
    lease_id: u64,
    _operation: ProjectOperationLease,
}

struct ProjectOperationLease {
    runtime: Arc<Mutex<RuntimeState>>,
    project: SelectedProject,
    lease_id: u64,
}

struct ProjectSwitchLease {
    runtime: Arc<Mutex<RuntimeState>>,
    lease_id: u64,
    expected_generation: u64,
    committed: bool,
}

struct RouteRegistryLease {
    runtime: Arc<Mutex<RuntimeState>>,
    project: SelectedProject,
    lease_id: u64,
}

struct ConfigMutationLease {
    runtime: Arc<Mutex<RuntimeState>>,
    lease_id: u64,
}

enum ConfigSaveReservation {
    Project(RouteRegistryLease),
    Global(ConfigMutationLease),
}

impl ConfigSaveReservation {
    fn project_lease(&self) -> Option<&RouteRegistryLease> {
        match self {
            Self::Project(lease) => Some(lease),
            Self::Global(lease) => {
                let _ = lease.lease_id;
                None
            }
        }
    }
}

impl RunLease {
    fn project(&self) -> &SelectedProject {
        &self.project
    }

    fn cancellation(&self) -> RunCancellation {
        self.cancellation.clone()
    }
}

impl Drop for RunLease {
    fn drop(&mut self) {
        let mut runtime = self.runtime.lock().unwrap();
        remove_run_if_matches(
            &mut runtime,
            &self.chat_id,
            self.project_generation,
            &self.run_id,
        );
    }
}

impl ChatMutationLease {
    fn project(&self) -> &SelectedProject {
        &self.project
    }
}

impl ProjectOperationLease {
    fn project(&self) -> &SelectedProject {
        &self.project
    }
}

impl RouteRegistryLease {
    fn project(&self) -> &SelectedProject {
        &self.project
    }
}

impl Drop for ProjectOperationLease {
    fn drop(&mut self) {
        let mut runtime = self.runtime.lock().unwrap();
        let matches = runtime
            .project_operations
            .get(&self.lease_id)
            .is_some_and(|generation| *generation == self.project.generation);
        if matches {
            runtime.project_operations.remove(&self.lease_id);
        }
    }
}

impl Drop for RouteRegistryLease {
    fn drop(&mut self) {
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.route_registry_exclusive == Some(self.lease_id) {
            runtime.route_registry_exclusive = None;
        }
    }
}

impl Drop for ConfigMutationLease {
    fn drop(&mut self) {
        self.runtime
            .lock()
            .unwrap()
            .config_mutations
            .remove(&self.lease_id);
    }
}

impl ProjectSwitchLease {
    fn commit(&mut self, db: Arc<DbManager>, path: PathBuf) -> Result<SelectedProject, String> {
        let mut runtime = self.runtime.lock().unwrap();
        let reservation_matches = runtime.project_switch.as_ref().is_some_and(|reservation| {
            reservation.lease_id == self.lease_id
                && reservation.expected_generation == self.expected_generation
        });
        if !reservation_matches {
            return Err("Project switch reservation is stale.".to_string());
        }
        let current_generation = runtime
            .selected_project
            .as_ref()
            .map(|project| project.generation)
            .unwrap_or_default();
        if current_generation != self.expected_generation
            || !runtime.active_runs.is_empty()
            || !runtime.chat_mutations.is_empty()
            || !runtime.project_operations.is_empty()
            || runtime.route_registry_exclusive.is_some()
            || !runtime.config_mutations.is_empty()
        {
            return Err("Project switch reservation was invalidated before commit.".to_string());
        }
        let generation = runtime
            .next_generation
            .checked_add(1)
            .ok_or_else(|| "Project generation exhausted; restart the application.".to_string())?;
        let selected = SelectedProject {
            db,
            path,
            generation,
        };
        runtime.next_generation = generation;
        runtime.selected_project = Some(selected.clone());
        runtime.discovery_catalogs.clear();
        runtime.project_switch = None;
        self.committed = true;
        Ok(selected)
    }
}

impl Drop for ProjectSwitchLease {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut runtime = self.runtime.lock().unwrap();
        let matches = runtime.project_switch.as_ref().is_some_and(|reservation| {
            reservation.lease_id == self.lease_id
                && reservation.expected_generation == self.expected_generation
        });
        if matches {
            runtime.project_switch = None;
        }
    }
}

impl Drop for ChatMutationLease {
    fn drop(&mut self) {
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.chat_mutations.get(&self.key) == Some(&self.lease_id) {
            runtime.chat_mutations.remove(&self.key);
        }
    }
}

pub struct PendingToolApproval {
    pub sender: oneshot::Sender<ToolApprovalDecision>,
    pub workspace_path: String,
    pub project_generation: u64,
    pub run_id: String,
    pub chat_id: String,
    pub turn_id: i64,
    pub policy_revision: i64,
    pub tool_call_id: i64,
}

#[derive(Serialize)]
struct WorkspaceFileEntry {
    name: String,
    relative_path: String,
    is_dir: bool,
    depth: usize,
}

#[derive(Serialize)]
struct CheckpointFileChange {
    relative_path: String,
    status: String,
    before_byte_count: Option<u64>,
    after_byte_count: Option<u64>,
    before_sha256: Option<String>,
    after_sha256: Option<String>,
}

#[derive(Serialize)]
struct CodexAuthStatus {
    connected: bool,
    expires_at: i64,
    account_id: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct ProjectSkill {
    name: String,
    content: String,
    updated_at: String,
}

#[derive(Serialize)]
struct ProjectSelectionResult {
    project_generation: u64,
    path: String,
    chats: Vec<db::ChatSession>,
    config_revision: u64,
    config: LlmConfig,
}

#[derive(Serialize)]
struct ProjectScoped<T> {
    project_generation: u64,
    value: T,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "snake_case")]
enum IpcErrorCode {
    InvalidRunId,
    ConfigRevisionConflict,
    MissingExpectedRevision,
    MissingExpectedProjectGeneration,
    MissingExpectedRunId,
    StaleProjectGeneration,
    ProjectSwitchInProgress,
    ConnectionInUse,
    ConnectionOriginInUse,
    DanglingConnectionRoute,
    CredentialUnavailable,
    DiscoveryProtocolError,
    CapabilityUnavailable,
    ConfigTransactionInProgress,
    RevisionConflict,
    Internal,
}

#[derive(Serialize, Clone)]
struct IpcError {
    code: IpcErrorCode,
    message: String,
}

fn ipc_error_from_text(text: impl Into<String>) -> IpcError {
    let text = text.into();
    let (code, message) = if text == "StaleProjectGeneration" {
        (
            IpcErrorCode::StaleProjectGeneration,
            "The project selection is stale.".to_string(),
        )
    } else if let Some(message) = text.strip_prefix("InvalidRunId: ") {
        (IpcErrorCode::InvalidRunId, message.to_string())
    } else if text == "ConfigRevisionConflict" {
        (
            IpcErrorCode::ConfigRevisionConflict,
            "Configuration revision conflict.".to_string(),
        )
    } else if text == "MissingExpectedProjectGeneration" {
        (
            IpcErrorCode::MissingExpectedProjectGeneration,
            "The project generation is required for this operation.".to_string(),
        )
    } else if text == "MissingExpectedRunId" {
        (
            IpcErrorCode::MissingExpectedRunId,
            "The run identifier is required for this operation.".to_string(),
        )
    } else if text == "MissingExpectedRevision" {
        (
            IpcErrorCode::MissingExpectedRevision,
            "The configuration revision is required for this operation.".to_string(),
        )
    } else if text.contains("missing expected") {
        (IpcErrorCode::MissingExpectedRevision, text.clone())
    } else if text.contains("revision conflict") {
        (IpcErrorCode::RevisionConflict, text.clone())
    } else if text.contains("ConnectionOriginInUse") {
        (
            IpcErrorCode::ConnectionOriginInUse,
            text.replace("ConnectionOriginInUse: ", ""),
        )
    } else if text.contains("ConnectionInUse") {
        (
            IpcErrorCode::ConnectionInUse,
            text.replace("ConnectionInUse: ", ""),
        )
    } else if text.contains("DanglingConnectionRoute") {
        (
            IpcErrorCode::DanglingConnectionRoute,
            text.replace("DanglingConnectionRoute: ", ""),
        )
    } else if text.contains("CredentialUnavailable") {
        (
            IpcErrorCode::CredentialUnavailable,
            text.replace("CredentialUnavailable: ", ""),
        )
    } else if text.contains("DiscoveryProtocolError") {
        (
            IpcErrorCode::DiscoveryProtocolError,
            text.replace("DiscoveryProtocolError: ", ""),
        )
    } else if text.contains("CapabilityUnavailable") {
        (
            IpcErrorCode::CapabilityUnavailable,
            text.replace("CapabilityUnavailable: ", ""),
        )
    } else if text.contains("ConfigTransactionInProgress") {
        (
            IpcErrorCode::ConfigTransactionInProgress,
            "Another configuration transaction is in progress.".to_string(),
        )
    } else if let Some(message) = text.strip_prefix("ProjectSwitchInProgress: ") {
        (IpcErrorCode::ProjectSwitchInProgress, message.to_string())
    } else if text.contains("Project switch") || text.contains("project switch") {
        (IpcErrorCode::ProjectSwitchInProgress, text.clone())
    } else {
        (IpcErrorCode::Internal, text.clone())
    };
    IpcError { code, message }
}

impl From<String> for IpcError {
    fn from(value: String) -> Self {
        ipc_error_from_text(value)
    }
}

impl From<&str> for IpcError {
    fn from(value: &str) -> Self {
        ipc_error_from_text(value)
    }
}

fn project_scoped<T>(project: &SelectedProject, value: T) -> ProjectScoped<T> {
    ProjectScoped {
        project_generation: project.generation,
        value,
    }
}

#[derive(Deserialize)]
struct CodexTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    id_token: Option<String>,
}

const KEYCHAIN_SERVICE: &str = "CodeMyCode";
const SECRET_GC_JOURNAL_VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SecretJournalPhase {
    Prepared,
    SecretsWritten,
    ConfigCommitted,
    Gc,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct SecretGcJournal {
    version: u32,
    transaction_id: String,
    phase: SecretJournalPhase,
    old_revision: u64,
    new_revision: u64,
    old_config_digest: String,
    new_config_digest: String,
    staged_accounts: Vec<String>,
    obsolete_accounts: Vec<String>,
    completed_accounts: Vec<String>,
}

fn get_config_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|error| format!("Failed to resolve application config directory: {}", error))?;
    match std::fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err("Application configuration directory cannot be a symlink.".to_string());
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err("Application configuration path is not a directory.".to_string());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&dir)
                .map_err(|_| "Failed to create application config directory.".to_string())?;
        }
        Err(_) => {
            return Err("Application configuration directory could not be inspected.".to_string())
        }
    }
    let canonical_dir = dir.canonicalize().map_err(|_| {
        "Application configuration directory could not be canonicalized.".to_string()
    })?;
    let path = canonical_dir.join("config.json");
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err("Configuration file must be a regular file.".to_string());
        }
    }
    Ok(path)
}

fn default_config() -> LlmConfig {
    let mut config = LlmConfig {
        config_revision: 0,
        secret_namespace: String::new(),
        provider: LlmProvider::OpenRouter,
        openai_key: String::new(),
        openrouter_key: String::new(),
        gemini_key: String::new(),
        antigravity_key: String::new(),
        codex_access_token: String::new(),
        codex_refresh_token: String::new(),
        codex_expires_at: 0,
        codex_account_id: String::new(),
        last_workspace_path: String::new(),
        model: "google/gemini-2.5-flash".to_string(),
        ui_language: "es".to_string(),
        runtime: RuntimeConfig::default(),
    };
    config.runtime = runtime_from_legacy(&config);
    config
}

fn runtime_from_legacy(config: &LlmConfig) -> RuntimeConfig {
    let selected_id = legacy_connection_id(&config.provider);
    let mut connections = vec![
        legacy_connection(
            "openai",
            "OpenAI",
            LlmProvider::OpenAi,
            "https://api.openai.com/v1",
            legacy_key(config, &LlmProvider::OpenAi),
            if selected_id == "openai" {
                &config.model
            } else {
                "gpt-4o-mini"
            },
            selected_id == "openai" || !config.openai_key.is_empty(),
        ),
        legacy_connection(
            "openrouter",
            "OpenRouter",
            LlmProvider::OpenRouter,
            "https://openrouter.ai/api/v1",
            legacy_key(config, &LlmProvider::OpenRouter),
            if selected_id == "openrouter" {
                &config.model
            } else {
                "google/gemini-2.5-flash"
            },
            selected_id == "openrouter" || !config.openrouter_key.is_empty(),
        ),
        legacy_connection(
            "gemini",
            "Google Gemini",
            LlmProvider::Gemini,
            "",
            legacy_key(config, &LlmProvider::Gemini),
            if selected_id == "gemini" {
                &config.model
            } else {
                "gemini-2.5-flash"
            },
            selected_id == "gemini" || !config.gemini_key.is_empty(),
        ),
        legacy_connection(
            "codex-oauth",
            "ChatGPT Codex",
            LlmProvider::CodexOAuth,
            "",
            String::new(),
            if selected_id == "codex-oauth" {
                &config.model
            } else {
                "gpt-5.3-codex"
            },
            selected_id == "codex-oauth"
                || !config.codex_access_token.is_empty()
                || !config.codex_refresh_token.is_empty(),
        ),
        legacy_connection(
            "anthropic",
            "Anthropic",
            LlmProvider::Anthropic,
            "https://api.anthropic.com/v1",
            String::new(),
            if selected_id == "anthropic" {
                &config.model
            } else {
                "claude-3-5-sonnet-latest"
            },
            selected_id == "anthropic",
        ),
        legacy_connection(
            "local",
            "Local OpenAI-compatible",
            LlmProvider::OpenAiCompatible,
            "http://localhost:11434/v1",
            String::new(),
            if selected_id == "local" {
                &config.model
            } else {
                "llama3"
            },
            selected_id == "local",
        ),
    ];

    if matches!(config.provider, LlmProvider::Antigravity) {
        connections.push(legacy_connection(
            "antigravity",
            "Antigravity (legacy)",
            LlmProvider::Antigravity,
            "",
            config.antigravity_key.clone(),
            &config.model,
            selected_id == "antigravity" || !config.antigravity_key.is_empty(),
        ));
    }

    let mut runtime = RuntimeConfig::default();
    runtime.connections = connections;
    runtime.new_chat_route = ModelRoute {
        connection_id: selected_id.to_string(),
        model: if config.model.trim().is_empty() {
            "google/gemini-2.5-flash".to_string()
        } else {
            config.model.clone()
        },
    };
    runtime.sync_legacy_mirrors();
    runtime
}

fn legacy_connection(
    id: &str,
    display_name: &str,
    provider: LlmProvider,
    base_url: &str,
    api_key: String,
    default_model: &str,
    enabled: bool,
) -> ProviderConnection {
    ProviderConnection {
        id: id.to_string(),
        display_name: display_name.to_string(),
        provider,
        enabled,
        base_url: base_url.to_string(),
        api_key,
        default_model: default_model.to_string(),
        discovery_mode: crate::runtime_config::DiscoveryMode::AutoAndManual,
        manual_models: Vec::new(),
    }
}

fn legacy_connection_id(provider: &LlmProvider) -> &'static str {
    match provider {
        LlmProvider::OpenAi => "openai",
        LlmProvider::OpenRouter => "openrouter",
        LlmProvider::Gemini => "gemini",
        LlmProvider::CodexOAuth => "codex-oauth",
        LlmProvider::Anthropic => "anthropic",
        LlmProvider::OpenAiCompatible => "local",
        LlmProvider::Antigravity => "antigravity",
    }
}

fn legacy_key(config: &LlmConfig, provider: &LlmProvider) -> String {
    match provider {
        LlmProvider::OpenAi => config.openai_key.clone(),
        LlmProvider::OpenRouter => config.openrouter_key.clone(),
        LlmProvider::Gemini => config.gemini_key.clone(),
        LlmProvider::Antigravity => config.antigravity_key.clone(),
        LlmProvider::Anthropic | LlmProvider::OpenAiCompatible | LlmProvider::CodexOAuth => {
            String::new()
        }
    }
}

fn normalize_config(mut config: LlmConfig, runtime_was_present: bool) -> Result<LlmConfig, String> {
    for (label, value) in [
        ("last_workspace_path", config.last_workspace_path.as_str()),
        ("secret_namespace", config.secret_namespace.as_str()),
        ("codex_account_id", config.codex_account_id.as_str()),
        ("model", config.model.as_str()),
        ("ui_language", config.ui_language.as_str()),
    ] {
        if value == SECRET_PLACEHOLDER {
            return Err(format!(
                "{} cannot use the secret placeholder outside a secret field",
                label
            ));
        }
    }
    config.ui_language = config.ui_language.trim().to_string();
    if !matches!(config.ui_language.as_str(), "es" | "en") {
        return Err("ui_language must be exactly 'es' or 'en'".to_string());
    }
    if config.secret_namespace.len() > 128
        || !config
            .secret_namespace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err("secret_namespace contains unsafe characters".to_string());
    }
    if !runtime_was_present {
        let existing_mcp_servers = config.runtime.mcp_servers.clone();
        config.runtime = runtime_from_legacy(&config);
        if !existing_mcp_servers.is_empty() {
            config.runtime.mcp_servers = existing_mcp_servers;
        }
    }
    config.runtime.normalize_in_place()?;
    Ok(config)
}

fn sync_default_profile_to_legacy(config: &mut LlmConfig) {
    let connection_id = legacy_connection_id(&config.provider);
    let model = if config.model.trim().is_empty() {
        config
            .runtime
            .connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .map(|connection| connection.default_model.clone())
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| "google/gemini-2.5-flash".to_string())
    } else {
        config.model.clone()
    };

    if let Some(connection) = config
        .runtime
        .connections
        .iter_mut()
        .find(|connection| connection.id == connection_id)
    {
        connection.enabled = true;
        connection.default_model = model.clone();
    }
    config.runtime.new_chat_route = ModelRoute {
        connection_id: connection_id.to_string(),
        model,
    };
    config.runtime.sync_legacy_mirrors();
}

fn legacy_provider_or_model_changed(incoming: &LlmConfig, existing: &LlmConfig) -> bool {
    incoming.provider != existing.provider || incoming.model != existing.model
}

fn runtime_configuration_changed(incoming: &LlmConfig, existing: &LlmConfig) -> bool {
    let mut incoming_runtime = incoming.runtime.clone();
    let mut existing_runtime = existing.runtime.clone();
    neutralize_runtime_secrets(&mut incoming_runtime);
    neutralize_runtime_secrets(&mut existing_runtime);
    incoming_runtime != existing_runtime
}

fn neutralize_runtime_secrets(runtime: &mut RuntimeConfig) {
    for connection in &mut runtime.connections {
        connection.api_key.clear();
    }
    for server in &mut runtime.mcp_servers {
        for item in server.env.iter_mut().chain(server.headers.iter_mut()) {
            if item.secret {
                item.value.clear();
            }
        }
    }
}

fn usable_secret(value: &str) -> bool {
    !value.trim().is_empty() && value != SECRET_PLACEHOLDER
}

fn validate_secret_placeholders(incoming: &LlmConfig, existing: &LlmConfig) -> Result<(), String> {
    let legacy_fields = [
        ("openai_key", &incoming.openai_key, &existing.openai_key),
        (
            "openrouter_key",
            &incoming.openrouter_key,
            &existing.openrouter_key,
        ),
        ("gemini_key", &incoming.gemini_key, &existing.gemini_key),
        (
            "antigravity_key",
            &incoming.antigravity_key,
            &existing.antigravity_key,
        ),
        (
            "codex_access_token",
            &incoming.codex_access_token,
            &existing.codex_access_token,
        ),
        (
            "codex_refresh_token",
            &incoming.codex_refresh_token,
            &existing.codex_refresh_token,
        ),
    ];
    for (label, incoming_value, existing_value) in legacy_fields {
        if incoming_value == SECRET_PLACEHOLDER && !usable_secret(existing_value) {
            return Err(format!(
                "{} references a credential that is not available",
                label
            ));
        }
    }

    for connection in &incoming.runtime.connections {
        if connection.api_key != SECRET_PLACEHOLDER {
            continue;
        }
        let available = existing
            .runtime
            .connections
            .iter()
            .find(|candidate| candidate.id == connection.id)
            .is_some_and(|candidate| {
                same_connection_origin(connection, candidate) && usable_secret(&candidate.api_key)
            });
        if !available {
            return Err(format!(
                "provider connection '{}' references a credential that is not available",
                connection.id
            ));
        }
    }

    for server in &incoming.runtime.mcp_servers {
        let Some(existing_server) = existing
            .runtime
            .mcp_servers
            .iter()
            .find(|candidate| candidate.id == server.id)
        else {
            if server
                .env
                .iter()
                .chain(server.headers.iter())
                .any(|item| item.secret && item.value == SECRET_PLACEHOLDER)
            {
                return Err(format!(
                    "MCP server '{}' references a credential that is not available",
                    server.id
                ));
            }
            continue;
        };
        let identity_matches = runtime_config::mcp_secret_identity_digest(server).ok()
            == runtime_config::mcp_secret_identity_digest(existing_server).ok();
        for (kind, values) in [("env", &server.env[..]), ("header", &server.headers[..])] {
            for item in values.iter().filter(|item| item.secret) {
                if item.value != SECRET_PLACEHOLDER {
                    continue;
                }
                let available = identity_matches
                    && mcp_secret_values(existing_server, kind)
                        .iter()
                        .find(|candidate| candidate.key == item.key && candidate.secret)
                        .is_some_and(|candidate| usable_secret(&candidate.value));
                if !available {
                    return Err(format!(
                        "MCP server '{}' secret '{}' references a credential that is not available",
                        server.id, item.key
                    ));
                }
            }
        }
    }
    Ok(())
}

fn mirror_legacy_fields_from_runtime(config: &mut LlmConfig) {
    let primary = &config.runtime.new_chat_route;
    if let Some(connection) = config
        .runtime
        .connections
        .iter()
        .find(|connection| connection.id == primary.connection_id)
    {
        config.provider = connection.provider.clone();
        config.model = primary.model.clone();
    }
}

fn prepare_config_for_persistence_with_presence(
    incoming: LlmConfig,
    existing: &LlmConfig,
    runtime_was_present: bool,
) -> LlmConfig {
    let runtime_changed = runtime_configuration_changed(&incoming, existing);
    let legacy_payload = !runtime_was_present;
    let legacy_changed = legacy_provider_or_model_changed(&incoming, existing);
    let mut merged =
        merge_config_secrets_with_presence(incoming, existing.clone(), runtime_was_present);

    if legacy_changed && (!runtime_changed || legacy_payload) {
        // The legacy form is still supported as an explicit compatibility action. It is
        // intentionally the only normal save path that changes the canonical primary route.
        sync_default_profile_to_legacy(&mut merged);
    } else {
        // Runtime is canonical. Legacy fields remain a read-compatible mirror only and must
        // never enable a connection or replace a multi-provider route here.
        mirror_legacy_fields_from_runtime(&mut merged);
    }
    merged
}

#[cfg(test)]
fn prepare_config_for_persistence(incoming: LlmConfig, existing: &LlmConfig) -> LlmConfig {
    prepare_config_for_persistence_with_presence(incoming, existing, true)
}

#[cfg(test)]
fn decode_config_payload(payload: serde_json::Value) -> Result<(LlmConfig, bool), String> {
    let runtime_was_present = payload.get("runtime").is_some();
    let config = serde_json::from_value(payload)
        .map_err(|error| format!("Invalid LLM configuration payload: {error}"))?;
    Ok((config, runtime_was_present))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigEditPayload {
    #[serde(default)]
    expected_config_revision: Option<u64>,
    #[serde(default)]
    expected_project_generation: Option<u64>,
    #[serde(default)]
    provider: LlmProvider,
    #[serde(default)]
    openai_key: String,
    #[serde(default)]
    openrouter_key: String,
    #[serde(default)]
    gemini_key: String,
    #[serde(default)]
    antigravity_key: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    ui_language: String,
    #[serde(default)]
    runtime: Option<RuntimeConfig>,
}

fn decode_config_edit_payload(
    payload: serde_json::Value,
) -> Result<(LlmConfig, u64, Option<u64>, bool), String> {
    let payload: ConfigEditPayload = serde_json::from_value(payload).map_err(|_| {
        "Configuration edit payload contains a reserved or invalid field.".to_string()
    })?;
    let expected_config_revision = payload
        .expected_config_revision
        .ok_or_else(|| "MissingExpectedRevision".to_string())?;
    let mut config = default_config();
    config.config_revision = expected_config_revision;
    config.provider = payload.provider;
    config.openai_key = payload.openai_key;
    config.openrouter_key = payload.openrouter_key;
    config.gemini_key = payload.gemini_key;
    config.antigravity_key = payload.antigravity_key;
    config.model = payload.model;
    config.ui_language = payload.ui_language;
    let runtime_was_present = payload.runtime.is_some();
    if let Some(runtime) = payload.runtime {
        config.runtime = runtime;
    }
    Ok((
        config,
        expected_config_revision,
        payload.expected_project_generation,
        runtime_was_present,
    ))
}

fn redact_config(mut config: LlmConfig) -> LlmConfig {
    if !config.openai_key.is_empty() {
        config.openai_key = SECRET_PLACEHOLDER.to_string();
    }
    if !config.openrouter_key.is_empty() {
        config.openrouter_key = SECRET_PLACEHOLDER.to_string();
    }
    if !config.gemini_key.is_empty() {
        config.gemini_key = SECRET_PLACEHOLDER.to_string();
    }
    if !config.antigravity_key.is_empty() {
        config.antigravity_key = SECRET_PLACEHOLDER.to_string();
    }
    if !config.codex_access_token.is_empty() {
        config.codex_access_token = SECRET_PLACEHOLDER.to_string();
    }
    if !config.codex_refresh_token.is_empty() {
        config.codex_refresh_token = SECRET_PLACEHOLDER.to_string();
    }
    for connection in &mut config.runtime.connections {
        if !connection.api_key.is_empty() {
            connection.api_key = SECRET_PLACEHOLDER.to_string();
        }
    }
    redact_mcp_secrets(&mut config);
    // The renderer receives the revision and redacted credential markers, but never the
    // host-owned Keychain namespace used to derive account names.
    config.secret_namespace.clear();
    config
}

fn merge_secret_field(incoming: String, existing: String) -> String {
    if incoming == SECRET_PLACEHOLDER {
        if usable_secret(&existing) {
            existing
        } else {
            String::new()
        }
    } else {
        incoming
    }
}

fn credential_base_url(connection: &ProviderConnection) -> Option<String> {
    let mut base_url = normalize_base_url(&connection.base_url).ok()?;
    let official_base = match connection.provider {
        LlmProvider::OpenAi => Some(("https://api.openai.com", "https://api.openai.com/v1")),
        LlmProvider::OpenRouter => Some(("https://openrouter.ai", "https://openrouter.ai/api/v1")),
        LlmProvider::Gemini => Some((
            "https://generativelanguage.googleapis.com",
            "https://generativelanguage.googleapis.com/v1beta",
        )),
        LlmProvider::Anthropic => {
            Some(("https://api.anthropic.com", "https://api.anthropic.com/v1"))
        }
        _ => None,
    };
    if let Some((root, canonical)) = official_base {
        if base_url.is_empty() || base_url == root {
            base_url = canonical.to_string();
        }
    }
    Some(base_url)
}

fn executable_connection_origin(connection: &ProviderConnection) -> Option<String> {
    let base_url = credential_base_url(connection)?;
    Some(format!("{:?}|{}", connection.provider, base_url))
}

fn same_connection_origin(left: &ProviderConnection, right: &ProviderConnection) -> bool {
    executable_connection_origin(left).is_some()
        && executable_connection_origin(left) == executable_connection_origin(right)
}

fn same_connection_route_origin(left: &ProviderConnection, right: &ProviderConnection) -> bool {
    // A credential is a secret attached to an executable destination, not part of that
    // destination's identity. Referenced routes may therefore set or clear a key without being
    // treated as an origin change; provider/base_url changes remain fenced.
    same_connection_origin(left, right)
}

fn connection_is_referenced(
    project: &SelectedProject,
    config: &LlmConfig,
    connection_id: &str,
) -> Result<bool, String> {
    let runtime_references = config.runtime.new_chat_route.connection_id == connection_id
        || config
            .runtime
            .default_fallbacks
            .iter()
            .any(|route| route.connection_id == connection_id)
        || config
            .runtime
            .agent_overrides
            .iter()
            .any(|item| item.route.connection_id == connection_id)
        || config.runtime.agent_tuning.iter().any(|tuning| {
            tuning
                .fallbacks
                .iter()
                .any(|route| route.connection_id == connection_id)
        });
    if runtime_references {
        return Ok(true);
    }
    Ok(!project
        .db
        .list_chat_routes(connection_id)
        .map_err(|_| "Failed to validate persisted chat routes.".to_string())?
        .is_empty())
}

fn validate_route_registry_change(
    lease: &RouteRegistryLease,
    existing: &LlmConfig,
    candidate: &LlmConfig,
) -> Result<(), String> {
    for previous in &existing.runtime.connections {
        let next = candidate
            .runtime
            .connections
            .iter()
            .find(|connection| connection.id == previous.id);
        let referenced = connection_is_referenced(lease.project(), existing, &previous.id)?;
        if !referenced {
            continue;
        }
        let Some(next) = next else {
            return Err(format!(
                "ConnectionInUse: connection '{}' is referenced by a project route",
                previous.id
            ));
        };
        if !next.enabled {
            return Err(format!(
                "ConnectionInUse: connection '{}' is referenced by a project route",
                previous.id
            ));
        }
        if !same_connection_route_origin(previous, next) {
            return Err(format!(
                "ConnectionOriginInUse: connection '{}' origin is referenced by a project route",
                previous.id
            ));
        }
    }
    Ok(())
}

fn merge_connection_secret(incoming: &ProviderConnection, existing: &ProviderConnection) -> String {
    if incoming.api_key == SECRET_PLACEHOLDER {
        if same_connection_origin(incoming, existing) && usable_secret(&existing.api_key) {
            existing.api_key.clone()
        } else {
            String::new()
        }
    } else {
        incoming.api_key.clone()
    }
}

fn mcp_secret_account(server: &McpServerConfig, kind: &str, key: &str) -> Option<String> {
    let digest = runtime_config::mcp_secret_identity_digest(server).ok()?;
    Some(format!(
        "mcp_secret:{}:{}:{}:{}",
        server.id, digest, kind, key
    ))
}

fn mcp_secret_values<'a>(server: &'a McpServerConfig, kind: &str) -> &'a [McpKeyValue] {
    match kind {
        "env" => &server.env,
        "header" => &server.headers,
        _ => &[],
    }
}

#[cfg(test)]
fn mcp_secret_identities(config: &LlmConfig) -> std::collections::HashSet<String> {
    config
        .runtime
        .mcp_servers
        .iter()
        .flat_map(|server| {
            ["env", "header"].into_iter().flat_map(move |kind| {
                mcp_secret_values(server, kind)
                    .iter()
                    .filter(|item| item.secret)
                    .filter_map(move |item| mcp_secret_account(server, kind, &item.key))
            })
        })
        .collect()
}

#[cfg(test)]
fn stale_mcp_secret_identities(
    previous: &LlmConfig,
    current: &LlmConfig,
) -> std::collections::HashSet<String> {
    let current_ids = mcp_secret_identities(current);
    mcp_secret_identities(previous)
        .difference(&current_ids)
        .cloned()
        .collect()
}

fn merge_mcp_key_values(
    incoming_server: &mut McpServerConfig,
    existing_server: Option<&McpServerConfig>,
    kind: &str,
) {
    let incoming_identity = incoming_server.clone();
    let existing_values = existing_server.map(|server| mcp_secret_values(server, kind));
    let values = match kind {
        "env" => &mut incoming_server.env,
        "header" => &mut incoming_server.headers,
        _ => return,
    };
    for incoming in values {
        if !incoming.secret || incoming.value != SECRET_PLACEHOLDER {
            continue;
        }
        let Some(existing_values) = existing_values else {
            incoming.value.clear();
            continue;
        };
        let Some(existing) = existing_values.iter().find(|item| item.key == incoming.key) else {
            incoming.value.clear();
            continue;
        };
        let identity_matches = existing_server
            .and_then(|server| {
                Some(
                    mcp_secret_account(&incoming_identity, kind, &incoming.key)?
                        == mcp_secret_account(server, kind, &existing.key)?,
                )
            })
            .unwrap_or(false);
        if !identity_matches || !existing.secret || !usable_secret(&existing.value) {
            incoming.value.clear();
        } else {
            incoming.value = existing.value.clone();
        }
    }
}

fn redact_mcp_secrets(config: &mut LlmConfig) {
    for server in &mut config.runtime.mcp_servers {
        for item in server.env.iter_mut().chain(server.headers.iter_mut()) {
            if item.secret && !item.value.is_empty() {
                item.value = SECRET_PLACEHOLDER.to_string();
            }
        }
    }
}

fn strip_mcp_secrets(config: &mut LlmConfig) {
    // A placeholder is safe JSON and is the only value that asks hydration to retrieve the
    // matching identity. Clear remains clear so a user deletion cannot resurrect a keychain item.
    redact_mcp_secrets(config);
}

fn set_legacy_connection_secret(config: &mut LlmConfig, connection_id: &str, value: String) {
    match connection_id {
        "openai" => config.openai_key = value,
        "openrouter" => config.openrouter_key = value,
        "gemini" => config.gemini_key = value,
        "antigravity" => config.antigravity_key = value,
        _ => {}
    }
}

fn set_runtime_connection_secret(config: &mut LlmConfig, connection_id: &str, value: String) {
    if let Some(connection) = config
        .runtime
        .connections
        .iter_mut()
        .find(|connection| connection.id == connection_id)
    {
        connection.api_key = value;
    }
}

fn runtime_has_conflicting_credential_edit(
    incoming: &LlmConfig,
    existing: &LlmConfig,
    connection_id: &str,
    legacy_runtime_payload: bool,
) -> bool {
    if legacy_runtime_payload {
        return false;
    }
    let incoming_connection = incoming
        .runtime
        .connections
        .iter()
        .find(|connection| connection.id == connection_id);
    let existing_connection = existing
        .runtime
        .connections
        .iter()
        .find(|connection| connection.id == connection_id);

    match (incoming_connection, existing_connection) {
        (None, Some(_)) => true,
        (Some(incoming), Some(existing)) => {
            !same_connection_origin(incoming, existing)
                || (incoming.api_key != SECRET_PLACEHOLDER && incoming.api_key != existing.api_key)
        }
        (Some(incoming), None) => {
            incoming.api_key != SECRET_PLACEHOLDER && !incoming.api_key.is_empty()
        }
        (None, None) => false,
    }
}

fn merge_config_secrets_with_presence(
    mut incoming: LlmConfig,
    existing: LlmConfig,
    runtime_was_present: bool,
) -> LlmConfig {
    let legacy_runtime_payload = !runtime_was_present;
    // The compatibility fields remain a supported input surface for older clients. Capture
    // explicit values before merging placeholders, then mirror them into the matching built-in
    // connection unless the canonical runtime payload performed its own credential/origin edit.
    let legacy_field_secret_updates = [
        (
            "openai",
            incoming.openai_key.clone(),
            existing.openai_key.clone(),
        ),
        (
            "openrouter",
            incoming.openrouter_key.clone(),
            existing.openrouter_key.clone(),
        ),
        (
            "gemini",
            incoming.gemini_key.clone(),
            existing.gemini_key.clone(),
        ),
        (
            "antigravity",
            incoming.antigravity_key.clone(),
            existing.antigravity_key.clone(),
        ),
    ]
    .into_iter()
    // Empty is explicit only when it changes a previously populated compatibility field.
    // This prevents an untouched empty legacy mirror from clearing a runtime-only credential.
    .filter(|(_, value, previous)| value != SECRET_PLACEHOLDER && value != previous)
    .filter(|(connection_id, _, _)| {
        !runtime_has_conflicting_credential_edit(
            &incoming,
            &existing,
            connection_id,
            legacy_runtime_payload,
        )
    })
    .map(|(connection_id, value, _)| (connection_id.to_string(), value))
    .collect::<Vec<_>>();
    let legacy_connection_secret_updates = if legacy_runtime_payload {
        Vec::new()
    } else {
        let mut updates = incoming
            .runtime
            .connections
            .iter()
            .filter_map(|incoming_connection| {
                let existing_connection = existing
                    .runtime
                    .connections
                    .iter()
                    .find(|candidate| candidate.id == incoming_connection.id);

                if existing_connection.is_some_and(|connection| {
                    is_legacy_connection_origin(connection)
                        && !same_connection_origin(connection, incoming_connection)
                }) {
                    // A built-in id that changes provider/origin must not retain a compatibility
                    // key that could later rehydrate when the official origin is restored.
                    return Some((incoming_connection.id.clone(), String::new()));
                }

                let runtime_secret_changed = match existing_connection {
                    Some(connection) => incoming_connection.api_key != connection.api_key,
                    None => !incoming_connection.api_key.is_empty(),
                };
                if is_legacy_connection_origin(incoming_connection)
                    && incoming_connection.api_key != SECRET_PLACEHOLDER
                    && runtime_secret_changed
                {
                    // Empty is an explicit clear from the redacted editor. Mirror both clear
                    // and replacement so the legacy field cannot resurrect stale credentials.
                    return Some((
                        incoming_connection.id.clone(),
                        incoming_connection.api_key.clone(),
                    ));
                }
                None
            })
            .collect::<Vec<_>>();
        for existing_connection in &existing.runtime.connections {
            if is_legacy_connection_origin(existing_connection)
                && !incoming
                    .runtime
                    .connections
                    .iter()
                    .any(|connection| connection.id == existing_connection.id)
            {
                updates.push((existing_connection.id.clone(), String::new()));
            }
        }
        updates
    };

    if legacy_runtime_payload {
        incoming.runtime = existing.runtime.clone();
    }
    incoming.openai_key = merge_secret_field(incoming.openai_key, existing.openai_key);
    incoming.openrouter_key = merge_secret_field(incoming.openrouter_key, existing.openrouter_key);
    incoming.gemini_key = merge_secret_field(incoming.gemini_key, existing.gemini_key);
    incoming.antigravity_key =
        merge_secret_field(incoming.antigravity_key, existing.antigravity_key);
    incoming.codex_access_token =
        merge_secret_field(incoming.codex_access_token, existing.codex_access_token);
    incoming.codex_refresh_token =
        merge_secret_field(incoming.codex_refresh_token, existing.codex_refresh_token);
    for connection in &mut incoming.runtime.connections {
        if let Some(existing_connection) = existing
            .runtime
            .connections
            .iter()
            .find(|candidate| candidate.id == connection.id)
        {
            connection.api_key = merge_connection_secret(connection, existing_connection);
        }
    }
    for server in &mut incoming.runtime.mcp_servers {
        let existing_server = existing
            .runtime
            .mcp_servers
            .iter()
            .find(|candidate| candidate.id == server.id);
        merge_mcp_key_values(server, existing_server, "env");
        merge_mcp_key_values(server, existing_server, "header");
    }
    for (connection_id, value) in legacy_connection_secret_updates {
        set_legacy_connection_secret(&mut incoming, &connection_id, value);
    }
    for (connection_id, value) in legacy_field_secret_updates {
        // An explicit compatibility-field action wins only because conflicting canonical edits
        // were filtered above; keep both views identical for old and new clients.
        set_legacy_connection_secret(&mut incoming, &connection_id, value.clone());
        set_runtime_connection_secret(&mut incoming, &connection_id, value);
    }
    incoming.runtime.reconcile_builtins();
    incoming
}

#[cfg(test)]
fn merge_config_secrets(incoming: LlmConfig, existing: LlmConfig) -> LlmConfig {
    merge_config_secrets_with_presence(incoming, existing, true)
}

fn strip_config_secrets(mut config: LlmConfig) -> LlmConfig {
    for value in [
        &mut config.openai_key,
        &mut config.openrouter_key,
        &mut config.gemini_key,
        &mut config.antigravity_key,
        &mut config.codex_access_token,
        &mut config.codex_refresh_token,
    ] {
        if !value.is_empty() {
            *value = SECRET_PLACEHOLDER.to_string();
        }
    }
    for connection in &mut config.runtime.connections {
        if !connection.api_key.is_empty() {
            connection.api_key = SECRET_PLACEHOLDER.to_string();
        }
    }
    strip_mcp_secrets(&mut config);
    config
}

fn config_has_file_secrets(config: &LlmConfig) -> bool {
    let has_secret = |value: &str| !value.is_empty() && value != SECRET_PLACEHOLDER;
    has_secret(&config.openai_key)
        || has_secret(&config.openrouter_key)
        || has_secret(&config.gemini_key)
        || has_secret(&config.antigravity_key)
        || has_secret(&config.codex_access_token)
        || has_secret(&config.codex_refresh_token)
        || config
            .runtime
            .connections
            .iter()
            .any(|connection| has_secret(&connection.api_key))
        || config.runtime.mcp_servers.iter().any(|server| {
            server
                .env
                .iter()
                .chain(server.headers.iter())
                .any(|item| item.secret && has_secret(&item.value))
        })
}

#[derive(Clone)]
enum KeychainReadResult {
    Found(String),
    NotFound,
    Denied,
    Unavailable,
}

trait KeychainStore {
    fn preflight_write(&self) -> Result<(), String> {
        Ok(())
    }

    fn get(&self, account: &str) -> Result<KeychainReadResult, String>;
    fn set(&self, account: &str, value: &str) -> Result<(), String>;
    fn delete(&self, account: &str) -> Result<(), String>;
}

struct PlatformKeychainStore;

impl KeychainStore for PlatformKeychainStore {
    fn preflight_write(&self) -> Result<(), String> {
        keychain_preflight()
    }

    fn get(&self, account: &str) -> Result<KeychainReadResult, String> {
        keychain_get(account)
    }

    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        keychain_set(account, value)
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        keychain_delete(account)
    }
}

const MAX_KEYCHAIN_VALUE_BYTES: usize = 1_048_576;

fn keychain_set_command_args(account: &str) -> Vec<String> {
    vec![
        "add-generic-password".to_string(),
        "-U".to_string(),
        "-s".to_string(),
        KEYCHAIN_SERVICE.to_string(),
        "-a".to_string(),
        account.to_string(),
        "-w".to_string(),
    ]
}

#[cfg(unix)]
fn drain_bounded<R: Read>(mut reader: R, limit: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let mut exceeded = false;
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|_| "Keychain process output could not be read.".to_string())?;
        if count == 0 {
            break;
        }
        if !exceeded {
            if bytes.len().saturating_add(count) > limit {
                exceeded = true;
                bytes.clear();
            } else {
                bytes.extend_from_slice(&buffer[..count]);
            }
        }
    }
    if exceeded {
        Err("Keychain process output exceeded the allowed size.".to_string())
    } else {
        Ok(bytes)
    }
}

#[cfg(unix)]
fn run_bounded_command(
    mut command: std::process::Command,
    stdin_payload: Option<&[u8]>,
    deadline: std::time::Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), String> {
    use std::os::unix::process::CommandExt;

    // The macOS `security` binary is expected to be a leaf process, but keeping the runner
    // correct for injected/fake commands matters: killing only the shell parent can leave a
    // descendant holding stdout/stderr open and make the reader joins outlive the deadline.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .stdin(if stdin_payload.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|_| "Keychain subprocess could not be started.".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Keychain stdout pipe was unavailable.".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Keychain stderr pipe was unavailable.".to_string())?;
    let stdout_reader = std::thread::spawn(move || drain_bounded(stdout, MAX_KEYCHAIN_VALUE_BYTES));
    let stderr_reader = std::thread::spawn(move || drain_bounded(stderr, 16 * 1024));
    let stdin_writer = stdin_payload.map(|payload| {
        let mut stdin = child.stdin.take();
        let payload = payload.to_vec();
        std::thread::spawn(move || {
            let Some(mut stdin) = stdin.take() else {
                return Err("Keychain stdin pipe was unavailable.".to_string());
            };
            stdin
                .write_all(&payload)
                .map_err(|_| "Keychain secret could not be delivered through stdin.".to_string())
        })
    });

    let started = std::time::Instant::now();
    let mut timed_out = false;
    let child_pid = child.id() as libc::pid_t;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= deadline => {
                timed_out = true;
                // A negative PID targets the process group created in pre_exec. The direct
                // kill fallback covers a platform/runtime race where the group no longer
                // exists, while wait below always reaps the child we spawned.
                if unsafe { libc::kill(-child_pid, libc::SIGKILL) } != 0 {
                    let _ = child.kill();
                }
                break child
                    .wait()
                    .map_err(|_| "Keychain subprocess could not be reaped.".to_string())?;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(_) => {
                if unsafe { libc::kill(-child_pid, libc::SIGKILL) } != 0 {
                    let _ = child.kill();
                }
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                if let Some(writer) = stdin_writer {
                    let _ = writer.join();
                }
                return Err("Keychain subprocess status was unavailable.".to_string());
            }
        }
    };

    let stdout = stdout_reader
        .join()
        .map_err(|_| "Keychain stdout reader failed.".to_string())??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| "Keychain stderr reader failed.".to_string())??;
    if let Some(writer) = stdin_writer {
        writer
            .join()
            .map_err(|_| "Keychain stdin writer failed.".to_string())??;
    }
    if timed_out {
        return Err("Keychain subprocess timed out.".to_string());
    }
    Ok((status, stdout, stderr))
}

#[cfg(target_os = "macos")]
fn keychain_preflight() -> Result<(), String> {
    let metadata = std::fs::symlink_metadata("/usr/bin/security").map_err(|_| {
        "CapabilityUnavailable: macOS Keychain executable is unavailable.".to_string()
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(
            "CapabilityUnavailable: macOS Keychain executable is not a regular file.".to_string(),
        );
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn keychain_preflight() -> Result<(), String> {
    Err(
        "CapabilityUnavailable: secure Keychain storage is unavailable on this platform."
            .to_string(),
    )
}

#[cfg(target_os = "macos")]
fn keychain_get(account: &str) -> Result<KeychainReadResult, String> {
    let mut command = std::process::Command::new("/usr/bin/security");
    command.args([
        "find-generic-password",
        "-s",
        KEYCHAIN_SERVICE,
        "-a",
        account,
        "-w",
    ]);
    let (status, stdout, stderr) =
        run_bounded_command(command, None, std::time::Duration::from_secs(10))?;
    let stderr = String::from_utf8_lossy(&stderr).to_lowercase();
    if status.success() {
        return Ok(KeychainReadResult::Found(
            String::from_utf8(stdout)
                .map_err(|_| "Keychain returned an invalid credential.".to_string())?
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        ));
    }
    if status.code() == Some(44)
        || stderr.contains("could not be found")
        || stderr.contains("item not found")
    {
        Ok(KeychainReadResult::NotFound)
    } else if stderr.contains("denied") || stderr.contains("not authorized") {
        Ok(KeychainReadResult::Denied)
    } else {
        Ok(KeychainReadResult::Unavailable)
    }
}

#[cfg(target_os = "macos")]
fn keychain_set(account: &str, value: &str) -> Result<(), String> {
    if value == SECRET_PLACEHOLDER {
        return Err("Refusing to persist a secret placeholder.".to_string());
    }
    let mut command = std::process::Command::new("/usr/bin/security");
    command.args(keychain_set_command_args(account));
    let (status, _, _) = run_bounded_command(
        command,
        Some(value.as_bytes()),
        std::time::Duration::from_secs(10),
    )?;
    if status.success() {
        Ok(())
    } else {
        Err("macOS Keychain rejected the secret write.".to_string())
    }
}

#[cfg(target_os = "macos")]
fn keychain_delete(account: &str) -> Result<(), String> {
    let mut command = std::process::Command::new("/usr/bin/security");
    command.args([
        "delete-generic-password",
        "-s",
        KEYCHAIN_SERVICE,
        "-a",
        account,
    ]);
    let (status, _, stderr) =
        run_bounded_command(command, None, std::time::Duration::from_secs(10))?;
    let stderr = String::from_utf8_lossy(&stderr).to_lowercase();
    if status.success()
        || status.code() == Some(44)
        || stderr.contains("could not be found")
        || stderr.contains("item not found")
    {
        Ok(())
    } else {
        Err("macOS Keychain rejected the secret deletion.".to_string())
    }
}

#[cfg(not(target_os = "macos"))]
fn keychain_get(_account: &str) -> Result<KeychainReadResult, String> {
    Ok(KeychainReadResult::Unavailable)
}

#[cfg(not(target_os = "macos"))]
fn keychain_set(_account: &str, _value: &str) -> Result<(), String> {
    Err(
        "Secure Keychain storage is unavailable on this platform; refusing to persist a secret."
            .to_string(),
    )
}

#[cfg(not(target_os = "macos"))]
fn keychain_delete(_account: &str) -> Result<(), String> {
    Err("Secure Keychain storage is unavailable on this platform.".to_string())
}

#[cfg(not(target_os = "macos"))]
fn persist_secret(account: &str, value: &str) -> Result<(), String> {
    if value == SECRET_PLACEHOLDER {
        return Ok(());
    }
    if value.is_empty() {
        keychain_delete(account)
    } else {
        keychain_set(account, value)
    }
}

fn versioned_secret_account(config: &LlmConfig, logical_account: &str) -> String {
    format!("v2:{}:{}", config.secret_namespace.trim(), logical_account)
}

fn secret_account(config: &LlmConfig, logical_account: &str) -> String {
    if config.secret_namespace.trim().is_empty() {
        logical_account.to_string()
    } else {
        versioned_secret_account(config, logical_account)
    }
}

fn provider_secret_account(config: &LlmConfig, connection_id: &str) -> String {
    secret_account(config, &format!("provider_connection:{}", connection_id))
}

fn provider_origin_account(config: &LlmConfig, connection_id: &str) -> String {
    secret_account(
        config,
        &format!("provider_connection_origin:{}", connection_id),
    )
}

fn mcp_secret_account_for_config(
    config: &LlmConfig,
    server: &McpServerConfig,
    kind: &str,
    key: &str,
) -> Option<String> {
    let digest = runtime_config::mcp_secret_identity_digest(server).ok()?;
    Some(secret_account(
        config,
        &format!("mcp_secret:{}:{}:{}:{}", server.id, digest, kind, key),
    ))
}

fn persist_staged_config_secrets_with<S: KeychainStore>(
    config: &LlmConfig,
    store: &S,
) -> Result<Vec<String>, String> {
    let mut staged = Vec::new();
    for (account, value) in [
        ("openai_key", &config.openai_key),
        ("openrouter_key", &config.openrouter_key),
        ("gemini_key", &config.gemini_key),
        ("antigravity_key", &config.antigravity_key),
        ("codex_access_token", &config.codex_access_token),
        ("codex_refresh_token", &config.codex_refresh_token),
    ] {
        if usable_secret(value) {
            let account = secret_account(config, account);
            store.set(&account, value)?;
            staged.push(account);
        }
    }
    for connection in &config.runtime.connections {
        if usable_secret(&connection.api_key) {
            let account = provider_secret_account(config, &connection.id);
            store.set(&account, &connection.api_key)?;
            staged.push(account);
            if let Some(origin) = executable_connection_origin(connection) {
                let account = provider_origin_account(config, &connection.id);
                store.set(&account, &origin)?;
                staged.push(account);
            }
        }
    }
    for server in &config.runtime.mcp_servers {
        for (kind, values) in [("env", &server.env[..]), ("header", &server.headers[..])] {
            for item in values.iter().filter(|item| item.secret) {
                let Some(account) = mcp_secret_account_for_config(config, server, kind, &item.key)
                else {
                    continue;
                };
                if usable_secret(&item.value) {
                    store.set(&account, &item.value)?;
                    staged.push(account);
                }
            }
        }
    }
    Ok(staged)
}

fn read_keychain_value_with<S: KeychainStore>(
    store: &S,
    account: &str,
) -> Result<Option<String>, String> {
    match store.get(account)? {
        KeychainReadResult::Found(value) if usable_secret(&value) => Ok(Some(value)),
        KeychainReadResult::Found(_) | KeychainReadResult::NotFound => Ok(None),
        KeychainReadResult::Denied | KeychainReadResult::Unavailable => Err(
            "CredentialUnavailable: secure credential storage could not be read; configuration was preserved."
                .to_string(),
        ),
    }
}

fn hydrate_placeholder_field_with<S: KeychainStore>(
    store: &S,
    field: &mut String,
    account: &str,
) -> Result<bool, String> {
    if field != SECRET_PLACEHOLDER {
        return Ok(false);
    }
    let value = read_keychain_value_with(store, account)?;
    *field = value.clone().unwrap_or_default();
    Ok(value.is_none())
}

fn hydrate_config_secrets_with<S: KeychainStore>(
    config: &mut LlmConfig,
    store: &S,
) -> Result<bool, String> {
    let mut missing = false;
    let account_config = config.clone();
    for (field, account) in [
        (&mut config.openai_key, "openai_key"),
        (&mut config.openrouter_key, "openrouter_key"),
        (&mut config.gemini_key, "gemini_key"),
        (&mut config.antigravity_key, "antigravity_key"),
        (&mut config.codex_access_token, "codex_access_token"),
        (&mut config.codex_refresh_token, "codex_refresh_token"),
    ] {
        missing |= hydrate_placeholder_field_with(
            store,
            field,
            &secret_account(&account_config, account),
        )?;
    }
    let legacy_config = config.clone();
    for connection in &mut config.runtime.connections {
        if connection.api_key != SECRET_PLACEHOLDER {
            continue;
        }
        let origin_account = provider_origin_account(&account_config, &connection.id);
        let stored_origin = read_keychain_value_with(store, &origin_account)?;
        let origin_matches = stored_origin
            .as_deref()
            .zip(executable_connection_origin(connection).as_deref())
            .is_some_and(|(stored, current)| stored == current);
        if origin_matches {
            connection.api_key = read_keychain_value_with(
                store,
                &provider_secret_account(&account_config, &connection.id),
            )?
            .unwrap_or_default();
            if connection.api_key.is_empty() {
                missing = true;
            }
        } else if stored_origin.is_none()
            && config.secret_namespace.is_empty()
            && is_legacy_connection_origin(connection)
        {
            // Keys written by the pre-runtime legacy store have no origin record. Only reuse
            // them for the exact built-in origin; custom/proxy origins fail closed.
            let legacy_secret = legacy_key(&legacy_config, &connection.provider);
            connection.api_key = if usable_secret(&legacy_secret) {
                legacy_secret
            } else {
                String::new()
            };
            missing |= connection.api_key.is_empty();
        } else {
            connection.api_key.clear();
            missing = true;
        }
    }
    for server in &mut config.runtime.mcp_servers {
        let identity_server = server.clone();
        for item in server.env.iter_mut().filter(|item| item.secret) {
            if item.value == SECRET_PLACEHOLDER {
                if let Some(account) = mcp_secret_account_for_config(
                    &account_config,
                    &identity_server,
                    "env",
                    &item.key,
                ) {
                    item.value = read_keychain_value_with(store, &account)?.unwrap_or_default();
                    missing |= item.value.is_empty();
                }
            }
        }
        for item in server.headers.iter_mut().filter(|item| item.secret) {
            if item.value == SECRET_PLACEHOLDER {
                if let Some(account) = mcp_secret_account_for_config(
                    &account_config,
                    &identity_server,
                    "header",
                    &item.key,
                ) {
                    item.value = read_keychain_value_with(store, &account)?.unwrap_or_default();
                    missing |= item.value.is_empty();
                }
            }
        }
    }
    Ok(missing)
}

fn hydrate_config_secrets(config: &mut LlmConfig) -> Result<bool, String> {
    hydrate_config_secrets_with(config, &PlatformKeychainStore)
}

fn is_legacy_connection_origin(connection: &ProviderConnection) -> bool {
    let credential_base = credential_base_url(connection);
    matches!(
        connection.id.as_str(),
        "openai" | "openrouter" | "gemini" | "codex-oauth" | "anthropic" | "local"
    ) && match connection.id.as_str() {
        "openai" => {
            connection.provider == LlmProvider::OpenAi
                && credential_base.as_deref() == Some("https://api.openai.com/v1")
        }
        "openrouter" => {
            connection.provider == LlmProvider::OpenRouter
                && credential_base.as_deref() == Some("https://openrouter.ai/api/v1")
        }
        "gemini" => {
            connection.provider == LlmProvider::Gemini
                && credential_base.as_deref()
                    == Some("https://generativelanguage.googleapis.com/v1beta")
        }
        "codex-oauth" => {
            connection.provider == LlmProvider::CodexOAuth && connection.base_url.is_empty()
        }
        "anthropic" => {
            connection.provider == LlmProvider::Anthropic
                && credential_base.as_deref() == Some("https://api.anthropic.com/v1")
        }
        "local" => {
            connection.provider == LlmProvider::OpenAiCompatible
                && credential_base.as_deref() == Some("http://localhost:11434/v1")
        }
        _ => false,
    }
}

#[cfg(not(unix))]
fn sync_parent_directory(_parent: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn atomic_write_file(path: &Path, content: &[u8]) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let parent = path
        .parent()
        .ok_or_else(|| "Configuration path has no parent directory.".to_string())?;
    let requested_parent = parent.to_path_buf();
    let metadata = std::fs::symlink_metadata(&requested_parent)
        .map_err(|_| "Configuration directory could not be inspected.".to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(
            "CapabilityUnavailable: configuration directory is not a real directory.".to_string(),
        );
    }
    let parent = parent
        .canonicalize()
        .map_err(|_| "Configuration directory could not be canonicalized.".to_string())?;
    let parent_was_canonical = parent == requested_parent;
    let metadata = std::fs::symlink_metadata(&parent)
        .map_err(|_| "Configuration directory could not be inspected.".to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(
            "CapabilityUnavailable: configuration directory is not a real directory.".to_string(),
        );
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Configuration path is not valid UTF-8.".to_string())?;
    let parent_c = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| "Configuration directory path contains an invalid byte.".to_string())?;
    let target_c = CString::new(file_name.as_bytes())
        .map_err(|_| "Configuration file name contains an invalid byte.".to_string())?;
    if parent_was_canonical
        && parent
            .canonicalize()
            .map_err(|_| "Configuration directory could not be revalidated.".to_string())?
            != parent
    {
        return Err(
            "CapabilityUnavailable: configuration directory changed through a symlink.".to_string(),
        );
    }
    let dir_fd = unsafe {
        libc::open(
            parent_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if dir_fd < 0 {
        return Err(
            "CapabilityUnavailable: configuration directory cannot be opened safely.".to_string(),
        );
    }

    let mut result = Err("Failed to create a private temporary configuration file.".to_string());
    let mut temporary_name = None;
    for _ in 0..16 {
        let suffix = match random_urlsafe(24) {
            Ok(suffix) => suffix,
            Err(error) => {
                unsafe {
                    libc::close(dir_fd);
                }
                return Err(error);
            }
        };
        let name = format!(".{file_name}.{suffix}.tmp");
        let name_c = match CString::new(name.as_bytes()) {
            Ok(name) => name,
            Err(_) => {
                unsafe {
                    libc::close(dir_fd);
                }
                return Err("Temporary configuration file name is invalid.".to_string());
            }
        };
        let file_fd = unsafe {
            libc::openat(
                dir_fd,
                name_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600,
            )
        };
        if file_fd < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            break;
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(file_fd) };
        result = file
            .write_all(content)
            .and_then(|_| file.sync_all())
            .map_err(|_| "Failed to durably write configuration.".to_string());
        drop(file);
        temporary_name = Some((name, name_c));
        break;
    }

    let Some((temporary_name, temporary_name_c)) = temporary_name else {
        unsafe {
            libc::close(dir_fd);
        }
        return result;
    };

    if result.is_ok()
        && unsafe { libc::renameat(dir_fd, temporary_name_c.as_ptr(), dir_fd, target_c.as_ptr()) }
            != 0
    {
        result = Err("Failed to atomically commit configuration.".to_string());
    }
    if result.is_err() {
        if let Ok(name) = CString::new(temporary_name.as_bytes()) {
            unsafe {
                libc::unlinkat(dir_fd, name.as_ptr(), 0);
            }
        }
    }
    if result.is_ok() && unsafe { libc::fsync(dir_fd) } != 0 {
        result = Err("Configuration directory could not be synced.".to_string());
    }
    unsafe {
        libc::close(dir_fd);
    }
    result
}

#[cfg(not(unix))]
fn restrict_config_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(not(unix))]
struct TemporaryFile {
    path: PathBuf,
    parent: PathBuf,
    committed: bool,
}

#[cfg(not(unix))]
impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let parent_is_still_safe = self
            .parent
            .canonicalize()
            .ok()
            .is_some_and(|canonical| canonical == self.parent);
        if !self.committed && parent_is_still_safe {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(not(unix))]
fn atomic_write_file(path: &Path, content: &[u8]) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = (path, content);
        return Err(
            "Atomic configuration replacement is unsupported on Windows in this build.".to_string(),
        );
    }
    let parent = path
        .parent()
        .ok_or_else(|| "Configuration path has no parent directory.".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create configuration directory: {}", error))?;
    let parent_metadata = std::fs::symlink_metadata(parent)
        .map_err(|_| "Configuration directory could not be inspected.".to_string())?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        return Err("Configuration directory must be a real directory.".to_string());
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|_| "Configuration directory could not be canonicalized.".to_string())?;
    if canonical_parent != parent {
        return Err(
            "CapabilityUnavailable: configuration directory changed through a symlink.".to_string(),
        );
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Configuration path is not valid UTF-8.".to_string())?;

    let (temporary_path, mut file) = (0..16)
        .find_map(|_| {
            let suffix = random_urlsafe(24).ok()?;
            let temporary_path = parent.join(format!(".{file_name}.{suffix}.tmp"));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&temporary_path) {
                Ok(file) => Some((temporary_path, file)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(_) => None,
            }
        })
        .ok_or_else(|| "Failed to create a private temporary configuration file.".to_string())?;
    let mut temporary = TemporaryFile {
        path: temporary_path,
        parent: parent.to_path_buf(),
        committed: false,
    };

    restrict_config_permissions(&temporary.path)?;
    file.write_all(content)
        .map_err(|error| format!("Failed to write configuration: {}", error))?;
    file.sync_all()
        .map_err(|error| format!("Failed to sync configuration: {}", error))?;
    drop(file);
    let current_parent = parent
        .canonicalize()
        .map_err(|_| "Configuration directory could not be revalidated.".to_string())?;
    if current_parent != canonical_parent {
        return Err(
            "CapabilityUnavailable: configuration directory changed while writing.".to_string(),
        );
    }
    std::fs::rename(&temporary.path, path)
        .map_err(|error| format!("Failed to commit configuration: {}", error))?;
    temporary.committed = true;
    sync_parent_directory(parent)?;
    restrict_config_permissions(path)?;
    Ok(())
}

#[cfg(unix)]
fn atomic_remove_file(path: &Path) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let parent = path
        .parent()
        .ok_or_else(|| "Configuration store file has no parent directory.".to_string())?;
    let requested_parent = parent.to_path_buf();
    let metadata = std::fs::symlink_metadata(&requested_parent)
        .map_err(|_| "Configuration directory could not be inspected.".to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(
            "CapabilityUnavailable: configuration directory is not a real directory.".to_string(),
        );
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Configuration store file name is invalid.".to_string())?;
    let canonical_parent = parent
        .canonicalize()
        .map_err(|_| "Configuration directory could not be canonicalized.".to_string())?;
    let parent_was_canonical = canonical_parent == requested_parent;
    if parent_was_canonical
        && parent
            .canonicalize()
            .map_err(|_| "Configuration directory could not be revalidated.".to_string())?
            != canonical_parent
    {
        return Err(
            "CapabilityUnavailable: configuration directory changed through a symlink.".to_string(),
        );
    }
    let parent = CString::new(canonical_parent.as_os_str().as_bytes())
        .map_err(|_| "Configuration directory path contains an invalid byte.".to_string())?;
    let name = CString::new(name.as_bytes())
        .map_err(|_| "Configuration store file name is invalid.".to_string())?;
    let dir_fd = unsafe {
        // A canonical configuration path is revalidated immediately before opening the
        // directory. Non-canonical aliases such as macOS /var are opened through their
        // canonical directory without rejecting the harmless alias.
        libc::open(
            parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if dir_fd < 0 {
        return Err("Configuration directory could not be opened safely.".to_string());
    }
    let unlink_result = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), 0) };
    let result = if unlink_result == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT)
    {
        if unsafe { libc::fsync(dir_fd) } == 0 {
            Ok(())
        } else {
            Err("Configuration directory could not be synced.".to_string())
        }
    } else {
        Err("Configuration store file could not be removed.".to_string())
    };
    unsafe {
        libc::close(dir_fd);
    }
    result
}

#[cfg(not(unix))]
fn atomic_remove_file(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = path;
        return Err(
            "Atomic configuration replacement is unsupported on Windows in this build.".to_string(),
        );
    }
    #[cfg(not(windows))]
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Configuration store file could not be removed.".to_string()),
    }
}

trait AtomicFileStore {
    fn write(&self, path: &Path, content: &[u8]) -> Result<(), String>;
    fn remove(&self, path: &Path) -> Result<(), String>;
}

struct FilesystemAtomicFileStore;

impl AtomicFileStore for FilesystemAtomicFileStore {
    fn write(&self, path: &Path, content: &[u8]) -> Result<(), String> {
        atomic_write_file(path, content)
    }

    fn remove(&self, path: &Path) -> Result<(), String> {
        atomic_remove_file(path)
    }
}

struct ConfigTransactionLease {
    coordinator: Arc<Mutex<ConfigCoordinatorState>>,
    transaction_number: u64,
    transaction_id: String,
    #[cfg(unix)]
    lock_file: std::fs::File,
}

fn config_lock_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("config.json.lock")
}

#[cfg(unix)]
fn open_private_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unsafe lock parent",
        ));
    }
    let canonical_parent = parent.canonicalize()?;
    if canonical_parent != parent {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "lock parent changed through a symlink",
        ));
    }
    let parent_c = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing name"))?;
    let name_c = CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid name"))?;
    let dir_fd = unsafe {
        libc::open(
            parent_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if dir_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let parent_fd = unsafe { OwnedFd::from_raw_fd(dir_fd) };
    let lock_fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            name_c.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600,
        )
    };
    if lock_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let lock_file = unsafe { std::fs::File::from_raw_fd(lock_fd) };
    let validate = |file: &std::fs::File| -> std::io::Result<()> {
        let mut fd_stat = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe { libc::fstat(file.as_raw_fd(), &mut fd_stat) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if (fd_stat.st_mode & libc::S_IFMT) != libc::S_IFREG || fd_stat.st_nlink != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "configuration lock must be a unique regular file",
            ));
        }
        if (fd_stat.st_mode & 0o777) != 0o600
            && unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0
        {
            return Err(std::io::Error::last_os_error());
        }

        let mut name_stat = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe {
            libc::fstatat(
                parent_fd.as_raw_fd(),
                name_c.as_ptr(),
                &mut name_stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        if name_stat.st_dev != fd_stat.st_dev
            || name_stat.st_ino != fd_stat.st_ino
            || (name_stat.st_mode & libc::S_IFMT) != libc::S_IFREG
            || name_stat.st_nlink != 1
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "configuration lock name changed or is multiply linked",
            ));
        }
        Ok(())
    };

    validate(&lock_file)?;
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if let Err(error) = validate(&lock_file) {
        let _ = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) };
        return Err(error);
    }
    Ok(lock_file)
}

#[cfg(not(unix))]
fn open_private_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    let _ = path;
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "safe configuration locking is unsupported on this platform",
    ))
}

fn begin_config_transaction(
    app: &AppHandle,
    coordinator: &Arc<Mutex<ConfigCoordinatorState>>,
) -> Result<ConfigTransactionLease, String> {
    let config_path = get_config_path(app)?;
    begin_config_transaction_at(&config_path, coordinator)
}

fn begin_config_transaction_at(
    config_path: &Path,
    coordinator: &Arc<Mutex<ConfigCoordinatorState>>,
) -> Result<ConfigTransactionLease, String> {
    #[cfg(not(unix))]
    {
        let _ = (config_path, coordinator);
        return Err(
            "CapabilityUnavailable: safe configuration locking is unsupported on this platform."
                .to_string(),
        );
    }

    #[cfg(unix)]
    let lock_path = config_lock_path(config_path);
    let nonce = random_urlsafe(18)?;
    let transaction_number = {
        let mut state = coordinator.lock().unwrap();
        if state.active_transaction.is_some() {
            return Err("ConfigTransactionInProgress".to_string());
        }
        let number = state
            .next_transaction_id
            .checked_add(1)
            .ok_or_else(|| "Configuration transaction identifier exhausted.".to_string())?;
        state.next_transaction_id = number;
        state.active_transaction = Some(number);
        number
    };
    let marker = format!("{}:{}:{}", std::process::id(), transaction_number, nonce);
    let transaction_id = format!("{}-{}-{}", std::process::id(), transaction_number, nonce);
    #[cfg(unix)]
    let mut lock_file = match open_private_lock_file(&lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            let mut state = coordinator.lock().unwrap();
            state.active_transaction = None;
            return Err("ConfigTransactionInProgress".to_string());
        }
        Err(error) => {
            let mut state = coordinator.lock().unwrap();
            state.active_transaction = None;
            return Err(format!(
                "CapabilityUnavailable: configuration lock could not be acquired safely: {}",
                error.kind()
            ));
        }
    };
    if lock_file
        .set_len(0)
        .and_then(|_| lock_file.seek(SeekFrom::Start(0)))
        .and_then(|_| lock_file.write_all(marker.as_bytes()))
        .and_then(|_| lock_file.sync_all())
        .is_err()
    {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let _ = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) };
        }
        let mut state = coordinator.lock().unwrap();
        state.active_transaction = None;
        return Err("Configuration lock could not be initialized.".to_string());
    }
    #[cfg(unix)]
    {
        return Ok(ConfigTransactionLease {
            coordinator: Arc::clone(coordinator),
            transaction_number,
            transaction_id,
            lock_file,
        });
    }
    #[cfg(not(unix))]
    {
        unreachable!("non-Unix configuration locking returned before opening a lock");
    }
}

impl ConfigTransactionLease {
    fn transaction_id(&self) -> String {
        self.transaction_id.clone()
    }
}

impl Drop for ConfigTransactionLease {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let _ = unsafe { libc::flock(self.lock_file.as_raw_fd(), libc::LOCK_UN) };
        }
        let mut state = self.coordinator.lock().unwrap();
        if state.active_transaction == Some(self.transaction_number) {
            state.active_transaction = None;
        }
    }
}

fn secret_gc_journal_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("config.json.keychain-gc.json")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(unix)]
fn read_regular_file_no_follow(path: &Path) -> Result<Option<String>, String> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let parent = path
        .parent()
        .ok_or_else(|| "Configuration store file has no parent directory.".to_string())?;
    let parent_metadata = std::fs::symlink_metadata(parent)
        .map_err(|_| "Configuration directory could not be inspected.".to_string())?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        return Err(
            "CapabilityUnavailable: configuration directory is not a real directory.".to_string(),
        );
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|_| "Configuration directory could not be canonicalized.".to_string())?;
    let parent_was_canonical = canonical_parent == parent;
    if parent_was_canonical
        && parent
            .canonicalize()
            .map_err(|_| "Configuration directory could not be revalidated.".to_string())?
            != canonical_parent
    {
        return Err(
            "CapabilityUnavailable: configuration directory changed through a symlink.".to_string(),
        );
    }
    let parent_c = CString::new(canonical_parent.as_os_str().as_bytes())
        .map_err(|_| "Configuration directory path contains an invalid byte.".to_string())?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Configuration store file name is invalid.".to_string())?;
    let name_c = CString::new(name.as_bytes())
        .map_err(|_| "Configuration store file name is invalid.".to_string())?;
    let dir_fd = unsafe {
        libc::open(
            parent_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if dir_fd < 0 {
        return Err("Configuration directory could not be opened safely.".to_string());
    }
    let file_fd = unsafe {
        libc::openat(
            dir_fd,
            name_c.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if file_fd < 0 {
        let error = std::io::Error::last_os_error();
        unsafe {
            libc::close(dir_fd);
        }
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err("Configuration store file could not be opened.".to_string());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(file_fd) };
    if !file
        .metadata()
        .map_err(|_| "Configuration store file could not be inspected.".to_string())?
        .is_file()
    {
        drop(file);
        unsafe {
            libc::close(dir_fd);
        }
        return Err("Configuration store file must be a regular file.".to_string());
    }
    let mut content = String::new();
    let result = file
        .read_to_string(&mut content)
        .map(|_| Some(content))
        .map_err(|_| "Configuration store file could not be read.".to_string());
    drop(file);
    unsafe {
        libc::close(dir_fd);
    }
    result
}

#[cfg(all(not(unix), not(windows)))]
fn read_regular_file_no_follow(path: &Path) -> Result<Option<String>, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Configuration store file has no parent directory.".to_string())?;
    let parent_metadata = std::fs::symlink_metadata(parent)
        .map_err(|_| "Configuration directory could not be inspected.".to_string())?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        return Err(
            "CapabilityUnavailable: configuration directory is not a real directory.".to_string(),
        );
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|_| "Configuration directory could not be canonicalized.".to_string())?;
    if canonical_parent != parent {
        return Err(
            "CapabilityUnavailable: configuration directory changed through a symlink.".to_string(),
        );
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err("Configuration store file must be a regular file.".to_string())
        }
        Ok(_) => {
            let mut file = std::fs::File::open(path)
                .map_err(|_| "Configuration store file could not be opened.".to_string())?;
            let mut content = String::new();
            file.read_to_string(&mut content)
                .map_err(|_| "Configuration store file could not be read.".to_string())?;
            Ok(Some(content))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("Configuration store file could not be inspected.".to_string()),
    }
}

#[cfg(windows)]
fn read_regular_file_no_follow(_path: &Path) -> Result<Option<String>, String> {
    Err(
        "CapabilityUnavailable: safe configuration reads are unsupported on Windows in this build."
            .to_string(),
    )
}

fn safe_config_digest(config: &LlmConfig) -> Result<String, String> {
    let safe_config = strip_config_secrets(config.clone());
    let bytes = serde_json::to_vec(&safe_config)
        .map_err(|error| format!("Failed to encode configuration digest: {}", error))?;
    Ok(sha256_hex(&bytes))
}

fn referenced_secret_accounts(config: &LlmConfig) -> HashSet<String> {
    let mut accounts = HashSet::new();
    let legacy_fields = [
        ("openai_key", &config.openai_key),
        ("openrouter_key", &config.openrouter_key),
        ("gemini_key", &config.gemini_key),
        ("antigravity_key", &config.antigravity_key),
        ("codex_access_token", &config.codex_access_token),
        ("codex_refresh_token", &config.codex_refresh_token),
    ];
    for (account, value) in legacy_fields {
        if usable_secret(value) || value == SECRET_PLACEHOLDER {
            accounts.insert(secret_account(config, account));
        }
    }
    for connection in &config.runtime.connections {
        if usable_secret(&connection.api_key) || connection.api_key == SECRET_PLACEHOLDER {
            accounts.insert(provider_secret_account(config, &connection.id));
            accounts.insert(provider_origin_account(config, &connection.id));
        }
    }
    for server in &config.runtime.mcp_servers {
        for (kind, values) in [("env", &server.env[..]), ("header", &server.headers[..])] {
            for item in values.iter().filter(|item| item.secret) {
                if usable_secret(&item.value) || item.value == SECRET_PLACEHOLDER {
                    if let Some(account) =
                        mcp_secret_account_for_config(config, server, kind, &item.key)
                    {
                        accounts.insert(account);
                    }
                }
            }
        }
    }
    accounts
}

fn secret_account_values(config: &LlmConfig) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let legacy_fields = [
        ("openai_key", &config.openai_key),
        ("openrouter_key", &config.openrouter_key),
        ("gemini_key", &config.gemini_key),
        ("antigravity_key", &config.antigravity_key),
        ("codex_access_token", &config.codex_access_token),
        ("codex_refresh_token", &config.codex_refresh_token),
    ];
    for (account, value) in legacy_fields {
        if usable_secret(value) {
            values.insert(secret_account(config, account), value.clone());
        }
    }
    for connection in &config.runtime.connections {
        if usable_secret(&connection.api_key) {
            values.insert(
                provider_secret_account(config, &connection.id),
                connection.api_key.clone(),
            );
            if let Some(origin) = executable_connection_origin(connection) {
                values.insert(provider_origin_account(config, &connection.id), origin);
            }
        }
    }
    for server in &config.runtime.mcp_servers {
        for (kind, values_for_kind) in [("env", &server.env[..]), ("header", &server.headers[..])] {
            for item in values_for_kind.iter().filter(|item| item.secret) {
                if usable_secret(&item.value) {
                    if let Some(account) =
                        mcp_secret_account_for_config(config, server, kind, &item.key)
                    {
                        values.insert(account, item.value.clone());
                    }
                }
            }
        }
    }
    values
}

fn stale_secret_accounts(previous: &LlmConfig, current: &LlmConfig) -> HashSet<String> {
    referenced_secret_accounts(previous)
        .difference(&referenced_secret_accounts(current))
        .cloned()
        .collect()
}

fn gc_deletion_plan(accounts: &[String], referenced: &HashSet<String>) -> Vec<String> {
    let mut plan = accounts
        .iter()
        .filter(|account| !referenced.contains(*account))
        .cloned()
        .collect::<Vec<_>>();
    plan.sort();
    plan.dedup();
    plan
}

fn read_secret_gc_journal(config_path: &Path) -> Result<Option<SecretGcJournal>, String> {
    let path = secret_gc_journal_path(config_path);
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err("Credential transaction journal must be a regular file.".to_string());
        }
    }
    let Some(content) = read_regular_file_no_follow(&path)? else {
        return Ok(None);
    };
    let journal: SecretGcJournal = serde_json::from_str(&content)
        .map_err(|_| "Credential transaction journal is invalid.".to_string())?;
    if journal.version != SECRET_GC_JOURNAL_VERSION || journal.transaction_id.is_empty() {
        return Err("Credential transaction journal version is unsupported.".to_string());
    }
    Ok(Some(journal))
}

fn write_secret_gc_journal_with<A: AtomicFileStore>(
    store: &A,
    config_path: &Path,
    journal: &SecretGcJournal,
) -> Result<(), String> {
    let content = serde_json::to_vec_pretty(journal)
        .map_err(|_| "Failed to encode credential transaction journal.".to_string())?;
    store.write(&secret_gc_journal_path(config_path), &content)
}

fn remove_secret_gc_journal_with<A: AtomicFileStore>(
    store: &A,
    config_path: &Path,
) -> Result<(), String> {
    store.remove(&secret_gc_journal_path(config_path))
}

fn sorted_accounts(accounts: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut accounts = accounts.into_iter().collect::<Vec<_>>();
    accounts.sort();
    accounts.dedup();
    accounts
}

fn recover_secret_journal_with<S: KeychainStore, A: AtomicFileStore>(
    config_path: &Path,
    current: &LlmConfig,
    keychain: &S,
    atomic: &A,
) -> Result<(), String> {
    let Some(mut journal) = read_secret_gc_journal(config_path)? else {
        return Ok(());
    };
    let current_digest = safe_config_digest(current)?;
    let current_is_old = current.config_revision == journal.old_revision
        && current_digest == journal.old_config_digest;
    let current_is_new = current.config_revision == journal.new_revision
        && current_digest == journal.new_config_digest;
    if !current_is_old && !current_is_new {
        return Err(
            "Credential transaction recovery found a configuration revision mismatch.".to_string(),
        );
    }

    let references = referenced_secret_accounts(current);
    let targets = if current_is_old {
        journal.staged_accounts.clone()
    } else {
        journal.obsolete_accounts.clone()
    };
    for account in gc_deletion_plan(&targets, &references) {
        keychain.delete(&account)?;
        if !journal.completed_accounts.contains(&account) {
            journal.completed_accounts.push(account);
        }
        journal.completed_accounts = sorted_accounts(journal.completed_accounts.clone());
        journal.phase = SecretJournalPhase::Gc;
        write_secret_gc_journal_with(atomic, config_path, &journal)?;
    }
    let remaining = gc_deletion_plan(&targets, &references)
        .into_iter()
        .filter(|account| !journal.completed_accounts.contains(account))
        .collect::<Vec<_>>();
    if remaining.is_empty() {
        remove_secret_gc_journal_with(atomic, config_path)?;
    }
    Ok(())
}

fn recover_secret_journal(config_path: &Path, current: &LlmConfig) -> Result<(), String> {
    recover_secret_journal_with(
        config_path,
        current,
        &PlatformKeychainStore,
        &FilesystemAtomicFileStore,
    )
}

fn sanitize_missing_placeholders_with<S: KeychainStore, A: AtomicFileStore>(
    path: &Path,
    before: &LlmConfig,
    repaired: &LlmConfig,
    transaction_id: &str,
    keychain: &S,
    atomic: &A,
) -> Result<(), String> {
    // Missing credentials are repaired through the same versioned saga as an ordinary save. This
    // stages every credential that was found under the old namespace before the repaired JSON
    // points at the new revision; otherwise a partial repair could strand valid credentials.
    commit_secret_gc_with(keychain, atomic, path, before, repaired, transaction_id)
}

fn prepare_secret_journal_with<A: AtomicFileStore>(
    atomic: &A,
    config_path: &Path,
    previous: &LlmConfig,
    current: &LlmConfig,
    transaction_id: &str,
) -> Result<SecretGcJournal, String> {
    let staged_accounts = secret_account_values(current)
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    let journal = SecretGcJournal {
        version: SECRET_GC_JOURNAL_VERSION,
        transaction_id: transaction_id.to_string(),
        phase: SecretJournalPhase::Prepared,
        old_revision: previous.config_revision,
        new_revision: current.config_revision,
        old_config_digest: safe_config_digest(previous)?,
        new_config_digest: safe_config_digest(current)?,
        staged_accounts: sorted_accounts(staged_accounts),
        obsolete_accounts: sorted_accounts(stale_secret_accounts(previous, current)),
        completed_accounts: Vec::new(),
    };
    write_secret_gc_journal_with(atomic, config_path, &journal)?;
    Ok(journal)
}

fn commit_secret_gc_with<S: KeychainStore, A: AtomicFileStore>(
    keychain: &S,
    atomic: &A,
    config_path: &Path,
    previous: &LlmConfig,
    current: &LlmConfig,
    transaction_id: &str,
) -> Result<(), String> {
    // Do not create a durable journal (or touch config.json) on a platform where the secure
    // store cannot perform the required stage/GC operations. Pure non-secret edits can still
    // proceed when neither staging nor deletion is needed.
    let needs_keychain = !secret_account_values(current).is_empty()
        || !stale_secret_accounts(previous, current).is_empty();
    if needs_keychain {
        keychain.preflight_write()?;
    }
    let mut journal =
        prepare_secret_journal_with(atomic, config_path, previous, current, transaction_id)?;
    let staged_accounts = persist_staged_config_secrets_with(current, keychain)?;
    journal.staged_accounts = sorted_accounts(
        journal
            .staged_accounts
            .into_iter()
            .chain(staged_accounts)
            .collect::<Vec<_>>(),
    );
    journal.phase = SecretJournalPhase::SecretsWritten;
    write_secret_gc_journal_with(atomic, config_path, &journal)?;

    let safe_config = strip_config_secrets(current.clone());
    let content = serde_json::to_vec_pretty(&safe_config)
        .map_err(|_| "Failed to encode configuration.".to_string())?;
    atomic.write(config_path, &content)?;

    journal.phase = SecretJournalPhase::ConfigCommitted;
    write_secret_gc_journal_with(atomic, config_path, &journal)?;
    recover_secret_journal_with(config_path, current, keychain, atomic)
}

fn commit_secret_gc(
    config_path: &Path,
    previous: &LlmConfig,
    current: &LlmConfig,
    transaction_id: &str,
) -> Result<(), String> {
    commit_secret_gc_with(
        &PlatformKeychainStore,
        &FilesystemAtomicFileStore,
        config_path,
        previous,
        current,
        transaction_id,
    )
}

fn read_config_under_transaction(path: &Path, transaction_id: &str) -> Result<LlmConfig, String> {
    let mut config = if let Some(content) = read_regular_file_no_follow(path)? {
        let raw: serde_json::Value = serde_json::from_str(&content)
            .map_err(|_| "Configuration JSON is invalid.".to_string())?;
        let runtime_was_present = raw.get("runtime").is_some();
        let mut config: LlmConfig = serde_json::from_value(raw)
            .map_err(|_| "Configuration payload is invalid.".to_string())?;
        if matches!(config.provider, LlmProvider::Antigravity) {
            config.provider = LlmProvider::OpenRouter;
            config.model = "google/gemini-2.5-flash".to_string();
        }
        normalize_config(config, runtime_was_present)?
    } else {
        normalize_config(default_config(), true)?
    };

    recover_secret_journal(path, &config)?;
    if config_has_file_secrets(&config) {
        let previous = config.clone();
        let mut migrated = config.clone();
        migrated.config_revision = previous
            .config_revision
            .checked_add(1)
            .ok_or_else(|| "Configuration revision exhausted.".to_string())?;
        migrated.secret_namespace.clear();
        let committed =
            persist_and_commit_config_without_lock(path, &previous, &migrated, transaction_id)?;
        config = committed;
    }
    let before_hydration = config.clone();
    let missing = hydrate_config_secrets(&mut config)?;
    if missing {
        // A missing Keychain item is the only absence that is safe to turn into a durable clear.
        // Denied/Unavailable returned above before this point and preserve the placeholder.
        config.config_revision = before_hydration
            .config_revision
            .checked_add(1)
            .ok_or_else(|| "Configuration revision exhausted.".to_string())?;
        config.secret_namespace = format!("r{}-{}", config.config_revision, transaction_id);
        config = normalize_config(config, true)?;
        sanitize_missing_placeholders_with(
            path,
            &before_hydration,
            &config,
            transaction_id,
            &PlatformKeychainStore,
            &FilesystemAtomicFileStore,
        )?;
    }
    Ok(config)
}

fn persist_and_commit_config_without_lock(
    path: &Path,
    previous: &LlmConfig,
    current: &LlmConfig,
    transaction_id: &str,
) -> Result<LlmConfig, String> {
    let mut next = current.clone();
    next.config_revision = previous
        .config_revision
        .checked_add(1)
        .ok_or_else(|| "Configuration revision exhausted.".to_string())?;
    next.secret_namespace = format!("r{}-{}", next.config_revision, transaction_id);
    next = normalize_config(next, true)?;
    commit_secret_gc(path, previous, &next, transaction_id)?;
    Ok(next)
}

fn read_config(
    app: &AppHandle,
    coordinator: &Arc<Mutex<ConfigCoordinatorState>>,
) -> Result<LlmConfig, String> {
    let lease = begin_config_transaction(app, coordinator)?;
    let path = get_config_path(app)?;
    let transaction_id = lease.transaction_id();
    read_config_under_transaction(&path, &transaction_id)
}

// Used only at the uncertain post-rename boundary of a project switch. It deliberately does
// not hydrate credentials or run GC: the raw revision/path tells the switch whether the new JSON
// is already active, while the durable journal remains available for the next normal load.
fn read_config_file_without_recovery(app: &AppHandle) -> Result<LlmConfig, String> {
    let path = get_config_path(app)?;
    let content = read_regular_file_no_follow(&path)?
        .ok_or_else(|| "Configuration file is not present.".to_string())?;
    let raw: serde_json::Value =
        serde_json::from_str(&content).map_err(|_| "Configuration JSON is invalid.".to_string())?;
    let runtime_was_present = raw.get("runtime").is_some();
    let mut config: LlmConfig =
        serde_json::from_value(raw).map_err(|_| "Configuration payload is invalid.".to_string())?;
    if matches!(config.provider, LlmProvider::Antigravity) {
        config.provider = LlmProvider::OpenRouter;
        config.model = "google/gemini-2.5-flash".to_string();
    }
    normalize_config(config, runtime_was_present)
}

fn persist_and_commit_config(
    app: &AppHandle,
    coordinator: &Arc<Mutex<ConfigCoordinatorState>>,
    previous: &LlmConfig,
    current: &LlmConfig,
) -> Result<LlmConfig, String> {
    let lease = begin_config_transaction(app, coordinator)?;
    let path = get_config_path(app)?;
    let transaction_id = lease.transaction_id();
    let on_disk = read_config_under_transaction(&path, &transaction_id)?;
    if on_disk.config_revision != previous.config_revision {
        return Err("ConfigRevisionConflict".to_string());
    }
    let committed =
        persist_and_commit_config_without_lock(&path, previous, current, &transaction_id)?;
    drop(lease);
    Ok(committed)
}

// Called by the LLM layer only after a refresh response has been validated. It re-reads the
// newest configuration and fences the write by both revision and secret namespace, so a logout,
// second login, or another window can never be overwritten by a late refresh callback.
fn apply_codex_credential_update(
    previous: &LlmConfig,
    update: llm::CodexCredentialUpdate,
) -> Result<LlmConfig, String> {
    if previous.config_revision != update.expected_config_revision
        || previous.secret_namespace != update.secret_namespace
    {
        return Err("ConfigRevisionConflict".to_string());
    }
    let mut current = previous.clone();
    current.codex_access_token = update.access_token;
    if let Some(refresh_token) = update.refresh_token {
        current.codex_refresh_token = refresh_token;
    }
    current.codex_expires_at = update.expires_at;
    if !update.account_id.trim().is_empty() {
        current.codex_account_id = update.account_id;
    }
    Ok(current)
}

fn persist_codex_credential_update(
    app: &AppHandle,
    update: llm::CodexCredentialUpdate,
) -> Result<(), String> {
    let state = app.state::<AppState>();
    let previous = read_config(app, &state.config_coordinator)?;
    let current = apply_codex_credential_update(&previous, update)?;
    persist_and_commit_config(app, &state.config_coordinator, &previous, &current).map(|_| ())
}

fn current_unix_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn random_urlsafe(bytes_len: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; bytes_len];
    getrandom::fill(&mut bytes)
        .map_err(|e| format!("Failed to generate secure random bytes: {}", e))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(crate) fn new_approval_id() -> Result<String, String> {
    random_urlsafe(32)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn url_encode(input: &str) -> String {
    let mut encoded = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{:02X}", byte)),
        }
    }
    encoded
}

fn query_value(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|part| {
        let (k, v) = part.split_once('=')?;
        if k == key {
            Some(percent_decode(&v.replace('+', " ")))
        } else {
            None
        }
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &input[index + 1..index + 3];
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                decoded.push(value);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }

    String::from_utf8_lossy(&decoded).to_string()
}

fn account_id_from_id_token(id_token: Option<&str>) -> String {
    let Some(token) = id_token else {
        return String::new();
    };
    let mut parts = token.split('.');
    let _header = parts.next();
    let Some(payload) = parts.next() else {
        return String::new();
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload) else {
        return String::new();
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return String::new();
    };

    value
        .get("https://api.openai.com/profile")
        .and_then(|profile| profile.get("account_id"))
        .or_else(|| value.get("sub"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn reserve_oauth_attempt(state: &AppState, nonce: &str) -> Result<u64, String> {
    let mut coordinator = state.config_coordinator.lock().unwrap();
    coordinator.oauth_epoch = coordinator
        .oauth_epoch
        .checked_add(1)
        .ok_or_else(|| "OAuth operation epoch exhausted.".to_string())?;
    coordinator.oauth_nonce = Some(nonce.to_string());
    Ok(coordinator.oauth_epoch)
}

fn ensure_oauth_attempt_current(state: &AppState, epoch: u64, nonce: &str) -> Result<(), String> {
    let coordinator = state.config_coordinator.lock().unwrap();
    if coordinator.oauth_epoch != epoch || coordinator.oauth_nonce.as_deref() != Some(nonce) {
        return Err("OAuth callback is stale and was discarded.".to_string());
    }
    Ok(())
}

fn invalidate_oauth_attempt(state: &AppState) {
    let mut coordinator = state.config_coordinator.lock().unwrap();
    coordinator.oauth_epoch = coordinator.oauth_epoch.saturating_add(1);
    coordinator.oauth_nonce = None;
}

fn apply_codex_token_response(config: &mut LlmConfig, token: CodexTokenResponse) {
    config.codex_access_token = token.access_token;
    if let Some(refresh_token) = token.refresh_token {
        config.codex_refresh_token = refresh_token;
    }
    let expires_in = token.expires_in.unwrap_or(3600);
    config.codex_expires_at = current_unix_ts().saturating_add(expires_in);
    config.codex_account_id = account_id_from_id_token(token.id_token.as_deref());
    if let Some(connection) = config
        .runtime
        .connections
        .iter_mut()
        .find(|connection| connection.id == "codex-oauth")
    {
        connection.enabled = true;
    }
}

fn clear_codex_credentials(config: &mut LlmConfig) {
    config.codex_access_token.clear();
    config.codex_refresh_token.clear();
    config.codex_expires_at = 0;
    config.codex_account_id.clear();
}

async fn wait_for_codex_callback(
    listener: TcpListener,
    expected_state: String,
) -> Result<String, String> {
    let callback = async move {
        let (mut stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let mut buffer = vec![0u8; 8192];
        let n = stream.read(&mut buffer).await.map_err(|e| e.to_string())?;
        let request = String::from_utf8_lossy(&buffer[..n]);
        let first_line = request.lines().next().unwrap_or_default();
        let path = first_line
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| "Invalid OAuth callback request.".to_string())?;
        let query = path
            .split_once('?')
            .map(|(_, query)| query)
            .unwrap_or_default();

        let response_html = "<!doctype html><html><body style=\"font-family:-apple-system,BlinkMacSystemFont,sans-serif;background:#0b1020;color:#f8fafc;padding:32px\"><h2>CodeMyCode connected</h2><p>You can close this window and return to the app.</p></body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_html.len(),
            response_html
        );
        stream
            .write_all(response.as_bytes())
            .await
            .map_err(|e| e.to_string())?;

        let state = query_value(query, "state")
            .ok_or_else(|| "OAuth callback missing state.".to_string())?;
        if state != expected_state {
            return Err("OAuth callback state mismatch.".to_string());
        }

        if let Some(error) = query_value(query, "error") {
            let _ = error;
            return Err("ChatGPT OAuth authorization was denied.".to_string());
        }

        query_value(query, "code")
            .ok_or_else(|| "OAuth callback missing authorization code.".to_string())
    };

    timeout(Duration::from_secs(180), callback)
        .await
        .map_err(|_| "Timed out waiting for ChatGPT OAuth callback.".to_string())?
}

async fn exchange_codex_code(code: &str, verifier: &str) -> Result<CodexTokenResponse, String> {
    let response = reqwest::Client::new()
        .post("https://auth.openai.com/oauth/token")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
            ("code", code),
            ("redirect_uri", "http://localhost:1455/auth/callback"),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .map_err(|e| format!("Failed to exchange ChatGPT OAuth code: {}", e))?;

    if !response.status().is_success() {
        let _ = response.bytes().await;
        return Err("ChatGPT OAuth token exchange failed.".to_string());
    }

    response
        .json::<CodexTokenResponse>()
        .await
        .map_err(|e| format!("Failed to parse ChatGPT OAuth token response: {}", e))
}

fn should_skip_entry(name: &str) -> bool {
    matches!(
        name,
        ".git" | ".codemycode" | "node_modules" | "target" | "dist" | ".DS_Store"
    )
}

fn collect_workspace_entries(
    root: &Path,
    current: &Path,
    depth: usize,
    max_depth: usize,
    entries: &mut Vec<WorkspaceFileEntry>,
) -> Result<(), String> {
    if depth > max_depth || entries.len() >= 250 {
        return Ok(());
    }

    let read_dir = std::fs::read_dir(current)
        .map_err(|e| format!("Failed to read workspace directory: {}", e))?;

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for item in read_dir {
        let entry = item.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_entry(&name) {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|e| format!("Failed to inspect workspace entry: {}", e))?;
        if file_type.is_symlink() {
            continue;
        }

        if file_type.is_dir() {
            dirs.push((name, path));
        } else {
            files.push((name, path));
        }
    }

    dirs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));

    for (name, path) in dirs.into_iter().chain(files.into_iter()) {
        if entries.len() >= 250 {
            break;
        }

        let relative_path = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        let is_dir = path.is_dir();

        entries.push(WorkspaceFileEntry {
            name,
            relative_path,
            is_dir,
            depth,
        });

        if is_dir {
            collect_workspace_entries(root, &path, depth + 1, max_depth, entries)?;
        }
    }

    Ok(())
}

fn safe_project_skill_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim().trim_end_matches(".md");
    if trimmed.is_empty() {
        return Err("Skill name cannot be empty.".to_string());
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(
            "Skill name can only use letters, numbers, dot, dash, and underscore.".to_string(),
        );
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err("Invalid skill name.".to_string());
    }
    Ok(trimmed.to_string())
}

fn skills_dir_for_workspace(workspace_path: &str) -> Result<PathBuf, String> {
    let root = canonical_existing_workspace(Path::new(workspace_path))?;
    let mut current = root.clone();
    for component in [".codemycode", "skills"] {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "Refusing project skills path through symlink: {}",
                    current.display()
                ));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(format!(
                    "Project skills component is not a directory: {}",
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("Failed to inspect project skills path: {}", error));
            }
        }
    }
    if current.exists() {
        let canonical = current
            .canonicalize()
            .map_err(|e| format!("Failed to resolve project skills path: {}", e))?;
        if !canonical.starts_with(&root) {
            return Err("Project skills directory resolves outside the workspace.".to_string());
        }
        return Ok(canonical);
    }
    Ok(current)
}

fn reject_symlink_skill_file(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "Refusing project skill through symlink: {}",
            path.display()
        )),
        Ok(metadata) if !metadata.is_file() => Err(format!(
            "Project skill target is not a regular file: {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Failed to inspect project skill: {}", error)),
    }
}

#[tauri::command]
fn load_config(app: AppHandle, state: State<'_, AppState>) -> Result<LlmConfig, IpcError> {
    Ok(read_config(&app, &state.config_coordinator).map(redact_config)?)
}

#[tauri::command]
fn save_config(
    app: AppHandle,
    state: State<'_, AppState>,
    config: serde_json::Value,
) -> Result<LlmConfig, IpcError> {
    let reservation = reserve_config_save(state.inner())?;
    let existing = read_config(&app, &state.config_coordinator)?;
    let (config, expected_config_revision, expected_project_generation, runtime_was_present) =
        decode_config_edit_payload(config)?;
    if let Some(route_lease) = reservation.project_lease() {
        let Some(expected_project_generation) = expected_project_generation else {
            return Err(IpcError::from("MissingExpectedProjectGeneration"));
        };
        if expected_project_generation != route_lease.project().generation {
            return Err(IpcError::from("StaleProjectGeneration"));
        }
    }
    if expected_config_revision != existing.config_revision {
        return Err(IpcError::from("ConfigRevisionConflict"));
    }
    validate_secret_placeholders(&config, &existing)?;
    let mut config = config;
    // These fields are host-owned. The renderer edit DTO cannot update them, and the host
    // carries the latest values forward before validation/commit.
    config.last_workspace_path = existing.last_workspace_path.clone();
    config.secret_namespace = existing.secret_namespace.clone();
    config.codex_access_token = existing.codex_access_token.clone();
    config.codex_refresh_token = existing.codex_refresh_token.clone();
    config.codex_expires_at = existing.codex_expires_at;
    config.codex_account_id = existing.codex_account_id.clone();
    config = prepare_config_for_persistence_with_presence(config, &existing, runtime_was_present);
    if let Some(route_lease) = reservation.project_lease() {
        validate_route_registry_change(route_lease, &existing, &config)?;
    }
    config = normalize_config(config, true).map_err(|error| {
        if error.contains("unknown connection") || error.contains("disabled connection") {
            IpcError::from(format!("DanglingConnectionRoute: {}", error))
        } else {
            IpcError::from(error)
        }
    })?;
    let committed = persist_and_commit_config(&app, &state.config_coordinator, &existing, &config)?;
    if let Some(route_lease) = reservation.project_lease() {
        invalidate_discovery_catalogs_for_generation(
            state.inner(),
            route_lease.project().generation,
        );
    }
    Ok(redact_config(committed))
}

#[tauri::command]
async fn start_codex_oauth_login(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<LlmConfig, IpcError> {
    let _config_mutation = reserve_config_mutation(state.inner())?;
    let verifier = random_urlsafe(64)?;
    let oauth_nonce = random_urlsafe(32)?;
    let oauth_epoch = reserve_oauth_attempt(&state, &oauth_nonce)?;
    let challenge = pkce_challenge(&verifier);
    let listener = TcpListener::bind("127.0.0.1:1455")
        .await
        .map_err(|e| format!("Failed to start local OAuth callback on port 1455: {}", e))?;
    let redirect_uri = "http://localhost:1455/auth/callback";
    let scope = "openid profile email offline_access";
    let auth_url = format!(
        "https://auth.openai.com/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=codemycode",
        url_encode("app_EMoamEEZ73f0CkXaXp7hrann"),
        url_encode(redirect_uri),
        url_encode(scope),
        url_encode(&challenge),
        url_encode(&oauth_nonce),
    );

    app.opener()
        .open_url(auth_url, None::<&str>)
        .map_err(|e| format!("Failed to open ChatGPT OAuth page: {}", e))?;

    let code = wait_for_codex_callback(listener, oauth_nonce.clone()).await?;
    let token = exchange_codex_code(&code, &verifier).await?;
    ensure_oauth_attempt_current(&state, oauth_epoch, &oauth_nonce)?;
    let previous = read_config(&app, &state.config_coordinator)?;
    // Logout or a second login may have invalidated the attempt while the token exchange was in
    // flight. Re-fence immediately before constructing the latest-revision commit.
    ensure_oauth_attempt_current(&state, oauth_epoch, &oauth_nonce)?;
    let mut config = previous.clone();
    // Authentication and routing are separate operations. Connecting an account must not
    // replace the user's canonical default/agent routes.
    apply_codex_token_response(&mut config, token);
    let committed = persist_and_commit_config(&app, &state.config_coordinator, &previous, &config)?;
    llm::invalidate_codex_refresh_cache();
    Ok(redact_config(committed))
}

#[tauri::command]
fn get_codex_auth_status(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<CodexAuthStatus, IpcError> {
    let config = read_config(&app, &state.config_coordinator)?;
    Ok(CodexAuthStatus {
        connected: codex_credentials_can_connect(&config, current_unix_ts()),
        expires_at: config.codex_expires_at,
        account_id: config.codex_account_id,
    })
}

fn codex_credentials_can_connect(config: &LlmConfig, now: i64) -> bool {
    !config.codex_refresh_token.trim().is_empty()
        || (!config.codex_access_token.trim().is_empty() && config.codex_expires_at > now)
}

#[tauri::command]
fn logout_codex(app: AppHandle, state: State<'_, AppState>) -> Result<LlmConfig, IpcError> {
    let _config_mutation = reserve_config_mutation(state.inner())?;
    invalidate_oauth_attempt(&state);
    let previous = read_config(&app, &state.config_coordinator)?;
    let mut config = previous.clone();
    // Removing credentials must not silently rewrite routes. A route that still targets Codex
    // remains visible and will report missing authentication until the user edits it.
    clear_codex_credentials(&mut config);
    let committed = persist_and_commit_config(&app, &state.config_coordinator, &previous, &config)?;
    llm::invalidate_codex_refresh_cache();
    Ok(redact_config(committed))
}

#[tauri::command]
fn select_project(
    app: AppHandle,
    state: State<'_, AppState>,
    project_path: String,
) -> Result<ProjectSelectionResult, IpcError> {
    // Reserve before canonicalization, DB creation, seeding, chat enumeration, or config I/O.
    // A rejected switch therefore cannot initialize or touch the requested workspace.
    let mut switch = reserve_project_switch(state.inner())?;
    let previous_config = read_config(&app, &state.config_coordinator)?;
    let path = canonical_existing_workspace(Path::new(&project_path))?;
    let canonical_project_path = path
        .to_str()
        .ok_or("The selected path is not valid UTF-8.")?
        .to_string();

    let config = previous_config.clone();
    let mut settings_seed = db::ChatRuntimeSettings::default_for_chat("chat_default");
    settings_seed.route = config.runtime.new_chat_route.clone();
    settings_seed.language = config.ui_language.clone();
    let control_root = app
        .path()
        .app_local_data_dir()
        .map_err(|error| format!("Failed to resolve the private control directory: {error}"))?
        .join("supervisor-control");
    let db_manager = DbManager::open_secure_with_runtime_settings_seed(
        &path,
        &control_root,
        Some(&settings_seed),
    )
    .map_err(|e| format!("Failed to init private SQLite control plane: {e}"))?;
    let db_arc = Arc::new(db_manager);
    db_arc
        .ensure_default_chat_with_runtime_settings(Some(&settings_seed))
        .map_err(|e| format!("Failed to create default chat: {}", e))?;

    let chats = db_arc
        .get_chats()
        .map_err(|e| format!("Failed to load chats for selected project: {}", e))?;
    validate_target_project_routes(&chats, &previous_config)?;
    // A different process may have committed an unrelated config revision while the target DB
    // was being prepared. Re-read immediately before the config CAS so a successful selection
    // never returns an older config snapshot than the one that is active on disk.
    let commit_base_config = read_config(&app, &state.config_coordinator)?;
    validate_target_project_routes(&chats, &commit_base_config)?;
    let mut config = commit_base_config.clone();
    let config_changed = config.last_workspace_path != canonical_project_path;
    if config.last_workspace_path != canonical_project_path {
        config.last_workspace_path = canonical_project_path.clone();
        config = match persist_and_commit_config(
            &app,
            &state.config_coordinator,
            &commit_base_config,
            &config,
        ) {
            Ok(committed) => committed,
            Err(error) => {
                // A post-rename fsync/journal failure may report Err after the new JSON became
                // active. Re-read through recovery before dropping the switch reservation; this
                // prevents runtime/config divergence on an uncertain commit boundary.
                match read_config(&app, &state.config_coordinator) {
                    Ok(recovered) if recovered.last_workspace_path == canonical_project_path => {
                        recovered
                    }
                    Ok(_) => return Err(IpcError::from(error)),
                    Err(recovery_error) => {
                        match read_config_file_without_recovery(&app) {
                            Ok(raw) if raw.last_workspace_path == canonical_project_path => raw,
                            Ok(_) => return Err(IpcError::from(error)),
                            Err(raw_error) => {
                                return Err(IpcError::from(format!(
                                    "Configuration commit failed and recovery could not establish the active revision: {}; raw configuration inspection also failed: {}",
                                    recovery_error, raw_error
                                )))
                            }
                        }
                    }
                }
            }
        };
    }
    let selected = match switch.commit(Arc::clone(&db_arc), path.clone()) {
        Ok(selected) => selected,
        Err(error) => {
            if config_changed {
                let rollback = persist_and_commit_config(
                    &app,
                    &state.config_coordinator,
                    &config,
                    &commit_base_config,
                );
                if let Err(rollback_error) = rollback {
                    // The in-memory CAS is normally infallible while the switch reservation is
                    // held. If a fault-injection or an unexpected local invalidation reports an
                    // error after the new config became durable, prefer completing the switch
                    // over returning an error with runtime/config pointing at different
                    // workspaces.
                    let recovered = read_config(&app, &state.config_coordinator)
                        .or_else(|_| read_config_file_without_recovery(&app));
                    if let Ok(recovered) = recovered {
                        if recovered.last_workspace_path == canonical_project_path {
                            if let Ok(selected) = switch.commit(Arc::clone(&db_arc), path) {
                                state.pending_tool_approvals.lock().unwrap().clear();
                                return Ok(ProjectSelectionResult {
                                    project_generation: selected.generation,
                                    path: selected.path.to_string_lossy().to_string(),
                                    chats,
                                    config_revision: recovered.config_revision,
                                    config: redact_config(recovered),
                                });
                            }
                        }
                    }
                    return Err(IpcError::from(format!(
                        "Project switch commit failed and configuration recovery failed: {}",
                        rollback_error
                    )));
                }
            }
            return Err(IpcError::from(error));
        }
    };
    state.pending_tool_approvals.lock().unwrap().clear();
    Ok(ProjectSelectionResult {
        project_generation: selected.generation,
        path: selected.path.to_string_lossy().to_string(),
        chats,
        config_revision: config.config_revision,
        config: redact_config(config),
    })
}

fn validate_target_project_routes(
    chats: &[db::ChatSession],
    config: &LlmConfig,
) -> Result<(), String> {
    let mut violations = Vec::new();
    for chat in chats {
        if let Err(error) = config.runtime.validate_route(
            &chat.runtime_settings.route,
            &format!("chat '{}' route", chat.id),
        ) {
            if violations.len() < 16 {
                violations.push(error);
            }
        }
    }
    if violations.is_empty() {
        return Ok(());
    }
    let suffix = if violations.len() == 16 {
        "; additional invalid routes were omitted"
    } else {
        ""
    };
    Err(format!(
        "DanglingConnectionRoute: selected project contains invalid persisted routes: {}{}",
        violations.join("; "),
        suffix
    ))
}

fn canonical_existing_workspace(path: &Path) -> Result<PathBuf, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("Failed to inspect workspace path: {}", error))?;
    if metadata.file_type().is_symlink() {
        return Err("The selected workspace cannot be a symlink.".to_string());
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("Failed to resolve workspace path: {}", error))?;
    let canonical_metadata = std::fs::symlink_metadata(&canonical)
        .map_err(|error| format!("Failed to inspect canonical workspace: {}", error))?;
    if canonical_metadata.file_type().is_symlink() || !canonical_metadata.is_dir() {
        return Err("The selected path is not a valid directory.".to_string());
    }
    Ok(canonical)
}

fn next_runtime_lease_id(runtime: &mut RuntimeState) -> Result<u64, String> {
    let lease_id = runtime.next_lease_id.checked_add(1).ok_or_else(|| {
        "Runtime lease identifier exhausted; restart the application.".to_string()
    })?;
    runtime.next_lease_id = lease_id;
    Ok(lease_id)
}

fn begin_project_operation(state: &AppState) -> Result<ProjectOperationLease, String> {
    let mut runtime = state.runtime.lock().unwrap();
    if runtime.project_switch.is_some() || runtime.route_registry_exclusive.is_some() {
        return Err("Project switch is in progress.".to_string());
    }
    let project = runtime
        .selected_project
        .as_ref()
        .ok_or_else(|| "No project selected.".to_string())?
        .clone();
    let lease_id = next_runtime_lease_id(&mut runtime)?;
    runtime
        .project_operations
        .insert(lease_id, project.generation);
    Ok(ProjectOperationLease {
        runtime: Arc::clone(&state.runtime),
        project,
        lease_id,
    })
}

fn begin_project_operation_for_generation(
    state: &AppState,
    expected_generation: u64,
) -> Result<ProjectOperationLease, String> {
    let operation = begin_project_operation(state)?;
    if operation.project().generation != expected_generation {
        return Err("StaleProjectGeneration".to_string());
    }
    Ok(operation)
}

fn reserve_project_switch(state: &AppState) -> Result<ProjectSwitchLease, String> {
    // Pending approvals are intentionally kept outside RuntimeState because their sender is a
    // one-shot capability. Read that short-lived map before the runtime lock; no lock is held
    // across the reservation and engine-owned approvals can only be created by an active run,
    // which is checked again below.
    let pending_approvals = !state.pending_tool_approvals.lock().unwrap().is_empty();
    let mut runtime = state.runtime.lock().unwrap();
    if runtime.project_switch.is_some() || runtime.route_registry_exclusive.is_some() {
        return Err("ProjectSwitchInProgress: project switch is already in progress.".to_string());
    }
    if !runtime.active_runs.is_empty() {
        return Err(
            "ProjectSwitchInProgress: cannot change the selected project while runs are active."
                .to_string(),
        );
    }
    if pending_approvals {
        return Err(
            "ProjectSwitchInProgress: cannot change the selected project while tool approvals are active."
                .to_string(),
        );
    }
    if !runtime.chat_mutations.is_empty() {
        return Err(
            "ProjectSwitchInProgress: cannot change the selected project while a chat mutation is active."
                .to_string(),
        );
    }
    if !runtime.project_operations.is_empty() {
        return Err(
            "ProjectSwitchInProgress: cannot change the selected project while a project operation is active."
                .to_string(),
        );
    }
    if !runtime.config_mutations.is_empty() {
        return Err(
            "ProjectSwitchInProgress: cannot change the selected project while configuration is being committed."
                .to_string(),
        );
    }
    let expected_generation = runtime
        .selected_project
        .as_ref()
        .map(|project| project.generation)
        .unwrap_or_default();
    if runtime.next_generation == u64::MAX {
        return Err("Project generation exhausted; restart the application.".to_string());
    }
    let lease_id = next_runtime_lease_id(&mut runtime)?;
    runtime.project_switch = Some(ProjectSwitchReservation {
        lease_id,
        expected_generation,
    });
    Ok(ProjectSwitchLease {
        runtime: Arc::clone(&state.runtime),
        lease_id,
        expected_generation,
        committed: false,
    })
}

#[cfg(test)]
fn reserve_route_registry_exclusive(state: &AppState) -> Result<RouteRegistryLease, String> {
    let mut runtime = state.runtime.lock().unwrap();
    if runtime.project_switch.is_some() || runtime.route_registry_exclusive.is_some() {
        return Err("Project switch or route registry operation is in progress.".to_string());
    }
    if !runtime.active_runs.is_empty() {
        return Err("Cannot edit route origins while runs are active.".to_string());
    }
    if !runtime.chat_mutations.is_empty() || !runtime.project_operations.is_empty() {
        return Err("Cannot edit route origins while project operations are active.".to_string());
    }
    if !runtime.config_mutations.is_empty() {
        return Err("A configuration mutation is already active.".to_string());
    }
    let project = runtime
        .selected_project
        .as_ref()
        .ok_or_else(|| "No project selected.".to_string())?
        .clone();
    let lease_id = next_runtime_lease_id(&mut runtime)?;
    runtime.route_registry_exclusive = Some(lease_id);
    Ok(RouteRegistryLease {
        runtime: Arc::clone(&state.runtime),
        project,
        lease_id,
    })
}

fn reserve_config_mutation(state: &AppState) -> Result<ConfigMutationLease, String> {
    let mut runtime = state.runtime.lock().unwrap();
    if runtime.project_switch.is_some() {
        return Err("Project switch is in progress.".to_string());
    }
    if runtime.route_registry_exclusive.is_some() {
        return Err("A route registry operation is in progress.".to_string());
    }
    if !runtime.config_mutations.is_empty() {
        return Err("A configuration mutation is already active.".to_string());
    }
    let lease_id = next_runtime_lease_id(&mut runtime)?;
    runtime.config_mutations.insert(lease_id);
    Ok(ConfigMutationLease {
        runtime: Arc::clone(&state.runtime),
        lease_id,
    })
}

fn reserve_config_save(state: &AppState) -> Result<ConfigSaveReservation, String> {
    // The selected-project decision and its fencing reservation intentionally happen in this
    // single RuntimeState critical section. A caller must never observe `is_some()` and reserve
    // a different class of lease after a project switch has committed.
    let mut runtime = state.runtime.lock().unwrap();
    if runtime.project_switch.is_some() {
        return Err("Project switch is in progress.".to_string());
    }
    if runtime.route_registry_exclusive.is_some() {
        return Err("A route registry operation is already active.".to_string());
    }

    if let Some(project) = runtime.selected_project.as_ref().cloned() {
        if !runtime.active_runs.is_empty() {
            return Err("Cannot edit route origins while runs are active.".to_string());
        }
        if !runtime.chat_mutations.is_empty() || !runtime.project_operations.is_empty() {
            return Err(
                "Cannot edit route origins while project operations are active.".to_string(),
            );
        }
        if !runtime.config_mutations.is_empty() {
            return Err("A configuration mutation is already active.".to_string());
        }
        let lease_id = next_runtime_lease_id(&mut runtime)?;
        runtime.route_registry_exclusive = Some(lease_id);
        return Ok(ConfigSaveReservation::Project(RouteRegistryLease {
            runtime: Arc::clone(&state.runtime),
            project,
            lease_id,
        }));
    }

    if !runtime.config_mutations.is_empty() {
        return Err("A configuration mutation is already active.".to_string());
    }
    let lease_id = next_runtime_lease_id(&mut runtime)?;
    runtime.config_mutations.insert(lease_id);
    Ok(ConfigSaveReservation::Global(ConfigMutationLease {
        runtime: Arc::clone(&state.runtime),
        lease_id,
    }))
}

fn active_run_for_chat<'a>(
    runtime: &'a RuntimeState,
    chat_id: &str,
    project_generation: u64,
) -> Option<&'a ActiveRun> {
    runtime
        .active_runs
        .values()
        .find(|run| run.chat_id == chat_id && run.project_generation == project_generation)
}

fn remove_run_if_matches(
    runtime: &mut RuntimeState,
    chat_id: &str,
    project_generation: u64,
    run_id: &str,
) -> bool {
    let matches = runtime.active_runs.get(run_id).is_some_and(|run| {
        run.chat_id == chat_id
            && run.project_generation == project_generation
            && run.run_id == run_id
    });
    if matches {
        runtime.active_runs.remove(run_id);
    }
    matches
}

fn validate_run_id(run_id: &str) -> Result<(), String> {
    const MAX_RUN_ID_BYTES: usize = 128;
    if run_id.is_empty() || run_id.len() > MAX_RUN_ID_BYTES {
        return Err("InvalidRunId: run_id must contain between 1 and 128 bytes.".to_string());
    }
    if !run_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(
            "InvalidRunId: run_id may contain only ASCII letters, digits, '-' or '_'.".to_string(),
        );
    }
    Ok(())
}

fn cancel_run_if_matches(
    runtime: &mut RuntimeState,
    project_generation: u64,
    chat_id: &str,
    expected_run_id: &str,
) -> bool {
    let Some(run) = runtime.active_runs.get(expected_run_id) else {
        return false;
    };
    if run.project_generation != project_generation
        || run.chat_id != chat_id
        || run.run_id != expected_run_id
        || run.cancellation.is_cancelled()
    {
        return false;
    }
    run.cancellation.cancel();
    true
}

fn begin_run(
    state: &AppState,
    chat_id: String,
    requested_workspace: &Path,
    expected_generation: u64,
    run_id: String,
    cancellation: RunCancellation,
) -> Result<RunLease, String> {
    validate_run_id(&run_id)?;
    let mut runtime = state.runtime.lock().unwrap();
    if runtime.project_switch.is_some() || runtime.route_registry_exclusive.is_some() {
        return Err("Project switch or route registry operation is in progress.".to_string());
    }
    let project = runtime
        .selected_project
        .as_ref()
        .ok_or_else(|| "No project selected.".to_string())?
        .clone();

    if project.path != requested_workspace {
        return Err(
            "Workspace mismatch: the request does not target the currently selected project."
                .to_string()
                .into(),
        );
    }
    if project.generation != expected_generation {
        return Err("StaleProjectGeneration".to_string());
    }

    let mutation_key = ChatMutationKey {
        project_generation: project.generation,
        chat_id: chat_id.clone(),
    };
    if runtime.chat_mutations.contains_key(&mutation_key) {
        return Err("A chat mutation is already reserved for this chat.".to_string());
    }
    if active_run_for_chat(&runtime, &chat_id, project.generation).is_some() {
        return Err("An agent run is already active for this chat.".to_string());
    }
    if runtime.active_runs.contains_key(&run_id) {
        return Err("A run with the generated identifier is already active.".to_string());
    }

    runtime.active_runs.insert(
        run_id.clone(),
        ActiveRun {
            cancellation: cancellation.clone(),
            project_generation: project.generation,
            chat_id: chat_id.clone(),
            run_id: run_id.clone(),
        },
    );

    Ok(RunLease {
        runtime: Arc::clone(&state.runtime),
        project,
        cancellation,
        project_generation: mutation_key.project_generation,
        chat_id,
        run_id,
    })
}

fn reserve_chat_mutation(
    state: &AppState,
    chat_id: String,
    expected_generation: u64,
) -> Result<ChatMutationLease, String> {
    let mut runtime = state.runtime.lock().unwrap();
    if runtime.project_switch.is_some() || runtime.route_registry_exclusive.is_some() {
        return Err("Project switch or route registry operation is in progress.".to_string());
    }
    let project = runtime
        .selected_project
        .as_ref()
        .ok_or_else(|| "No project selected.".to_string())?
        .clone();
    if project.generation != expected_generation {
        return Err("StaleProjectGeneration".to_string());
    }
    let key = ChatMutationKey {
        project_generation: project.generation,
        chat_id: chat_id.clone(),
    };
    if active_run_for_chat(&runtime, &chat_id, project.generation).is_some() {
        return Err("Cannot mutate a chat while an agent run is active.".to_string());
    }
    if runtime.chat_mutations.contains_key(&key) {
        return Err("A chat mutation is already active for this chat.".to_string());
    }
    let lease_id = match next_runtime_lease_id(&mut runtime) {
        Ok(lease_id) => lease_id,
        Err(error) => return Err(error),
    };
    runtime.chat_mutations.insert(key.clone(), lease_id);
    runtime
        .project_operations
        .insert(lease_id, project.generation);
    let operation = ProjectOperationLease {
        runtime: Arc::clone(&state.runtime),
        project: project.clone(),
        lease_id,
    };
    Ok(ChatMutationLease {
        runtime: Arc::clone(&state.runtime),
        project,
        key,
        lease_id,
        _operation: operation,
    })
}

#[tauri::command]
fn list_workspace_files(
    state: State<'_, AppState>,
    workspace_path: String,
) -> Result<ProjectScoped<Vec<WorkspaceFileEntry>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let root = operation.project().path.clone();
    let requested = canonical_existing_workspace(Path::new(&workspace_path))?;
    if requested != root {
        return Err(
            "Workspace mismatch: the request does not target the currently selected project."
                .to_string()
                .into(),
        );
    }

    let mut entries = Vec::new();
    collect_workspace_entries(&root, &root, 0, 3, &mut entries)?;
    Ok(project_scoped(operation.project(), entries))
}

fn checkpoint_record(
    snapshot: snapshot::SnapshotResult,
    chat_id: &str,
    branch_id: &str,
    turn_id: i64,
    kind: &str,
) -> db::CheckpointRecord {
    db::CheckpointRecord {
        id: snapshot.id,
        chat_id: chat_id.to_string(),
        branch_id: branch_id.to_string(),
        turn_id,
        kind: kind.to_string(),
        path: snapshot.path.to_string_lossy().to_string(),
        file_count: snapshot.file_count,
        byte_count: snapshot.byte_count,
        created_at: String::new(),
    }
}

#[tauri::command]
fn get_chats(state: State<'_, AppState>) -> Result<ProjectScoped<Vec<db::ChatSession>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let chats = operation
        .project()
        .db
        .get_chats()
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), chats))
}

#[tauri::command]
fn create_chat(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    title: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    let config = read_config(&app, &state.config_coordinator)?;
    let mut settings = db::ChatRuntimeSettings::default_for_chat(&id);
    settings.route = config.runtime.new_chat_route.clone();
    settings.language = config.ui_language.clone();
    operation
        .project()
        .db
        .create_chat_with_runtime_settings(&id, &title, Some(&settings))
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), ()))
}

#[tauri::command]
fn rename_chat(
    state: State<'_, AppState>,
    id: String,
    title: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(IpcError::from("Chat title cannot be empty."));
    }
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    operation
        .project()
        .db
        .rename_chat(&id, trimmed)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), ()))
}

#[tauri::command]
fn delete_chat(
    state: State<'_, AppState>,
    id: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let mutation = reserve_chat_mutation(state.inner(), id.clone(), expected_project_generation)?;
    mutation
        .project()
        .db
        .delete_chat(&id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(mutation.project(), ()))
}

#[tauri::command]
fn get_messages(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<ProjectScoped<Vec<db::ChatMessage>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let messages = operation
        .project()
        .db
        .get_messages(&chat_id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), messages))
}

#[tauri::command]
fn get_chat_state(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<ProjectScoped<db::ChatState>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let chat_state = operation
        .project()
        .db
        .get_chat_state(&chat_id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), chat_state))
}

#[tauri::command]
fn get_chat_runtime_settings(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<ProjectScoped<db::ChatRuntimeSettings>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let settings = operation
        .project()
        .db
        .get_chat_runtime_settings(&chat_id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), settings))
}

fn merge_last_valid_discovery_catalog(
    catalog: &mut llm::ModelCatalog,
    previous: Option<&llm::ModelCatalog>,
) {
    let Some(previous) = previous else {
        return;
    };
    let mut seen = catalog
        .entries
        .iter()
        .map(|entry| entry.id.clone())
        .collect::<HashSet<_>>();
    catalog.entries.extend(
        previous
            .entries
            .iter()
            .filter(|entry| matches!(entry.source, llm::ModelSource::Remote))
            .filter(|entry| seen.insert(entry.id.clone()))
            .cloned(),
    );
}

fn invalidate_discovery_catalogs_for_generation(state: &AppState, generation: u64) {
    let mut runtime = state.runtime.lock().unwrap();
    runtime
        .discovery_catalogs
        .retain(|(cached_generation, _, _, _), _| *cached_generation != generation);
}

fn discovery_catalog_cache_key(
    generation: u64,
    config_revision: u64,
    connection: &ProviderConnection,
) -> (u64, u64, String, String) {
    (
        generation,
        config_revision,
        connection.id.clone(),
        executable_connection_origin(connection).unwrap_or_default(),
    )
}

#[tauri::command]
fn update_chat_runtime_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
    settings: db::ChatRuntimeSettings,
    expected_revision: Option<i64>,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<db::ChatRuntimeSettings>, IpcError> {
    let expected_revision = expected_revision.ok_or("MissingExpectedRevision")?;
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    let config = read_config(&app, &state.config_coordinator)?;
    config
        .runtime
        .validate_route(&settings.route, "chat runtime settings route")?;
    let saved = operation
        .project()
        .db
        .update_chat_runtime_settings(&chat_id, &settings, expected_revision)
        .map_err(|error| {
            if db::is_chat_settings_revision_conflict(&error) {
                "chat runtime settings revision conflict".to_string()
            } else {
                error.to_string()
            }
        })?;
    Ok(project_scoped(operation.project(), saved))
}

#[tauri::command]
async fn discover_connection_models(
    app: AppHandle,
    state: State<'_, AppState>,
    connection_id: String,
    chat_id: Option<String>,
) -> Result<ProjectScoped<llm::ModelCatalog>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let config = read_config(&app, &state.config_coordinator)?;
    let connection = config
        .runtime
        .connections
        .iter()
        .find(|connection| connection.id == connection_id)
        .cloned()
        .ok_or_else(|| format!("unknown provider connection '{}'.", connection_id))?;
    let api_key = connection_api_key_for_discovery(&config, &connection);
    let mut current_routes = vec![config.runtime.new_chat_route.clone()];
    current_routes.extend(
        config
            .runtime
            .agent_overrides
            .iter()
            .map(|override_item| override_item.route.clone()),
    );
    if let Some(chat_id) = chat_id {
        current_routes.push(
            operation
                .project()
                .db
                .get_chat_runtime_settings(&chat_id)
                .map_err(|e| format!("Failed to load chat runtime settings: {}", e))?
                .route,
        );
    }
    current_routes.extend(
        operation
            .project()
            .db
            .list_chat_routes(&connection.id)
            .map_err(|e| format!("Failed to enumerate chat routes: {}", e))?,
    );
    let mut catalog =
        llm::discover_connection_models_for_routes(&connection, &api_key, &current_routes)
            .await
            .map_err(|error| error.to_string())?;
    let generation = operation.project().generation;
    let cache_key = discovery_catalog_cache_key(generation, config.config_revision, &connection);
    let mut runtime = state.runtime.lock().unwrap();
    if catalog.error_code.is_none() {
        runtime
            .discovery_catalogs
            .insert(cache_key.clone(), catalog.clone());
    } else {
        let previous = runtime.discovery_catalogs.get(&cache_key).cloned();
        merge_last_valid_discovery_catalog(&mut catalog, previous.as_ref());
    }
    Ok(project_scoped(operation.project(), catalog))
}

#[tauri::command]
async fn send_user_message(
    app: AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
    workspace_path: String,
    user_input: String,
    history_mode: String,
    expected_project_generation: Option<u64>,
    run_id: String,
) -> Result<ProjectScoped<db::ChatState>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    // Canonicalize the renderer input before the single RuntimeState lock. The lock then
    // compares this exact path with the selected project and registers the run atomically.
    let requested_workspace = canonical_existing_workspace(Path::new(&workspace_path))?;
    let cancellation = RunCancellation::new();
    let run = begin_run(
        state.inner(),
        chat_id.clone(),
        &requested_workspace,
        expected_project_generation,
        run_id,
        cancellation,
    )?;
    let project = run.project().clone();
    let workspace_path = project
        .path
        .to_str()
        .ok_or("The selected workspace path is not valid UTF-8.")?
        .to_string();
    let cancellation = run.cancellation();

    let result = async {
    // 1. Use the coherent project snapshot captured with the run lease.
    let db = Arc::clone(&project.db);
    let config = normalize_config(read_config(&app, &state.config_coordinator)?, true)?;
    let chat_runtime_settings = db
        .get_chat_runtime_settings(&chat_id)
        .map_err(|e| format!("Failed to load chat runtime settings: {}", e))?;
    config
        .runtime
        .validate_route(&chat_runtime_settings.route, "chat runtime route")?;

    // 2. Locate agents directory before creating a durable turn.
    let base_dir = PathBuf::from(&workspace_path);
    let bundled_agents_dirs = app.path().resource_dir().ok().map(|resource_dir| {
        [
            resource_dir.join("agents"),
            resource_dir.join("_up_").join("agents"),
        ]
    });
    let agents_dir = find_agents_dir(&base_dir)
        .or_else(|| {
            bundled_agents_dirs
                .and_then(|paths| paths.into_iter().find(|path| path.exists() && path.is_dir()))
        })
        .ok_or_else(|| "Failed to find 'agents' configuration directory. Please place it in the project root or install the bundled app resources correctly.".to_string())?;

    // 3. Load agent metadata.
    let agents_meta = parse_agents_index(&agents_dir)?;

    let turn = db
        .create_turn_with_runtime_settings(
            &chat_id,
            &user_input,
            &history_mode,
            &chat_runtime_settings,
        )
        .map_err(|e| format!("Failed to create chat turn: {}", e))?;

    let before_snapshot = match snapshot::create_checkpoint(
        Path::new(&workspace_path),
        &chat_id,
        turn.id,
        "before",
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let _ = db.fail_turn(
                turn.id,
                &format!("Failed to create checkpoint before execution: {}", err),
                None,
            );
            return Err(err);
        }
    };
    let before_record = checkpoint_record(
        before_snapshot,
        &chat_id,
        &turn.branch_id,
        turn.id,
        "before",
    );
    db.add_checkpoint(&before_record)
        .map_err(|e| e.to_string())?;
    db.set_turn_checkpoint_before(turn.id, &before_record.id)
        .map_err(|e| e.to_string())?;

    // 4. Setup execution context
    let agent_states = Arc::new(Mutex::new(HashMap::new()));
    let history = db
        .get_messages_until_turn(&chat_id, turn.parent_turn_id)
        .map_err(|e| e.to_string())?;
    let context = Arc::new(ExecutionContext {
        app_handle: app.clone(),
        project_generation: run.project_generation,
        run_id: run.run_id.clone(),
        chat_id: chat_id.clone(),
        turn_id: turn.id,
        workspace_path,
        agents_dir,
        llm_config: config,
        db: Arc::clone(&db),
        chat_runtime_settings,
        caveman_mode: true,
        history,
        cancellation,
        agent_states,
        agents_meta,
    });

    // 5. Trigger CEO cascading task execution in background
    let ceo_outcome = match run_agent_task(
        Arc::clone(&context),
        "ceo".to_string(),
        user_input,
        "user".to_string(),
    )
    .await
    {
        Ok(response) => response,
        Err(err) => {
            let _ = db.block_running_activations_for_turn(turn.id, &err);
            let after_checkpoint_id = match snapshot::create_checkpoint(
                Path::new(&context.workspace_path),
                &chat_id,
                turn.id,
                "after_error",
            ) {
                Ok(after_snapshot) => {
                    let after_record = checkpoint_record(
                        after_snapshot,
                        &chat_id,
                        &turn.branch_id,
                        turn.id,
                        "after_error",
                    );
                    let _ = db.add_checkpoint(&after_record);
                    Some(after_record.id)
                }
                Err(_) => None,
            };
            let _ = db.fail_turn(
                turn.id,
                &format!("Error in execution cascade: {}", err),
                after_checkpoint_id.as_deref(),
            );
            return Err(err);
        }
    };

    let after_checkpoint_id = match snapshot::create_checkpoint(
        Path::new(&context.workspace_path),
        &chat_id,
        turn.id,
        "after",
    ) {
        Ok(after_snapshot) => {
            let after_record =
                checkpoint_record(after_snapshot, &chat_id, &turn.branch_id, turn.id, "after");
            db.add_checkpoint(&after_record)
                .map_err(|e| e.to_string())?;
            Some(after_record.id)
        }
        Err(err) => {
            let _ = db.add_message_for_turn(
                &chat_id,
                Some(turn.id),
                "system",
                &format!(
                    "Warning: failed to create checkpoint after execution: {}",
                    err
                ),
            );
            None
        }
    };
    db.finish_turn(
        turn.id,
        &ceo_outcome.response,
        &ceo_outcome.status,
        after_checkpoint_id.as_deref(),
    )
        .map_err(|e| e.to_string())?;

    db.get_chat_state(&chat_id).map_err(|e| e.to_string())
    }
    .await;

    result
        .map(|chat_state| project_scoped(run.project(), chat_state))
        .map_err(IpcError::from)
}

#[tauri::command]
fn stop_agents(
    state: State<'_, AppState>,
    chat_id: String,
    expected_project_generation: Option<u64>,
    expected_run_id: Option<String>,
) -> Result<ProjectScoped<bool>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let expected_run_id = expected_run_id.ok_or("MissingExpectedRunId")?;
    let operation = begin_project_operation(state.inner())?;
    let stopped = {
        let mut runtime = state.runtime.lock().unwrap();
        cancel_run_if_matches(
            &mut runtime,
            expected_project_generation,
            &chat_id,
            &expected_run_id,
        )
    };
    Ok(project_scoped(operation.project(), stopped))
}

#[tauri::command]
fn restore_chat_turn(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<db::ChatState>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let _mutation =
        reserve_chat_mutation(state.inner(), chat_id.clone(), expected_project_generation)?;
    let db = Arc::clone(&_mutation.project().db);
    let workspace_path = _mutation.project().path.clone();

    if let Some(checkpoint) = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?
    {
        if checkpoint.chat_id != chat_id || checkpoint.turn_id != turn_id {
            return Err(IpcError::from(
                "Checkpoint does not belong to the selected chat turn.",
            ));
        }
        snapshot::restore_checkpoint(&workspace_path, Path::new(&checkpoint.path))?;
    }
    db.restore_turn_pointer(&chat_id, turn_id)
        .map_err(|e| e.to_string())?;
    let chat_state = db.get_chat_state(&chat_id).map_err(|e| e.to_string())?;
    Ok(project_scoped(_mutation.project(), chat_state))
}

#[tauri::command]
fn list_turn_checkpoint_files(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
) -> Result<ProjectScoped<Vec<snapshot::SnapshotFile>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let db = Arc::clone(&operation.project().db);
    let workspace_path = operation.project().path.clone();
    let checkpoint = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Selected turn does not have an after checkpoint.".to_string())?;
    if checkpoint.chat_id != chat_id {
        return Err("Checkpoint does not belong to the selected chat."
            .to_string()
            .into());
    }
    let files = snapshot::list_checkpoint_files(&workspace_path, Path::new(&checkpoint.path))?;
    Ok(project_scoped(operation.project(), files))
}

#[tauri::command]
fn list_turn_checkpoint_file_changes(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
) -> Result<ProjectScoped<Vec<CheckpointFileChange>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let db = Arc::clone(&operation.project().db);
    let workspace_path = operation.project().path.clone();
    let before = db
        .checkpoint_before_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    let after = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    for checkpoint in [before.as_ref(), after.as_ref()].into_iter().flatten() {
        if checkpoint.chat_id != chat_id {
            return Err("Checkpoint does not belong to the selected chat."
                .to_string()
                .into());
        }
    }
    if before.is_none() && after.is_none() {
        return Err("Selected turn does not have checkpoints."
            .to_string()
            .into());
    }

    let before_files = match before.as_ref() {
        Some(checkpoint) => {
            snapshot::list_checkpoint_files(&workspace_path, Path::new(&checkpoint.path))?
        }
        None => Vec::new(),
    };
    let after_files = match after.as_ref() {
        Some(checkpoint) => {
            snapshot::list_checkpoint_files(&workspace_path, Path::new(&checkpoint.path))?
        }
        None => Vec::new(),
    };

    let mut files: BTreeMap<
        String,
        (
            Option<snapshot::SnapshotFile>,
            Option<snapshot::SnapshotFile>,
        ),
    > = BTreeMap::new();
    for file in before_files {
        let relative_path = file.relative_path.clone();
        files.entry(relative_path).or_insert((None, None)).0 = Some(file);
    }
    for file in after_files {
        let relative_path = file.relative_path.clone();
        files.entry(relative_path).or_insert((None, None)).1 = Some(file);
    }

    let changes = files
        .into_iter()
        .map(|(relative_path, (before, after))| {
            let status = match (&before, &after) {
                (None, Some(_)) => "created",
                (Some(_), None) => "deleted",
                (Some(before), Some(after))
                    if before.sha256 != after.sha256 || before.byte_count != after.byte_count =>
                {
                    "modified"
                }
                _ => "unchanged",
            };
            CheckpointFileChange {
                relative_path,
                status: status.to_string(),
                before_byte_count: before.as_ref().map(|file| file.byte_count),
                after_byte_count: after.as_ref().map(|file| file.byte_count),
                before_sha256: before.as_ref().map(|file| file.sha256.clone()),
                after_sha256: after.as_ref().map(|file| file.sha256.clone()),
            }
        })
        .collect();
    Ok(project_scoped(operation.project(), changes))
}

#[tauri::command]
fn restore_checkpoint_file(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
    relative_path: String,
    checkpoint_kind: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let _mutation =
        reserve_chat_mutation(state.inner(), chat_id.clone(), expected_project_generation)?;
    let db = Arc::clone(&_mutation.project().db);
    let workspace_path = _mutation.project().path.clone();
    let before = db
        .checkpoint_before_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    let after = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    for checkpoint in [before.as_ref(), after.as_ref()].into_iter().flatten() {
        if checkpoint.chat_id != chat_id {
            return Err(IpcError::from(
                "Checkpoint does not belong to the selected chat.",
            ));
        }
    }

    let selected = match checkpoint_kind.as_str() {
        "before" => before.as_ref(),
        "after" => after.as_ref(),
        _ => return Err(IpcError::from("checkpoint_kind must be before or after.")),
    };
    let opposite = match checkpoint_kind.as_str() {
        "before" => after.as_ref(),
        "after" => before.as_ref(),
        _ => None,
    };

    if let Some(checkpoint) = selected {
        let selected_files =
            snapshot::list_checkpoint_files(&workspace_path, Path::new(&checkpoint.path))?;
        if selected_files
            .iter()
            .any(|file| file.relative_path == relative_path)
        {
            snapshot::restore_checkpoint_file(
                &workspace_path,
                Path::new(&checkpoint.path),
                &relative_path,
            )?;
            return Ok(project_scoped(_mutation.project(), ()));
        }
    }

    if let Some(checkpoint) = opposite {
        let opposite_files =
            snapshot::list_checkpoint_files(&workspace_path, Path::new(&checkpoint.path))?;
        if opposite_files
            .iter()
            .any(|file| file.relative_path == relative_path)
        {
            snapshot::delete_workspace_file(&workspace_path, &relative_path)?;
            return Ok(project_scoped(_mutation.project(), ()));
        }
    }

    Err(IpcError::from(format!(
        "File is not present in the checkpoint comparison: {}",
        relative_path
    )))
}

#[tauri::command]
fn fork_chat_at_turn(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<db::ChatState>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let _mutation =
        reserve_chat_mutation(state.inner(), chat_id.clone(), expected_project_generation)?;
    let db = &_mutation.project().db;
    db.fork_at_turn(&chat_id, turn_id)
        .map_err(|e| e.to_string())?;
    let state = db.get_chat_state(&chat_id).map_err(|e| e.to_string())?;
    Ok(project_scoped(_mutation.project(), state))
}

#[tauri::command]
fn rewind_chat_before_turn(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<db::ChatState>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let _mutation =
        reserve_chat_mutation(state.inner(), chat_id.clone(), expected_project_generation)?;
    let db = &_mutation.project().db;
    db.rewind_before_turn(&chat_id, turn_id)
        .map_err(|e| e.to_string())?;
    let state = db.get_chat_state(&chat_id).map_err(|e| e.to_string())?;
    Ok(project_scoped(_mutation.project(), state))
}

#[tauri::command]
fn get_agent_activations(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<ProjectScoped<Vec<db::AgentActivation>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let activations = operation
        .project()
        .db
        .get_activations(&chat_id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), activations))
}

#[tauri::command]
fn get_tool_calls(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<ProjectScoped<Vec<db::ToolCallRecord>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let calls = operation
        .project()
        .db
        .get_tool_calls(&chat_id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), calls))
}

fn approval_context_matches(
    entry: &PendingToolApproval,
    selected_workspace: &str,
    expected_project_generation: u64,
    expected_run_id: &str,
    chat_id: &str,
    turn_id: i64,
    policy_revision: i64,
) -> bool {
    entry.workspace_path == selected_workspace
        && entry.project_generation == expected_project_generation
        && entry.run_id == expected_run_id
        && entry.chat_id == chat_id
        && entry.turn_id == turn_id
        && entry.policy_revision == policy_revision
}

#[tauri::command]
fn resolve_tool_approval(
    state: State<'_, AppState>,
    approval_id: String,
    chat_id: String,
    expected_run_id: String,
    turn_id: i64,
    policy_revision: i64,
    approved: bool,
    remember: bool,
    scope: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<bool>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    let selected_workspace = operation.project().path.clone();
    let selected_workspace = canonical_existing_workspace(&selected_workspace)?
        .to_str()
        .ok_or("The selected workspace path is not valid UTF-8.")?
        .to_string();

    let entry = {
        let mut pending = state.pending_tool_approvals.lock().unwrap();
        let Some(entry) = pending.get(&approval_id) else {
            return Ok(project_scoped(operation.project(), false));
        };
        if !approval_context_matches(
            entry,
            &selected_workspace,
            expected_project_generation,
            &expected_run_id,
            &chat_id,
            turn_id,
            policy_revision,
        ) {
            return Err(IpcError::from(
                "Tool approval context mismatch; approval was not consumed.",
            ));
        }
        pending
            .remove(&approval_id)
            .expect("pending approval was checked while holding its mutex")
    };
    let _ = entry.sender.send(ToolApprovalDecision {
        approved,
        remember,
        scope,
    });
    Ok(project_scoped(operation.project(), true))
}

#[tauri::command]
fn get_chat_tool_permission_rules(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<ProjectScoped<Vec<db::ToolPermissionRule>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let rules = operation
        .project()
        .db
        .get_chat_tool_permission_rules(&chat_id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), rules))
}

#[tauri::command]
fn delete_chat_tool_permission_rule(
    state: State<'_, AppState>,
    chat_id: String,
    id: i64,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let mutation =
        reserve_chat_mutation(state.inner(), chat_id.clone(), expected_project_generation)?;
    mutation
        .project()
        .db
        .delete_chat_tool_permission_rule(&chat_id, id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(mutation.project(), ()))
}

#[tauri::command]
fn get_durable_memories(
    state: State<'_, AppState>,
) -> Result<ProjectScoped<Vec<db::DurableMemory>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let memories = operation
        .project()
        .db
        .get_durable_memories()
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), memories))
}

#[tauri::command]
fn save_durable_memory(
    state: State<'_, AppState>,
    id: Option<i64>,
    agent_id: String,
    key: String,
    observation: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let agent_id = agent_id.trim();
    let key = key.trim();
    let observation = observation.trim();
    if agent_id.is_empty() || key.is_empty() || observation.is_empty() {
        return Err(IpcError::from(
            "Memory agent, key, and observation are required.",
        ));
    }

    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    let db = Arc::clone(&operation.project().db);
    if let Some(id) = id {
        db.update_durable_memory(id, agent_id, key, observation)
            .map_err(|e| e.to_string())
            .map(|_| project_scoped(operation.project(), ()))
            .map_err(IpcError::from)
    } else {
        db.add_durable_memory(agent_id, key, observation)
            .map_err(|e| e.to_string())
            .map(|_| project_scoped(operation.project(), ()))
            .map_err(IpcError::from)
    }
}

#[tauri::command]
fn delete_durable_memory(
    state: State<'_, AppState>,
    id: i64,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    operation
        .project()
        .db
        .delete_durable_memory(id)
        .map_err(|e| e.to_string())?;
    Ok(project_scoped(operation.project(), ()))
}

#[tauri::command]
fn list_project_skills(
    state: State<'_, AppState>,
    workspace_path: String,
) -> Result<ProjectScoped<Vec<ProjectSkill>>, IpcError> {
    let operation = begin_project_operation(state.inner())?;
    let workspace = operation.project().path.clone();
    let requested = canonical_existing_workspace(Path::new(&workspace_path))?;
    if requested != workspace {
        return Err(
            "Workspace mismatch: the request does not target the currently selected project."
                .to_string()
                .into(),
        );
    }
    let workspace = workspace
        .to_str()
        .ok_or("The selected workspace path is not valid UTF-8.")?;
    let skills_dir = skills_dir_for_workspace(workspace)?;
    if !skills_dir.exists() {
        return Ok(project_scoped(operation.project(), Vec::new()));
    }

    let mut skills = Vec::new();
    for entry in std::fs::read_dir(&skills_dir)
        .map_err(|e| format!("Failed to read skills directory: {}", e))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if entry
            .file_type()
            .map_err(|e| format!("Failed to inspect project skill: {}", e))?
            .is_symlink()
        {
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string();
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        let updated_at = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs().to_string())
            .unwrap_or_default();
        skills.push(ProjectSkill {
            name,
            content,
            updated_at,
        });
    }
    skills.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(project_scoped(operation.project(), skills))
}

#[tauri::command]
fn save_project_skill(
    state: State<'_, AppState>,
    workspace_path: String,
    name: String,
    content: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let name = safe_project_skill_name(&name)?;
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    let workspace = operation.project().path.clone();
    let requested = canonical_existing_workspace(Path::new(&workspace_path))?;
    if requested != workspace {
        return Err(IpcError::from(
            "Workspace mismatch: the request does not target the currently selected project.",
        ));
    }
    let workspace = workspace
        .to_str()
        .ok_or("The selected workspace path is not valid UTF-8.")?;
    let skills_dir = skills_dir_for_workspace(workspace)?;
    std::fs::create_dir_all(&skills_dir)
        .map_err(|e| format!("Failed to create skills directory: {}", e))?;
    let skills_dir = skills_dir_for_workspace(workspace)?;
    let target = skills_dir.join(format!("{}.md", name));
    reject_symlink_skill_file(&target)?;
    std::fs::write(target, content).map_err(|e| format!("Failed to write skill: {}", e))?;
    Ok(project_scoped(operation.project(), ()))
}

#[tauri::command]
fn delete_project_skill(
    state: State<'_, AppState>,
    workspace_path: String,
    name: String,
    expected_project_generation: Option<u64>,
) -> Result<ProjectScoped<()>, IpcError> {
    let name = safe_project_skill_name(&name)?;
    let expected_project_generation =
        expected_project_generation.ok_or("MissingExpectedProjectGeneration")?;
    let operation =
        begin_project_operation_for_generation(state.inner(), expected_project_generation)?;
    let workspace = operation.project().path.clone();
    let requested = canonical_existing_workspace(Path::new(&workspace_path))?;
    if requested != workspace {
        return Err(IpcError::from(
            "Workspace mismatch: the request does not target the currently selected project.",
        ));
    }
    let workspace = workspace
        .to_str()
        .ok_or("The selected workspace path is not valid UTF-8.")?;
    let skills_dir = skills_dir_for_workspace(workspace)?;
    let path = skills_dir.join(format!("{}.md", name));
    if path.exists() {
        reject_symlink_skill_file(&path)?;
        std::fs::remove_file(path).map_err(|e| format!("Failed to delete skill: {}", e))?;
    }
    Ok(project_scoped(operation.project(), ()))
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_os = "macos"))]
    use super::persist_secret;
    use super::{
        active_run_for_chat, apply_codex_credential_update, apply_codex_token_response,
        approval_context_matches, atomic_write_file, begin_config_transaction_at,
        begin_project_operation, begin_run, cancel_run_if_matches, clear_codex_credentials,
        codex_credentials_can_connect, config_has_file_secrets, decode_config_payload,
        default_config, gc_deletion_plan, merge_config_secrets, merge_config_secrets_with_presence,
        normalize_config, prepare_config_for_persistence,
        prepare_config_for_persistence_with_presence, redact_config, remove_run_if_matches,
        reserve_chat_mutation, reserve_config_mutation, reserve_config_save,
        reserve_project_switch, reserve_route_registry_exclusive, runtime_configuration_changed,
        runtime_from_legacy, skills_dir_for_workspace, stale_mcp_secret_identities,
        strip_config_secrets, validate_secret_placeholders, validate_target_project_routes,
        ActiveRun, AppState, CodexTokenResponse, PendingToolApproval, RuntimeState,
        SelectedProject, SECRET_PLACEHOLDER,
    };
    use crate::agent::engine::RunCancellation;
    use crate::db;
    use crate::db::DbManager;
    use crate::llm::{CodexCredentialUpdate, LlmProvider};
    use crate::runtime_config::{
        McpKeyValue, McpServerConfig, ModelRoute, ProviderConnection, RuntimeConfig,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct FakeKeychainStore {
        values: Mutex<BTreeMap<String, String>>,
        set_calls: Mutex<usize>,
        fail_set_at: Option<usize>,
        read_override: Option<super::KeychainReadResult>,
    }

    impl FakeKeychainStore {
        fn new(fail_set_at: Option<usize>) -> Self {
            Self {
                values: Mutex::new(BTreeMap::new()),
                set_calls: Mutex::new(0),
                fail_set_at,
                read_override: None,
            }
        }

        fn with_read_override(read_override: super::KeychainReadResult) -> Self {
            let mut store = Self::new(None);
            store.read_override = Some(read_override);
            store
        }
    }

    impl super::KeychainStore for FakeKeychainStore {
        fn get(&self, account: &str) -> Result<super::KeychainReadResult, String> {
            if let Some(result) = self.read_override.as_ref() {
                return Ok(result.clone());
            }
            Ok(self
                .values
                .lock()
                .unwrap()
                .get(account)
                .cloned()
                .map(super::KeychainReadResult::Found)
                .unwrap_or(super::KeychainReadResult::NotFound))
        }

        fn set(&self, account: &str, value: &str) -> Result<(), String> {
            let mut calls = self.set_calls.lock().unwrap();
            *calls += 1;
            if self.fail_set_at == Some(*calls) {
                return Err("injected keychain set failure".to_string());
            }
            self.values
                .lock()
                .unwrap()
                .insert(account.to_string(), value.to_string());
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            self.values.lock().unwrap().remove(account);
            Ok(())
        }
    }

    struct FaultAtomicFileStore {
        writes: Mutex<usize>,
        fail_write_at: Option<usize>,
    }

    impl FaultAtomicFileStore {
        fn new(fail_write_at: Option<usize>) -> Self {
            Self {
                writes: Mutex::new(0),
                fail_write_at,
            }
        }
    }

    impl super::AtomicFileStore for FaultAtomicFileStore {
        fn write(&self, path: &Path, content: &[u8]) -> Result<(), String> {
            let mut writes = self.writes.lock().unwrap();
            *writes += 1;
            if self.fail_write_at == Some(*writes) {
                return Err("injected atomic write failure".to_string());
            }
            super::atomic_write_file(path, content)
        }

        fn remove(&self, path: &Path) -> Result<(), String> {
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.to_string()),
            }
        }
    }

    fn test_runtime_state(root: &Path) -> (AppState, SelectedProject) {
        std::fs::create_dir_all(root).unwrap();
        let path = std::fs::canonicalize(root).unwrap();
        let project = SelectedProject {
            db: Arc::new(DbManager::new(&path).unwrap()),
            path,
            generation: 1,
        };
        let state = AppState {
            runtime: Arc::new(std::sync::Mutex::new(RuntimeState {
                selected_project: Some(project.clone()),
                next_generation: project.generation,
                ..RuntimeState::default()
            })),
            pending_tool_approvals: std::sync::Mutex::new(HashMap::new()),
            config_coordinator: Arc::new(std::sync::Mutex::new(
                super::ConfigCoordinatorState::default(),
            )),
        };
        (state, project)
    }

    #[test]
    fn runtime_state_does_not_swap_after_a_run_is_registered() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-swap");
        let new_root = root.join("new");
        let old_root = root.join("old");
        let (state, old_project) = test_runtime_state(&old_root);
        std::fs::create_dir_all(&new_root).unwrap();
        let run = begin_run(
            &state,
            "chat-a".to_string(),
            &old_project.path,
            old_project.generation,
            "run-old".to_string(),
            RunCancellation::new(),
        )
        .unwrap();

        let error = match reserve_project_switch(&state) {
            Ok(_) => panic!("a registered run must block project swap"),
            Err(error) => error,
        };
        assert!(error.contains("runs"));
        let selected = begin_project_operation(&state).unwrap();
        let selected = selected.project().clone();
        assert_eq!(selected.path, old_project.path);
        assert_eq!(selected.generation, old_project.generation);

        drop(run);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chat_mutation_reservation_blocks_a_new_run_until_drop() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-mutation");
        let (state, project) = test_runtime_state(&root);
        let mutation =
            reserve_chat_mutation(&state, "chat-a".to_string(), project.generation).unwrap();
        let error = match begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-blocked".to_string(),
            RunCancellation::new(),
        ) {
            Ok(_) => panic!("a destructive chat lease must block a run"),
            Err(error) => error,
        };
        assert!(error.contains("mutation"));
        drop(mutation);

        let run = begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-after-mutation".to_string(),
            RunCancellation::new(),
        )
        .unwrap();
        assert!(
            active_run_for_chat(&state.runtime.lock().unwrap(), "chat-a", project.generation)
                .is_some()
        );
        drop(run);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_switch_reservation_fences_operations_and_runs_until_drop() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-switch-fence");
        let (state, project) = test_runtime_state(&root);
        let switch = reserve_project_switch(&state).unwrap();

        assert!(begin_project_operation(&state).is_err());
        assert!(begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-during-switch".to_string(),
            RunCancellation::new(),
        )
        .is_err());

        drop(switch);
        let operation = begin_project_operation(&state).unwrap();
        assert_eq!(operation.project().generation, project.generation);
        drop(operation);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_switch_commit_cas_failure_keeps_previous_selection() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-switch-cas");
        let (state, project) = test_runtime_state(&root);
        let mut switch = reserve_project_switch(&state).unwrap();
        state.runtime.lock().unwrap().active_runs.insert(
            "late-run".to_string(),
            ActiveRun {
                cancellation: RunCancellation::new(),
                project_generation: project.generation,
                chat_id: "chat-a".to_string(),
                run_id: "late-run".to_string(),
            },
        );

        assert!(switch
            .commit(Arc::clone(&project.db), project.path.clone())
            .is_err());
        let runtime = state.runtime.lock().unwrap();
        let selected = runtime.selected_project.as_ref().unwrap();
        assert_eq!(selected.path, project.path);
        assert_eq!(selected.generation, project.generation);
        assert!(runtime.project_switch.is_some());
        drop(runtime);
        drop(switch);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn route_registry_exclusive_lease_fences_runs_and_project_switches() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-route-fence");
        let (state, project) = test_runtime_state(&root);
        let route_lease = reserve_route_registry_exclusive(&state).unwrap();

        assert!(begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-during-route-edit".to_string(),
            RunCancellation::new(),
        )
        .is_err());
        assert!(reserve_chat_mutation(&state, "chat-a".to_string(), project.generation).is_err());
        assert!(reserve_project_switch(&state).is_err());

        drop(route_lease);
        let run = begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-after-route-edit".to_string(),
            RunCancellation::new(),
        )
        .unwrap();
        drop(run);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stop_identity_cannot_cancel_an_older_run_after_a_new_run_reuses_the_chat() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-stop-identity-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (state, project) = test_runtime_state(&root);
        let first = begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-r1".to_string(),
            RunCancellation::new(),
        )
        .unwrap();
        drop(first);
        let second = begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-r2".to_string(),
            RunCancellation::new(),
        )
        .unwrap();

        let mut runtime = state.runtime.lock().unwrap();
        assert!(!cancel_run_if_matches(
            &mut runtime,
            project.generation,
            "chat-a",
            "run-r1"
        ));
        assert!(!second.cancellation.is_cancelled());
        drop(runtime);
        drop(second);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stop_identity_rejects_an_old_project_generation() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-stop-generation-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (state, project) = test_runtime_state(&root);
        let run = begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-generation".to_string(),
            RunCancellation::new(),
        )
        .unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        assert!(!cancel_run_if_matches(
            &mut runtime,
            project.generation.saturating_sub(1),
            "chat-a",
            "run-generation"
        ));
        assert!(!run.cancellation.is_cancelled());
        drop(runtime);
        drop(run);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exact_stop_identity_cancels_once() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-stop-exact-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (state, project) = test_runtime_state(&root);
        let run = begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "run-exact".to_string(),
            RunCancellation::new(),
        )
        .unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        assert!(cancel_run_if_matches(
            &mut runtime,
            project.generation,
            "chat-a",
            "run-exact"
        ));
        assert!(!cancel_run_if_matches(
            &mut runtime,
            project.generation,
            "chat-a",
            "run-exact"
        ));
        assert!(run.cancellation.is_cancelled());
        drop(runtime);
        drop(run);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_run_id_is_rejected_before_runtime_state_mutation() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-invalid-run-id-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (state, project) = test_runtime_state(&root);
        let before = state.runtime.lock().unwrap().active_runs.len();
        let error = match begin_run(
            &state,
            "chat-a".to_string(),
            &project.path,
            project.generation,
            "bad run id".to_string(),
            RunCancellation::new(),
        ) {
            Ok(_) => panic!("invalid run IDs must be rejected"),
            Err(error) => error,
        };
        assert!(error.starts_with("InvalidRunId:"));
        assert_eq!(state.runtime.lock().unwrap().active_runs.len(), before);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_mutation_lease_fences_project_switch_and_route_registry() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-config-fence");
        let (state, _) = test_runtime_state(&root);
        let config_lease = reserve_config_mutation(&state).unwrap();
        assert!(reserve_project_switch(&state).is_err());
        assert!(reserve_route_registry_exclusive(&state).is_err());
        drop(config_lease);
        let switch = reserve_project_switch(&state).unwrap();
        assert!(reserve_config_mutation(&state).is_err());
        drop(switch);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_save_reservation_cannot_be_raced_by_a_project_selection() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-config-save-reservation");
        let (state, project) = test_runtime_state(&root);
        let reservation = reserve_config_save(&state).expect("selected project save lease");
        assert!(reserve_project_switch(&state).is_err());
        if let super::ConfigSaveReservation::Project(lease) = &reservation {
            assert_eq!(lease.project().generation, project.generation);
            assert_eq!(lease.project().path, project.path);
        } else {
            panic!("a selected project must reserve the route registry");
        }
        drop(reservation);
        assert!(reserve_project_switch(&state).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn referenced_connection_cannot_be_removed_or_have_its_origin_changed() {
        let root = std::env::temp_dir().join("codemycode-route-registry-validation");
        let (state, _) = test_runtime_state(&root);
        let lease = reserve_route_registry_exclusive(&state).unwrap();
        let existing = default_config();

        let mut removed = existing.clone();
        removed
            .runtime
            .connections
            .retain(|connection| connection.id != "openrouter");
        let error = super::validate_route_registry_change(&lease, &existing, &removed)
            .expect_err("a referenced connection must not be removed");
        assert!(error.starts_with("ConnectionInUse:"));
        assert!(matches!(
            super::ipc_error_from_text(error).code,
            super::IpcErrorCode::ConnectionInUse
        ));

        let mut changed = existing.clone();
        let connection = changed
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .unwrap();
        connection.base_url = "http://localhost:9000/v1".to_string();
        let error = super::validate_route_registry_change(&lease, &existing, &changed)
            .expect_err("a referenced connection origin must not change");
        assert!(error.starts_with("ConnectionOriginInUse:"));

        let mut key_set = existing.clone();
        key_set
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .unwrap()
            .api_key = "new-key".to_string();
        assert!(super::validate_route_registry_change(&lease, &existing, &key_set).is_ok());

        let mut existing_with_key = existing.clone();
        existing_with_key
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .unwrap()
            .api_key = "old-key".to_string();
        let mut key_clear = existing_with_key.clone();
        key_clear
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .unwrap()
            .api_key
            .clear();
        assert!(
            super::validate_route_registry_change(&lease, &existing_with_key, &key_clear).is_ok()
        );
        drop(lease);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn target_project_routes_are_rejected_before_selection_commit_when_connection_is_disabled() {
        let root = std::env::temp_dir().join("codemycode-target-project-route-validation");
        let (state, previous) = test_runtime_state(&root);
        let mut settings = db::ChatRuntimeSettings::default_for_chat("chat-in-b");
        settings.route = ModelRoute {
            connection_id: "openrouter".to_string(),
            model: "persisted-model".to_string(),
        };
        let chats = vec![db::ChatSession {
            id: "chat-in-b".to_string(),
            title: "B".to_string(),
            created_at: String::new(),
            active_branch_id: None,
            active_turn_id: None,
            runtime_settings: settings,
        }];
        let mut config = default_config();
        config
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .unwrap()
            .enabled = false;
        let switch = reserve_project_switch(&state).unwrap();
        let error = validate_target_project_routes(&chats, &config)
            .expect_err("disabled persisted route must reject a project selection");
        assert!(error.starts_with("DanglingConnectionRoute:"));
        let runtime = state.runtime.lock().unwrap();
        let selected = runtime.selected_project.clone().unwrap();
        assert_eq!(selected.path, previous.path);
        assert_eq!(selected.generation, previous.generation);
        assert!(runtime.project_switch.is_some());
        drop(runtime);
        drop(switch);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovery_cache_key_fences_revision_and_executable_origin_without_secret_values() {
        let connection = default_config()
            .runtime
            .connections
            .into_iter()
            .find(|connection| connection.id == "openrouter")
            .unwrap();
        let base = super::discovery_catalog_cache_key(4, 7, &connection);
        let revision = super::discovery_catalog_cache_key(4, 8, &connection);
        assert_ne!(base, revision);

        let mut origin_changed = connection.clone();
        origin_changed.base_url = "https://openrouter.ai/other".to_string();
        assert_ne!(
            base,
            super::discovery_catalog_cache_key(4, 7, &origin_changed)
        );
        let mut secret_changed = connection;
        secret_changed.api_key = "discovery-canary".to_string();
        assert_eq!(
            base,
            super::discovery_catalog_cache_key(4, 7, &secret_changed)
        );
    }

    #[test]
    fn stale_run_cleanup_cannot_remove_a_new_run_with_a_different_id() {
        let cancellation = RunCancellation::new();
        let mut runtime = RuntimeState {
            active_runs: HashMap::from([(
                "run-new".to_string(),
                ActiveRun {
                    cancellation,
                    project_generation: 4,
                    chat_id: "chat-a".to_string(),
                    run_id: "run-new".to_string(),
                },
            )]),
            ..RuntimeState::default()
        };
        assert!(!remove_run_if_matches(&mut runtime, "chat-a", 4, "run-old"));
        assert!(!runtime.active_runs.contains_key("run-old"));
        assert!(runtime.active_runs.contains_key("run-new"));
        assert!(remove_run_if_matches(&mut runtime, "chat-a", 4, "run-new"));
        assert!(!runtime.active_runs.contains_key("run-old"));
    }

    #[test]
    fn project_operation_keeps_db_path_and_generation_together() {
        let root = std::env::temp_dir().join("codemycode-runtime-state-snapshot");
        let (state, expected) = test_runtime_state(&root);
        let snapshot = begin_project_operation(&state).unwrap();
        let project = snapshot.project().clone();
        assert_eq!(project.path, expected.path);
        assert_eq!(project.generation, expected.generation);
        assert!(Arc::ptr_eq(&project.db, &expected.db));
        project.db.create_chat("chat-a", "A").unwrap();
        assert_eq!(project.db.get_chats().unwrap().len(), 1);
        drop(snapshot);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_redaction_hides_all_secret_fields() {
        let mut config = default_config();
        config.openai_key = "openai-secret".to_string();
        config.openrouter_key = "openrouter-secret".to_string();
        config.gemini_key = "gemini-secret".to_string();
        config.codex_access_token = "access-secret".to_string();
        config.codex_refresh_token = "refresh-secret".to_string();
        config.runtime.connections[0].api_key = "runtime-secret".to_string();
        config.runtime.mcp_servers.push(McpServerConfig {
            id: "mcp-redaction".to_string(),
            display_name: "MCP redaction".to_string(),
            command: Some("mcp-tool".to_string()),
            env: vec![McpKeyValue {
                key: "TOKEN".to_string(),
                value: "mcp-secret".to_string(),
                secret: true,
            }],
            ..McpServerConfig::default()
        });

        let redacted = redact_config(config);

        assert_eq!(redacted.openai_key, SECRET_PLACEHOLDER);
        assert_eq!(redacted.openrouter_key, SECRET_PLACEHOLDER);
        assert_eq!(redacted.gemini_key, SECRET_PLACEHOLDER);
        assert_eq!(redacted.codex_access_token, SECRET_PLACEHOLDER);
        assert_eq!(redacted.codex_refresh_token, SECRET_PLACEHOLDER);
        assert_eq!(redacted.runtime.connections[0].api_key, SECRET_PLACEHOLDER);
        assert_eq!(
            redacted
                .runtime
                .mcp_servers
                .iter()
                .find(|server| server.id == "mcp-redaction")
                .unwrap()
                .env[0]
                .value,
            SECRET_PLACEHOLDER
        );
        assert!(!config_has_file_secrets(&redacted));
    }

    #[test]
    fn ui_language_has_safe_default_and_strict_validation() {
        let config = default_config();
        assert_eq!(config.ui_language, "es");
        let decoded: crate::llm::LlmConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(decoded.ui_language, "es");

        let mut invalid = config;
        invalid.ui_language = "fr".to_string();
        assert!(normalize_config(invalid, true)
            .unwrap_err()
            .contains("ui_language"));
    }

    #[test]
    fn config_edit_requires_revision_and_rejects_host_owned_fields() {
        let missing = super::decode_config_edit_payload(serde_json::json!({
            "provider": "OpenRouter",
            "model": "model"
        }))
        .unwrap_err();
        assert_eq!(missing, "MissingExpectedRevision");

        let reserved = super::decode_config_edit_payload(serde_json::json!({
            "expected_config_revision": 1,
            "last_workspace_path": "/outside",
            "provider": "OpenRouter",
            "model": "model"
        }))
        .unwrap_err();
        assert!(reserved.contains("reserved"));

        let error = super::ipc_error_from_text("ConfigRevisionConflict");
        let encoded = serde_json::to_value(error).unwrap();
        assert_eq!(encoded["code"], "config_revision_conflict");
        assert_eq!(encoded["message"], "Configuration revision conflict.");

        let error = super::ipc_error_from_text(
            "ProjectSwitchInProgress: cannot change the selected project while runs are active.",
        );
        assert!(matches!(
            error.code,
            super::IpcErrorCode::ProjectSwitchInProgress
        ));
    }

    #[test]
    fn mcp_secret_merge_is_origin_bound_and_stale_identity_is_enumerable() {
        let mut existing = default_config();
        existing.runtime.mcp_servers.push(McpServerConfig {
            id: "mcp-secret".to_string(),
            display_name: "MCP secret".to_string(),
            command: Some("mcp-tool".to_string()),
            env: vec![McpKeyValue {
                key: "TOKEN".to_string(),
                value: "stored-secret".to_string(),
                secret: true,
            }],
            ..McpServerConfig::default()
        });
        let redacted = redact_config(existing.clone());
        let merged = merge_config_secrets(redacted.clone(), existing.clone());
        assert_eq!(
            merged
                .runtime
                .mcp_servers
                .iter()
                .find(|server| server.id == "mcp-secret")
                .unwrap()
                .env[0]
                .value,
            "stored-secret"
        );

        let mut changed_origin = redacted;
        changed_origin
            .runtime
            .mcp_servers
            .iter_mut()
            .find(|server| server.id == "mcp-secret")
            .unwrap()
            .command = Some("different-mcp-tool".to_string());
        let merged = merge_config_secrets(changed_origin.clone(), existing.clone());
        assert!(merged
            .runtime
            .mcp_servers
            .iter()
            .find(|server| server.id == "mcp-secret")
            .unwrap()
            .env[0]
            .value
            .is_empty());
        assert_eq!(stale_mcp_secret_identities(&existing, &merged).len(), 1);
    }

    #[test]
    fn runtime_change_ignores_mcp_secret_values_but_keeps_executable_changes() {
        let mut existing = default_config();
        existing.runtime.mcp_servers.push(McpServerConfig {
            id: "mcp-runtime-change".into(),
            display_name: "MCP".into(),
            command: Some("mcp".into()),
            args: vec!["--safe".into()],
            env: vec![
                McpKeyValue {
                    key: "TOKEN".into(),
                    value: "old-secret".into(),
                    secret: true,
                },
                McpKeyValue {
                    key: "MODE".into(),
                    value: "safe".into(),
                    secret: false,
                },
            ],
            ..McpServerConfig::default()
        });
        let mut incoming = existing.clone();
        incoming
            .runtime
            .mcp_servers
            .iter_mut()
            .find(|server| server.id == "mcp-runtime-change")
            .unwrap()
            .env[0]
            .value = "new-secret".into();
        assert!(!runtime_configuration_changed(&incoming, &existing));

        let mut placeholder = redact_config(existing.clone());
        assert!(!runtime_configuration_changed(&placeholder, &existing));
        placeholder
            .runtime
            .mcp_servers
            .iter_mut()
            .find(|server| server.id == "mcp-runtime-change")
            .unwrap()
            .args
            .push("--changed".into());
        assert!(runtime_configuration_changed(&placeholder, &existing));
    }

    #[test]
    fn secret_placeholders_require_the_same_existing_identity() {
        let mut existing = default_config();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .unwrap()
            .api_key = "router-secret".into();
        let mut provider_payload = redact_config(existing.clone());
        assert!(validate_secret_placeholders(&provider_payload, &existing).is_ok());

        provider_payload
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .unwrap()
            .base_url = "https://openrouter.ai/changed".into();
        assert!(validate_secret_placeholders(&provider_payload, &existing).is_err());

        let mut new_connection = default_config();
        new_connection.runtime.connections.push(ProviderConnection {
            id: "new-connection".into(),
            api_key: SECRET_PLACEHOLDER.into(),
            ..ProviderConnection::default()
        });
        assert!(validate_secret_placeholders(&new_connection, &existing).is_err());

        let server = McpServerConfig {
            id: "mcp-placeholder".into(),
            display_name: "MCP".into(),
            command: Some("mcp".into()),
            env: vec![McpKeyValue {
                key: "TOKEN".into(),
                value: "mcp-secret".into(),
                secret: true,
            }],
            ..McpServerConfig::default()
        };
        existing.runtime.mcp_servers.push(server);
        let mcp_payload = redact_config(existing.clone());
        assert!(validate_secret_placeholders(&mcp_payload, &existing).is_ok());

        let mut changed_mcp = mcp_payload;
        changed_mcp
            .runtime
            .mcp_servers
            .iter_mut()
            .find(|server| server.id == "mcp-placeholder")
            .unwrap()
            .args
            .push("different".into());
        assert!(validate_secret_placeholders(&changed_mcp, &existing).is_err());

        let mut new_mcp = default_config();
        new_mcp.runtime.mcp_servers.push(McpServerConfig {
            id: "mcp-new".into(),
            display_name: "new".into(),
            command: Some("mcp".into()),
            env: vec![McpKeyValue {
                key: "TOKEN".into(),
                value: SECRET_PLACEHOLDER.into(),
                secret: true,
            }],
            ..McpServerConfig::default()
        });
        assert!(validate_secret_placeholders(&new_mcp, &existing).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_config_write_uses_private_temp_and_leaves_no_temp_file() {
        let root = std::env::temp_dir().join("codemycode-atomic-config");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        atomic_write_file(&path, br#"{"safe":true}"#).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"safe":true}"#);
        let names = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["config.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_config_lock_is_kernel_backed_persistent_and_process_independent() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-config-lock-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let config_path = root.join("config.json");
        let first_coordinator = Arc::new(Mutex::new(super::ConfigCoordinatorState::default()));
        let second_coordinator = Arc::new(Mutex::new(super::ConfigCoordinatorState::default()));
        let first = begin_config_transaction_at(&config_path, &first_coordinator).unwrap();
        let blocked = match begin_config_transaction_at(&config_path, &second_coordinator) {
            Ok(_) => panic!("a second coordinator must observe the kernel lock"),
            Err(error) => error,
        };
        assert_eq!(blocked, "ConfigTransactionInProgress");

        let lock_path = config_path.with_file_name("config.json.lock");
        let metadata = std::fs::metadata(&lock_path).unwrap();
        assert!(metadata.is_file());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        drop(first);

        // Liveness is the kernel lock, never the diagnostic marker. An empty marker and a marker
        // claiming a live PID are both harmless after the owning FD has released flock.
        std::fs::write(&lock_path, "").unwrap();
        let second = begin_config_transaction_at(&config_path, &second_coordinator).unwrap();
        drop(second);
        std::fs::write(&lock_path, format!("{}:foreign", std::process::id())).unwrap();
        let third = begin_config_transaction_at(&config_path, &first_coordinator).unwrap();
        drop(third);
        assert!(lock_path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_config_lock_rejects_symlink_and_hardlink_without_touching_target() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "codemycode-config-lock-unsafe-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let config_path = root.join("config.json");
        let lock_path = config_path.with_file_name("config.json.lock");
        let target = root.join("outside-target");
        std::fs::write(&target, "target-marker").unwrap();
        std::fs::hard_link(&target, &lock_path).unwrap();
        assert!(super::open_private_lock_file(&lock_path).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "target-marker");
        std::fs::remove_file(&lock_path).unwrap();

        symlink(&target, &lock_path).unwrap();
        assert!(super::open_private_lock_file(&lock_path).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "target-marker");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_atomic_config_write_fails_closed_without_replacing_target() {
        let path = std::env::temp_dir().join("codemycode-atomic-config-windows.json");
        let error = atomic_write_file(&path, br#"{"safe":true}"#)
            .expect_err("this build has no safe Windows replacement primitive");
        assert!(error.contains("unsupported"));
        assert!(!path.exists());
    }

    #[test]
    fn keychain_write_plan_and_debug_redaction_never_expose_secret() {
        let secret = "canary-secret-value";
        let args = super::keychain_set_command_args("account");
        assert!(args.iter().all(|argument| argument != secret));
        assert_eq!(args.last().map(String::as_str), Some("-w"));

        let mut config = default_config();
        config.openai_key = secret.to_string();
        config.codex_refresh_token = secret.to_string();
        config.runtime.connections[0].api_key = secret.to_string();
        config.runtime.mcp_servers[0].env.push(McpKeyValue {
            key: "TOKEN".to_string(),
            value: secret.to_string(),
            secret: true,
        });
        assert!(!format!("{config:?}").contains(secret));
        assert!(!format!("{:?}", config.runtime).contains(secret));
    }

    #[cfg(unix)]
    #[test]
    fn keychain_process_runner_times_out_reaps_and_drains_both_streams() {
        let started = std::time::Instant::now();
        let mut timeout_command = std::process::Command::new("/bin/sh");
        timeout_command.args(["-c", "sleep 5"]);
        let timeout_error = super::run_bounded_command(
            timeout_command,
            None,
            std::time::Duration::from_millis(100),
        )
        .expect_err("a sleeping keychain process must hit the deadline");
        assert!(timeout_error.contains("timed out"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        let mut noisy_command = std::process::Command::new("/bin/sh");
        noisy_command.args([
            "-c",
            "i=0; while [ $i -lt 20000 ]; do printf x; printf y >&2; i=$((i+1)); done",
        ]);
        let noisy =
            super::run_bounded_command(noisy_command, None, std::time::Duration::from_secs(5))
                .expect_err("oversized diagnostics must be bounded");
        assert!(noisy.contains("exceeded") || noisy.contains("reader"));
    }

    #[test]
    fn credential_journal_contains_accounts_and_digests_but_never_secret_values() {
        let mut previous = default_config();
        previous.config_revision = 4;
        previous.secret_namespace = "r4-old".to_string();
        let mut current = previous.clone();
        current.config_revision = 5;
        current.secret_namespace = "r5-new".to_string();
        current.openai_key = "journal-canary-secret".to_string();
        let journal = super::SecretGcJournal {
            version: super::SECRET_GC_JOURNAL_VERSION,
            transaction_id: "tx-test".to_string(),
            phase: super::SecretJournalPhase::Prepared,
            old_revision: previous.config_revision,
            new_revision: current.config_revision,
            old_config_digest: super::safe_config_digest(&previous).unwrap(),
            new_config_digest: super::safe_config_digest(&current).unwrap(),
            staged_accounts: vec!["v2:r5-new:openai_key".to_string()],
            obsolete_accounts: vec!["v2:r4-old:openai_key".to_string()],
            completed_accounts: Vec::new(),
        };
        let encoded = serde_json::to_string(&journal).unwrap();
        assert!(!encoded.contains("journal-canary-secret"));
        assert!(encoded.contains("v2:r5-new:openai_key"));
    }

    #[test]
    fn missing_placeholder_is_cleared_and_sanitized_durably_after_restart() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-missing-placeholder-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        let mut before = default_config();
        before.config_revision = 7;
        before.secret_namespace = "r7-old".to_string();
        before.openai_key = SECRET_PLACEHOLDER.to_string();
        let safe_before = serde_json::to_vec(&strip_config_secrets(before.clone())).unwrap();
        atomic_write_file(&path, &safe_before).unwrap();

        let keychain = FakeKeychainStore::new(None);
        let mut repaired = before.clone();
        let missing = super::hydrate_config_secrets_with(&mut repaired, &keychain).unwrap();
        assert!(missing);
        assert!(repaired.openai_key.is_empty());
        super::sanitize_missing_placeholders_with(
            &path,
            &before,
            &repaired,
            "tx-repair",
            &keychain,
            &FaultAtomicFileStore::new(None),
        )
        .unwrap();
        super::recover_secret_journal_with(
            &path,
            &repaired,
            &keychain,
            &FaultAtomicFileStore::new(None),
        )
        .unwrap();
        let persisted = std::fs::read_to_string(&path).unwrap();
        assert!(!persisted.contains(SECRET_PLACEHOLDER));
        assert!(super::read_secret_gc_journal(&path).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_placeholder_repair_rehomes_found_credentials_before_gc() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-missing-placeholder-found-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        let mut before = default_config();
        before.config_revision = 7;
        before.secret_namespace = "r7-old".to_string();
        before.openai_key = SECRET_PLACEHOLDER.to_string();
        before.openrouter_key = SECRET_PLACEHOLDER.to_string();
        atomic_write_file(
            &path,
            &serde_json::to_vec(&strip_config_secrets(before.clone())).unwrap(),
        )
        .unwrap();

        let keychain = FakeKeychainStore::new(None);
        let old_account = super::secret_account(&before, "openai_key");
        keychain
            .values
            .lock()
            .unwrap()
            .insert(old_account.clone(), "found-before-repair".to_string());
        let mut repaired = before.clone();
        assert!(super::hydrate_config_secrets_with(&mut repaired, &keychain).unwrap());
        assert_eq!(repaired.openai_key, "found-before-repair");
        assert!(repaired.openrouter_key.is_empty());
        repaired.config_revision = 8;
        repaired.secret_namespace = "r8-repair".to_string();
        super::sanitize_missing_placeholders_with(
            &path,
            &before,
            &repaired,
            "tx-repair-found",
            &keychain,
            &FaultAtomicFileStore::new(None),
        )
        .unwrap();

        let values = keychain.values.lock().unwrap();
        assert_eq!(
            values.get(&super::secret_account(&repaired, "openai_key")),
            Some(&"found-before-repair".to_string())
        );
        assert!(!values.contains_key(&old_account));
        drop(values);
        assert!(super::read_secret_gc_journal(&path).unwrap().is_none());
        let persisted = std::fs::read_to_string(&path).unwrap();
        assert!(persisted.contains(SECRET_PLACEHOLDER));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn denied_or_unavailable_keychain_never_sanitizes_a_placeholder() {
        for outcome in [
            super::KeychainReadResult::Denied,
            super::KeychainReadResult::Unavailable,
        ] {
            let mut config = default_config();
            config.secret_namespace = "r1".to_string();
            config.openai_key = SECRET_PLACEHOLDER.to_string();
            let keychain = FakeKeychainStore::with_read_override(outcome);
            let error = super::hydrate_config_secrets_with(&mut config, &keychain)
                .expect_err("credential denial must be recoverable, not absence");
            assert!(error.contains("CredentialUnavailable"));
            assert_eq!(config.openai_key, SECRET_PLACEHOLDER);
        }
    }

    #[test]
    fn secret_saga_faults_at_each_durable_phase_recover_idempotently() {
        for fail_write_at in 1..=4 {
            let root = std::env::temp_dir().join(format!(
                "codemycode-secret-saga-{}-{}",
                fail_write_at,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let config_path = root.join("config.json");
            let mut previous = default_config();
            previous.config_revision = 1;
            previous.secret_namespace = "r1-old".to_string();
            let mut current = previous.clone();
            current.config_revision = 2;
            current.secret_namespace = "r2-new".to_string();
            current.openai_key = "saga-canary".to_string();
            let keychain = FakeKeychainStore::new(None);
            let atomic = FaultAtomicFileStore::new(Some(fail_write_at));

            assert!(super::commit_secret_gc_with(
                &keychain,
                &atomic,
                &config_path,
                &previous,
                &current,
                "tx-saga",
            )
            .is_err());

            let config_is_new = std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
                .and_then(|value| {
                    value
                        .get("config_revision")
                        .and_then(|value| value.as_u64())
                })
                == Some(current.config_revision);
            if super::read_secret_gc_journal(&config_path)
                .unwrap()
                .is_some()
            {
                super::recover_secret_journal_with(
                    &config_path,
                    if config_is_new { &current } else { &previous },
                    &keychain,
                    &FaultAtomicFileStore::new(None),
                )
                .unwrap();
                super::recover_secret_journal_with(
                    &config_path,
                    if config_is_new { &current } else { &previous },
                    &keychain,
                    &FaultAtomicFileStore::new(None),
                )
                .unwrap();
            }
            let values = keychain.values.lock().unwrap();
            if config_is_new {
                assert_eq!(values.len(), 1);
                assert!(values.values().any(|value| value == "saga-canary"));
            } else {
                assert!(values.is_empty());
            }
            drop(values);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn secret_saga_keychain_faults_leave_old_revision_recoverable() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-secret-keychain-fault-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let config_path = root.join("config.json");
        let mut previous = default_config();
        previous.config_revision = 1;
        previous.secret_namespace = "r1-old".to_string();
        let mut current = previous.clone();
        current.config_revision = 2;
        current.secret_namespace = "r2-new".to_string();
        current.openai_key = "keychain-canary".to_string();

        let keychain = FakeKeychainStore::new(Some(1));
        let atomic = FaultAtomicFileStore::new(None);
        assert!(super::commit_secret_gc_with(
            &keychain,
            &atomic,
            &config_path,
            &previous,
            &current,
            "tx-keychain",
        )
        .is_err());
        super::recover_secret_journal_with(
            &config_path,
            &previous,
            &keychain,
            &FaultAtomicFileStore::new(None),
        )
        .unwrap();
        assert!(keychain.values.lock().unwrap().is_empty());
        assert!(super::read_secret_gc_journal(&config_path)
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_rollback_revision_is_durable_and_loadable_after_restart() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-config-rollback-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        let mut previous = default_config();
        previous.last_workspace_path = "/workspace/old".to_string();
        let mut candidate = previous.clone();
        candidate.last_workspace_path = "/workspace/new".to_string();
        let committed = super::persist_and_commit_config_without_lock(
            &path,
            &previous,
            &candidate,
            "tx-select",
        )
        .unwrap();
        let mut rollback = previous.clone();
        rollback.last_workspace_path = previous.last_workspace_path.clone();
        let rolled_back = super::persist_and_commit_config_without_lock(
            &path,
            &committed,
            &rollback,
            "tx-rollback",
        )
        .unwrap();
        let recovered = super::read_config_under_transaction(&path, "tx-restart").unwrap();
        assert_eq!(recovered.last_workspace_path, "/workspace/old");
        assert_eq!(recovered.config_revision, rolled_back.config_revision);
        assert!(super::read_secret_gc_journal(&path).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_secret_commit_fails_before_journal_or_config_write() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-secret-preflight-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        let previous = default_config();
        let mut current = previous.clone();
        current.config_revision = 1;
        current.secret_namespace = "r1-new".to_string();
        current.openai_key = "preflight-canary".to_string();
        let error = super::commit_secret_gc_with(
            &super::PlatformKeychainStore,
            &super::FilesystemAtomicFileStore,
            &path,
            &previous,
            &current,
            "tx-preflight",
        )
        .expect_err("secret persistence must fail closed without Keychain");
        assert!(error.contains("CapabilityUnavailable") || error.contains("unavailable"));
        assert!(!path.exists());
        assert!(super::read_secret_gc_journal(&path).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn keychain_gc_plan_never_deletes_a_current_reference() {
        let referenced = std::collections::HashSet::from(["current".to_string()]);
        let plan = gc_deletion_plan(
            &[
                "current".to_string(),
                "obsolete".to_string(),
                "obsolete".to_string(),
            ],
            &referenced,
        );
        assert_eq!(plan, vec!["obsolete"]);
    }

    #[test]
    fn approval_context_mismatch_does_not_match_a_valid_entry() {
        let (sender, _receiver) = tokio::sync::oneshot::channel();
        let entry = PendingToolApproval {
            sender,
            workspace_path: "/workspace/project".to_string(),
            project_generation: 4,
            run_id: "run-approval".to_string(),
            chat_id: "chat-a".to_string(),
            turn_id: 7,
            policy_revision: 3,
            tool_call_id: 11,
        };
        assert!(approval_context_matches(
            &entry,
            "/workspace/project",
            4,
            "run-approval",
            "chat-a",
            7,
            3
        ));
        assert!(!approval_context_matches(
            &entry,
            "/workspace/project",
            4,
            "run-approval",
            "chat-b",
            7,
            3
        ));
        assert!(!approval_context_matches(
            &entry,
            "/workspace/project",
            4,
            "run-approval",
            "chat-a",
            8,
            3
        ));
    }

    #[test]
    fn codex_auth_actions_do_not_rewrite_canonical_routes() {
        let mut config = default_config();
        let expected_provider = config.provider.clone();
        let expected_model = config.model.clone();
        let expected_default_profile = config.runtime.default_profile.clone();
        let expected_agent_profiles = config.runtime.agent_profiles.clone();

        apply_codex_token_response(
            &mut config,
            CodexTokenResponse {
                access_token: "access".to_string(),
                refresh_token: Some("refresh".to_string()),
                expires_in: Some(3600),
                id_token: None,
            },
        );
        assert_eq!(config.provider, expected_provider);
        assert_eq!(config.model, expected_model);
        assert_eq!(config.runtime.default_profile, expected_default_profile);
        assert_eq!(config.runtime.agent_profiles, expected_agent_profiles);
        assert!(
            config
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "codex-oauth")
                .expect("Codex connection")
                .enabled
        );

        let runtime_after_login = config.runtime.clone();
        clear_codex_credentials(&mut config);
        assert_eq!(config.provider, expected_provider);
        assert_eq!(config.model, expected_model);
        assert_eq!(config.runtime, runtime_after_login);
        assert!(config.codex_access_token.is_empty());
        assert!(config.codex_refresh_token.is_empty());
    }

    #[test]
    fn late_codex_refresh_cannot_cross_revision_or_secret_namespace() {
        let mut previous = default_config();
        previous.config_revision = 12;
        previous.secret_namespace = "r12-live".to_string();
        let update = CodexCredentialUpdate {
            expected_config_revision: previous.config_revision,
            secret_namespace: previous.secret_namespace.clone(),
            access_token: "refreshed-access".to_string(),
            refresh_token: Some("rotated-refresh".to_string()),
            expires_at: 1234,
            account_id: "account-a".to_string(),
        };
        let committed = apply_codex_credential_update(&previous, update).unwrap();
        assert_eq!(committed.codex_access_token, "refreshed-access");
        assert_eq!(committed.codex_refresh_token, "rotated-refresh");
        assert_eq!(committed.codex_expires_at, 1234);
        assert_eq!(committed.codex_account_id, "account-a");

        let mut logged_out = previous.clone();
        logged_out.config_revision += 1;
        logged_out.secret_namespace = "r13-logout".to_string();
        let stale = CodexCredentialUpdate {
            expected_config_revision: previous.config_revision,
            secret_namespace: previous.secret_namespace,
            access_token: "late-access".to_string(),
            refresh_token: Some("late-refresh".to_string()),
            expires_at: 5678,
            account_id: "account-a".to_string(),
        };
        assert_eq!(
            apply_codex_credential_update(&logged_out, stale).unwrap_err(),
            "ConfigRevisionConflict"
        );
        assert!(logged_out.codex_access_token.is_empty());
        assert!(logged_out.codex_refresh_token.is_empty());
    }

    #[test]
    fn config_merge_preserves_placeholders_and_allows_clear() {
        let mut existing = default_config();
        existing.openai_key = "existing-openai".to_string();
        existing.openrouter_key = "existing-openrouter".to_string();

        let mut incoming = default_config();
        incoming.openai_key = SECRET_PLACEHOLDER.to_string();
        incoming.openrouter_key = String::new();

        let merged = merge_config_secrets(incoming, existing);

        assert_eq!(merged.openai_key, "existing-openai");
        assert!(merged.openrouter_key.is_empty());
    }

    #[test]
    fn config_strip_removes_file_secrets_before_disk_write() {
        let mut config = default_config();
        config.openai_key = "openai-secret".to_string();
        config.codex_refresh_token = "refresh-secret".to_string();
        assert!(config_has_file_secrets(&config));

        let stripped = strip_config_secrets(config);

        assert!(!config_has_file_secrets(&stripped));
        assert!(stripped.model.contains("gemini"));
        assert!(stripped
            .runtime
            .connections
            .iter()
            .all(|connection| connection.api_key.is_empty()));
    }

    #[test]
    fn legacy_normalization_is_idempotent_and_adds_disabled_builtin_connections() {
        let mut config = default_config();
        config.provider = LlmProvider::OpenAi;
        config.model = "gpt-test".to_string();
        config.openai_key = "openai-secret".to_string();
        config.runtime = RuntimeConfig {
            connections: Vec::new(),
            ..RuntimeConfig::default()
        };

        let normalized = normalize_config(config, false).expect("legacy config normalizes");
        let normalized_again =
            normalize_config(normalized.clone(), true).expect("second normalization succeeds");

        assert_eq!(normalized_again.runtime, normalized.runtime);
        assert_eq!(normalized_again.provider, normalized.provider);
        assert_eq!(normalized_again.model, normalized.model);
        assert_eq!(normalized.runtime.new_chat_route.connection_id, "openai");
        assert_eq!(normalized.runtime.new_chat_route.model, "gpt-test");
        assert!(
            normalized
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openai")
                .expect("openai connection")
                .enabled
        );
        assert!(
            !normalized
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "anthropic")
                .expect("anthropic connection")
                .enabled
        );
        assert!(
            !normalized
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "local")
                .expect("local connection")
                .enabled
        );
        assert_eq!(runtime_from_legacy(&normalized).schema_version, 3);
    }

    #[test]
    fn runtime_secret_merge_is_by_connection_id_without_resurrection() {
        let mut existing = default_config();
        existing.runtime.connections[0].api_key = "existing-openrouter".to_string();
        existing
            .runtime
            .connections
            .push(crate::runtime_config::ProviderConnection {
                id: "custom".to_string(),
                display_name: "Custom".to_string(),
                provider: LlmProvider::OpenAiCompatible,
                enabled: true,
                base_url: "http://localhost:9000/v1".to_string(),
                api_key: "custom-secret".to_string(),
                default_model: "custom".to_string(),
                discovery_mode: crate::runtime_config::DiscoveryMode::AutoAndManual,
                manual_models: Vec::new(),
            });
        let mut incoming = existing.clone();
        incoming
            .runtime
            .connections
            .retain(|connection| connection.id != "custom");
        incoming.runtime.connections[0].api_key = SECRET_PLACEHOLDER.to_string();
        let merged = merge_config_secrets(incoming, existing);

        assert!(!merged
            .runtime
            .connections
            .iter()
            .any(|connection| connection.id == "custom"));
        assert_eq!(merged.runtime.connections[0].api_key, "existing-openrouter");

        let mut existing = default_config();
        existing.runtime.connections[0].api_key = "existing".to_string();
        let mut incoming = existing.clone();
        incoming.runtime.connections[0].api_key.clear();
        let merged = merge_config_secrets(incoming, existing);
        assert!(merged.runtime.connections[0].api_key.is_empty());
    }

    #[test]
    fn clearing_builtin_runtime_credential_clears_legacy_mirror() {
        let mut existing = default_config();
        existing.openrouter_key = "legacy-router-secret".to_string();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "runtime-router-secret".to_string();

        let mut incoming = redact_config(existing.clone());
        incoming
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key
            .clear();

        let merged = merge_config_secrets(incoming, existing);
        assert!(merged.openrouter_key.is_empty());
        assert!(merged
            .runtime
            .connections
            .iter()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key
            .is_empty());
    }

    #[test]
    fn replacing_builtin_runtime_credential_updates_legacy_mirror() {
        let mut existing = default_config();
        existing.openrouter_key = "old-legacy-secret".to_string();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "old-runtime-secret".to_string();

        let mut incoming = redact_config(existing.clone());
        incoming
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "new-secret".to_string();

        let merged = merge_config_secrets(incoming, existing);
        assert_eq!(merged.openrouter_key, "new-secret");
        assert_eq!(
            merged
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .api_key,
            "new-secret"
        );
    }

    #[test]
    fn legacy_credential_clear_updates_the_canonical_runtime_connection() {
        let mut existing = default_config();
        existing.openrouter_key = "old-legacy-secret".to_string();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "old-runtime-secret".to_string();

        let mut incoming = redact_config(existing.clone());
        incoming.openrouter_key.clear();

        let merged = merge_config_secrets(incoming, existing);
        assert!(merged.openrouter_key.is_empty());
        assert!(merged
            .runtime
            .connections
            .iter()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key
            .is_empty());
    }

    #[test]
    fn legacy_credential_replacement_updates_a_restored_runtime_payload() {
        let mut existing = default_config();
        existing.openrouter_key = "old-legacy-secret".to_string();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "old-runtime-secret".to_string();

        let mut incoming = redact_config(existing.clone());
        incoming.runtime = RuntimeConfig::default();
        incoming.openrouter_key = "new-legacy-secret".to_string();

        let merged = merge_config_secrets_with_presence(incoming, existing, false);
        assert_eq!(merged.openrouter_key, "new-legacy-secret");
        assert_eq!(
            merged
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .api_key,
            "new-legacy-secret"
        );
    }

    #[test]
    fn first_legacy_credential_set_updates_an_empty_runtime_round_trip() {
        let existing = default_config();
        let mut incoming = existing.clone();
        incoming.openrouter_key = "first-legacy-secret".to_string();

        let merged = merge_config_secrets(incoming, existing);
        assert_eq!(merged.openrouter_key, "first-legacy-secret");
        assert_eq!(
            merged
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .api_key,
            "first-legacy-secret"
        );
    }

    #[test]
    fn unchanged_empty_legacy_mirror_does_not_clear_a_runtime_only_secret() {
        let mut existing = default_config();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "runtime-only-secret".to_string();
        let incoming = redact_config(existing.clone());

        let merged = merge_config_secrets(incoming, existing);
        assert!(merged.openrouter_key.is_empty());
        assert_eq!(
            merged
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .api_key,
            "runtime-only-secret"
        );
    }

    #[test]
    fn canonical_runtime_credential_edit_wins_over_a_conflicting_legacy_field() {
        let mut existing = default_config();
        existing.openrouter_key = "old-secret".to_string();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "old-secret".to_string();

        let mut incoming = redact_config(existing.clone());
        incoming.openrouter_key = "legacy-conflict".to_string();
        incoming
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "canonical-secret".to_string();

        let merged = merge_config_secrets(incoming, existing);
        assert_eq!(merged.openrouter_key, "canonical-secret");
        assert_eq!(
            merged
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .api_key,
            "canonical-secret"
        );
    }

    #[test]
    fn equivalent_official_urls_cannot_bypass_builtin_credential_clear() {
        for base_url in ["https://openrouter.ai/api/v1/", "https://openrouter.ai", ""] {
            let mut existing = default_config();
            existing.openrouter_key = "legacy-router-secret".to_string();
            existing
                .runtime
                .connections
                .iter_mut()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .api_key = "runtime-router-secret".to_string();

            let mut incoming = redact_config(existing.clone());
            let connection = incoming
                .runtime
                .connections
                .iter_mut()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection");
            connection.base_url = base_url.to_string();
            connection.api_key.clear();

            let merged = merge_config_secrets(incoming, existing);
            assert!(merged.openrouter_key.is_empty(), "{base_url}");
            assert!(merged
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .api_key
                .is_empty());
        }
    }

    #[test]
    fn deleting_builtin_connection_clears_its_legacy_credential() {
        let mut existing = default_config();
        existing.openrouter_key = "legacy-router-secret".to_string();
        existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key = "runtime-router-secret".to_string();

        let mut incoming = redact_config(existing.clone());
        incoming
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "anthropic")
            .expect("Anthropic connection")
            .enabled = true;
        incoming.runtime.new_chat_route = ModelRoute {
            connection_id: "anthropic".to_string(),
            model: "claude-test".to_string(),
        };
        incoming
            .runtime
            .connections
            .retain(|connection| connection.id != "openrouter");

        let merged = merge_config_secrets(incoming, existing);
        assert!(merged.openrouter_key.is_empty());
        assert!(!merged
            .runtime
            .connections
            .iter()
            .any(|connection| connection.id == "openrouter"));
    }

    #[test]
    fn placeholder_is_not_treated_as_file_secret() {
        let mut config = default_config();
        config.runtime.connections[0].api_key = SECRET_PLACEHOLDER.to_string();
        assert!(!config_has_file_secrets(&config));
    }

    #[test]
    fn runtime_edit_is_canonical_and_not_overwritten_by_legacy_mirror() {
        let existing = default_config();
        let mut incoming = existing.clone();
        incoming.provider = LlmProvider::OpenRouter;
        incoming.model = "stale-legacy-model".to_string();
        let anthropic = incoming
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "anthropic")
            .expect("Anthropic connection");
        anthropic.enabled = true;
        incoming.runtime.new_chat_route = crate::runtime_config::ModelRoute {
            connection_id: "anthropic".to_string(),
            model: "claude-x".to_string(),
        };

        let prepared = prepare_config_for_persistence(incoming, &existing);

        assert_eq!(prepared.runtime.new_chat_route.connection_id, "anthropic");
        assert_eq!(prepared.runtime.new_chat_route.model, "claude-x");
        assert_eq!(prepared.provider, LlmProvider::Anthropic);
        assert_eq!(prepared.model, "claude-x");
        assert!(
            prepared
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "openrouter")
                .expect("OpenRouter connection")
                .enabled
        );
    }

    #[test]
    fn legacy_provider_change_remains_an_explicit_compatibility_action() {
        let existing = default_config();
        let mut incoming = existing.clone();
        incoming.runtime = RuntimeConfig::default();
        incoming.provider = LlmProvider::Anthropic;
        incoming.model = "claude-x".to_string();

        let prepared = prepare_config_for_persistence_with_presence(incoming, &existing, false);

        assert_eq!(prepared.runtime.new_chat_route.connection_id, "anthropic");
        assert_eq!(prepared.runtime.new_chat_route.model, "claude-x");
        assert!(
            prepared
                .runtime
                .connections
                .iter()
                .find(|connection| connection.id == "anthropic")
                .expect("Anthropic connection")
                .enabled
        );
    }

    #[test]
    fn legacy_form_change_is_detected_even_when_it_round_trips_runtime() {
        let existing = default_config();
        let mut incoming = existing.clone();
        incoming.provider = LlmProvider::Anthropic;
        incoming.model = "claude-from-legacy-form".to_string();

        let prepared = prepare_config_for_persistence(incoming, &existing);

        assert_eq!(prepared.runtime.new_chat_route.connection_id, "anthropic");
        assert_eq!(
            prepared.runtime.new_chat_route.model,
            "claude-from-legacy-form"
        );
    }

    #[test]
    fn explicit_runtime_default_is_not_confused_with_an_omitted_legacy_payload() {
        let mut existing = default_config();
        existing
            .runtime
            .connections
            .push(crate::runtime_config::ProviderConnection {
                id: "custom".to_string(),
                display_name: "Custom".to_string(),
                provider: LlmProvider::OpenAiCompatible,
                enabled: true,
                base_url: "http://localhost:9000/v1".to_string(),
                api_key: String::new(),
                default_model: "custom-model".to_string(),
                discovery_mode: crate::runtime_config::DiscoveryMode::AutoAndManual,
                manual_models: Vec::new(),
            });
        let mut incoming = existing.clone();
        incoming.runtime = RuntimeConfig::default();

        let prepared = prepare_config_for_persistence(incoming, &existing);
        assert_eq!(prepared.runtime, RuntimeConfig::default());
        assert!(!prepared
            .runtime
            .connections
            .iter()
            .any(|connection| connection.id == "custom"));

        let payload = serde_json::to_value(default_config()).unwrap();
        assert!(decode_config_payload(payload).unwrap().1);
        let legacy_payload = serde_json::json!({
            "provider": "OpenRouter",
            "model": "legacy-model"
        });
        assert!(!decode_config_payload(legacy_payload).unwrap().1);
    }

    #[test]
    fn legacy_form_change_ignores_secret_placeholder_runtime_differences() {
        let mut existing = default_config();
        existing.runtime.connections[0].api_key = "stored-router-secret".to_string();
        let mut incoming = redact_config(existing.clone());
        incoming.provider = LlmProvider::Anthropic;
        incoming.model = "claude-redacted-form".to_string();

        let prepared = prepare_config_for_persistence(incoming, &existing);

        assert_eq!(prepared.runtime.new_chat_route.connection_id, "anthropic");
        assert_eq!(prepared.model, "claude-redacted-form");
        assert_eq!(
            prepared.runtime.connections[0].api_key,
            "stored-router-secret"
        );
    }

    #[test]
    fn selected_anthropic_and_local_legacy_migrations_are_valid() {
        for provider in [LlmProvider::Anthropic, LlmProvider::OpenAiCompatible] {
            let mut config = default_config();
            config.provider = provider.clone();
            config.model = "selected-model".to_string();
            config.runtime = RuntimeConfig::default();

            let normalized = normalize_config(config, false).expect("selected provider migrates");
            let selected_id = if provider == LlmProvider::Anthropic {
                "anthropic"
            } else {
                "local"
            };
            assert_eq!(normalized.runtime.new_chat_route.connection_id, selected_id);
            assert!(
                normalized
                    .runtime
                    .connections
                    .iter()
                    .find(|connection| connection.id == selected_id)
                    .expect("selected connection")
                    .enabled
            );
            normalized
                .runtime
                .validate()
                .expect("migrated runtime validates");
        }
    }

    #[test]
    fn runtime_placeholder_key_is_not_reused_after_origin_changes() {
        let mut existing = default_config();
        existing.openrouter_key = "old-legacy-secret".to_string();
        let existing_connection = existing
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection");
        existing_connection.api_key = "old-secret".to_string();

        let mut incoming = existing.clone();
        let connection = incoming
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection");
        connection.provider = LlmProvider::OpenAiCompatible;
        connection.base_url = "http://localhost:11434/v1".to_string();
        connection.api_key = SECRET_PLACEHOLDER.to_string();

        let merged = merge_config_secrets(incoming, existing);
        assert!(merged.openrouter_key.is_empty());
        assert!(merged
            .runtime
            .connections
            .iter()
            .find(|connection| connection.id == "openrouter")
            .expect("OpenRouter connection")
            .api_key
            .is_empty());
    }

    #[test]
    fn invalid_runtime_is_reported_instead_of_replaced_by_defaults() {
        let mut config = default_config();
        config.runtime.new_chat_route.connection_id = "missing".to_string();
        let error = normalize_config(config, true).expect_err("invalid runtime must propagate");
        assert!(error.contains("unknown connection 'missing'"));
    }

    #[test]
    fn codex_refresh_credential_keeps_connection_available_after_access_expiry() {
        let mut config = default_config();
        config.codex_access_token = "expired-access".to_string();
        config.codex_expires_at = 10;
        config.codex_refresh_token = "refresh".to_string();
        assert!(codex_credentials_can_connect(&config, 20));

        config.codex_refresh_token.clear();
        assert!(!codex_credentials_can_connect(&config, 20));
    }

    #[test]
    fn renderer_cannot_mix_selected_database_with_another_workspace() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-workspace-identity-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let selected = root.join("selected");
        let other = root.join("other");
        std::fs::create_dir_all(&selected).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let selected = std::fs::canonicalize(selected).unwrap();
        let selected_db = Arc::new(crate::db::DbManager::new(&selected).unwrap());
        let state = AppState {
            runtime: Arc::new(std::sync::Mutex::new(RuntimeState {
                selected_project: Some(SelectedProject {
                    db: selected_db,
                    path: selected.clone(),
                    generation: 1,
                }),
                next_generation: 1,
                ..RuntimeState::default()
            })),
            pending_tool_approvals: std::sync::Mutex::new(std::collections::HashMap::new()),
            config_coordinator: Arc::new(std::sync::Mutex::new(
                super::ConfigCoordinatorState::default(),
            )),
        };

        let operation = begin_project_operation(&state).unwrap();
        assert_eq!(operation.project().path, selected);
        drop(operation);
        let error = match begin_run(
            &state,
            "chat-a".to_string(),
            &std::fs::canonicalize(&other).unwrap(),
            1,
            "workspace-mismatch".to_string(),
            RunCancellation::new(),
        ) {
            Ok(_) => panic!("a second workspace must not share the selected database"),
            Err(error) => error,
        };
        assert!(error.contains("Workspace mismatch"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn project_skills_directory_cannot_escape_through_symlink() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "codemycode-skill-symlink-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(outside.join("skills")).unwrap();
        symlink(&outside, workspace.join(".codemycode")).unwrap();

        let error = skills_dir_for_workspace(workspace.to_str().unwrap())
            .expect_err("skills storage must reject a symlinked parent");
        assert!(error.contains("symlink"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_secret_persistence_fails_closed() {
        let error = persist_secret("provider_connection:test", "secret")
            .expect_err("non-macOS stub must not claim to store secrets");
        assert!(error.contains("refusing to persist"));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            runtime: Arc::new(Mutex::new(RuntimeState::default())),
            pending_tool_approvals: Mutex::new(HashMap::new()),
            config_coordinator: Arc::new(Mutex::new(ConfigCoordinatorState::default())),
        })
        .setup(|app| {
            let app_handle = app.handle().clone();
            llm::install_codex_refresh_persistor(Arc::new(move |update| {
                let app_handle = app_handle.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        persist_codex_credential_update(&app_handle, update)
                    })
                    .await
                    .map_err(|_| "Codex credential persistence failed.".to_string())?
                })
            }))
            .map_err(|error| {
                Box::new(std::io::Error::new(std::io::ErrorKind::Other, error))
                    as Box<dyn std::error::Error>
            })?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_config,
            save_config,
            start_codex_oauth_login,
            get_codex_auth_status,
            logout_codex,
            select_project,
            list_workspace_files,
            get_chats,
            create_chat,
            rename_chat,
            delete_chat,
            get_messages,
            get_chat_state,
            get_chat_runtime_settings,
            update_chat_runtime_settings,
            discover_connection_models,
            send_user_message,
            stop_agents,
            restore_chat_turn,
            list_turn_checkpoint_files,
            list_turn_checkpoint_file_changes,
            restore_checkpoint_file,
            fork_chat_at_turn,
            rewind_chat_before_turn,
            get_agent_activations,
            get_tool_calls,
            resolve_tool_approval,
            get_chat_tool_permission_rules,
            delete_chat_tool_permission_rule,
            get_durable_memories,
            save_durable_memory,
            delete_durable_memory,
            list_project_skills,
            save_project_skill,
            delete_project_skill
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
