mod db;
mod llm;
mod snapshot;
mod agent {
    pub mod engine;
    pub mod parser;
}

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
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
use llm::{LlmConfig, LlmProvider};

// Global App State
pub struct AppState {
    pub db: Mutex<Option<Arc<DbManager>>>,
    pub project_path: Mutex<Option<PathBuf>>,
    pub active_runs: Mutex<HashMap<String, RunCancellation>>,
    pub pending_tool_approvals: Mutex<HashMap<i64, oneshot::Sender<ToolApprovalDecision>>>,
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

#[derive(Deserialize)]
struct CodexTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    id_token: Option<String>,
}

const SECRET_PLACEHOLDER: &str = "__CODEMYCODE_SECRET_SAVED__";
const KEYCHAIN_SERVICE: &str = "CodeMyCode";

fn get_config_path(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);
    dir.join("config.json")
}

fn default_config() -> LlmConfig {
    LlmConfig {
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
    }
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
    config
}

fn merge_secret_field(incoming: String, existing: String) -> String {
    if incoming == SECRET_PLACEHOLDER {
        existing
    } else {
        incoming
    }
}

fn merge_config_secrets(mut incoming: LlmConfig, existing: LlmConfig) -> LlmConfig {
    incoming.openai_key = merge_secret_field(incoming.openai_key, existing.openai_key);
    incoming.openrouter_key = merge_secret_field(incoming.openrouter_key, existing.openrouter_key);
    incoming.gemini_key = merge_secret_field(incoming.gemini_key, existing.gemini_key);
    incoming.antigravity_key =
        merge_secret_field(incoming.antigravity_key, existing.antigravity_key);
    incoming.codex_access_token =
        merge_secret_field(incoming.codex_access_token, existing.codex_access_token);
    incoming.codex_refresh_token =
        merge_secret_field(incoming.codex_refresh_token, existing.codex_refresh_token);
    incoming
}

fn strip_config_secrets(mut config: LlmConfig) -> LlmConfig {
    config.openai_key.clear();
    config.openrouter_key.clear();
    config.gemini_key.clear();
    config.antigravity_key.clear();
    config.codex_access_token.clear();
    config.codex_refresh_token.clear();
    config
}

fn config_has_file_secrets(config: &LlmConfig) -> bool {
    !config.openai_key.is_empty()
        || !config.openrouter_key.is_empty()
        || !config.gemini_key.is_empty()
        || !config.antigravity_key.is_empty()
        || !config.codex_access_token.is_empty()
        || !config.codex_refresh_token.is_empty()
}

#[cfg(target_os = "macos")]
fn keychain_get(account: &str) -> Result<Option<String>, String> {
    let output = std::process::Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            account,
            "-w",
        ])
        .output()
        .map_err(|e| format!("Failed to read macOS Keychain: {}", e))?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&output.stdout)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        ));
    }
    Ok(None)
}

#[cfg(target_os = "macos")]
fn keychain_set(account: &str, value: &str) -> Result<(), String> {
    let status = std::process::Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            account,
            "-w",
            value,
        ])
        .status()
        .map_err(|e| format!("Failed to write macOS Keychain: {}", e))?;
    if status.success() {
        Ok(())
    } else {
        Err("macOS Keychain rejected the secret write.".to_string())
    }
}

