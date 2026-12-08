use crate::db::ChatMessage;
use crate::runtime_config::{
    normalize_base_url, validate_connection_endpoint, validate_provider_base_url, DiscoveryMode,
    ModelRoute, ProviderConnection, ResolvedAgentProfile, RuntimeConfig,
};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Url;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::{self, Display, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

const SECRET_PLACEHOLDER: &str = "__CODEMYCODE_SECRET_SAVED__";
const MODEL_DISCOVERY_TIMEOUT_SECONDS: u64 = 15;
const MODEL_DISCOVERY_MAX_PAGES: usize = 3;
const MODEL_DISCOVERY_MAX_MODELS: usize = 500;
const MODEL_DISCOVERY_MAX_BODY_BYTES: usize = 1_048_576;
const MODEL_DISCOVERY_MAX_ID_BYTES: usize = 256;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum LlmProvider {
    OpenAi,
    OpenRouter,
    Gemini,
    Antigravity,
    CodexOAuth,
    Anthropic,
    OpenAiCompatible,
}

impl Default for LlmProvider {
    fn default() -> Self {
        Self::OpenRouter
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct LlmConfig {
    #[serde(default)]
    pub config_revision: u64,
    #[serde(default)]
    pub secret_namespace: String,
    #[serde(default)]
    pub provider: LlmProvider,
    #[serde(default)]
    pub openai_key: String,
    #[serde(default)]
    pub openrouter_key: String,
    #[serde(default)]
    pub gemini_key: String,
    #[serde(default)]
    pub antigravity_key: String,
    #[serde(default)]
    pub codex_access_token: String,
    #[serde(default)]
    pub codex_refresh_token: String,
    #[serde(default)]
    pub codex_expires_at: i64,
    #[serde(default)]
    pub codex_account_id: String,
    #[serde(default)]
    pub last_workspace_path: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_ui_language")]
    pub ui_language: String,
    #[serde(default)]
    pub runtime: RuntimeConfig,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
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
        }
    }
}

impl fmt::Debug for LlmConfig {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LlmConfig")
            .field("config_revision", &self.config_revision)
            .field("secret_namespace", &self.secret_namespace)
            .field("provider", &self.provider)
            .field(
                "openai_key",
                &(!self.openai_key.is_empty()).then_some("<redacted>"),
            )
            .field(
                "openrouter_key",
                &(!self.openrouter_key.is_empty()).then_some("<redacted>"),
            )
            .field(
                "gemini_key",
                &(!self.gemini_key.is_empty()).then_some("<redacted>"),
            )
            .field(
                "antigravity_key",
                &(!self.antigravity_key.is_empty()).then_some("<redacted>"),
            )
            .field(
                "codex_access_token",
                &(!self.codex_access_token.is_empty()).then_some("<redacted>"),
            )
            .field(
                "codex_refresh_token",
                &(!self.codex_refresh_token.is_empty()).then_some("<redacted>"),
            )
            .field("codex_expires_at", &self.codex_expires_at)
            .field("codex_account_id", &self.codex_account_id)
            .field("last_workspace_path", &self.last_workspace_path)
            .field("model", &self.model)
            .field("ui_language", &self.ui_language)
            .field("runtime", &self.runtime)
            .finish()
    }
}

fn default_model() -> String {
    "google/gemini-2.5-flash".to_string()
}

fn default_ui_language() -> String {
    "es".to_string()
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedLlmConfig {
    pub provider: LlmProvider,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub codex_access_token: String,
    pub codex_refresh_token: String,
    pub codex_expires_at: i64,
    pub codex_account_id: String,
    pub config_revision: u64,
    pub secret_namespace: String,
    pub max_output_tokens: u32,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedLlmRoute {
    pub connection_id: String,
    pub config: ResolvedLlmConfig,
}

// Codex refreshes are host-owned credential transactions. The callback is installed by the
// Tauri host during setup and must commit the rotated credential before the refreshed access
// token is returned to an inference request. This type intentionally has no Debug impl.
pub(crate) struct CodexCredentialUpdate {
    pub expected_config_revision: u64,
    pub secret_namespace: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: i64,
    pub account_id: String,
}

type CodexRefreshPersistor = Arc<dyn Fn(CodexCredentialUpdate) -> CodexRefreshFuture + Send + Sync>;
type CodexRefreshFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

#[derive(Clone)]
struct CachedCodexToken {
    access_token: String,
    source_refresh_token: String,
    expires_at: i64,
    source_config_revision: u64,
}

static CODEX_REFRESH_PERSISTOR: OnceLock<CodexRefreshPersistor> = OnceLock::new();
static CODEX_REFRESH_GATES: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>> =
    OnceLock::new();
static CODEX_REFRESH_CACHE: OnceLock<Mutex<HashMap<String, CachedCodexToken>>> = OnceLock::new();

pub(crate) fn install_codex_refresh_persistor(
    persistor: CodexRefreshPersistor,
) -> Result<(), String> {
    CODEX_REFRESH_PERSISTOR
        .set(persistor)
        .map_err(|_| "Codex credential persistence was initialized more than once.".to_string())
}

pub(crate) fn invalidate_codex_refresh_cache() {
    if let Some(cache) = CODEX_REFRESH_CACHE.get() {
        cache.lock().unwrap().clear();
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ModelSource {
    Remote,
    Manual,
    Current,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogEntry {
    pub id: String,
    pub display_name: Option<String>,
    pub source: ModelSource,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalog {
    pub connection_id: String,
    pub entries: Vec<ModelCatalogEntry>,
    pub warning: Option<String>,
    pub error_code: Option<ModelCatalogErrorCode>,
    pub automatic_supported: bool,
    pub truncated: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelCatalogErrorCode {
    RemoteUnavailable,
    DiscoveryProtocolError,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ModelDiscoveryRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

impl Serialize for ModelDiscoveryRequest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("ModelDiscoveryRequest", 3)?;
        state.serialize_field("method", &self.method)?;
        state.serialize_field("url", &self.url)?;
        let headers = self
            .headers
            .iter()
            .map(|(name, _)| (name, "<redacted>"))
            .collect::<Vec<_>>();
        state.serialize_field("headers", &headers)?;
        state.end()
    }
}

impl fmt::Debug for ModelDiscoveryRequest {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelDiscoveryRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| (name, "<redacted>"))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[derive(Debug)]
struct DiscoveryPage {
    entries: Vec<ModelCatalogEntry>,
    next: Option<String>,
}

#[derive(Debug)]
struct RemoteCatalog {
    entries: Vec<ModelCatalogEntry>,
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmErrorCategory {
    Configuration,
    Transport,
    Http,
    Parse,
    Schema,
    Provider,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmError {
    pub category: LlmErrorCategory,
    pub status: Option<u16>,
    pub retryable: bool,
    pub message: String,
}

impl LlmError {
    fn configuration(message: impl Into<String>) -> Self {
        Self {
            category: LlmErrorCategory::Configuration,
            status: None,
            retryable: false,
            message: message.into(),
        }
    }

    fn transport(message: impl Into<String>) -> Self {
        Self {
            category: LlmErrorCategory::Transport,
            status: None,
            retryable: true,
            message: message.into(),
        }
    }

    fn http(status: u16) -> Self {
        Self {
            category: LlmErrorCategory::Http,
            status: Some(status),
            retryable: is_retryable_status(status),
            message: format!("LLM provider returned HTTP status {}", status),
        }
    }

    fn parse(message: impl Into<String>) -> Self {
        Self {
            category: LlmErrorCategory::Parse,
            status: None,
            retryable: false,
            message: message.into(),
        }
    }

    fn schema(message: impl Into<String>) -> Self {
        Self {
            category: LlmErrorCategory::Schema,
            status: None,
            retryable: false,
            message: message.into(),
        }
    }

    fn provider(message: impl Into<String>) -> Self {
        Self {
            category: LlmErrorCategory::Provider,
            status: None,
            retryable: false,
            message: message.into(),
        }
    }
}

impl Display for LlmError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        if let Some(status) = self.status {
            write!(formatter, "{} (HTTP {})", self.message, status)
        } else {
            formatter.write_str(&self.message)
        }
    }
}

impl std::error::Error for LlmError {}

pub fn model_discovery_request_plan(
    connection: &ProviderConnection,
    api_key: &str,
) -> Result<Option<ModelDiscoveryRequest>, LlmError> {
    let mut connection = connection.clone();
    connection.normalize().map_err(LlmError::configuration)?;
    validate_connection_endpoint(&connection).map_err(LlmError::configuration)?;
    if !automatic_discovery_supported(&connection.provider) {
        return Ok(None);
    }

    let mut headers = Vec::new();
    let url = match connection.provider {
        LlmProvider::OpenAi => {
            add_bearer_header(&mut headers, api_key);
            format!(
                "{}/models",
                provider_api_root(&connection, "https://api.openai.com/v1")?
            )
        }
        LlmProvider::OpenRouter => {
            add_bearer_header(&mut headers, api_key);
            headers.push((
                "HTTP-Referer".to_string(),
                "http://localhost:1420".to_string(),
            ));
            headers.push(("X-Title".to_string(), "CodeMyCode".to_string()));
            format!(
                "{}/models",
                provider_api_root(&connection, "https://openrouter.ai/api/v1")?
            )
        }
        LlmProvider::Anthropic => {
            if !api_key.trim().is_empty() {
                headers.push(("x-api-key".to_string(), api_key.trim().to_string()));
            }
            headers.push(("anthropic-version".to_string(), "2023-06-01".to_string()));
            format!(
                "{}/models",
                provider_api_root(&connection, "https://api.anthropic.com/v1")?
            )
        }
        LlmProvider::Gemini => {
            let url = Url::parse("https://generativelanguage.googleapis.com/v1beta/models")
                .map_err(|_| LlmError::configuration("Gemini discovery URL is invalid"))?;
            if !api_key.trim().is_empty() {
                headers.push(("x-goog-api-key".to_string(), api_key.trim().to_string()));
            }
            url.to_string()
        }
        LlmProvider::OpenAiCompatible => {
            add_bearer_header(&mut headers, api_key);
            format!("{}/models", connection.base_url.trim_end_matches('/'))
        }
        LlmProvider::CodexOAuth | LlmProvider::Antigravity => return Ok(None),
    };

    Ok(Some(ModelDiscoveryRequest {
        method: "GET".to_string(),
        url,
        headers,
    }))
}

#[allow(dead_code)]
pub async fn discover_connection_models(
    connection: &ProviderConnection,
    api_key: &str,
    current: Option<&ModelRoute>,
) -> Result<ModelCatalog, LlmError> {
    let current_routes = current.into_iter().cloned().collect::<Vec<_>>();
    discover_connection_models_for_routes(connection, api_key, &current_routes).await
}

pub async fn discover_connection_models_for_routes(
    connection: &ProviderConnection,
    api_key: &str,
    current_routes: &[ModelRoute],
) -> Result<ModelCatalog, LlmError> {
    let mut connection = connection.clone();
    connection.normalize().map_err(LlmError::configuration)?;
    validate_connection_endpoint(&connection).map_err(LlmError::configuration)?;

    let automatic_supported = automatic_discovery_supported(&connection.provider);
    let include_remote = connection.enabled
        && automatic_supported
        && matches!(
            connection.discovery_mode,
            DiscoveryMode::Auto | DiscoveryMode::AutoAndManual
        );
    let remote = if include_remote {
        if api_key.trim().is_empty()
            && matches!(
                connection.provider,
                LlmProvider::OpenAi
                    | LlmProvider::OpenRouter
                    | LlmProvider::Anthropic
                    | LlmProvider::Gemini
            )
        {
            Some(Err(LlmError::configuration(
                "remote model discovery needs a saved provider credential",
            )))
        } else {
            Some(fetch_remote_catalog(&connection, api_key).await)
        }
    } else {
        None
    };

    Ok(assemble_model_catalog_for_routes(
        &connection,
        current_routes,
        remote,
    ))
}

#[allow(dead_code)]
fn assemble_model_catalog(
    connection: &ProviderConnection,
    current: Option<&ModelRoute>,
    remote: Option<Result<RemoteCatalog, LlmError>>,
) -> ModelCatalog {
    let current_routes = current.into_iter().cloned().collect::<Vec<_>>();
    assemble_model_catalog_for_routes(connection, &current_routes, remote)
}

fn assemble_model_catalog_for_routes(
    connection: &ProviderConnection,
    current_routes: &[ModelRoute],
    remote: Option<Result<RemoteCatalog, LlmError>>,
) -> ModelCatalog {
    let automatic_supported = automatic_discovery_supported(&connection.provider);
    // Manual entries are a user-owned catalog and remain useful even when automatic discovery
    // is disabled, unsupported, or unavailable.
    let include_manual = true;
    let mut entries = Vec::new();
    let truncated = remote.as_ref().is_some_and(|result| {
        result
            .as_ref()
            .map(|catalog| catalog.truncated)
            .unwrap_or(false)
    });
    let warning = remote.as_ref().and_then(|result| match result {
        Ok(catalog) if catalog.truncated => Some(discovery_truncated_warning()),
        Ok(_) => None,
        Err(error) => Some(discovery_warning(error)),
    });
    let error_code = remote.as_ref().and_then(|result| match result {
        Ok(_) => None,
        Err(error) if error.message.starts_with("DiscoveryProtocolError:") => {
            Some(ModelCatalogErrorCode::DiscoveryProtocolError)
        }
        Err(_) => Some(ModelCatalogErrorCode::RemoteUnavailable),
    });

    // User-owned selections must win deduplication and may never be displaced by a large
    // provider response. The remote fetch has its own independent safety cap.
    for current in current_routes
        .iter()
        .filter(|route| route.connection_id == connection.id)
    {
        if validate_model_id_for_discovery(&current.model).is_ok() {
            entries.push(ModelCatalogEntry {
                id: current.model.trim().to_string(),
                display_name: None,
                source: ModelSource::Current,
            });
        }
    }
    if let Some(default_model) = nonempty_model_id(&connection.default_model) {
        entries.push(ModelCatalogEntry {
            id: default_model,
            display_name: None,
            source: ModelSource::Current,
        });
    }
    if include_manual {
        entries.extend(connection.manual_models.iter().map(|id| ModelCatalogEntry {
            id: id.clone(),
            display_name: None,
            source: ModelSource::Manual,
        }));
    }
    if let Some(Ok(remote_catalog)) = remote {
        entries.extend(remote_catalog.entries);
    }

    let entries = deduplicate_catalog_entries(entries);
    let warning = warning.or_else(|| truncated.then(discovery_truncated_warning));

    ModelCatalog {
        connection_id: connection.id.clone(),
        entries,
        warning,
        error_code,
        automatic_supported,
        truncated,
    }
}

fn nonempty_model_id(model: &str) -> Option<String> {
    let model = model.trim();
    (validate_model_id_for_discovery(model).is_ok()).then(|| model.to_string())
}

#[allow(dead_code)]
pub fn parse_openai_model_catalog(body: &str) -> Result<Vec<ModelCatalogEntry>, String> {
    parse_openai_page(body).map(|page| page.entries)
}

#[allow(dead_code)]
pub fn parse_openrouter_model_catalog(body: &str) -> Result<Vec<ModelCatalogEntry>, String> {
    parse_openai_model_catalog(body)
}

#[allow(dead_code)]
pub fn parse_local_model_catalog(body: &str) -> Result<Vec<ModelCatalogEntry>, String> {
    parse_openai_model_catalog(body)
}

#[allow(dead_code)]
pub fn parse_anthropic_model_catalog(body: &str) -> Result<Vec<ModelCatalogEntry>, String> {
    parse_anthropic_page(body).map(|page| page.entries)
}

#[allow(dead_code)]
pub fn parse_gemini_model_catalog(body: &str) -> Result<Vec<ModelCatalogEntry>, String> {
    parse_gemini_page(body).map(|page| page.entries)
}

async fn fetch_remote_catalog(
    connection: &ProviderConnection,
    api_key: &str,
) -> Result<RemoteCatalog, LlmError> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(
            MODEL_DISCOVERY_TIMEOUT_SECONDS,
        ))
        .build()
        .map_err(|_| LlmError::configuration("failed to initialize model discovery client"))?;

    let mut cursor = None;
    let mut all_entries = Vec::new();
    let mut truncated = false;
    for page_index in 0..MODEL_DISCOVERY_MAX_PAGES {
        let request = discovery_request_for_page(connection, api_key, cursor.as_deref())?
            .ok_or_else(|| LlmError::configuration("model discovery is not supported"))?;
        let mut builder = client.get(&request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| transport_error(error, "model discovery request failed"))?;
        if !response.status().is_success() {
            return Err(LlmError::http(response.status().as_u16()));
        }
        let body = bounded_response_body(response).await?;
        let page = parse_discovery_page(&connection.provider, &body)?;
        all_entries.extend(page.entries);
        if all_entries.len() > MODEL_DISCOVERY_MAX_MODELS {
            all_entries.truncate(MODEL_DISCOVERY_MAX_MODELS);
            truncated = true;
            break;
        }
        if all_entries.len() == MODEL_DISCOVERY_MAX_MODELS && page.next.is_some() {
            truncated = true;
            break;
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
        if page_index + 1 >= MODEL_DISCOVERY_MAX_PAGES {
            truncated = true;
            break;
        }
    }
    Ok(RemoteCatalog {
        entries: all_entries,
        truncated,
    })
}

async fn bounded_response_body(response: reqwest::Response) -> Result<String, LlmError> {
    if response
        .content_length()
        .is_some_and(|length| length > MODEL_DISCOVERY_MAX_BODY_BYTES as u64)
    {
        return Err(LlmError::schema(
            "model discovery response exceeded the allowed size",
        ));
    }
    let mut bytes = Vec::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| LlmError::transport("model discovery response could not be read"))?
    {
        if bytes.len().saturating_add(chunk.len()) > MODEL_DISCOVERY_MAX_BODY_BYTES {
            return Err(LlmError::schema(
                "model discovery response exceeded the allowed size",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes)
        .map_err(|_| LlmError::parse("model discovery response was not valid UTF-8"))
}

fn parse_discovery_page(provider: &LlmProvider, body: &str) -> Result<DiscoveryPage, LlmError> {
    match provider {
        LlmProvider::OpenAi | LlmProvider::OpenRouter | LlmProvider::OpenAiCompatible => {
            parse_openai_page(body).map_err(LlmError::parse)
        }
        LlmProvider::Anthropic => parse_anthropic_page(body).map_err(LlmError::parse),
        LlmProvider::Gemini => parse_gemini_page(body).map_err(LlmError::parse),
        LlmProvider::CodexOAuth | LlmProvider::Antigravity => Err(LlmError::configuration(
            "automatic model discovery is not supported for this provider",
        )),
    }
}

fn parse_openai_page(body: &str) -> Result<DiscoveryPage, String> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| "model discovery response had invalid JSON".to_string())?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "model discovery response did not contain a data array".to_string())?;
    let entries = data
        .iter()
        .map(|item| {
            model_entry_from_object(item, "id", "name", ModelSource::Remote).ok_or_else(|| {
                "model discovery response contained a malformed model entry".to_string()
            })?
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DiscoveryPage {
        entries,
        next: None,
    })
}

fn parse_anthropic_page(body: &str) -> Result<DiscoveryPage, String> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| "model discovery response had invalid JSON".to_string())?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "Anthropic model response did not contain a data array".to_string())?;
    let entries = data
        .iter()
        .map(|item| {
            model_entry_from_object(item, "id", "display_name", ModelSource::Remote).ok_or_else(
                || "Anthropic model response contained a malformed model entry".to_string(),
            )?
        })
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = value
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let next = if has_more {
        let last_id = value
            .get("last_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| validate_model_id_for_discovery(id).is_ok())
            .ok_or_else(|| {
                "DiscoveryProtocolError: Anthropic discovery response requested another page without a valid cursor"
                    .to_string()
            })?;
        Some(last_id.to_string())
    } else {
        None
    };
    Ok(DiscoveryPage { entries, next })
}

fn parse_gemini_page(body: &str) -> Result<DiscoveryPage, String> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| "model discovery response had invalid JSON".to_string())?;
    let models = value
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "Gemini model response did not contain a models array".to_string())?;
    let mut entries = Vec::new();
    for item in models {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "Gemini model response contained a malformed model entry".to_string())?;
        let methods = item
            .get("supportedGenerationMethods")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                "Gemini model response contained a malformed generation-method list".to_string()
            })?;
        let supported = methods
            .iter()
            .any(|method| method.as_str() == Some("generateContent"));
        if !supported {
            continue;
        }
        let name = name.trim();
        let id = name.strip_prefix("models/").unwrap_or(name).trim();
        validate_model_id_for_discovery(id)?;
        entries.push(ModelCatalogEntry {
            id: id.to_string(),
            display_name: item
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::to_string),
            source: ModelSource::Remote,
        });
    }
    let next = value
        .get("nextPageToken")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .map(str::to_string);
    Ok(DiscoveryPage { entries, next })
}