#[cfg(target_os = "macos")]
fn keychain_delete(account: &str) -> Result<(), String> {
    let _ = std::process::Command::new("/usr/bin/security")
        .args([
            "delete-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            account,
        ])
        .status()
        .map_err(|e| format!("Failed to delete macOS Keychain item: {}", e))?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn keychain_get(_account: &str) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
fn keychain_set(_account: &str, _value: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn keychain_delete(_account: &str) -> Result<(), String> {
    Ok(())
}

fn persist_secret(account: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        keychain_delete(account)
    } else {
        keychain_set(account, value)
    }
}

fn persist_config_secrets(config: &LlmConfig) -> Result<(), String> {
    persist_secret("openai_key", &config.openai_key)?;
    persist_secret("openrouter_key", &config.openrouter_key)?;
    persist_secret("gemini_key", &config.gemini_key)?;
    persist_secret("antigravity_key", &config.antigravity_key)?;
    persist_secret("codex_access_token", &config.codex_access_token)?;
    persist_secret("codex_refresh_token", &config.codex_refresh_token)?;
    Ok(())
}

fn hydrate_config_secrets(config: &mut LlmConfig) -> Result<(), String> {
    if let Some(secret) = keychain_get("openai_key")? {
        config.openai_key = secret;
    }
    if let Some(secret) = keychain_get("openrouter_key")? {
        config.openrouter_key = secret;
    }
    if let Some(secret) = keychain_get("gemini_key")? {
        config.gemini_key = secret;
    }
    if let Some(secret) = keychain_get("antigravity_key")? {
        config.antigravity_key = secret;
    }
    if let Some(secret) = keychain_get("codex_access_token")? {
        config.codex_access_token = secret;
    }
    if let Some(secret) = keychain_get("codex_refresh_token")? {
        config.codex_refresh_token = secret;
    }
    Ok(())
}

#[cfg(unix)]
fn restrict_config_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(path, permissions)
        .map_err(|e| format!("Failed to restrict config file permissions: {}", e))
}

#[cfg(not(unix))]
fn restrict_config_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn read_config(app: &AppHandle) -> Result<LlmConfig, String> {
    let path = get_config_path(app);
    if path.exists() {
        let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut config: LlmConfig = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        if matches!(config.provider, LlmProvider::Antigravity) {
            config.provider = LlmProvider::OpenRouter;
            config.model = "google/gemini-2.5-flash".to_string();
        }
        if config_has_file_secrets(&config) {
            persist_config_secrets(&config)?;
            write_config(app, &config)?;
            config = strip_config_secrets(config);
        }
        hydrate_config_secrets(&mut config)?;
        Ok(config)
    } else {
        let mut config = default_config();
        hydrate_config_secrets(&mut config)?;
        Ok(config)
    }
}

fn write_config(app: &AppHandle, config: &LlmConfig) -> Result<(), String> {
    let path = get_config_path(app);
    let safe_config = strip_config_secrets(config.clone());
    let content = serde_json::to_string_pretty(&safe_config).map_err(|e| e.to_string())?;
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    restrict_config_permissions(&path)?;
    Ok(())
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
            return Err(format!("ChatGPT OAuth error: {}", error));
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
        let err_text = response.text().await.unwrap_or_default();
        return Err(format!("ChatGPT OAuth token exchange failed: {}", err_text));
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

        if path.is_dir() {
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
    let root = PathBuf::from(workspace_path);
    if !root.exists() || !root.is_dir() {
        return Err("Workspace path is not a valid directory.".to_string());
    }
    Ok(root.join(".codemycode").join("skills"))
}

#[tauri::command]
fn load_config(app: AppHandle) -> Result<LlmConfig, String> {
    read_config(&app).map(redact_config)
}

#[tauri::command]
fn save_config(app: AppHandle, config: LlmConfig) -> Result<LlmConfig, String> {
    let existing = read_config(&app).unwrap_or_else(|_| default_config());
    let config = merge_config_secrets(config, existing);
    persist_config_secrets(&config)?;
    write_config(&app, &config)?;
    Ok(redact_config(config))
}

#[tauri::command]
async fn start_codex_oauth_login(app: AppHandle) -> Result<LlmConfig, String> {
    let verifier = random_urlsafe(64)?;
    let state = random_urlsafe(32)?;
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
        url_encode(&state),
    );

    app.opener()
        .open_url(auth_url, None::<&str>)
        .map_err(|e| format!("Failed to open ChatGPT OAuth page: {}", e))?;

    let code = wait_for_codex_callback(listener, state).await?;
    let token = exchange_codex_code(&code, &verifier).await?;
    let mut config = read_config(&app)?;
    config.provider = LlmProvider::CodexOAuth;
    config.model = "gpt-5.3-codex".to_string();
    config.codex_access_token = token.access_token;
    if let Some(refresh_token) = token.refresh_token {
        config.codex_refresh_token = refresh_token;
    }
    let expires_in = token.expires_in.unwrap_or(3600);
    config.codex_expires_at = current_unix_ts().saturating_add(expires_in);
    config.codex_account_id = account_id_from_id_token(token.id_token.as_deref());
    persist_config_secrets(&config)?;
    write_config(&app, &config)?;
    Ok(redact_config(config))
}