fn model_entry_from_object(
    item: &Value,
    id_key: &str,
    display_key: &str,
    source: ModelSource,
) -> Option<Result<ModelCatalogEntry, String>> {
    let id = item.get(id_key).and_then(Value::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    if let Err(error) = validate_model_id_for_discovery(id) {
        return Some(Err(error));
    }
    Some(Ok(ModelCatalogEntry {
        id: id.to_string(),
        display_name: item
            .get(display_key)
            .and_then(Value::as_str)
            .map(str::to_string),
        source,
    }))
}

fn discovery_request_for_page(
    connection: &ProviderConnection,
    api_key: &str,
    cursor: Option<&str>,
) -> Result<Option<ModelDiscoveryRequest>, LlmError> {
    let mut request = model_discovery_request_plan(connection, api_key)?;
    let Some(request) = request.as_mut() else {
        return Ok(None);
    };
    if let Some(cursor) = cursor {
        let query_name = if connection.provider == LlmProvider::Anthropic {
            "after_id"
        } else {
            "pageToken"
        };
        let mut url = Url::parse(&request.url)
            .map_err(|_| LlmError::configuration("model discovery URL is invalid"))?;
        url.query_pairs_mut().append_pair(query_name, cursor);
        request.url = url.to_string();
    }
    Ok(Some(request.clone()))
}

fn provider_api_root(
    connection: &ProviderConnection,
    default_root: &str,
) -> Result<String, LlmError> {
    let normalized = normalize_base_url(&connection.base_url).map_err(|error| {
        LlmError::configuration(format!("invalid discovery base URL: {}", error))
    })?;
    if normalized.is_empty() {
        return Ok(default_root.to_string());
    }
    if normalized.ends_with("/v1")
        || normalized.ends_with("/api/v1")
        || connection.provider == LlmProvider::OpenAiCompatible
    {
        return Ok(normalized);
    }
    let suffix = if connection.provider == LlmProvider::OpenRouter {
        "/api/v1"
    } else {
        "/v1"
    };
    Ok(format!("{}{}", normalized.trim_end_matches('/'), suffix))
}

fn add_bearer_header(headers: &mut Vec<(String, String)>, api_key: &str) {
    if !api_key.trim().is_empty() {
        headers.push((
            AUTHORIZATION.as_str().to_string(),
            format!("Bearer {}", api_key.trim()),
        ));
    }
}

fn automatic_discovery_supported(provider: &LlmProvider) -> bool {
    !matches!(provider, LlmProvider::CodexOAuth | LlmProvider::Antigravity)
}

fn validate_model_id_for_discovery(id: &str) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("model id cannot be empty".to_string());
    }
    if id.len() > MODEL_DISCOVERY_MAX_ID_BYTES {
        return Err("model id exceeded the allowed size".to_string());
    }
    if id.chars().any(|ch| ch.is_control()) {
        return Err("model id contained control characters".to_string());
    }
    Ok(())
}

fn is_safe_gemini_model_segment(model: &str) -> bool {
    let model = model.trim();
    !model.is_empty()
        && model.len() <= MODEL_DISCOVERY_MAX_ID_BYTES
        && model != "."
        && model != ".."
        && model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn gemini_generate_content_url(model: &str) -> Result<Url, LlmError> {
    if !is_safe_gemini_model_segment(model) {
        return Err(LlmError::configuration(
            "Google Gemini model identifier is invalid",
        ));
    }
    // The model is restricted to one safe path segment before interpolation. The RPC suffix is
    // part of the Google endpoint grammar, not a second URL/path supplied by the caller.
    Url::parse(&format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        model.trim()
    ))
    .map_err(|_| LlmError::configuration("Google Gemini endpoint is invalid"))
}

fn deduplicate_catalog_entries(entries: Vec<ModelCatalogEntry>) -> Vec<ModelCatalogEntry> {
    let mut seen = std::collections::HashSet::new();
    entries
        .into_iter()
        .filter(|entry| seen.insert(entry.id.clone()))
        .collect()
}

fn discovery_warning(error: &LlmError) -> String {
    match error.status {
        Some(status) => format!(
            "remote model discovery returned HTTP {}; manual models were preserved",
            status
        ),
        None => "remote model discovery failed; manual models were preserved".to_string(),
    }
}

fn discovery_truncated_warning() -> String {
    "remote model discovery was truncated at the configured safety limit".to_string()
}

#[derive(Serialize, Deserialize)]
struct OpenAiMessage {
    role: String,
    content: String,
}

#[derive(Serialize)]
struct OpenAiRequest {
    model: String,
    messages: Vec<OpenAiMessage>,
    temperature: f32,
    #[serde(rename = "max_tokens")]
    max_output_tokens: u32,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiResponse {
    choices: Vec<OpenAiChoice>,
    usage: Option<LlmUsage>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct LlmUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub content: String,
    pub usage: LlmUsage,
}

#[allow(dead_code)]
pub fn resolve_agent_routes(
    config: &LlmConfig,
    agent_id: &str,
) -> Result<(ResolvedAgentProfile, Vec<ResolvedLlmRoute>), LlmError> {
    let runtime = config.runtime.clone();
    runtime.validate().map_err(LlmError::configuration)?;
    resolve_agent_routes_with_chat_route(config, agent_id, &runtime.new_chat_route)
}

pub fn resolve_agent_routes_for_chat(
    config: &LlmConfig,
    agent_id: &str,
    chat_route: &ModelRoute,
) -> Result<(ResolvedAgentProfile, Vec<ResolvedLlmRoute>), LlmError> {
    let runtime = config.runtime.clone();
    runtime.validate().map_err(LlmError::configuration)?;
    resolve_agent_routes_with_chat_route(config, agent_id, chat_route)
}

fn resolve_agent_routes_with_chat_route(
    config: &LlmConfig,
    agent_id: &str,
    chat_route: &ModelRoute,
) -> Result<(ResolvedAgentProfile, Vec<ResolvedLlmRoute>), LlmError> {
    let runtime = config.runtime.clone();
    let profile = runtime
        .resolved_profile_for_chat(agent_id, chat_route)
        .map_err(LlmError::configuration)?;

    let mut routes = Vec::with_capacity(profile.routes.len());
    for route in &profile.routes {
        let connection = runtime
            .connections
            .iter()
            .find(|connection| connection.id == route.connection_id)
            .ok_or_else(|| {
                LlmError::configuration(format!(
                    "agent '{}' route points to unknown connection '{}'",
                    agent_id, route.connection_id
                ))
            })?;
        let api_key = connection_api_key(config, connection);
        let base_url = normalize_base_url(&connection.base_url).map_err(|error| {
            LlmError::configuration(format!(
                "connection '{}' has an invalid base_url: {}",
                connection.id, error
            ))
        })?;
        routes.push(ResolvedLlmRoute {
            connection_id: connection.id.clone(),
            config: ResolvedLlmConfig {
                provider: connection.provider.clone(),
                model: route.model.clone(),
                base_url,
                api_key,
                codex_access_token: secret_or_empty(&config.codex_access_token),
                codex_refresh_token: secret_or_empty(&config.codex_refresh_token),
                codex_expires_at: config.codex_expires_at,
                codex_account_id: config.codex_account_id.clone(),
                config_revision: config.config_revision,
                secret_namespace: config.secret_namespace.clone(),
                max_output_tokens: profile.max_output_tokens,
            },
        });
    }

    Ok((profile, routes))
}

fn secret_or_empty(value: &str) -> String {
    if value == SECRET_PLACEHOLDER {
        String::new()
    } else {
        value.to_string()
    }
}

fn connection_api_key(config: &LlmConfig, connection: &ProviderConnection) -> String {
    if !connection.api_key.trim().is_empty() && connection.api_key != SECRET_PLACEHOLDER {
        return connection.api_key.clone();
    }

    let is_legacy_connection = matches!(
        connection.id.as_str(),
        "openai" | "openrouter" | "gemini" | "antigravity"
    );
    if !is_legacy_connection {
        return String::new();
    }

    let legacy_key = match connection.provider {
        LlmProvider::OpenAi => config.openai_key.as_str(),
        LlmProvider::OpenRouter => config.openrouter_key.as_str(),
        LlmProvider::Gemini => config.gemini_key.as_str(),
        LlmProvider::Antigravity => config.antigravity_key.as_str(),
        LlmProvider::Anthropic | LlmProvider::OpenAiCompatible | LlmProvider::CodexOAuth => "",
    };
    if legacy_key == SECRET_PLACEHOLDER {
        String::new()
    } else {
        legacy_key.to_string()
    }
}

pub fn connection_api_key_for_discovery(
    config: &LlmConfig,
    connection: &ProviderConnection,
) -> String {
    connection_api_key(config, connection)
}

// Gemini specific models JSON
#[derive(Serialize, Deserialize)]
struct GeminiPart {
    text: String,
}

#[derive(Serialize, Deserialize)]
struct GeminiContent {
    role: String,
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiSystemInstruction {
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(rename = "systemInstruction")]
    system_instruction: Option<GeminiSystemInstruction>,
    #[serde(rename = "generationConfig")]
    generation_config: GeminiGenerationConfig,
}

#[derive(Serialize)]
struct GeminiGenerationConfig {
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: u32,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: GeminiContent,
    #[serde(rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct GeminiResponse {
    candidates: Option<Vec<GeminiCandidate>>,
    #[serde(rename = "usageMetadata")]
    usage_metadata: Option<GeminiUsageMetadata>,
}

#[derive(Deserialize)]
struct GeminiUsageMetadata {
    #[serde(rename = "promptTokenCount")]
    prompt_token_count: Option<u32>,
    #[serde(rename = "candidatesTokenCount")]
    candidates_token_count: Option<u32>,
    #[serde(rename = "totalTokenCount")]
    total_token_count: Option<u32>,
}

pub fn estimate_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }

    // Deliberately fail closed before a provider call: byte-level tokenizers cannot emit more
    // content tokens than the UTF-8 byte count, and the fixed allowance covers role/message
    // framing for each independently measured prompt segment. This is a conservative planning
    // ceiling, not a provider-specific tokenizer claim; reported usage remains authoritative
    // after the call.
    u32::try_from(text.len())
        .unwrap_or(u32::MAX)
        .saturating_add(16)
}

fn estimated_input_tokens(system_prompt: &str, user_prompt: &str, history: &[ChatMessage]) -> u32 {
    let history_tokens: u32 = history
        .iter()
        .map(|message| estimate_tokens(&message.content))
        .sum();

    estimate_tokens(system_prompt)
        .saturating_add(estimate_tokens(user_prompt))
        .saturating_add(history_tokens)
}

fn usage_with_fallback(
    usage: Option<LlmUsage>,
    system_prompt: &str,
    user_prompt: &str,
    history: &[ChatMessage],
    content: &str,
) -> LlmUsage {
    let prompt_fallback = estimated_input_tokens(system_prompt, user_prompt, history);
    let completion_fallback = estimate_tokens(content);

    let mut resolved = usage.unwrap_or_default();
    if resolved.prompt_tokens == 0 {
        resolved.prompt_tokens = prompt_fallback;
    }
    if resolved.completion_tokens == 0 {
        resolved.completion_tokens = completion_fallback;
    }
    if resolved.total_tokens == 0 {
        resolved.total_tokens = resolved
            .prompt_tokens
            .saturating_add(resolved.completion_tokens);
    } else {
        // Keep provider-reported fields authoritative while normalizing an inconsistent total
        // conservatively so cumulative budgets cannot be bypassed by a low total field.
        resolved.total_tokens = resolved.total_tokens.max(
            resolved
                .prompt_tokens
                .saturating_add(resolved.completion_tokens),
        );
    }
    resolved
}

pub fn is_retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..=599).contains(&status)
}

fn client_with_timeout() -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|error| {
            LlmError::configuration(format!("failed to initialize HTTP client: {}", error))
        })
}

fn transport_error(error: reqwest::Error, operation: &str) -> LlmError {
    let retryable = error.is_connect() || error.is_timeout();
    if retryable {
        LlmError::transport(format!("{}: network connection or timeout", operation))
    } else {
        LlmError {
            category: LlmErrorCategory::Transport,
            status: None,
            retryable: false,
            message: format!("{}: network transport failed", operation),
        }
    }
}

fn openai_chat_url(provider: &LlmProvider, base_url: &str) -> Result<String, LlmError> {
    let default_url = match provider {
        LlmProvider::OpenAi => "https://api.openai.com/v1/chat/completions",
        LlmProvider::OpenRouter => "https://openrouter.ai/api/v1/chat/completions",
        _ => {
            return Err(LlmError::configuration(
                "OpenAI chat URL requested for another provider",
            ))
        }
    };
    if base_url.trim().is_empty() {
        return Ok(default_url.to_string());
    }
    let normalized =
        validate_provider_base_url(provider, base_url).map_err(LlmError::configuration)?;
    let official_root = match provider {
        LlmProvider::OpenAi => "https://api.openai.com",
        LlmProvider::OpenRouter => "https://openrouter.ai",
        _ => "",
    };
    if normalized == official_root {
        return Ok(default_url.to_string());
    }
    append_chat_completions_url(&normalized)
}

fn compatible_chat_url(base_url: &str) -> Result<String, LlmError> {
    append_chat_completions_url(base_url)
}

fn append_chat_completions_url(base_url: &str) -> Result<String, LlmError> {
    let normalized = validate_provider_base_url(&LlmProvider::OpenAiCompatible, base_url)
        .map_err(LlmError::configuration)?;
    if normalized.ends_with("/chat/completions") {
        Ok(normalized)
    } else {
        Ok(format!("{}/chat/completions", normalized))
    }
}

fn anthropic_messages_url(base_url: &str) -> Result<String, LlmError> {
    if base_url.trim().is_empty() {
        return Ok("https://api.anthropic.com/v1/messages".to_string());
    }
    let normalized = validate_provider_base_url(&LlmProvider::Anthropic, base_url)
        .map_err(LlmError::configuration)?;
    let root = normalized.trim_end_matches('/');
    if root.ends_with("/v1") {
        Ok(format!("{}/messages", root))
    } else {
        Ok(format!("{}/v1/messages", root))
    }
}

fn anthropic_request_body(
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    history: &[ChatMessage],
    max_output_tokens: u32,
) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for message in history {
        let role = if message.sender == "user" {
            "user"
        } else {
            "assistant"
        };
        append_anthropic_message(&mut messages, role, &message.content);
    }
    append_anthropic_message(&mut messages, "user", user_prompt);

    let mut body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": max_output_tokens,
        "stream": false,
    });
    if !system_prompt.is_empty() {
        body["system"] = Value::String(system_prompt.to_string());
    }
    body
}

fn append_anthropic_message(messages: &mut Vec<Value>, role: &str, content: &str) {
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(last_content) = last.get_mut("content").and_then(Value::as_array_mut) {
                last_content.push(json!({"type": "text", "text": content}));
                return;
            }
        }
    }
    messages.push(json!({
        "role": role,
        "content": [{"type": "text", "text": content}],
    }));
}

fn anthropic_response_from_value(
    value: &Value,
    system_prompt: &str,
    user_prompt: &str,
    history: &[ChatMessage],
) -> Result<LlmResponse, LlmError> {
    let stop_reason = value
        .get("stop_reason")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            LlmError::schema(
                "Anthropic response has no final stop_reason; incomplete text cannot close an agent run.",
            )
        })?;
    match stop_reason {
        "end_turn" | "stop_sequence" => {}
        "tool_use" => {
            return Err(LlmError::schema(
                "Anthropic stopped for tool_use, but the canonical native tool_use/tool_result protocol is not enabled; the response cannot close an agent run.",
            ));
        }
        "max_tokens" => {
            return Err(LlmError::provider(
                "Anthropic stopped at max_tokens; partial text cannot be accepted as a complete agent report.",
            ));
        }
        other => {
            return Err(LlmError::provider(format!(
                "Anthropic returned unresolved stop_reason '{}'; the response requires explicit handling before closure.",
                other
            )));
        }
    }
    let content_blocks = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::schema("Anthropic response has no content blocks"))?;
    if content_blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
    {
        return Err(LlmError::schema(
            "Anthropic response contained an unexpected tool_use block; native tool protocol requires a future canonical tool_use/tool_result conversation.",
        ));
    }
    let text_blocks = content_blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();
    if text_blocks.is_empty() {
        return Err(LlmError::schema(
            "Anthropic response contained no non-empty text blocks",
        ));
    }
    let content = text_blocks.join("\n");
    let usage = usage_with_fallback(
        response_usage_from_value(value),
        system_prompt,
        user_prompt,
        history,
        &content,
    );
    Ok(LlmResponse { content, usage })
}

fn ensure_openai_finish_reason(
    provider: &LlmProvider,
    reason: Option<&str>,
) -> Result<(), LlmError> {
    match (provider, reason) {
        (_, Some("stop")) => Ok(()),
        (LlmProvider::OpenAiCompatible, None) => Ok(()),
        (_, None) => Err(LlmError::schema(
            "OpenAI-compatible response has no final finish_reason; incomplete text cannot close an agent run.",
        )),
        (_, Some("length")) => Err(LlmError::provider(
            "OpenAI-compatible provider stopped at the output limit; partial text cannot be accepted as a complete agent report.",
        )),
        (_, Some("content_filter")) => Err(LlmError::provider(
            "OpenAI-compatible provider filtered the response; partial text cannot be accepted as a complete agent report.",
        )),
        (_, Some(reason)) => Err(LlmError::schema(format!(
            "OpenAI-compatible response stopped for unresolved finish_reason '{}'; tool/function output or partial text cannot close an agent run.",
            reason
        ))),
    }
}

fn ensure_gemini_finish_reason(reason: Option<&str>) -> Result<(), LlmError> {
    match reason {
        Some("STOP") => Ok(()),
        None => Err(LlmError::schema(
            "Google Gemini response has no final finishReason; incomplete text cannot close an agent run.",
        )),
        Some("MAX_TOKENS") => Err(LlmError::provider(
            "Google Gemini stopped at the output limit; partial text cannot be accepted as a complete agent report.",
        )),
        Some("SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII") => {
            Err(LlmError::provider(
                "Google Gemini blocked or filtered the response; partial text cannot be accepted as a complete agent report.",
            ))
        }
        Some(reason) => Err(LlmError::schema(format!(
            "Google Gemini returned unresolved finishReason '{}'; partial or function output cannot close an agent run.",
            reason
        ))),
    }
}

fn stream_error_to_llm_error(error: &str) -> LlmError {
    let lower = error.to_lowercase();
    if lower.contains("overload")
        || lower.contains("overloaded")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many")
        || lower.contains("capacity")
        || lower.contains("529")
    {
        let mut classified = LlmError::provider("LLM stream reported a transient overload");
        classified.retryable = true;
        if lower.contains("529") {
            classified.status = Some(529);
        }
        classified
    } else {
        LlmError::schema("LLM stream response could not be parsed")
    }
}

fn current_unix_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

async fn response_body_lossy(
    response: reqwest::Response,
    error_prefix: &str,
) -> Result<String, String> {
    let bytes = response
        .bytes()
        .await
        .map_err(|_| format!("{}: response body read failed", error_prefix))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Deserialize)]
struct CodexTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

fn codex_refresh_key(config: &ResolvedLlmConfig) -> String {
    let account = if config.codex_account_id.trim().is_empty() {
        let digest = Sha256::digest(config.codex_refresh_token.as_bytes());
        let digest = digest
            .iter()
            .map(|byte| format!("{:02x}", byte))
            .collect::<String>();
        format!("refresh:{}", digest)
    } else {
        format!("account:{}", config.codex_account_id.trim())
    };
    format!("{}:{}", config.secret_namespace, account)
}

fn codex_refresh_gate(key: &str) -> Arc<tokio::sync::Semaphore> {
    let gates = CODEX_REFRESH_GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut gates = gates.lock().unwrap();
    gates
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
        .clone()
}

fn codex_cached_token(key: &str, config: &ResolvedLlmConfig) -> Option<String> {
    let cache = CODEX_REFRESH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cache = cache.lock().unwrap();
    let token = cache.get(key)?;
    if token.source_config_revision == config.config_revision
        && token.source_refresh_token == config.codex_refresh_token
        && token.expires_at > current_unix_ts() + 60
    {
        Some(token.access_token.clone())
    } else {
        None
    }
}

async fn persist_codex_refresh(update: CodexCredentialUpdate) -> Result<(), LlmError> {
    let persistor = CODEX_REFRESH_PERSISTOR
        .get()
        .ok_or_else(|| LlmError::configuration("Codex credential persistence is unavailable."))?;
    (persistor)(update)
        .await
        .map_err(|_| LlmError::configuration("Codex token refresh could not be committed."))
}

async fn refresh_codex_access_token(
    config: &ResolvedLlmConfig,
) -> Result<CachedCodexToken, LlmError> {
    if config.codex_refresh_token.is_empty() {
        return Err(LlmError::configuration(
            "ChatGPT Codex session expired. Connect ChatGPT again in settings.",
        ));
    }

    let client = client_with_timeout()?;
    let response = client
        .post("https://auth.openai.com/oauth/token")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
            ("refresh_token", config.codex_refresh_token.as_str()),
        ])
        .send()
        .await
        .map_err(|error| transport_error(error, "Failed to refresh ChatGPT Codex token"))?;

    if !response.status().is_success() {
        return Err(LlmError::http(response.status().as_u16()));
    }

    let token: CodexTokenResponse = response
        .json()
        .await
        .map_err(|_| LlmError::parse("Failed to parse ChatGPT Codex refresh response"))?;

    if token.access_token.trim().is_empty() {
        return Err(LlmError::schema(
            "ChatGPT Codex refresh response did not include an access token",
        ));
    }

    let expires_at = current_unix_ts().saturating_add(token.expires_in.unwrap_or(3600));
    persist_codex_refresh(CodexCredentialUpdate {
        expected_config_revision: config.config_revision,
        secret_namespace: config.secret_namespace.clone(),
        access_token: token.access_token.clone(),
        refresh_token: token.refresh_token,
        expires_at,
        account_id: config.codex_account_id.clone(),
    })
    .await?;

    Ok(CachedCodexToken {
        access_token: token.access_token,
        source_refresh_token: config.codex_refresh_token.clone(),
        expires_at,
        source_config_revision: config.config_revision,
    })
}

async fn resolve_codex_access_token(config: &ResolvedLlmConfig) -> Result<String, LlmError> {
    if config.codex_access_token.is_empty() && config.codex_refresh_token.is_empty() {
        return Err(LlmError::configuration(
            "ChatGPT is not connected. Open settings and connect ChatGPT Codex OAuth.",
        ));
    }

    if !config.codex_access_token.is_empty() && config.codex_expires_at > current_unix_ts() + 60 {
        return Ok(config.codex_access_token.clone());
    }

    let key = codex_refresh_key(config);
    let gate = codex_refresh_gate(&key);
    let _permit = gate
        .acquire()
        .await
        .map_err(|_| LlmError::configuration("Codex refresh coordination is unavailable."))?;
    if let Some(access_token) = codex_cached_token(&key, config) {
        return Ok(access_token);
    }

    let refreshed = refresh_codex_access_token(config).await?;
    let access_token = refreshed.access_token.clone();
    CODEX_REFRESH_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(key, refreshed);
    Ok(access_token)
}