#[tauri::command]
fn get_codex_auth_status(app: AppHandle) -> Result<CodexAuthStatus, String> {
    let config = read_config(&app)?;
    Ok(CodexAuthStatus {
        connected: !config.codex_access_token.is_empty()
            && config.codex_expires_at > current_unix_ts(),
        expires_at: config.codex_expires_at,
        account_id: config.codex_account_id,
    })
}

#[tauri::command]
fn logout_codex(app: AppHandle) -> Result<LlmConfig, String> {
    let mut config = read_config(&app)?;
    config.codex_access_token.clear();
    config.codex_refresh_token.clear();
    config.codex_expires_at = 0;
    config.codex_account_id.clear();
    if matches!(config.provider, LlmProvider::CodexOAuth) {
        config.provider = LlmProvider::OpenRouter;
        config.model = "google/gemini-2.5-flash".to_string();
    }
    persist_config_secrets(&config)?;
    write_config(&app, &config)?;
    Ok(redact_config(config))
}

#[tauri::command]
fn select_project(
    app: AppHandle,
    state: State<'_, AppState>,
    project_path: String,
) -> Result<Vec<db::ChatSession>, String> {
    let path = Path::new(&project_path);
    if !path.exists() || !path.is_dir() {
        return Err("The selected path is not a valid directory.".to_string());
    }

    let db_manager = DbManager::new(path).map_err(|e| format!("Failed to init SQLite: {}", e))?;
    let db_arc = Arc::new(db_manager);
    db_arc
        .ensure_default_chat()
        .map_err(|e| format!("Failed to create default chat: {}", e))?;

    // Store connection in global state
    let mut db_guard = state.db.lock().unwrap();
    *db_guard = Some(Arc::clone(&db_arc));
    let mut path_guard = state.project_path.lock().unwrap();
    *path_guard = Some(path.to_path_buf());
    drop(path_guard);
    drop(db_guard);

    let mut config = read_config(&app)?;
    if config.last_workspace_path != project_path {
        config.last_workspace_path = project_path;
        write_config(&app, &config)?;
    }

    // Return current chats
    let chats = db_arc.get_chats().map_err(|e| e.to_string())?;
    Ok(chats)
}

#[tauri::command]
fn list_workspace_files(workspace_path: String) -> Result<Vec<WorkspaceFileEntry>, String> {
    let root = PathBuf::from(workspace_path);
    if !root.exists() || !root.is_dir() {
        return Err("Workspace path is not a valid directory.".to_string());
    }

    let mut entries = Vec::new();
    collect_workspace_entries(&root, &root, 0, 3, &mut entries)?;
    Ok(entries)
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
fn get_chats(state: State<'_, AppState>) -> Result<Vec<db::ChatSession>, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    let chats = db.get_chats().map_err(|e| e.to_string())?;
    Ok(chats)
}

#[tauri::command]
fn create_chat(state: State<'_, AppState>, id: String, title: String) -> Result<(), String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    db.create_chat(&id, &title).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn rename_chat(state: State<'_, AppState>, id: String, title: String) -> Result<(), String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err("Chat title cannot be empty.".to_string());
    }
    db.rename_chat(&id, trimmed).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn delete_chat(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    db.delete_chat(&id).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_messages(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<Vec<db::ChatMessage>, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    let msgs = db.get_messages(&chat_id).map_err(|e| e.to_string())?;
    Ok(msgs)
}

#[tauri::command]
fn get_chat_state(state: State<'_, AppState>, chat_id: String) -> Result<db::ChatState, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    db.get_chat_state(&chat_id).map_err(|e| e.to_string())
}

#[tauri::command]
async fn send_user_message(
    app: AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
    workspace_path: String,
    user_input: String,
    config: LlmConfig,
    caveman_mode: bool,
    history_mode: String,
) -> Result<db::ChatState, String> {
    let cancellation = RunCancellation::new();
    {
        let mut active_runs = state.active_runs.lock().unwrap();
        if active_runs.contains_key(&chat_id) {
            return Err("An agent run is already active for this chat.".to_string());
        }
        active_runs.insert(chat_id.clone(), cancellation.clone());
    }

    let result = async {
    // 1. Get database manager
    let db = {
        let db_guard = state.db.lock().unwrap();
        db_guard
            .as_ref()
            .ok_or("No active project database found.")?
            .clone()
    };
    let config = merge_config_secrets(config, read_config(&app).unwrap_or_else(|_| default_config()));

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
        .create_turn(&chat_id, &user_input, &history_mode)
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
        chat_id: chat_id.clone(),
        turn_id: turn.id,
        workspace_path,
        agents_dir,
        llm_config: config,
        db: Arc::clone(&db),
        caveman_mode,
        history,
        cancellation,
        agent_states,
        agents_meta,
    });

    // 5. Trigger CEO cascading task execution in background
    let ceo_res = match run_agent_task(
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
    db.complete_turn(turn.id, &ceo_res, after_checkpoint_id.as_deref())
        .map_err(|e| e.to_string())?;

    db.get_chat_state(&chat_id).map_err(|e| e.to_string())
    }
    .await;

    state.active_runs.lock().unwrap().remove(&chat_id);
    result
}