fn response_text_from_value(value: &Value) -> Option<String> {
    if let Some(text) = value.get("output_text").and_then(Value::as_str) {
        return Some(text.to_string());
    }

    if let Some(choice_text) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
    {
        return Some(choice_text.to_string());
    }

    let mut parts = Vec::new();
    collect_response_text_parts(value, &mut parts);

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn collect_response_text_parts(value: &Value, parts: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(text) = map.get("output_text").and_then(Value::as_str) {
                if !text.trim().is_empty() {
                    parts.push(text.to_string());
                    return;
                }
            }

            for key in ["text", "content", "delta"] {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }

            for key in [
                "response", "item", "message", "part", "output", "content", "choices", "delta",
            ] {
                if let Some(next) = map.get(key) {
                    collect_response_text_parts(next, parts);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_response_text_parts(item, parts);
            }
        }
        _ => {}
    }
}

fn response_usage_from_value(value: &Value) -> Option<LlmUsage> {
    let usage = value.get("usage")?;
    let prompt_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
        .unwrap_or_default();
    let completion_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
        .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
        .unwrap_or_default();
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens) as u64)
        .try_into()
        .unwrap_or(u32::MAX);

    Some(LlmUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
    })
}

fn codex_error_from_value(value: &Value) -> Option<String> {
    let error = value.get("error").or_else(|| {
        value
            .get("response")
            .and_then(|response| response.get("error"))
    })?;

    if let Some(message) = error.as_str() {
        return Some(message.to_string());
    }

    error
        .get("message")
        .or_else(|| error.get("detail"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| Some(error.to_string()))
}

fn sse_events(text: &str) -> Vec<(String, String)> {
    let mut events = Vec::new();
    let mut event_name = String::new();
    let mut data_lines: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_lines.is_empty() {
                events.push((event_name.clone(), data_lines.join("\n")));
                event_name.clear();
                data_lines.clear();
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("event:") {
            event_name = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start().to_string());
        }
    }

    if !data_lines.is_empty() {
        events.push((event_name, data_lines.join("\n")));
    }

    events
}

fn codex_stream_response_from_text(text: &str) -> Result<(String, Option<LlmUsage>), String> {
    let trimmed = text.trim();

    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("Failed to parse ChatGPT Codex JSON response: {}", e))?;
        if let Some(error) = codex_error_from_value(&value) {
            return Err(error);
        }
        let status = value
            .get("status")
            .or_else(|| value.get("response").and_then(|response| response.get("status")))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                "ChatGPT Codex JSON response has no terminal status; partial text cannot close an agent run."
                    .to_string()
            })?;
        if status != "completed" {
            return Err(format!(
                "ChatGPT Codex JSON response is not complete (status: {}).",
                status
            ));
        }
        let content = response_text_from_value(&value)
            .ok_or_else(|| "ChatGPT Codex returned an empty response.".to_string())?;
        return Ok((content, response_usage_from_value(&value)));
    }

    let mut content = String::new();
    let mut usage = None;
    let mut final_value: Option<Value> = None;
    let mut last_value: Option<Value> = None;
    let mut last_non_empty_text: Option<String> = None;
    let mut event_types: Vec<String> = Vec::new();
    let mut completed = false;

    for (event_name, data) in sse_events(trimmed) {
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }

        let value: Value = serde_json::from_str(data)
            .map_err(|e| format!("Failed to parse ChatGPT Codex stream event: {}", e))?;
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event_name.as_str());
        if !event_type.is_empty() {
            event_types.push(event_type.to_string());
        }
        let is_error_event = event_type.contains("error") || event_type.ends_with(".failed");

        if is_error_event {
            if let Some(error) = codex_error_from_value(&value) {
                return Err(error);
            }
        }
        if event_type.ends_with(".incomplete")
            || event_type.ends_with(".cancelled")
            || event_type.ends_with(".canceled")
        {
            return Err(format!(
                "ChatGPT Codex stream ended without completion (event: {}).",
                event_type
            ));
        }

        if event_type.ends_with(".delta") || event_name.ends_with(".delta") {
            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                content.push_str(delta);
            } else if let Some(delta_text) = response_text_from_value(&value) {
                content.push_str(&delta_text);
            }
        } else if let Some(text) = response_text_from_value(&value) {
            if !text.trim().is_empty() {
                last_non_empty_text = Some(text);
            }
        }

        if let Some(response) = value.get("response") {
            if event_type == "response.completed" || event_name == "response.completed" {
                completed = true;
                final_value = Some(response.clone());
            }
            if usage.is_none() {
                usage = response_usage_from_value(response);
            }
        }

        if usage.is_none() {
            usage = response_usage_from_value(&value);
        }
        last_value = Some(value);
    }

    if !completed {
        return Err(
            "ChatGPT Codex stream ended without response.completed; partial text was discarded."
                .to_string(),
        );
    }

    if content.trim().is_empty() {
        if let Some(value) = final_value.as_ref().or(last_value.as_ref()) {
            content = response_text_from_value(value).unwrap_or_default();
        }
        if content.trim().is_empty() {
            content = last_non_empty_text.unwrap_or_default();
        }
    }

    if content.trim().is_empty() {
        let event_summary = if event_types.is_empty() {
            "no parseable SSE events".to_string()
        } else {
            event_types.join(", ")
        };
        Err(format!(
            "ChatGPT Codex returned an empty streamed response. Stream event types: {}",
            event_summary
        ))
    } else {
        Ok((content, usage))
    }
}

fn codex_instructions(system_prompt: &str) -> String {
    let trimmed = system_prompt.trim();
    if trimmed.is_empty() {
        "You are CodeMyCode, a coding agent that helps inspect, modify, and explain the selected workspace.".to_string()
    } else {
        trimmed.to_string()
    }
}

fn codex_input_items(user_prompt: &str, history: Vec<ChatMessage>) -> Vec<Value> {
    let mut input = Vec::new();

    for msg in history {
        let role = if msg.sender == "user" {
            "user"
        } else {
            "assistant"
        };
        let content_type = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        input.push(json!({
            "role": role,
            "content": [{ "type": content_type, "text": msg.content }]
        }));
    }

    input.push(json!({
        "role": "user",
        "content": [{ "type": "input_text", "text": user_prompt }]
    }));

    input
}

#[cfg(test)]
fn codex_request_body(
    model: String,
    system_prompt: &str,
    user_prompt: &str,
    history: Vec<ChatMessage>,
    stream: bool,
) -> Value {
    codex_request_body_with_max(model, system_prompt, user_prompt, history, stream, 4_096)
}

fn codex_request_body_with_max(
    model: String,
    system_prompt: &str,
    user_prompt: &str,
    history: Vec<ChatMessage>,
    stream: bool,
    max_output_tokens: u32,
) -> Value {
    json!({
        "model": model,
        "instructions": codex_instructions(system_prompt),
        "input": codex_input_items(user_prompt, history),
        "stream": stream,
        "store": false,
        "max_output_tokens": max_output_tokens,
    })
}