#[tauri::command]
fn stop_agents(state: State<'_, AppState>, chat_id: String) -> Result<bool, String> {
    let cancel_token = {
        let active_runs = state.active_runs.lock().unwrap();
        active_runs.get(&chat_id).cloned()
    };

    if let Some(cancel_token) = cancel_token {
        cancel_token.cancel();
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tauri::command]
fn restore_chat_turn(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
) -> Result<db::ChatState, String> {
    let db = {
        let db_guard = state.db.lock().unwrap();
        db_guard.as_ref().ok_or("No project selected.")?.clone()
    };
    let workspace_path = {
        let path_guard = state.project_path.lock().unwrap();
        path_guard.as_ref().ok_or("No project selected.")?.clone()
    };

    if let Some(checkpoint) = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?
    {
        snapshot::restore_checkpoint(&workspace_path, Path::new(&checkpoint.path))?;
    }
    db.restore_turn_pointer(&chat_id, turn_id)
        .map_err(|e| e.to_string())?;
    db.get_chat_state(&chat_id).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_turn_checkpoint_files(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
) -> Result<Vec<snapshot::SnapshotFile>, String> {
    let db = {
        let db_guard = state.db.lock().unwrap();
        db_guard.as_ref().ok_or("No project selected.")?.clone()
    };
    let workspace_path = {
        let path_guard = state.project_path.lock().unwrap();
        path_guard.as_ref().ok_or("No project selected.")?.clone()
    };
    let checkpoint = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Selected turn does not have an after checkpoint.".to_string())?;
    if checkpoint.chat_id != chat_id {
        return Err("Checkpoint does not belong to the selected chat.".to_string());
    }
    snapshot::list_checkpoint_files(&workspace_path, Path::new(&checkpoint.path))
}

#[tauri::command]
fn list_turn_checkpoint_file_changes(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
) -> Result<Vec<CheckpointFileChange>, String> {
    let db = {
        let db_guard = state.db.lock().unwrap();
        db_guard.as_ref().ok_or("No project selected.")?.clone()
    };
    let workspace_path = {
        let path_guard = state.project_path.lock().unwrap();
        path_guard.as_ref().ok_or("No project selected.")?.clone()
    };
    let before = db
        .checkpoint_before_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    let after = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    for checkpoint in [before.as_ref(), after.as_ref()].into_iter().flatten() {
        if checkpoint.chat_id != chat_id {
            return Err("Checkpoint does not belong to the selected chat.".to_string());
        }
    }
    if before.is_none() && after.is_none() {
        return Err("Selected turn does not have checkpoints.".to_string());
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

    Ok(files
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
        .collect())
}

#[tauri::command]
fn restore_checkpoint_file(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
    relative_path: String,
    checkpoint_kind: String,
) -> Result<(), String> {
    let db = {
        let db_guard = state.db.lock().unwrap();
        db_guard.as_ref().ok_or("No project selected.")?.clone()
    };
    let workspace_path = {
        let path_guard = state.project_path.lock().unwrap();
        path_guard.as_ref().ok_or("No project selected.")?.clone()
    };
    let before = db
        .checkpoint_before_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    let after = db
        .checkpoint_after_for_turn(turn_id)
        .map_err(|e| e.to_string())?;
    for checkpoint in [before.as_ref(), after.as_ref()].into_iter().flatten() {
        if checkpoint.chat_id != chat_id {
            return Err("Checkpoint does not belong to the selected chat.".to_string());
        }
    }

    let selected = match checkpoint_kind.as_str() {
        "before" => before.as_ref(),
        "after" => after.as_ref(),
        _ => return Err("checkpoint_kind must be before or after.".to_string()),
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
            return snapshot::restore_checkpoint_file(
                &workspace_path,
                Path::new(&checkpoint.path),
                &relative_path,
            );
        }
    }

    if let Some(checkpoint) = opposite {
        let opposite_files =
            snapshot::list_checkpoint_files(&workspace_path, Path::new(&checkpoint.path))?;
        if opposite_files
            .iter()
            .any(|file| file.relative_path == relative_path)
        {
            return snapshot::delete_workspace_file(&workspace_path, &relative_path);
        }
    }

    Err(format!(
        "File is not present in the checkpoint comparison: {}",
        relative_path
    ))
}

#[tauri::command]
fn fork_chat_at_turn(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
) -> Result<db::ChatState, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    db.fork_at_turn(&chat_id, turn_id)
        .map_err(|e| e.to_string())?;
    db.get_chat_state(&chat_id).map_err(|e| e.to_string())
}

#[tauri::command]
fn rewind_chat_before_turn(
    state: State<'_, AppState>,
    chat_id: String,
    turn_id: i64,
) -> Result<db::ChatState, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No project selected.")?;
    db.rewind_before_turn(&chat_id, turn_id)
        .map_err(|e| e.to_string())?;
    db.get_chat_state(&chat_id).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_agent_activations(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<Vec<db::AgentActivation>, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No active project database.")?;
    let activations = db.get_activations(&chat_id).map_err(|e| e.to_string())?;
    Ok(activations)
}

#[tauri::command]
fn get_tool_calls(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<Vec<db::ToolCallRecord>, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No active project database.")?;
    db.get_tool_calls(&chat_id).map_err(|e| e.to_string())
}

#[tauri::command]
fn resolve_tool_approval(
    state: State<'_, AppState>,
    tool_call_id: i64,
    approved: bool,
    remember: bool,
    scope: String,
) -> Result<bool, String> {
    let sender = state
        .pending_tool_approvals
        .lock()
        .unwrap()
        .remove(&tool_call_id);

    if let Some(sender) = sender {
        let _ = sender.send(ToolApprovalDecision {
            approved,
            remember,
            scope,
        });
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tauri::command]
fn get_tool_permission_rules(
    state: State<'_, AppState>,
) -> Result<Vec<db::ToolPermissionRule>, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No active project database.")?;
    db.get_tool_permission_rules().map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_tool_permission_rule(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No active project database.")?;
    db.delete_tool_permission_rule(id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_durable_memories(state: State<'_, AppState>) -> Result<Vec<db::DurableMemory>, String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No active project database.")?;
    db.get_durable_memories().map_err(|e| e.to_string())
}

#[tauri::command]
fn save_durable_memory(
    state: State<'_, AppState>,
    id: Option<i64>,
    agent_id: String,
    key: String,
    observation: String,
) -> Result<(), String> {
    let agent_id = agent_id.trim();
    let key = key.trim();
    let observation = observation.trim();
    if agent_id.is_empty() || key.is_empty() || observation.is_empty() {
        return Err("Memory agent, key, and observation are required.".to_string());
    }

    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No active project database.")?;
    if let Some(id) = id {
        db.update_durable_memory(id, agent_id, key, observation)
            .map_err(|e| e.to_string())
    } else {
        db.add_durable_memory(agent_id, key, observation)
            .map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn delete_durable_memory(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let db_guard = state.db.lock().unwrap();
    let db = db_guard.as_ref().ok_or("No active project database.")?;
    db.delete_durable_memory(id).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_project_skills(workspace_path: String) -> Result<Vec<ProjectSkill>, String> {
    let skills_dir = skills_dir_for_workspace(&workspace_path)?;
    if !skills_dir.exists() {
        return Ok(Vec::new());
    }

    let mut skills = Vec::new();
    for entry in std::fs::read_dir(&skills_dir)
        .map_err(|e| format!("Failed to read skills directory: {}", e))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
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
    Ok(skills)
}

#[tauri::command]
fn save_project_skill(workspace_path: String, name: String, content: String) -> Result<(), String> {
    let name = safe_project_skill_name(&name)?;
    let skills_dir = skills_dir_for_workspace(&workspace_path)?;
    std::fs::create_dir_all(&skills_dir)
        .map_err(|e| format!("Failed to create skills directory: {}", e))?;
    std::fs::write(skills_dir.join(format!("{}.md", name)), content)
        .map_err(|e| format!("Failed to write skill: {}", e))
}

#[tauri::command]
fn delete_project_skill(workspace_path: String, name: String) -> Result<(), String> {
    let name = safe_project_skill_name(&name)?;
    let skills_dir = skills_dir_for_workspace(&workspace_path)?;
    let path = skills_dir.join(format!("{}.md", name));
    if path.exists() {
        std::fs::remove_file(path).map_err(|e| format!("Failed to delete skill: {}", e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        config_has_file_secrets, default_config, merge_config_secrets, redact_config,
        strip_config_secrets, SECRET_PLACEHOLDER,
    };

    #[test]
    fn config_redaction_hides_all_secret_fields() {
        let mut config = default_config();
        config.openai_key = "openai-secret".to_string();
        config.openrouter_key = "openrouter-secret".to_string();
        config.gemini_key = "gemini-secret".to_string();
        config.codex_access_token = "access-secret".to_string();
        config.codex_refresh_token = "refresh-secret".to_string();

        let redacted = redact_config(config);

        assert_eq!(redacted.openai_key, SECRET_PLACEHOLDER);
        assert_eq!(redacted.openrouter_key, SECRET_PLACEHOLDER);
        assert_eq!(redacted.gemini_key, SECRET_PLACEHOLDER);
        assert_eq!(redacted.codex_access_token, SECRET_PLACEHOLDER);
        assert_eq!(redacted.codex_refresh_token, SECRET_PLACEHOLDER);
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
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            db: Mutex::new(None),
            project_path: Mutex::new(None),
            active_runs: Mutex::new(HashMap::new()),
            pending_tool_approvals: Mutex::new(HashMap::new()),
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
            get_tool_permission_rules,
            delete_tool_permission_rule,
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