pub async fn call_llm(
    system_prompt: &str,
    user_prompt: &str,
    history: Vec<ChatMessage>,
    config: &ResolvedLlmConfig,
) -> Result<LlmResponse, LlmError> {
    if config.model.trim().is_empty() {
        return Err(LlmError::configuration(
            "The resolved LLM route has an empty model.",
        ));
    }
    if config.max_output_tokens == 0 {
        return Err(LlmError::configuration(
            "The resolved LLM route has a zero output-token budget.",
        ));
    }

    let client = client_with_timeout()?;
    let history_for_usage = history.clone();

    let resolved_provider = config.provider.clone();
    let resolved_model = config.model.trim().to_string();

    match resolved_provider {
        LlmProvider::OpenAi | LlmProvider::OpenRouter | LlmProvider::OpenAiCompatible => {
            let url = if resolved_provider == LlmProvider::OpenAiCompatible {
                compatible_chat_url(&config.base_url)?
            } else {
                openai_chat_url(&resolved_provider, &config.base_url)?
            };

            if matches!(
                resolved_provider,
                LlmProvider::OpenAi | LlmProvider::OpenRouter
            ) && config.api_key.trim().is_empty()
            {
                return Err(LlmError::configuration(
                    "API key is empty for the selected provider.",
                ));
            }

            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            if !config.api_key.trim().is_empty() {
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {}", config.api_key))
                        .map_err(|_| LlmError::configuration("Invalid API key format"))?,
                );
            }

            if resolved_provider == LlmProvider::OpenRouter {
                headers.insert(
                    "HTTP-Referer",
                    HeaderValue::from_static("http://localhost:1420"),
                );
                headers.insert("X-Title", HeaderValue::from_static("CodeMyCode"));
            }

            let mut messages = Vec::new();
            messages.push(OpenAiMessage {
                role: "system".to_string(),
                content: system_prompt.to_string(),
            });

            for msg in history {
                let role = if msg.sender == "user" {
                    "user"
                } else {
                    "assistant"
                };
                messages.push(OpenAiMessage {
                    role: role.to_string(),
                    content: msg.content.clone(),
                });
            }

            messages.push(OpenAiMessage {
                role: "user".to_string(),
                content: user_prompt.to_string(),
            });

            let req_body = OpenAiRequest {
                model: resolved_model,
                messages,
                temperature: 0.2,
                max_output_tokens: config.max_output_tokens,
            };

            let response = client
                .post(&url)
                .headers(headers)
                .json(&req_body)
                .send()
                .await
                .map_err(|error| transport_error(error, "Failed to send request to LLM"))?;

            if !response.status().is_success() {
                return Err(LlmError::http(response.status().as_u16()));
            }

            let res_json: OpenAiResponse = response
                .json()
                .await
                .map_err(|_| LlmError::parse("Failed to parse LLM JSON response"))?;

            if let Some(choice) = res_json.choices.first() {
                ensure_openai_finish_reason(&resolved_provider, choice.finish_reason.as_deref())?;
                let content = choice.message.content.clone();
                if content.trim().is_empty() {
                    return Err(LlmError::schema(
                        "LLM response choice did not contain text content.",
                    ));
                }
                let usage = usage_with_fallback(
                    res_json.usage,
                    system_prompt,
                    user_prompt,
                    &history_for_usage,
                    &content,
                );
                Ok(LlmResponse { content, usage })
            } else {
                Err(LlmError::schema("LLM response contained no choices."))
            }
        }

        LlmProvider::Gemini => {
            if config.api_key.trim().is_empty() {
                return Err(LlmError::configuration("Google Gemini API key is empty."));
            }

            let url = gemini_generate_content_url(&resolved_model)?;

            let mut contents = Vec::new();

            // Map history
            for msg in history {
                let role = if msg.sender == "user" {
                    "user"
                } else {
                    "model"
                };
                contents.push(GeminiContent {
                    role: role.to_string(),
                    parts: vec![GeminiPart {
                        text: msg.content.clone(),
                    }],
                });
            }

            // Append current prompt
            contents.push(GeminiContent {
                role: "user".to_string(),
                parts: vec![GeminiPart {
                    text: user_prompt.to_string(),
                }],
            });

            let system_instruction = if !system_prompt.is_empty() {
                Some(GeminiSystemInstruction {
                    parts: vec![GeminiPart {
                        text: system_prompt.to_string(),
                    }],
                })
            } else {
                None
            };

            let req_body = GeminiRequest {
                contents,
                system_instruction,
                generation_config: GeminiGenerationConfig {
                    max_output_tokens: config.max_output_tokens,
                },
            };

            let response = client
                .post(url)
                .header(CONTENT_TYPE, "application/json")
                .header("x-goog-api-key", config.api_key.trim())
                .json(&req_body)
                .send()
                .await
                .map_err(|error| transport_error(error, "Failed to connect to Google Gemini"))?;

            if !response.status().is_success() {
                return Err(LlmError::http(response.status().as_u16()));
            }

            let res_json: GeminiResponse = response
                .json()
                .await
                .map_err(|_| LlmError::parse("Failed to parse Gemini response"))?;

            if let Some(candidates) = res_json.candidates {
                if let Some(candidate) = candidates.first() {
                    ensure_gemini_finish_reason(candidate.finish_reason.as_deref())?;
                    let content = candidate
                        .content
                        .parts
                        .iter()
                        .map(|part| part.text.as_str())
                        .filter(|text| !text.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !content.trim().is_empty() {
                        let provider_usage = res_json.usage_metadata.map(|usage| {
                            let prompt_tokens = usage.prompt_token_count.unwrap_or_default();
                            let completion_tokens =
                                usage.candidates_token_count.unwrap_or_default();
                            let total_tokens = usage
                                .total_token_count
                                .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));

                            LlmUsage {
                                prompt_tokens,
                                completion_tokens,
                                total_tokens,
                            }
                        });
                        let usage = usage_with_fallback(
                            provider_usage,
                            system_prompt,
                            user_prompt,
                            &history_for_usage,
                            &content,
                        );
                        return Ok(LlmResponse { content, usage });
                    }
                }
            }
            Err(LlmError::schema(
                "Google Gemini response contained no non-empty text.",
            ))
        }

        LlmProvider::Anthropic => {
            if config.api_key.trim().is_empty() {
                return Err(LlmError::configuration("Anthropic API key is empty."));
            }
            let url = anthropic_messages_url(&config.base_url)?;
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            headers.insert(
                "x-api-key",
                HeaderValue::from_str(&config.api_key)
                    .map_err(|_| LlmError::configuration("Invalid Anthropic API key format"))?,
            );
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));

            // Native tool_use/tool_result turns are intentionally not declared here. The
            // engine does not yet preserve that canonical conversation protocol across turns.
            let request_body = anthropic_request_body(
                &resolved_model,
                system_prompt,
                user_prompt,
                &history,
                config.max_output_tokens,
            );
            let response = client
                .post(&url)
                .headers(headers)
                .json(&request_body)
                .send()
                .await
                .map_err(|error| transport_error(error, "Failed to connect to Anthropic"))?;
            if !response.status().is_success() {
                return Err(LlmError::http(response.status().as_u16()));
            }
            let response_value: Value = response
                .json()
                .await
                .map_err(|_| LlmError::parse("Failed to parse Anthropic response"))?;
            anthropic_response_from_value(
                &response_value,
                system_prompt,
                user_prompt,
                &history_for_usage,
            )
        }

        LlmProvider::CodexOAuth => {
            let codex_client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .build()
                .map_err(|_| {
                    LlmError::configuration("Failed to initialize ChatGPT Codex HTTP client.")
                })?;
            let access_token = resolve_codex_access_token(config).await?;
            let model = if resolved_model.trim().is_empty() {
                "gpt-5.3-codex".to_string()
            } else {
                resolved_model
            };

            let req_body = codex_request_body_with_max(
                model.clone(),
                system_prompt,
                user_prompt,
                history.clone(),
                true,
                config.max_output_tokens,
            );

            let mut request = codex_client
                .post("https://chatgpt.com/backend-api/codex/responses")
                .bearer_auth(&access_token)
                .header(CONTENT_TYPE, "application/json")
                .header("Accept", "text/event-stream")
                .header(ACCEPT_ENCODING, "identity")
                .header("originator", "codemycode")
                .header("User-Agent", "CodeMyCode");

            if !config.codex_account_id.trim().is_empty() {
                request = request.header("ChatGPT-Account-Id", config.codex_account_id.trim());
            }

            let response =
                request.json(&req_body).send().await.map_err(|error| {
                    transport_error(error, "Failed to connect to ChatGPT Codex")
                })?;

            if !response.status().is_success() {
                return Err(LlmError::http(response.status().as_u16()));
            }

            let stream_text = response_body_lossy(response, "Failed to read ChatGPT Codex stream")
                .await
                .map_err(LlmError::transport)?;
            let (content, provider_usage) = match codex_stream_response_from_text(&stream_text) {
                Ok(parsed) => parsed,
                Err(stream_err) if stream_err.contains("empty streamed response") => {
                    let fallback_body = codex_request_body_with_max(
                        model,
                        system_prompt,
                        user_prompt,
                        history,
                        false,
                        config.max_output_tokens,
                    );
                    let mut fallback_request = codex_client
                        .post("https://chatgpt.com/backend-api/codex/responses")
                        .bearer_auth(&access_token)
                        .header(CONTENT_TYPE, "application/json")
                        .header("Accept", "application/json")
                        .header(ACCEPT_ENCODING, "identity")
                        .header("originator", "codemycode")
                        .header("User-Agent", "CodeMyCode");

                    if !config.codex_account_id.trim().is_empty() {
                        fallback_request = fallback_request
                            .header("ChatGPT-Account-Id", config.codex_account_id.trim());
                    }

                    let fallback_response = fallback_request
                        .json(&fallback_body)
                        .send()
                        .await
                        .map_err(|error| {
                            transport_error(error, "Failed to retry ChatGPT Codex without stream")
                        })?;

                    if !fallback_response.status().is_success() {
                        return Err(LlmError::http(fallback_response.status().as_u16()));
                    }

                    let fallback_text = response_body_lossy(
                        fallback_response,
                        "Failed to read ChatGPT Codex retry response",
                    )
                    .await
                    .map_err(LlmError::transport)?;
                    codex_stream_response_from_text(&fallback_text).map_err(|fallback_err| {
                        stream_error_to_llm_error(&format!(
                            "{}; non-stream retry also failed",
                            fallback_err
                        ))
                    })?
                }
                Err(err) => return Err(stream_error_to_llm_error(&err)),
            };
            let usage = usage_with_fallback(
                provider_usage,
                system_prompt,
                user_prompt,
                &history_for_usage,
                &content,
            );

            Ok(LlmResponse { content, usage })
        }

        LlmProvider::Antigravity => Err(LlmError::configuration(
            "Antigravity provider is not implemented.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        anthropic_messages_url, anthropic_request_body, anthropic_response_from_value,
        assemble_model_catalog, codex_request_body, codex_stream_response_from_text,
        compatible_chat_url, ensure_gemini_finish_reason, ensure_openai_finish_reason,
        estimate_tokens, is_retryable_status, model_discovery_request_plan, openai_chat_url,
        parse_anthropic_page, parse_gemini_page, parse_local_model_catalog,
        parse_openai_model_catalog, parse_openrouter_model_catalog, resolve_agent_routes,
        LlmConfig, LlmErrorCategory, LlmProvider, ModelCatalogEntry, ModelCatalogErrorCode,
        ModelSource, OpenAiMessage, OpenAiRequest, RemoteCatalog,
    };
    use crate::db::ChatMessage;
    use crate::runtime_config::{
        AgentModelOverride, AgentRuntimeTuning, DiscoveryMode, ModelRoute, ProviderConnection,
    };

    fn message(sender: &str, content: &str) -> ChatMessage {
        ChatMessage {
            id: None,
            chat_id: "chat-a".to_string(),
            turn_id: Some(1),
            sender: sender.to_string(),
            content: content.to_string(),
            timestamp: "now".to_string(),
        }
    }

    #[test]
    fn codex_oauth_body_uses_required_instructions_field() {
        let body = codex_request_body(
            "gpt-5.3-codex".to_string(),
            "system rules",
            "current task",
            vec![
                message("user", "previous prompt"),
                message("ceo", "previous answer"),
            ],
            true,
        );

        assert_eq!(body["instructions"], "system rules");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["input"].as_array().unwrap().len(), 3);
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][1]["role"], "assistant");
        assert_eq!(body["input"][1]["content"][0]["type"], "output_text");
        assert_ne!(body["input"][0]["role"], "system");
    }

    #[test]
    fn codex_oauth_body_has_fallback_instructions() {
        let body = codex_request_body("gpt-5.3-codex".to_string(), "   ", "task", Vec::new(), true);

        assert!(body["instructions"]
            .as_str()
            .unwrap()
            .contains("CodeMyCode"));
        assert_eq!(body["store"], false);
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn codex_oauth_body_can_disable_streaming() {
        let body = codex_request_body(
            "gpt-5.3-codex".to_string(),
            "system rules",
            "task",
            Vec::new(),
            false,
        );

        assert_eq!(body["stream"], false);
    }

    #[test]
    fn codex_oauth_stream_parses_delta_events_and_usage() {
        let stream = r#"event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"hello "}

event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"world"}

event: response.completed
data: {"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9},"output":[{"content":[{"text":"ignored fallback"}]}]}}

data: [DONE]
"#;

        let (content, usage) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "hello world");
        let usage = usage.unwrap();
        assert_eq!(usage.prompt_tokens, 7);
        assert_eq!(usage.completion_tokens, 2);
        assert_eq!(usage.total_tokens, 9);
    }

    #[test]
    fn codex_oauth_stream_reads_object_delta_text() {
        let stream = r#"event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":{"text":"object delta"}}

event: response.completed
data: {"type":"response.completed","response":{"output":[]}}

data: [DONE]
"#;

        let (content, _) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "object delta");
    }

    #[test]
    fn codex_oauth_stream_falls_back_to_completed_response_text() {
        let stream = r#"event: response.completed
data: {"type":"response.completed","response":{"output":[{"content":[{"text":"final response"}]}]}}
"#;

        let (content, _) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "final response");
    }

    #[test]
    fn codex_oauth_stream_reads_output_item_done_text() {
        let stream = r#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"item response"}]}}

event: response.completed
data: {"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7},"output":[]}}

data: [DONE]
"#;

        let (content, usage) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "item response");
        assert_eq!(usage.unwrap().total_tokens, 7);
    }

    #[test]
    fn codex_oauth_stream_reads_output_text_done_text() {
        let stream = r#"event: response.output_text.done
data: {"type":"response.output_text.done","text":"done response"}

event: response.completed
data: {"type":"response.completed","response":{"output":[]}}

data: [DONE]
"#;

        let (content, _) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "done response");
    }

    #[test]
    fn codex_oauth_stream_rejects_delta_without_completed_event() {
        let stream = r#"event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"partial"}

data: [DONE]
"#;

        let error = codex_stream_response_from_text(stream)
            .expect_err("a cut stream must not close with partial text");
        assert!(error.contains("response.completed"));
        assert!(error.contains("discarded"));
    }

    #[test]
    fn codex_oauth_stream_reports_error_event() {
        let stream = r#"event: response.failed
data: {"type":"response.failed","response":{"error":{"message":"bad request"}}}
"#;

        let err = codex_stream_response_from_text(stream).unwrap_err();

        assert_eq!(err, "bad request");
    }

    #[test]
    fn anthropic_body_separates_system_and_combines_consecutive_roles() {
        let body = anthropic_request_body(
            "claude-x",
            "system rules",
            "current task",
            &[
                message("user", "first"),
                message("user", "second"),
                message("agent", "answer"),
                message("ceo", "follow-up"),
            ],
            321,
        );

        assert_eq!(body["model"], "claude-x");
        assert_eq!(body["system"], "system rules");
        assert_eq!(body["max_tokens"], 321);
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"][0]["text"], "first");
        assert_eq!(body["messages"][0]["content"][1]["text"], "second");
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["content"][0]["text"], "answer");
        assert_eq!(body["messages"][1]["content"][1]["text"], "follow-up");
        assert_eq!(body["messages"][2]["role"], "user");
        assert_eq!(body["messages"][2]["content"][0]["text"], "current task");
    }

    #[test]
    fn anthropic_response_keeps_text_blocks_and_usage() {
        let value = serde_json::json!({
            "stop_reason": "end_turn",
            "content": [
                {"type": "text", "text": "one"},
                {"type": "text", "text": "   "},
                {"type": "text", "text": "two"}
            ],
            "usage": {"input_tokens": 11, "output_tokens": 7}
        });

        let response =
            anthropic_response_from_value(&value, "system", "task", &[]).expect("valid response");
        assert_eq!(response.content, "one\ntwo");
        assert_eq!(response.usage.prompt_tokens, 11);
        assert_eq!(response.usage.completion_tokens, 7);
        assert_eq!(response.usage.total_tokens, 18);
    }

    #[test]
    fn provider_usage_saturates_instead_of_wrapping_u64_values() {
        let value = serde_json::json!({
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "bounded"}],
            "usage": {
                "input_tokens": u64::MAX,
                "output_tokens": u64::MAX,
                "total_tokens": u64::MAX
            }
        });

        let response = anthropic_response_from_value(&value, "system", "task", &[])
            .expect("text response remains parseable");
        assert_eq!(response.usage.prompt_tokens, u32::MAX);
        assert_eq!(response.usage.completion_tokens, u32::MAX);
        assert_eq!(response.usage.total_tokens, u32::MAX);
    }

    #[test]
    fn conservative_token_ceiling_counts_nonempty_whitespace() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("   \n"), 20);
    }

    #[test]
    fn anthropic_tool_use_is_a_non_retryable_schema_error() {
        let value = serde_json::json!({
            "stop_reason": "tool_use",
            "content": [{"type": "tool_use"}]
        });
        let error = anthropic_response_from_value(&value, "system", "task", &[])
            .expect_err("unexpected native tool block must fail");
        assert_eq!(error.category, LlmErrorCategory::Schema);
        assert!(!error.retryable);
        assert_eq!(error.status, None);
        assert!(error.message.contains("tool_use"));
        assert!(error.message.contains("canonical"));
    }

    #[test]
    fn anthropic_text_plus_tool_use_is_not_silently_dropped() {
        let value = serde_json::json!({
            "stop_reason": "tool_use",
            "content": [
                {"type": "text", "text": "partial"},
                {"type": "tool_use", "id": "unexpected", "name": "unknown"}
            ]
        });
        let error = anthropic_response_from_value(&value, "system", "task", &[])
            .expect_err("mixed native tool response must fail");
        assert_eq!(error.category, LlmErrorCategory::Schema);
    }

    #[test]
    fn anthropic_max_tokens_text_is_not_accepted_as_complete() {
        let value = serde_json::json!({
            "stop_reason": "max_tokens",
            "content": [{"type": "text", "text": "partial report"}]
        });
        let error = anthropic_response_from_value(&value, "system", "task", &[])
            .expect_err("truncated Anthropic text must not close an agent run");
        assert_eq!(error.category, LlmErrorCategory::Provider);
        assert!(!error.retryable);
        assert!(error.message.contains("partial"));
    }

    #[test]
    fn provider_finish_reasons_do_not_accept_known_partial_responses() {
        let openai = ensure_openai_finish_reason(&LlmProvider::OpenAi, Some("length"))
            .expect_err("OpenAI output-limit response must remain incomplete");
        assert_eq!(openai.category, LlmErrorCategory::Provider);
        assert!(!openai.retryable);
        assert!(openai.message.contains("partial"));
        ensure_openai_finish_reason(&LlmProvider::OpenAi, Some("stop"))
            .expect("normal OpenAI stop");
        assert!(ensure_openai_finish_reason(&LlmProvider::OpenAi, Some("tool_calls")).is_err());
        ensure_openai_finish_reason(&LlmProvider::OpenAiCompatible, None)
            .expect("some local-compatible servers omit finish_reason");

        let gemini = ensure_gemini_finish_reason(Some("MAX_TOKENS"))
            .expect_err("Gemini output-limit response must remain incomplete");
        assert_eq!(gemini.category, LlmErrorCategory::Provider);
        assert!(!gemini.retryable);
        assert!(gemini.message.contains("partial"));
        ensure_gemini_finish_reason(Some("STOP")).expect("normal Gemini stop");
        assert!(ensure_gemini_finish_reason(Some("MALFORMED_FUNCTION_CALL")).is_err());
        assert!(ensure_gemini_finish_reason(None).is_err());
    }

    #[test]
    fn anthropic_text_without_a_final_stop_reason_is_rejected() {
        let value = serde_json::json!({
            "content": [{"type": "text", "text": "possibly partial"}]
        });
        let error = anthropic_response_from_value(&value, "system", "task", &[])
            .expect_err("missing final stop reason must not close the run");
        assert_eq!(error.category, LlmErrorCategory::Schema);
        assert!(error.message.contains("stop_reason"));
    }

    #[test]
    fn provider_urls_normalize_v1_without_duplication() {
        assert_eq!(
            openai_chat_url(&LlmProvider::OpenAi, "https://api.openai.com").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            openai_chat_url(&LlmProvider::OpenRouter, "https://openrouter.ai").unwrap(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com").unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1/").unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            compatible_chat_url("http://localhost:11434/v1/").unwrap(),
            "http://localhost:11434/v1/chat/completions"
        );
        assert_eq!(
            compatible_chat_url("https://example.test/api/chat/completions").unwrap(),
            "https://example.test/api/chat/completions"
        );
    }

    #[test]
    fn status_classification_only_retries_transport_statuses() {
        assert!(is_retryable_status(408));
        assert!(is_retryable_status(429));
        assert!(is_retryable_status(529));
        assert!(!is_retryable_status(400));
        assert!(!is_retryable_status(401));
        assert!(!is_retryable_status(404));
    }

    #[test]
    fn http_errors_keep_status_for_fallback_classification() {
        let transient = super::LlmError::http(429);
        assert_eq!(transient.status, Some(429));
        assert!(transient.retryable);
        let auth = super::LlmError::http(401);
        assert_eq!(auth.status, Some(401));
        assert!(!auth.retryable);
    }

    #[test]
    fn agent_routes_select_anthropic_for_frontend_and_openrouter_for_ceo() {
        let mut config = LlmConfig::default();
        config.openrouter_key = "router-key".to_string();
        let anthropic = config
            .runtime
            .connections
            .iter_mut()
            .find(|connection| connection.id == "anthropic")
            .expect("default Anthropic connection");
        anthropic.enabled = true;
        anthropic.api_key = "anthropic-key".to_string();
        anthropic.default_model = "claude-x".to_string();
        config.runtime.agent_overrides.push(AgentModelOverride {
            agent_id: "frontend-developer".to_string(),
            route: ModelRoute {
                connection_id: "anthropic".to_string(),
                model: "claude-x".to_string(),
            },
        });

        let (_, frontend_routes) =
            resolve_agent_routes(&config, "frontend-developer").expect("frontend routes");
        assert_eq!(frontend_routes[0].config.provider, LlmProvider::Anthropic);
        assert_eq!(frontend_routes[0].config.model, "claude-x");
        assert_eq!(frontend_routes.len(), 1);

        let (_, ceo_routes) = resolve_agent_routes(&config, "ceo").expect("CEO routes");
        assert_eq!(ceo_routes[0].config.provider, LlmProvider::OpenRouter);
        assert_eq!(ceo_routes[0].config.model, "google/gemini-2.5-flash");
    }

    #[test]
    fn migrated_fallbacks_and_worker_budgets_reach_resolved_llm_routes() {
        let mut config = LlmConfig::default();
        config.runtime.default_fallbacks = vec![ModelRoute {
            connection_id: "openrouter".to_string(),
            model: "default-fallback".to_string(),
        }];
        config.runtime.agent_tuning.push(AgentRuntimeTuning {
            agent_id: "worker".to_string(),
            fallbacks: vec![ModelRoute {
                connection_id: "openrouter".to_string(),
                model: "worker-fallback".to_string(),
            }],
            max_input_tokens: 100,
            max_output_tokens: 20,
            max_total_tokens: 200,
            max_steps: 4,
        });
        config.runtime.normalize_in_place().unwrap();
        let (profile, routes) = resolve_agent_routes(&config, "worker").unwrap();
        assert_eq!(
            profile
                .routes
                .iter()
                .map(|route| route.model.as_str())
                .collect::<Vec<_>>(),
            vec!["google/gemini-2.5-flash", "worker-fallback"]
        );
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[1].config.model, "worker-fallback");
        assert_eq!(routes[0].config.max_output_tokens, 20);
        assert_eq!(routes[1].config.max_output_tokens, 20);
    }

    #[test]
    fn custom_connection_does_not_inherit_a_legacy_provider_secret() {
        let mut config = LlmConfig::default();
        config.openrouter_key = "legacy-router-key".to_string();
        config
            .runtime
            .connections
            .push(crate::runtime_config::ProviderConnection {
                id: "router-copy".to_string(),
                display_name: "Router copy".to_string(),
                provider: LlmProvider::OpenRouter,
                enabled: true,
                base_url: "https://openrouter.ai/api/v1".to_string(),
                api_key: String::new(),
                default_model: "model-copy".to_string(),
                discovery_mode: crate::runtime_config::DiscoveryMode::AutoAndManual,
                manual_models: Vec::new(),
            });
        config.runtime.new_chat_route = ModelRoute {
            connection_id: "router-copy".to_string(),
            model: "model-copy".to_string(),
        };

        let (_, routes) = resolve_agent_routes(&config, "ceo").expect("custom route");
        assert!(routes[0].config.api_key.is_empty());
    }

    #[test]
    fn openai_body_includes_resolved_output_budget() {
        let body = serde_json::to_value(OpenAiRequest {
            model: "local-model".to_string(),
            messages: vec![OpenAiMessage {
                role: "user".to_string(),
                content: "task".to_string(),
            }],
            temperature: 0.2,
            max_output_tokens: 17,
        })
        .expect("request serializes");
        assert_eq!(body["max_tokens"], 17);
    }

    #[test]
    fn model_discovery_request_plans_use_public_provider_endpoints() {
        let openai = ProviderConnection {
            id: "openai-test".to_string(),
            provider: LlmProvider::OpenAi,
            enabled: true,
            base_url: String::new(),
            ..ProviderConnection::default()
        };
        let plan = model_discovery_request_plan(&openai, "openai-secret")
            .unwrap()
            .unwrap();
        assert_eq!(plan.method, "GET");
        assert_eq!(plan.url, "https://api.openai.com/v1/models");
        assert!(plan
            .headers
            .iter()
            .any(|(name, value)| name == "authorization" && value == "Bearer openai-secret"));
        let serialized = serde_json::to_string(&plan).unwrap();
        assert!(!serialized.contains("openai-secret"));
        assert!(serialized.contains("<redacted>"));

        let openrouter = ProviderConnection {
            id: "router-test".to_string(),
            provider: LlmProvider::OpenRouter,
            enabled: true,
            base_url: "https://openrouter.ai".to_string(),
            ..ProviderConnection::default()
        };
        let plan = model_discovery_request_plan(&openrouter, "router-secret")
            .unwrap()
            .unwrap();
        assert_eq!(plan.url, "https://openrouter.ai/api/v1/models");
        assert!(plan
            .headers
            .iter()
            .any(|(name, value)| { name == "HTTP-Referer" && value == "http://localhost:1420" }));
        assert!(plan
            .headers
            .iter()
            .any(|(name, value)| name == "X-Title" && value == "CodeMyCode"));

        let anthropic = ProviderConnection {
            id: "anthropic-test".to_string(),
            provider: LlmProvider::Anthropic,
            enabled: true,
            base_url: String::new(),
            ..ProviderConnection::default()
        };
        let plan = model_discovery_request_plan(&anthropic, "anthropic-secret")
            .unwrap()
            .unwrap();
        assert_eq!(plan.url, "https://api.anthropic.com/v1/models");
        assert!(plan
            .headers
            .iter()
            .any(|(name, value)| name == "x-api-key" && value == "anthropic-secret"));
        assert!(plan
            .headers
            .iter()
            .any(|(name, value)| name == "anthropic-version" && value == "2023-06-01"));

        let gemini = ProviderConnection {
            id: "gemini-test".to_string(),
            provider: LlmProvider::Gemini,
            enabled: true,
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            ..ProviderConnection::default()
        };
        let plan = model_discovery_request_plan(&gemini, "gemini-secret")
            .unwrap()
            .unwrap();
        assert_eq!(
            plan.url,
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        assert!(plan
            .headers
            .iter()
            .any(|(name, value)| name == "x-goog-api-key" && value == "gemini-secret"));
        assert!(!plan.url.contains("gemini-secret"));

        let local = ProviderConnection {
            id: "local-test".to_string(),
            provider: LlmProvider::OpenAiCompatible,
            enabled: true,
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            ..ProviderConnection::default()
        };
        let plan = model_discovery_request_plan(&local, "").unwrap().unwrap();
        assert_eq!(plan.url, "http://127.0.0.1:11434/v1/models");
        assert!(plan.headers.is_empty());

        let codex = ProviderConnection {
            id: "codex-test".to_string(),
            provider: LlmProvider::CodexOAuth,
            enabled: true,
            ..ProviderConnection::default()
        };
        assert!(model_discovery_request_plan(&codex, "secret")
            .unwrap()
            .is_none());
    }

    #[test]
    fn gemini_generate_content_url_uses_rpc_suffix_and_rejects_path_injection() {
        assert_eq!(
            super::gemini_generate_content_url("gemini-2.5-flash")
                .unwrap()
                .to_string(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        for malicious in [
            "../other",
            "gemini?key=secret",
            "gemini#fragment",
            "gemini/generateContent",
        ] {
            assert!(
                super::gemini_generate_content_url(malicious).is_err(),
                "{malicious}"
            );
        }
    }

    #[test]
    fn model_catalog_parsers_accept_provider_fixtures_and_filter_gemini() {
        let openai_fixture = r#"{
            "data": [
                {"id":"gpt-test","name":"GPT Test"},
                {"id":"router/model"}
            ]
        }"#;
        assert_eq!(parse_openai_model_catalog(openai_fixture).unwrap().len(), 2);
        assert_eq!(
            parse_openrouter_model_catalog(openai_fixture).unwrap()[0].id,
            "gpt-test"
        );
        assert_eq!(
            parse_local_model_catalog(openai_fixture).unwrap()[1].id,
            "router/model"
        );
        assert!(parse_openai_model_catalog(r#"{"data":[{"name":"missing-id"}]}"#).is_err());
        assert!(parse_openai_model_catalog(r#"{"data":[]}"#)
            .unwrap()
            .is_empty());
        assert!(parse_openai_model_catalog(r#"{"data":[{"id":"bad\u0001model"}]}"#).is_err());

        let anthropic_fixture = r#"{
            "data":[{"id":"claude-test","display_name":"Claude Test"}],
            "has_more":true,
            "last_id":"claude-test"
        }"#;
        let anthropic_page = parse_anthropic_page(anthropic_fixture).unwrap();
        assert_eq!(
            anthropic_page.entries[0].display_name.as_deref(),
            Some("Claude Test")
        );
        assert_eq!(anthropic_page.next.as_deref(), Some("claude-test"));

        let gemini_fixture = r#"{
            "models":[
                {"name":"  models/gemini-good  ","displayName":"Good","supportedGenerationMethods":["generateContent"]},
                {"name":"models/embed-only","supportedGenerationMethods":["embedContent"]}
            ],
            "nextPageToken":"page-2"
        }"#;
        let gemini_page = parse_gemini_page(gemini_fixture).unwrap();
        assert_eq!(gemini_page.entries.len(), 1);
        assert_eq!(gemini_page.entries[0].id, "gemini-good");
        assert_eq!(gemini_page.next.as_deref(), Some("page-2"));

        let invalid_anthropic = r#"{
            "data": [],
            "has_more": true
        }"#;
        assert!(parse_anthropic_page(invalid_anthropic).is_err());
    }

    #[test]
    fn remote_catalog_failure_preserves_manual_and_current_entries_without_secret() {
        let connection = ProviderConnection {
            id: "router-test".to_string(),
            provider: LlmProvider::OpenRouter,
            enabled: true,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            default_model: "default-model".to_string(),
            discovery_mode: DiscoveryMode::Auto,
            manual_models: vec!["manual-model".to_string()],
            ..ProviderConnection::default()
        };
        let catalog = assemble_model_catalog(
            &connection,
            Some(&ModelRoute {
                connection_id: "router-test".to_string(),
                model: "current-model".to_string(),
            }),
            Some(Err(super::LlmError::transport(
                "provider body contained TOP-SECRET-TOKEN",
            ))),
        );
        let ids: Vec<&str> = catalog
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert!(ids.contains(&"manual-model"));
        assert!(ids.contains(&"default-model"));
        assert!(ids.contains(&"current-model"));
        assert_eq!(
            catalog.warning.as_deref(),
            Some("remote model discovery failed; manual models were preserved")
        );
        assert!(!catalog
            .warning
            .as_deref()
            .unwrap()
            .contains("TOP-SECRET-TOKEN"));
    }

    #[test]
    fn malformed_remote_catalog_is_error_state_and_never_a_valid_empty_catalog() {
        let connection = ProviderConnection {
            id: "router-test".to_string(),
            provider: LlmProvider::OpenRouter,
            enabled: true,
            default_model: "default-model".to_string(),
            manual_models: vec!["manual-model".to_string()],
            ..ProviderConnection::default()
        };
        let catalog = assemble_model_catalog(
            &connection,
            Some(&ModelRoute {
                connection_id: connection.id.clone(),
                model: "current-model".to_string(),
            }),
            Some(Err(super::LlmError::parse(
                "model discovery response contained a malformed model entry",
            ))),
        );
        assert_eq!(
            catalog.error_code,
            Some(ModelCatalogErrorCode::RemoteUnavailable)
        );
        assert!(catalog
            .entries
            .iter()
            .all(|entry| { matches!(entry.source, ModelSource::Current | ModelSource::Manual) }));
        assert!(catalog
            .entries
            .iter()
            .any(|entry| entry.id == "current-model"));
        assert!(catalog
            .entries
            .iter()
            .any(|entry| entry.id == "manual-model"));
    }

    #[test]
    fn remote_catalog_limit_never_evicts_current_or_manual_models() {
        let connection = ProviderConnection {
            id: "router-test".to_string(),
            provider: LlmProvider::OpenRouter,
            default_model: "default-model".to_string(),
            manual_models: vec!["manual-model".to_string()],
            ..ProviderConnection::default()
        };
        let remote_entries = (0..super::MODEL_DISCOVERY_MAX_MODELS)
            .map(|index| ModelCatalogEntry {
                id: format!("remote-{index}"),
                display_name: None,
                source: ModelSource::Remote,
            })
            .collect();
        let catalog = assemble_model_catalog(
            &connection,
            Some(&ModelRoute {
                connection_id: connection.id.clone(),
                model: "current-model".to_string(),
            }),
            Some(Ok(RemoteCatalog {
                entries: remote_entries,
                truncated: false,
            })),
        );

        assert!(!catalog.truncated);
        assert_eq!(catalog.entries[0].id, "current-model");
        assert!(catalog
            .entries
            .iter()
            .any(|entry| entry.id == "manual-model"));
        assert_eq!(
            catalog
                .entries
                .iter()
                .filter(|entry| entry.source == ModelSource::Remote)
                .count(),
            super::MODEL_DISCOVERY_MAX_MODELS
        );
    }

    #[tokio::test]
    async fn codex_catalog_is_manual_only_and_marks_automatic_discovery_unsupported() {
        let connection = ProviderConnection {
            id: "codex-test".to_string(),
            provider: LlmProvider::CodexOAuth,
            enabled: true,
            default_model: "codex-default".to_string(),
            discovery_mode: DiscoveryMode::AutoAndManual,
            manual_models: vec!["codex-manual".to_string()],
            ..ProviderConnection::default()
        };
        let catalog = super::discover_connection_models(
            &connection,
            "",
            Some(&ModelRoute {
                connection_id: "codex-test".to_string(),
                model: "codex-current".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(!catalog.automatic_supported);
        let ids: Vec<&str> = catalog
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert!(ids.contains(&"codex-manual"));
        assert!(ids.contains(&"codex-default"));
        assert!(ids.contains(&"codex-current"));
    }
}
