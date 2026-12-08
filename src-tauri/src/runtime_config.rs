use crate::llm::LlmProvider;
use reqwest::Url;
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;

pub const DEFAULT_SCHEMA_VERSION: u32 = 3;
pub const DEFAULT_MAX_INPUT_TOKENS: u32 = 24_000;
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 4_096;
pub const DEFAULT_MAX_TOTAL_TOKENS: u32 = 60_000;
pub const DEFAULT_MAX_STEPS: u32 = 10;

const CHROME_DEVTOOLS_ID: &str = "chrome-devtools";
const CONTEXT7_ID: &str = "context7";
pub const SECRET_PLACEHOLDER: &str = "__CODEMYCODE_SECRET_SAVED__";
const MAX_CONNECTIONS: usize = 128;
const MAX_MANUAL_MODELS: usize = 512;
const MAX_MODEL_ID_BYTES: usize = 256;
const MAX_SERVER_ID_BYTES: usize = 100;
const MAX_STABLE_ID_BYTES: usize = 128;
const MIN_MCP_TIMEOUT_MS: u64 = 100;
const MAX_MCP_TIMEOUT_MS: u64 = 300_000;

#[derive(Serialize, Clone)]
pub struct RuntimeConfig {
    pub schema_version: u32,
    pub connections: Vec<ProviderConnection>,
    pub new_chat_route: ModelRoute,
    #[serde(default)]
    pub default_fallbacks: Vec<ModelRoute>,
    pub agent_overrides: Vec<AgentModelOverride>,
    #[serde(default)]
    pub agent_tuning: Vec<AgentRuntimeTuning>,
    pub runtime_limits: RuntimeLimits,
    pub mcp_servers: Vec<McpServerConfig>,

    // These fields are kept as an in-memory compatibility mirror for the existing backend
    // helpers and old Rust callers. They are deliberately absent from v3 JSON; routing reads
    // the canonical routes/tuning fields and budgets read the canonical limit fields.
    #[serde(skip)]
    pub default_profile: AgentRuntimeProfile,
    #[serde(skip)]
    pub agent_profiles: Vec<AgentRuntimeProfile>,
    #[serde(skip)]
    #[allow(dead_code)]
    pub execution_mode: ExecutionMode,
}

impl PartialEq for RuntimeConfig {
    fn eq(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.connections == other.connections
            && self.new_chat_route == other.new_chat_route
            && self.default_fallbacks == other.default_fallbacks
            && self.agent_overrides == other.agent_overrides
            && self.agent_tuning == other.agent_tuning
            && self.runtime_limits == other.runtime_limits
            && self.mcp_servers == other.mcp_servers
    }
}

impl Eq for RuntimeConfig {}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RuntimeConfigWire {
    #[serde(default)]
    schema_version: Option<u32>,
    #[serde(default)]
    connections: Option<Vec<ProviderConnection>>,
    #[serde(default)]
    new_chat_route: Option<ModelRoute>,
    #[serde(default)]
    default_fallbacks: Option<Vec<ModelRoute>>,
    #[serde(default)]
    agent_overrides: Option<Vec<AgentModelOverride>>,
    #[serde(default)]
    agent_tuning: Option<Vec<AgentRuntimeTuning>>,
    #[serde(default)]
    runtime_limits: Option<RuntimeLimits>,
    #[serde(default)]
    mcp_servers: Option<Vec<McpServerConfig>>,

    // v1 compatibility input only.
    #[serde(default)]
    default_profile: Option<AgentRuntimeProfile>,
    #[serde(default)]
    agent_profiles: Option<Vec<AgentRuntimeProfile>>,
    #[serde(default)]
    execution_mode: Option<ExecutionMode>,
}

impl<'de> Deserialize<'de> for RuntimeConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeConfigWire::deserialize(deserializer)?;
        let version = wire.schema_version.unwrap_or_else(|| {
            if wire.default_fallbacks.is_some() || wire.agent_tuning.is_some() {
                DEFAULT_SCHEMA_VERSION
            } else if wire.new_chat_route.is_some() || wire.agent_overrides.is_some() {
                2
            } else {
                1
            }
        });

        if version > DEFAULT_SCHEMA_VERSION {
            return Err(D::Error::custom(format!(
                "unsupported runtime schema_version {}; this build supports version {}",
                version, DEFAULT_SCHEMA_VERSION
            )));
        }

        let legacy_profiles = wire.agent_profiles.unwrap_or_default();
        let legacy_default = wire
            .default_profile
            .or_else(|| {
                legacy_profiles
                    .iter()
                    .find(|profile| profile.agent_id == "*")
                    .cloned()
            })
            .unwrap_or_default();
        let connections = wire.connections.unwrap_or_else(default_connections);
        let new_chat_route = wire
            .new_chat_route
            .or_else(|| Some(legacy_default.primary.clone()))
            .unwrap_or_else(|| default_agent_profile().primary);

        let has_v2_agent_overrides = wire.agent_overrides.is_some();
        let agent_overrides = match wire.agent_overrides {
            Some(overrides) => overrides,
            None => legacy_profiles
                .clone()
                .into_iter()
                .filter(|profile| profile.agent_id != "*" && profile.agent_id != "ceo")
                .map(|profile| AgentModelOverride {
                    agent_id: profile.agent_id,
                    route: profile.primary,
                })
                .collect(),
        };
        if version >= DEFAULT_SCHEMA_VERSION
            && has_v2_agent_overrides
            && agent_overrides
                .iter()
                .any(|item| item.agent_id.trim() == "ceo")
        {
            return Err(D::Error::custom(
                "agent override for 'ceo' is invalid; CEO inherits the chat route",
            ));
        }

        let legacy_limits = RuntimeLimits {
            max_input_tokens: if legacy_default.max_input_tokens == 0 {
                DEFAULT_MAX_INPUT_TOKENS
            } else {
                legacy_default.max_input_tokens
            },
            max_output_tokens: if legacy_default.max_output_tokens == 0 {
                DEFAULT_MAX_OUTPUT_TOKENS
            } else {
                legacy_default.max_output_tokens
            },
            max_total_tokens: if legacy_default.max_total_tokens == 0 {
                DEFAULT_MAX_TOTAL_TOKENS
            } else {
                legacy_default.max_total_tokens
            },
            max_steps: if legacy_default.max_steps == 0 {
                DEFAULT_MAX_STEPS
            } else {
                legacy_default.max_steps
            },
        };

        let default_fallbacks = wire
            .default_fallbacks
            .unwrap_or_else(|| legacy_default.fallbacks.clone());
        let agent_tuning = wire.agent_tuning.unwrap_or_else(|| {
            // v1 CEO primaries were not allowed to replace the chat route in the canonical
            // model. Preserve them as the first CEO fallback instead of dropping them.
            legacy_profiles
                .iter()
                .filter(|profile| profile.agent_id != "*")
                .map(|profile| {
                    let mut fallbacks = Vec::new();
                    if profile.agent_id == "ceo" {
                        fallbacks.push(profile.primary.clone());
                    }
                    fallbacks.extend(profile.fallbacks.clone());
                    AgentRuntimeTuning {
                        agent_id: profile.agent_id.clone(),
                        fallbacks,
                        max_input_tokens: profile.max_input_tokens,
                        max_output_tokens: profile.max_output_tokens,
                        max_total_tokens: profile.max_total_tokens,
                        max_steps: profile.max_steps,
                    }
                })
                .collect()
        });

        let mut config = Self {
            schema_version: DEFAULT_SCHEMA_VERSION,
            connections,
            new_chat_route,
            default_fallbacks,
            agent_overrides,
            agent_tuning,
            runtime_limits: wire.runtime_limits.unwrap_or(legacy_limits),
            mcp_servers: wire.mcp_servers.unwrap_or_else(builtin_mcp_servers),
            default_profile: AgentRuntimeProfile::default(),
            agent_profiles: Vec::new(),
            execution_mode: wire.execution_mode.unwrap_or_default(),
        };
        config.normalize_in_place().map_err(D::Error::custom)?;
        Ok(config)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct RuntimeLimits {
    pub max_input_tokens: u32,
    pub max_output_tokens: u32,
    pub max_total_tokens: u32,
    pub max_steps: u32,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_input_tokens: DEFAULT_MAX_INPUT_TOKENS,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            max_total_tokens: DEFAULT_MAX_TOTAL_TOKENS,
            max_steps: DEFAULT_MAX_STEPS,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct ProviderConnection {
    pub id: String,
    pub display_name: String,
    pub provider: LlmProvider,
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    pub default_model: String,
    pub discovery_mode: DiscoveryMode,
    pub manual_models: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryMode {
    #[serde(alias = "Auto")]
    Auto,
    #[serde(alias = "Manual")]
    Manual,
    #[serde(alias = "AutoAndManual")]
    AutoAndManual,
}

impl Default for DiscoveryMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ModelRoute {
    pub connection_id: String,
    pub model: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentModelOverride {
    pub agent_id: String,
    pub route: ModelRoute,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct AgentRuntimeTuning {
    pub agent_id: String,
    pub fallbacks: Vec<ModelRoute>,
    pub max_input_tokens: u32,
    pub max_output_tokens: u32,
    pub max_total_tokens: u32,
    pub max_steps: u32,
}

impl Default for AgentRuntimeTuning {
    fn default() -> Self {
        Self {
            agent_id: String::new(),
            fallbacks: Vec::new(),
            max_input_tokens: DEFAULT_MAX_INPUT_TOKENS,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            max_total_tokens: DEFAULT_MAX_TOTAL_TOKENS,
            max_steps: DEFAULT_MAX_STEPS,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct AgentRuntimeProfile {
    pub agent_id: String,
    pub primary: ModelRoute,
    pub fallbacks: Vec<ModelRoute>,
    pub max_input_tokens: u32,
    pub max_output_tokens: u32,
    pub max_total_tokens: u32,
    pub max_steps: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAgentProfile {
    pub agent_id: String,
    pub routes: Vec<ModelRoute>,
    pub max_input_tokens: u32,
    pub max_output_tokens: u32,
    pub max_total_tokens: u32,
    pub max_steps: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum ExecutionMode {
    Restrictive,
    Controlled,
    Autonomous,
}

impl Default for ExecutionMode {
    fn default() -> Self {
        Self::Controlled
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    #[serde(alias = "Stdio")]
    Stdio,
    #[serde(alias = "StreamableHttp")]
    StreamableHttp,
    #[serde(alias = "Sse")]
    Sse,
}

impl Default for McpTransport {
    fn default() -> Self {
        Self::Stdio
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct McpKeyValue {
    pub key: String,
    pub value: String,
    pub secret: bool,
}

impl Default for McpKeyValue {
    fn default() -> Self {
        Self {
            key: String::new(),
            value: String::new(),
            secret: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct McpServerConfig {
    pub id: String,
    pub display_name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<McpKeyValue>,
    pub url: Option<String>,
    pub headers: Vec<McpKeyValue>,
    pub startup_timeout_ms: u64,
    pub request_timeout_ms: u64,
    pub auto_start: bool,
    pub disabled: bool,
    pub required: bool,
    pub builtin: bool,
}

impl fmt::Debug for ProviderConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderConnection")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("provider", &self.provider)
            .field("enabled", &self.enabled)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &(!self.api_key.is_empty()).then_some("<redacted>"),
            )
            .field("default_model", &self.default_model)
            .field("discovery_mode", &self.discovery_mode)
            .field("manual_models", &self.manual_models)
            .finish()
    }
}

impl fmt::Debug for McpKeyValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = if self.secret {
            "<redacted>"
        } else {
            self.value.as_str()
        };
        formatter
            .debug_struct("McpKeyValue")
            .field("key", &self.key)
            .field("value", &value)
            .field("secret", &self.secret)
            .finish()
    }
}

impl fmt::Debug for McpServerConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpServerConfig")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &self.env)
            .field("url", &self.url)
            .field("headers", &self.headers)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("auto_start", &self.auto_start)
            .field("disabled", &self.disabled)
            .field("required", &self.required)
            .field("builtin", &self.builtin)
            .finish()
    }
}

impl fmt::Debug for RuntimeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeConfig")
            .field("schema_version", &self.schema_version)
            .field("connections", &self.connections)
            .field("new_chat_route", &self.new_chat_route)
            .field("default_fallbacks", &self.default_fallbacks)
            .field("agent_overrides", &self.agent_overrides)
            .field("agent_tuning", &self.agent_tuning)
            .field("runtime_limits", &self.runtime_limits)
            .field("mcp_servers", &self.mcp_servers)
            .finish()
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let mut config = Self {
            schema_version: DEFAULT_SCHEMA_VERSION,
            connections: default_connections(),
            new_chat_route: default_agent_profile().primary,
            default_fallbacks: Vec::new(),
            agent_overrides: Vec::new(),
            agent_tuning: Vec::new(),
            runtime_limits: RuntimeLimits::default(),
            mcp_servers: builtin_mcp_servers(),
            default_profile: AgentRuntimeProfile::default(),
            agent_profiles: Vec::new(),
            execution_mode: ExecutionMode::Controlled,
        };
        config.sync_legacy_mirrors();
        config
    }
}

impl Default for ProviderConnection {
    fn default() -> Self {
        Self {
            id: String::new(),
            display_name: String::new(),
            provider: LlmProvider::OpenRouter,
            enabled: false,
            base_url: String::new(),
            api_key: String::new(),
            default_model: String::new(),
            discovery_mode: DiscoveryMode::Auto,
            manual_models: Vec::new(),
        }
    }
}

impl Default for AgentRuntimeProfile {
    fn default() -> Self {
        default_agent_profile()
    }
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            display_name: String::new(),
            transport: McpTransport::Stdio,
            command: None,
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            url: None,
            headers: Vec::new(),
            startup_timeout_ms: 30_000,
            request_timeout_ms: 60_000,
            auto_start: false,
            disabled: false,
            required: false,
            builtin: false,
        }
    }
}

#[derive(Serialize)]
struct McpSecretIdentityKeyValue {
    key: String,
    secret: bool,
    value: String,
}

#[derive(Serialize)]
struct McpSecretIdentityMaterial {
    transport: &'static str,
    command: Option<String>,
    args: Vec<String>,
    cwd: Option<String>,
    env: Vec<McpSecretIdentityKeyValue>,
    url: Option<String>,
    headers: Vec<McpSecretIdentityKeyValue>,
}

pub fn mcp_secret_identity_digest(server: &McpServerConfig) -> Result<String, String> {
    let (transport, command, args, cwd, env, url, headers) = match server.transport {
        McpTransport::Stdio => (
            "stdio",
            server
                .command
                .as_deref()
                .map(|value| value.trim().to_string()),
            server.args.iter().cloned().collect(),
            server.cwd.as_deref().map(|value| value.trim().to_string()),
            stable_secret_identity_values(&server.env, false),
            None,
            Vec::new(),
        ),
        McpTransport::StreamableHttp => (
            "streamable_http",
            None,
            Vec::new(),
            None,
            Vec::new(),
            Some(normalize_base_url(
                server.url.as_deref().unwrap_or_default(),
            )?),
            stable_secret_identity_values(&server.headers, true),
        ),
        McpTransport::Sse => (
            "sse",
            None,
            Vec::new(),
            None,
            Vec::new(),
            Some(normalize_base_url(
                server.url.as_deref().unwrap_or_default(),
            )?),
            stable_secret_identity_values(&server.headers, true),
        ),
    };
    let material = McpSecretIdentityMaterial {
        transport,
        command,
        args,
        cwd,
        env,
        url,
        headers,
    };
    let bytes = serde_json::to_vec(&material)
        .map_err(|_| "failed to encode MCP secret identity".to_string())?;
    let digest = Sha256::digest(bytes);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn stable_secret_identity_values(
    values: &[McpKeyValue],
    case_insensitive_keys: bool,
) -> Vec<McpSecretIdentityKeyValue> {
    let mut normalized = values
        .iter()
        .map(|item| McpSecretIdentityKeyValue {
            key: if case_insensitive_keys {
                item.key.trim().to_ascii_lowercase()
            } else {
                item.key.trim().to_string()
            },
            secret: item.secret,
            value: if item.secret {
                "<secret>".to_string()
            } else {
                item.value.clone()
            },
        })
        .collect::<Vec<_>>();
    normalized.sort_by(|left, right| {
        left.key
            .cmp(&right.key)
            .then(left.secret.cmp(&right.secret))
            .then(left.value.cmp(&right.value))
    });
    normalized
}

impl RuntimeConfig {
    pub fn reconcile_builtins(&mut self) {
        reconcile_builtins(&mut self.mcp_servers);
    }

    pub fn sync_legacy_mirrors(&mut self) {
        self.default_profile = AgentRuntimeProfile {
            agent_id: "*".to_string(),
            primary: self.new_chat_route.clone(),
            fallbacks: self.default_fallbacks.clone(),
            max_input_tokens: self.runtime_limits.max_input_tokens,
            max_output_tokens: self.runtime_limits.max_output_tokens,
            max_total_tokens: self.runtime_limits.max_total_tokens,
            max_steps: self.runtime_limits.max_steps,
        };
        let mut profiles = Vec::new();
        for item in &self.agent_overrides {
            let tuning = self
                .agent_tuning
                .iter()
                .find(|tuning| tuning.agent_id == item.agent_id);
            profiles.push(AgentRuntimeProfile {
                agent_id: item.agent_id.clone(),
                primary: item.route.clone(),
                fallbacks: tuning
                    .map(|tuning| tuning.fallbacks.clone())
                    .unwrap_or_else(|| self.default_fallbacks.clone()),
                max_input_tokens: tuning
                    .map(|tuning| tuning.max_input_tokens)
                    .unwrap_or(self.runtime_limits.max_input_tokens),
                max_output_tokens: tuning
                    .map(|tuning| tuning.max_output_tokens)
                    .unwrap_or(self.runtime_limits.max_output_tokens),
                max_total_tokens: tuning
                    .map(|tuning| tuning.max_total_tokens)
                    .unwrap_or(self.runtime_limits.max_total_tokens),
                max_steps: tuning
                    .map(|tuning| tuning.max_steps)
                    .unwrap_or(self.runtime_limits.max_steps),
            });
        }
        for tuning in &self.agent_tuning {
            if tuning.agent_id == "ceo"
                || profiles
                    .iter()
                    .any(|profile| profile.agent_id == tuning.agent_id)
            {
                continue;
            }
            profiles.push(AgentRuntimeProfile {
                agent_id: tuning.agent_id.clone(),
                primary: self.new_chat_route.clone(),
                fallbacks: tuning.fallbacks.clone(),
                max_input_tokens: tuning.max_input_tokens,
                max_output_tokens: tuning.max_output_tokens,
                max_total_tokens: tuning.max_total_tokens,
                max_steps: tuning.max_steps,
            });
        }
        if let Some(tuning) = self
            .agent_tuning
            .iter()
            .find(|tuning| tuning.agent_id == "ceo")
        {
            profiles.push(AgentRuntimeProfile {
                agent_id: "ceo".to_string(),
                primary: self.new_chat_route.clone(),
                fallbacks: tuning.fallbacks.clone(),
                max_input_tokens: tuning.max_input_tokens,
                max_output_tokens: tuning.max_output_tokens,
                max_total_tokens: tuning.max_total_tokens,
                max_steps: tuning.max_steps,
            });
        }
        self.agent_profiles = profiles;
    }

    pub fn normalize_in_place(&mut self) -> Result<(), String> {
        self.schema_version = DEFAULT_SCHEMA_VERSION;
        if self.connections.len() > MAX_CONNECTIONS {
            return Err(format!(
                "runtime contains too many provider connections (maximum {})",
                MAX_CONNECTIONS
            ));
        }
        for connection in &mut self.connections {
            connection.normalize()?;
        }
        // Reconcile the protected definitions before validating their transport-specific
        // fields. A stale v1/custom payload must not be able to make an incorporated server
        // disappear or turn its immutable command into an invalid remote transport.
        reconcile_builtins(&mut self.mcp_servers);
        normalize_route(&mut self.new_chat_route)?;
        for fallback in &mut self.default_fallbacks {
            normalize_route(fallback)?;
        }
        for override_item in &mut self.agent_overrides {
            override_item.agent_id = override_item.agent_id.trim().to_string();
            reject_secret_placeholder(&override_item.agent_id, "agent override id")?;
        }
        if self
            .agent_overrides
            .iter()
            .any(|item| item.agent_id == "ceo")
        {
            return Err("agent override for 'ceo' is invalid; CEO inherits the chat route".into());
        }
        for override_item in &mut self.agent_overrides {
            normalize_route(&mut override_item.route)?;
        }
        let mut tuning_ids = HashSet::new();
        for tuning in &mut self.agent_tuning {
            tuning.agent_id = tuning.agent_id.trim().to_string();
            reject_secret_placeholder(&tuning.agent_id, "agent tuning id")?;
            if tuning.agent_id == "*" {
                return Err("agent tuning id '*' is reserved for the default profile".into());
            }
            validate_stable_id(&tuning.agent_id, "agent tuning id")?;
            if !tuning_ids.insert(tuning.agent_id.clone()) {
                return Err(format!(
                    "agent tuning id '{}' is duplicated",
                    tuning.agent_id
                ));
            }
            if tuning.max_input_tokens == 0 {
                tuning.max_input_tokens = DEFAULT_MAX_INPUT_TOKENS;
            }
            if tuning.max_output_tokens == 0 {
                tuning.max_output_tokens = DEFAULT_MAX_OUTPUT_TOKENS;
            }
            if tuning.max_total_tokens == 0 {
                tuning.max_total_tokens = DEFAULT_MAX_TOTAL_TOKENS;
            }
            if tuning.max_steps == 0 {
                tuning.max_steps = DEFAULT_MAX_STEPS;
            }
            validate_runtime_limits(&RuntimeLimits {
                max_input_tokens: tuning.max_input_tokens,
                max_output_tokens: tuning.max_output_tokens,
                max_total_tokens: tuning.max_total_tokens,
                max_steps: tuning.max_steps,
            })
            .map_err(|error| format!("agent tuning '{}': {}", tuning.agent_id, error))?;
            for fallback in &mut tuning.fallbacks {
                normalize_route(fallback)?;
            }
        }
        for server in &mut self.mcp_servers {
            normalize_mcp_server(server)?;
        }
        reconcile_builtins(&mut self.mcp_servers);
        self.sync_legacy_mirrors();
        self.validate()
    }

    #[allow(dead_code)]
    pub fn profile_for_agent(&self, agent_id: &str) -> &AgentRuntimeProfile {
        self.agent_profiles
            .iter()
            .find(|profile| profile.agent_id == agent_id)
            .unwrap_or(&self.default_profile)
    }

    #[allow(dead_code)]
    pub fn route_for_agent(&self, agent_id: &str) -> Result<ModelRoute, String> {
        if agent_id.trim().is_empty() {
            return Err("agent id cannot be empty".to_string());
        }
        let route = if agent_id == "ceo" {
            self.new_chat_route.clone()
        } else {
            self.agent_overrides
                .iter()
                .find(|item| item.agent_id == agent_id)
                .map(|item| item.route.clone())
                .unwrap_or_else(|| self.new_chat_route.clone())
        };
        validate_route(
            &route,
            &self.connections,
            &format!("agent '{}' route", agent_id),
        )?;
        Ok(route)
    }

    pub fn validate_route(&self, route: &ModelRoute, label: &str) -> Result<(), String> {
        validate_route(route, &self.connections, label)
    }

    #[allow(dead_code)]
    pub fn resolved_profile(&self, agent_id: &str) -> Result<ResolvedAgentProfile, String> {
        self.validate()?;
        self.resolved_profile_for_chat(agent_id, &self.new_chat_route)
    }

    pub fn resolved_profile_for_chat(
        &self,
        agent_id: &str,
        chat_route: &ModelRoute,
    ) -> Result<ResolvedAgentProfile, String> {
        self.validate_route(chat_route, "chat route")?;
        let route = if agent_id == "ceo" {
            chat_route.clone()
        } else {
            self.agent_overrides
                .iter()
                .find(|item| item.agent_id == agent_id)
                .map(|item| item.route.clone())
                .unwrap_or_else(|| chat_route.clone())
        };
        self.validate_route(&route, &format!("agent '{}' primary route", agent_id))?;
        let tuning = self
            .agent_tuning
            .iter()
            .find(|tuning| tuning.agent_id == agent_id);
        let fallback_routes = tuning
            .map(|tuning| tuning.fallbacks.as_slice())
            .unwrap_or(self.default_fallbacks.as_slice());
        let mut routes = vec![route];
        for fallback in fallback_routes {
            self.validate_route(fallback, &format!("agent '{}' fallback route", agent_id))?;
            if !routes.contains(fallback) {
                routes.push(fallback.clone());
            }
        }
        let limits = tuning
            .map(|tuning| RuntimeLimits {
                max_input_tokens: tuning.max_input_tokens,
                max_output_tokens: tuning.max_output_tokens,
                max_total_tokens: tuning.max_total_tokens,
                max_steps: tuning.max_steps,
            })
            .unwrap_or_else(|| self.runtime_limits.clone());
        Ok(ResolvedAgentProfile {
            agent_id: agent_id.to_string(),
            routes,
            max_input_tokens: limits.max_input_tokens,
            max_output_tokens: limits.max_output_tokens,
            max_total_tokens: limits.max_total_tokens,
            max_steps: limits.max_steps,
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != DEFAULT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported runtime schema_version {}; this build supports version {}",
                self.schema_version, DEFAULT_SCHEMA_VERSION
            ));
        }
        validate_runtime_limits(&self.runtime_limits)?;

        let mut connection_ids = HashSet::new();
        for connection in &self.connections {
            let id = connection.id.trim();
            if id.is_empty() {
                return Err("runtime connection id cannot be empty".to_string());
            }
            if id != connection.id {
                return Err(format!(
                    "runtime connection id '{}' cannot have surrounding whitespace",
                    connection.id
                ));
            }
            validate_stable_id(id, "runtime connection id")?;
            if !connection_ids.insert(id.to_string()) {
                return Err(format!("runtime connection id '{}' is duplicated", id));
            }
            validate_connection_endpoint(connection)
                .map_err(|error| format!("runtime connection '{}': {}", id, error))?;
            if connection.manual_models.len() > MAX_MANUAL_MODELS {
                return Err(format!(
                    "runtime connection '{}' has too many manual models",
                    id
                ));
            }
            for model in &connection.manual_models {
                validate_model_id(model).map_err(|error| {
                    format!("runtime connection '{}' manual model: {}", id, error)
                })?;
            }
        }

        validate_route(&self.new_chat_route, &self.connections, "new_chat_route")?;
        for (index, fallback) in self.default_fallbacks.iter().enumerate() {
            validate_route(
                fallback,
                &self.connections,
                &format!("default fallback {}", index),
            )?;
        }

        let mut override_ids = HashSet::new();
        for item in &self.agent_overrides {
            if item.agent_id.trim().is_empty() {
                return Err("agent override id cannot be empty".to_string());
            }
            if item.agent_id.trim() != item.agent_id {
                return Err(format!(
                    "agent override id '{}' cannot have surrounding whitespace",
                    item.agent_id
                ));
            }
            validate_stable_id(&item.agent_id, "agent override id")?;
            if item.agent_id == "ceo" {
                return Err(
                    "agent override for 'ceo' is not allowed; CEO always uses new_chat_route"
                        .to_string(),
                );
            }
            if !override_ids.insert(item.agent_id.clone()) {
                return Err(format!(
                    "agent override id '{}' is duplicated",
                    item.agent_id
                ));
            }
            validate_route(
                &item.route,
                &self.connections,
                &format!("agent override '{}'", item.agent_id),
            )?;
        }

        let mut tuning_ids = HashSet::new();
        for tuning in &self.agent_tuning {
            if tuning.agent_id.trim().is_empty() || tuning.agent_id.trim() != tuning.agent_id {
                return Err("agent tuning id cannot be empty or padded".to_string());
            }
            validate_stable_id(&tuning.agent_id, "agent tuning id")?;
            if !tuning_ids.insert(tuning.agent_id.clone()) {
                return Err(format!(
                    "agent tuning id '{}' is duplicated",
                    tuning.agent_id
                ));
            }
            validate_runtime_limits(&RuntimeLimits {
                max_input_tokens: tuning.max_input_tokens,
                max_output_tokens: tuning.max_output_tokens,
                max_total_tokens: tuning.max_total_tokens,
                max_steps: tuning.max_steps,
            })
            .map_err(|error| format!("agent tuning '{}': {}", tuning.agent_id, error))?;
            for (index, fallback) in tuning.fallbacks.iter().enumerate() {
                validate_route(
                    fallback,
                    &self.connections,
                    &format!("agent tuning '{}' fallback {}", tuning.agent_id, index),
                )?;
            }
        }

        let mut server_ids = HashSet::new();
        for server in &self.mcp_servers {
            if !server_ids.insert(server.id.clone()) {
                return Err(format!("MCP server id '{}' is duplicated", server.id));
            }
            validate_mcp_server(server)?;
        }
        validate_builtin_set(&self.mcp_servers)
    }
}

impl ProviderConnection {
    pub fn normalize(&mut self) -> Result<(), String> {
        self.id = self.id.trim().to_string();
        reject_secret_placeholder(&self.id, "runtime connection id")?;
        if !self.id.is_empty() {
            validate_stable_id(&self.id, "runtime connection id")?;
        }
        self.display_name = self.display_name.trim().to_string();
        reject_secret_placeholder(&self.display_name, "runtime connection display_name")?;
        self.base_url = normalize_base_url(&self.base_url)?;
        reject_secret_placeholder(&self.base_url, "runtime connection base_url")?;
        self.api_key = self.api_key.trim().to_string();
        self.default_model = self.default_model.trim().to_string();
        reject_secret_placeholder(&self.default_model, "runtime connection default_model")?;
        self.manual_models = normalize_model_list(&self.manual_models)?;
        Ok(())
    }
}

pub fn reconcile_builtins(servers: &mut Vec<McpServerConfig>) {
    for builtin in builtin_mcp_servers() {
        if let Some(index) = servers.iter().position(|server| server.id == builtin.id) {
            let disabled = servers[index].disabled;
            servers[index] = builtin;
            servers[index].disabled = disabled;
            let mut duplicate_index = index + 1;
            while duplicate_index < servers.len() {
                if servers[duplicate_index].id == servers[index].id {
                    servers.remove(duplicate_index);
                } else {
                    duplicate_index += 1;
                }
            }
        } else {
            servers.push(builtin);
        }
    }
}

pub fn builtin_mcp_servers() -> Vec<McpServerConfig> {
    vec![
        McpServerConfig {
            id: CHROME_DEVTOOLS_ID.to_string(),
            display_name: "Chrome DevTools".to_string(),
            transport: McpTransport::Stdio,
            command: Some("npx".to_string()),
            args: vec!["-y".to_string(), "chrome-devtools-mcp@latest".to_string()],
            cwd: None,
            env: Vec::new(),
            url: None,
            headers: Vec::new(),
            startup_timeout_ms: 30_000,
            request_timeout_ms: 60_000,
            auto_start: true,
            disabled: false,
            required: true,
            builtin: true,
        },
        McpServerConfig {
            id: CONTEXT7_ID.to_string(),
            display_name: "Context7".to_string(),
            transport: McpTransport::Stdio,
            command: Some("npx".to_string()),
            args: vec!["-y".to_string(), "@upstash/context7-mcp@latest".to_string()],
            cwd: None,
            env: Vec::new(),
            url: None,
            headers: Vec::new(),
            startup_timeout_ms: 30_000,
            request_timeout_ms: 60_000,
            auto_start: true,
            disabled: false,
            required: true,
            builtin: true,
        },
    ]
}

pub fn default_openrouter_connection() -> ProviderConnection {
    ProviderConnection {
        id: "openrouter".to_string(),
        display_name: "OpenRouter".to_string(),
        provider: LlmProvider::OpenRouter,
        enabled: true,
        base_url: "https://openrouter.ai/api/v1".to_string(),
        api_key: String::new(),
        default_model: "google/gemini-2.5-flash".to_string(),
        discovery_mode: DiscoveryMode::AutoAndManual,
        manual_models: Vec::new(),
    }
}

pub fn default_anthropic_connection() -> ProviderConnection {
    ProviderConnection {
        id: "anthropic".to_string(),
        display_name: "Anthropic".to_string(),
        provider: LlmProvider::Anthropic,
        enabled: false,
        base_url: "https://api.anthropic.com/v1".to_string(),
        api_key: String::new(),
        default_model: "claude-3-5-sonnet-latest".to_string(),
        discovery_mode: DiscoveryMode::AutoAndManual,
        manual_models: Vec::new(),
    }
}

pub fn default_local_connection() -> ProviderConnection {
    ProviderConnection {
        id: "local".to_string(),
        display_name: "Local OpenAI-compatible".to_string(),
        provider: LlmProvider::OpenAiCompatible,
        enabled: false,
        base_url: "http://localhost:11434/v1".to_string(),
        api_key: String::new(),
        default_model: "llama3".to_string(),
        discovery_mode: DiscoveryMode::AutoAndManual,
        manual_models: Vec::new(),
    }
}

pub fn default_agent_profile() -> AgentRuntimeProfile {
    AgentRuntimeProfile {
        agent_id: "*".to_string(),
        primary: ModelRoute {
            connection_id: "openrouter".to_string(),
            model: "google/gemini-2.5-flash".to_string(),
        },
        fallbacks: Vec::new(),
        max_input_tokens: DEFAULT_MAX_INPUT_TOKENS,
        max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
        max_total_tokens: DEFAULT_MAX_TOTAL_TOKENS,
        max_steps: DEFAULT_MAX_STEPS,
    }
}

fn default_connections() -> Vec<ProviderConnection> {
    vec![
        default_openrouter_connection(),
        default_anthropic_connection(),
        default_local_connection(),
    ]
}

fn validate_runtime_limits(limits: &RuntimeLimits) -> Result<(), String> {
    if limits.max_input_tokens == 0 {
        return Err("runtime max_input_tokens must be greater than zero".to_string());
    }
    if limits.max_output_tokens == 0 {
        return Err("runtime max_output_tokens must be greater than zero".to_string());
    }
    if limits.max_total_tokens == 0 {
        return Err("runtime max_total_tokens must be greater than zero".to_string());
    }
    if limits.max_output_tokens > limits.max_total_tokens {
        return Err("runtime max_output_tokens cannot exceed max_total_tokens".to_string());
    }
    if !(1..=50).contains(&limits.max_steps) {
        return Err("runtime max_steps must be between 1 and 50".to_string());
    }
    Ok(())
}

fn validate_route(
    route: &ModelRoute,
    connections: &[ProviderConnection],
    label: &str,
) -> Result<(), String> {
    if route.connection_id.trim().is_empty() {
        return Err(format!(
            "{} contains a route with an empty connection_id",
            label
        ));
    }
    validate_model_id(&route.model)
        .map_err(|error| format!("{} has an invalid model: {}", label, error))?;
    let connection = connections
        .iter()
        .find(|connection| connection.id == route.connection_id)
        .ok_or_else(|| {
            format!(
                "{} points to unknown connection '{}'",
                label, route.connection_id
            )
        })?;
    if !connection.enabled {
        return Err(format!(
            "{} points to disabled connection '{}'",
            label, connection.id
        ));
    }
    Ok(())
}

fn normalize_route(route: &mut ModelRoute) -> Result<(), String> {
    route.connection_id = route.connection_id.trim().to_string();
    route.model = route.model.trim().to_string();
    reject_secret_placeholder(&route.connection_id, "route connection_id")?;
    reject_secret_placeholder(&route.model, "route model")?;
    validate_model_id(&route.model)
}

fn validate_model_id(model: &str) -> Result<(), String> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return Err("model cannot be empty".to_string());
    }
    if trimmed.len() > MAX_MODEL_ID_BYTES {
        return Err(format!("model id exceeds {} bytes", MAX_MODEL_ID_BYTES));
    }
    if trimmed.chars().any(|ch| ch.is_control()) {
        return Err("model id contains control characters".to_string());
    }
    Ok(())
}

fn validate_stable_id(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_STABLE_ID_BYTES {
        return Err(format!(
            "{} must be 1..{} ASCII bytes",
            label, MAX_STABLE_ID_BYTES
        ));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(format!("{} contains unsafe characters", label));
    }
    Ok(())
}

fn normalize_model_list(models: &[String]) -> Result<Vec<String>, String> {
    if models.len() > MAX_MANUAL_MODELS {
        return Err(format!(
            "manual model list exceeds {} entries",
            MAX_MANUAL_MODELS
        ));
    }
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();
    for model in models {
        let model = model.trim();
        reject_secret_placeholder(model, "manual model")?;
        if model.is_empty() {
            continue;
        }
        validate_model_id(model)?;
        if seen.insert(model.to_string()) {
            normalized.push(model.to_string());
        }
    }
    Ok(normalized)
}

fn normalize_mcp_server(server: &mut McpServerConfig) -> Result<(), String> {
    server.id = server.id.trim().to_string();
    server.display_name = server.display_name.trim().to_string();
    reject_secret_placeholder(&server.id, "MCP server id")?;
    reject_secret_placeholder(&server.display_name, "MCP server display_name")?;
    server.command = server
        .command
        .take()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(command) = server.command.as_deref() {
        reject_secret_placeholder(command, "MCP command")?;
    }
    server.cwd = server
        .cwd
        .take()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(cwd) = server.cwd.as_deref() {
        reject_secret_placeholder(cwd, "MCP cwd")?;
    }
    server.url = server
        .url
        .take()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(url) = server.url.as_deref() {
        reject_secret_placeholder(url, "MCP URL")?;
    }
    if let Some(url) = server.url.as_deref() {
        server.url = Some(validate_mcp_url(url)?);
    }
    for arg in &server.args {
        reject_secret_placeholder(arg, "MCP argument")?;
        if arg.contains('\0') {
            return Err("MCP argument cannot contain NUL".to_string());
        }
    }
    normalize_key_values(&mut server.env, true)?;
    normalize_key_values(&mut server.headers, false)?;
    Ok(())
}

fn normalize_key_values(values: &mut Vec<McpKeyValue>, environment: bool) -> Result<(), String> {
    let mut seen = HashSet::new();
    for value in values.iter_mut() {
        value.key = value.key.trim().to_string();
        reject_secret_placeholder(
            &value.key,
            if environment {
                "MCP environment name"
            } else {
                "MCP header name"
            },
        )?;
        if environment {
            validate_env_name(&value.key)?;
        } else {
            validate_mcp_name(&value.key, "MCP header name")?;
        }
        if !value.secret && value.value == SECRET_PLACEHOLDER {
            return Err(format!(
                "MCP {} '{}' cannot use the secret placeholder in a non-secret value",
                if environment {
                    "environment value"
                } else {
                    "header value"
                },
                value.key
            ));
        }
        let duplicate_key = if environment {
            value.key.clone()
        } else {
            value.key.to_ascii_lowercase()
        };
        if !seen.insert(duplicate_key) {
            return Err(format!("duplicate MCP key '{}'", value.key));
        }
    }
    Ok(())
}

fn reject_secret_placeholder(value: &str, label: &str) -> Result<(), String> {
    if value == SECRET_PLACEHOLDER {
        return Err(format!(
            "{} cannot use the secret placeholder outside a secret field",
            label
        ));
    }
    Ok(())
}

fn validate_mcp_server(server: &McpServerConfig) -> Result<(), String> {
    if server.id.is_empty() || server.id.len() > MAX_SERVER_ID_BYTES {
        return Err(format!(
            "MCP server id must be 1..{} bytes",
            MAX_SERVER_ID_BYTES
        ));
    }
    if !server
        .id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(format!(
            "MCP server id '{}' contains invalid characters",
            server.id
        ));
    }
    if server.display_name.trim().is_empty() {
        return Err(format!(
            "MCP server '{}' display_name cannot be empty",
            server.id
        ));
    }
    if server.builtin && !matches!(server.id.as_str(), CONTEXT7_ID | CHROME_DEVTOOLS_ID) {
        return Err(format!(
            "custom MCP server '{}' cannot set builtin=true",
            server.id
        ));
    }
    if !(MIN_MCP_TIMEOUT_MS..=MAX_MCP_TIMEOUT_MS).contains(&server.startup_timeout_ms) {
        return Err(format!(
            "MCP server '{}' startup_timeout_ms is outside the supported range",
            server.id
        ));
    }
    if !(MIN_MCP_TIMEOUT_MS..=MAX_MCP_TIMEOUT_MS).contains(&server.request_timeout_ms) {
        return Err(format!(
            "MCP server '{}' request_timeout_ms is outside the supported range",
            server.id
        ));
    }
    for key_value in &server.env {
        validate_env_name(&key_value.key)?;
    }
    for key_value in &server.headers {
        validate_mcp_name(&key_value.key, "MCP header name")?;
    }

    match server.transport {
        McpTransport::Stdio => {
            if server
                .command
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                return Err(format!("stdio MCP server '{}' requires command", server.id));
            }
            if server.url.is_some() {
                return Err(format!(
                    "stdio MCP server '{}' cannot define url",
                    server.id
                ));
            }
            if !server.headers.is_empty() {
                return Err(format!(
                    "stdio MCP server '{}' cannot define HTTP headers",
                    server.id
                ));
            }
        }
        McpTransport::StreamableHttp | McpTransport::Sse => {
            if server.url.is_none() {
                return Err(format!("HTTP MCP server '{}' requires url", server.id));
            }
            if server.command.is_some() || !server.args.is_empty() || server.cwd.is_some() {
                return Err(format!(
                    "HTTP MCP server '{}' cannot define stdio command, args or cwd",
                    server.id
                ));
            }
            if !server.env.is_empty() {
                return Err(format!(
                    "HTTP MCP server '{}' cannot define stdio environment variables",
                    server.id
                ));
            }
            let url = validate_mcp_url(server.url.as_deref().unwrap())?;
            if url != server.url.as_deref().unwrap_or_default() {
                return Err(format!("MCP server '{}' url is not normalized", server.id));
            }
        }
    }
    Ok(())
}

fn validate_env_name(value: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err("MCP environment name must be 1..128 bytes".to_string());
    }
    if !bytes[0].is_ascii_alphabetic() && bytes[0] != b'_' {
        return Err(format!(
            "MCP environment name '{}' contains invalid characters",
            value
        ));
    }
    if !bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
    {
        return Err(format!(
            "MCP environment name '{}' contains invalid characters",
            value
        ));
    }
    Ok(())
}

fn validate_mcp_url(raw: &str) -> Result<String, String> {
    let normalized = normalize_base_url(raw)?;
    let url = Url::parse(&normalized).map_err(|_| "MCP url must be a valid URL".to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("MCP url cannot include userinfo".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("MCP url cannot include query or fragment".to_string());
    }
    let host = url.host_str().unwrap_or_default();
    if url.scheme() == "http" && !is_loopback_host(host) {
        return Err(
            "remote MCP HTTP url must use HTTPS; HTTP is allowed only for loopback".to_string(),
        );
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err("MCP url must use http:// or https://".to_string());
    }
    Ok(normalized)
}

fn validate_mcp_name(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 128 {
        return Err(format!("{} must be 1..128 bytes", label));
    }
    if !value.bytes().all(is_http_token_byte) {
        return Err(format!("{} '{}' contains invalid characters", label, value));
    }
    Ok(())
}

fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn validate_builtin_set(servers: &[McpServerConfig]) -> Result<(), String> {
    for builtin in builtin_mcp_servers() {
        let configured = servers
            .iter()
            .find(|server| server.id == builtin.id)
            .ok_or_else(|| format!("required builtin MCP '{}' is missing", builtin.id))?;
        let disabled = configured.disabled;
        if configured
            != &(McpServerConfig {
                disabled,
                ..builtin.clone()
            })
        {
            return Err(format!(
                "builtin MCP '{}' is immutable except for disabled",
                builtin.id
            ));
        }
    }
    Ok(())
}

pub fn normalize_base_url(base_url: &str) -> Result<String, String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let url = Url::parse(trimmed).map_err(|_| {
        "base_url must be a valid URL using http:// or https:// with a host".to_string()
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("base_url must use http:// or https://".to_string());
    }
    if url.host_str().is_none() {
        return Err("base_url must include a valid host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("base_url cannot include userinfo".to_string());
    }
    if url.fragment().is_some() {
        return Err("base_url cannot include a fragment".to_string());
    }
    if url.query().is_some() {
        return Err("base_url cannot include a query string".to_string());
    }
    let mut normalized = url;
    let path = normalized.path().trim_end_matches('/').to_string();
    normalized.set_path(&path);
    Ok(normalized.to_string().trim_end_matches('/').to_string())
}

pub fn validate_connection_endpoint(connection: &ProviderConnection) -> Result<(), String> {
    match connection.provider {
        LlmProvider::OpenAi => validate_official_base_url(
            &connection.base_url,
            "api.openai.com",
            &["", "/v1"],
            "OpenAI",
        ),
        LlmProvider::OpenRouter => validate_official_base_url(
            &connection.base_url,
            "openrouter.ai",
            &["", "/api/v1"],
            "OpenRouter",
        ),
        LlmProvider::Anthropic => validate_official_base_url(
            &connection.base_url,
            "api.anthropic.com",
            &["", "/v1"],
            "Anthropic",
        ),
        LlmProvider::Gemini => validate_official_base_url(
            &connection.base_url,
            "generativelanguage.googleapis.com",
            &["", "/v1beta"],
            "Google Gemini",
        ),
        LlmProvider::CodexOAuth | LlmProvider::Antigravity => {
            if connection.base_url.trim().is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "{} connections do not accept a custom base_url",
                    provider_label(&connection.provider)
                ))
            }
        }
        LlmProvider::OpenAiCompatible => {
            let normalized = normalize_base_url(&connection.base_url)?;
            if normalized.is_empty() {
                return Err("OpenAI-compatible connections require a base_url".to_string());
            }
            let url = Url::parse(&normalized)
                .map_err(|_| "OpenAI-compatible base_url could not be parsed".to_string())?;
            let host = url.host_str().unwrap_or_default();
            if url.scheme() == "http" && !is_loopback_host(host) {
                return Err(
                    "OpenAI-compatible HTTP base_url is allowed only for loopback hosts"
                        .to_string(),
                );
            }
            Ok(())
        }
    }
}

pub fn validate_provider_base_url(
    provider: &LlmProvider,
    base_url: &str,
) -> Result<String, String> {
    let connection = ProviderConnection {
        provider: provider.clone(),
        base_url: base_url.to_string(),
        ..ProviderConnection::default()
    };
    validate_connection_endpoint(&connection)?;
    normalize_base_url(base_url)
}

fn validate_official_base_url(
    base_url: &str,
    official_host: &str,
    allowed_paths: &[&str],
    provider_name: &str,
) -> Result<(), String> {
    let normalized = normalize_base_url(base_url)?;
    if normalized.is_empty() {
        return Ok(());
    }
    let url = Url::parse(&normalized)
        .map_err(|_| format!("{} base_url could not be parsed", provider_name))?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(official_host))
        || !allowed_paths.contains(&url.path().trim_end_matches('/'))
    {
        return Err(format!(
            "{} credentials may only be sent to https://{}/{}; use OpenAiCompatible for a proxy or custom origin",
            provider_name,
            official_host,
            match allowed_paths.iter().find(|path| !path.is_empty()) {
                Some(path) => path.trim_start_matches('/'),
                None => "",
            }
        ));
    }
    Ok(())
}

fn provider_label(provider: &LlmProvider) -> &'static str {
    match provider {
        LlmProvider::OpenAi => "OpenAI",
        LlmProvider::OpenRouter => "OpenRouter",
        LlmProvider::Gemini => "Google Gemini",
        LlmProvider::Antigravity => "Antigravity",
        LlmProvider::CodexOAuth => "Codex",
        LlmProvider::Anthropic => "Anthropic",
        LlmProvider::OpenAiCompatible => "OpenAI-compatible",
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::LlmProvider;

    #[test]
    fn v1_migration_preserves_routes_budgets_and_round_trips_losslessly() {
        let value = serde_json::json!({
            "schema_version": 1,
            "connections": [default_openrouter_connection()],
            "default_profile": {
                "agent_id": "*",
                "primary": {"connection_id":"openrouter","model":"chat-model"},
                "fallbacks": [{"connection_id":"openrouter","model":"fallback"}],
                "max_input_tokens": 10,
                "max_output_tokens": 5,
                "max_total_tokens": 20,
                "max_steps": 2
            },
            "agent_profiles": [{
                "agent_id":"worker",
                "primary":{"connection_id":"openrouter","model":"worker-model"},
                "fallbacks":[{"connection_id":"openrouter","model":"worker-fallback"}],
                "max_input_tokens":10,"max_output_tokens":5,"max_total_tokens":20,"max_steps":2
            }, {
                "agent_id":"ceo",
                "primary":{"connection_id":"openrouter","model":"legacy-ceo-primary"},
                "fallbacks":[{"connection_id":"openrouter","model":"legacy-ceo-fallback"}],
                "max_input_tokens":30,"max_output_tokens":15,"max_total_tokens":40,"max_steps":3
            }]
        });
        let config: RuntimeConfig = serde_json::from_value(value).unwrap();
        assert_eq!(config.schema_version, 3);
        assert_eq!(config.new_chat_route.model, "chat-model");
        assert_eq!(config.default_fallbacks[0].model, "fallback");
        assert_eq!(config.agent_overrides[0].route.model, "worker-model");
        let worker = config.resolved_profile("worker").unwrap();
        assert_eq!(
            worker
                .routes
                .iter()
                .map(|route| route.model.as_str())
                .collect::<Vec<_>>(),
            vec!["worker-model", "worker-fallback"]
        );
        assert_eq!(worker.max_input_tokens, 10);
        assert_eq!(worker.max_output_tokens, 5);
        assert_eq!(worker.max_total_tokens, 20);
        assert_eq!(worker.max_steps, 2);
        let ceo = config.resolved_profile("ceo").unwrap();
        assert_eq!(ceo.routes[0].model, "chat-model");
        assert_eq!(ceo.routes[1].model, "legacy-ceo-primary");
        assert_eq!(ceo.routes[2].model, "legacy-ceo-fallback");
        assert_eq!(ceo.max_output_tokens, 15);

        let encoded = serde_json::to_value(&config).unwrap();
        assert!(encoded.get("default_profile").is_none());
        assert!(encoded.get("agent_profiles").is_none());
        assert_eq!(encoded["default_fallbacks"][0]["model"], "fallback");
        assert_eq!(
            encoded["agent_tuning"][0]["fallbacks"][0]["model"],
            "worker-fallback"
        );
        let decoded: RuntimeConfig = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, config);
    }

    #[test]
    fn routing_ceo_chat_and_override_are_exact() {
        let mut config = RuntimeConfig::default();
        let local = config
            .connections
            .iter_mut()
            .find(|item| item.id == "local")
            .unwrap();
        local.enabled = true;
        config.new_chat_route = ModelRoute {
            connection_id: "openrouter".into(),
            model: "chat".into(),
        };
        config.agent_overrides.push(AgentModelOverride {
            agent_id: "worker".into(),
            route: ModelRoute {
                connection_id: "local".into(),
                model: "local".into(),
            },
        });
        let mut invalid = config.clone();
        invalid.agent_overrides.push(AgentModelOverride {
            agent_id: "ceo".into(),
            route: ModelRoute {
                connection_id: "local".into(),
                model: "accidental-ceo-override".into(),
            },
        });
        assert!(invalid.normalize_in_place().is_err());

        config.normalize_in_place().unwrap();
        let serialized = serde_json::to_value(&config).unwrap();
        assert!(serialized["agent_overrides"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["agent_id"] != "ceo"));
        assert_eq!(config.route_for_agent("ceo").unwrap().model, "chat");
        assert_eq!(
            config.route_for_agent("ceo").unwrap().connection_id,
            "openrouter"
        );
        assert_eq!(config.route_for_agent("child").unwrap().model, "chat");
        assert_eq!(
            config.route_for_agent("worker").unwrap().connection_id,
            "local"
        );
        config.agent_overrides[0].route.connection_id = "missing".into();
        assert!(config.route_for_agent("worker").is_err());
    }

    #[test]
    fn v2_rejects_ceo_override_while_legacy_ceo_data_is_preserved_as_tuning() {
        let v2 = serde_json::json!({
            "schema_version": 2,
            "connections": default_connections(),
            "new_chat_route": {"connection_id":"openrouter","model":"chat"},
            "agent_overrides": [{
                "agent_id":"ceo",
                "route":{"connection_id":"openrouter","model":"other"}
            }]
        });
        assert!(serde_json::from_value::<RuntimeConfig>(v2).is_err());

        let legacy = serde_json::json!({
            "schema_version": 1,
            "connections": default_connections(),
            "default_profile": {
                "agent_id":"*",
                "primary":{"connection_id":"openrouter","model":"chat"}
            },
            "agent_profiles": [{
                "agent_id":"ceo",
                "primary":{"connection_id":"openrouter","model":"other"}
            }]
        });
        let migrated: RuntimeConfig = serde_json::from_value(legacy).unwrap();
        assert!(migrated.agent_overrides.is_empty());
        assert_eq!(migrated.route_for_agent("ceo").unwrap().model, "chat");
        assert_eq!(migrated.agent_tuning.len(), 1);
        assert_eq!(migrated.agent_tuning[0].agent_id, "ceo");
        assert_eq!(migrated.agent_tuning[0].fallbacks[0].model, "other");
    }

    #[test]
    fn manual_models_trim_deduplicate_and_drop_empty_values() {
        let mut connection = default_openrouter_connection();
        connection.manual_models = vec![
            " model-a ".into(),
            "".into(),
            "model-a".into(),
            "model-b".into(),
        ];
        connection.normalize().unwrap();
        assert_eq!(connection.manual_models, vec!["model-a", "model-b"]);
    }

    #[test]
    fn connection_and_agent_ids_are_bounded_ascii_identifiers() {
        let mut config = RuntimeConfig::default();
        config.connections[0].id = "open router".into();
        assert!(config.normalize_in_place().unwrap_err().contains("unsafe"));

        let mut config = RuntimeConfig::default();
        config.agent_overrides.push(AgentModelOverride {
            agent_id: "work\ner".into(),
            route: config.new_chat_route.clone(),
        });
        assert!(config.normalize_in_place().unwrap_err().contains("unsafe"));
    }

    #[test]
    fn mcp_round_trips_all_transports_and_rejects_unsafe_values() {
        for transport in [
            McpTransport::Stdio,
            McpTransport::StreamableHttp,
            McpTransport::Sse,
        ] {
            let mut server = McpServerConfig {
                id: format!("server-{:?}", transport),
                display_name: "Test server".into(),
                transport: transport.clone(),
                ..McpServerConfig::default()
            };
            match &transport {
                McpTransport::Stdio => server.command = Some("tool".into()),
                _ => server.url = Some("https://example.test/mcp".into()),
            }
            let value = serde_json::to_value(&server).unwrap();
            assert_eq!(
                value["transport"].as_str(),
                Some(match &transport {
                    McpTransport::Stdio => "stdio",
                    McpTransport::StreamableHttp => "streamable_http",
                    McpTransport::Sse => "sse",
                })
            );
            let decoded: McpServerConfig = serde_json::from_value(value).unwrap();
            let mut config = RuntimeConfig::default();
            config.mcp_servers.push(decoded);
            config.normalize_in_place().unwrap();
        }

        let mut config = RuntimeConfig::default();
        config.mcp_servers.push(McpServerConfig {
            id: "unsafe".into(),
            display_name: "Transient secret test".into(),
            command: Some("tool".into()),
            env: vec![McpKeyValue {
                key: "TOKEN".into(),
                value: "clear-secret".into(),
                secret: true,
            }],
            ..McpServerConfig::default()
        });
        config
            .normalize_in_place()
            .expect("editor may submit a transient clear MCP secret value");
        assert_eq!(
            config
                .mcp_servers
                .iter()
                .find(|server| server.id == "unsafe")
                .unwrap()
                .env[0]
                .value,
            "clear-secret"
        );

        let mut invalid_public = RuntimeConfig::default();
        invalid_public.agent_overrides.push(AgentModelOverride {
            agent_id: "ceo".into(),
            route: invalid_public.new_chat_route.clone(),
        });
        assert!(invalid_public.validate().unwrap_err().contains("CEO"));

        let mut invalid_placeholder = RuntimeConfig::default();
        invalid_placeholder.mcp_servers.push(McpServerConfig {
            id: "placeholder-public".into(),
            display_name: "Placeholder public value".into(),
            command: Some("tool".into()),
            env: vec![McpKeyValue {
                key: "MODE".into(),
                value: SECRET_PLACEHOLDER.into(),
                secret: false,
            }],
            ..McpServerConfig::default()
        });
        assert!(invalid_placeholder.normalize_in_place().is_err());

        let mut invalid_placeholder_key = RuntimeConfig::default();
        invalid_placeholder_key.mcp_servers.push(McpServerConfig {
            id: "placeholder-key".into(),
            display_name: "Placeholder key".into(),
            command: Some("tool".into()),
            env: vec![McpKeyValue {
                key: SECRET_PLACEHOLDER.into(),
                value: "safe".into(),
                secret: false,
            }],
            ..McpServerConfig::default()
        });
        assert!(invalid_placeholder_key.normalize_in_place().is_err());

        let mut invalid_stdio = McpServerConfig {
            id: "stdio-headers".into(),
            display_name: "Invalid stdio".into(),
            command: Some("tool".into()),
            headers: vec![McpKeyValue {
                key: "Authorization".into(),
                value: "value".into(),
                secret: false,
            }],
            ..McpServerConfig::default()
        };
        normalize_mcp_server(&mut invalid_stdio).unwrap();
        let error = validate_mcp_server(&invalid_stdio).unwrap_err();
        assert!(error.contains("HTTP headers"));

        let mut invalid_http = McpServerConfig {
            id: "http-env".into(),
            display_name: "Invalid HTTP".into(),
            transport: McpTransport::StreamableHttp,
            url: Some("https://example.test/mcp".into()),
            env: vec![McpKeyValue {
                key: "TOKEN".into(),
                value: "value".into(),
                secret: false,
            }],
            ..McpServerConfig::default()
        };
        normalize_mcp_server(&mut invalid_http).unwrap();
        let error = validate_mcp_server(&invalid_http).unwrap_err();
        assert!(error.contains("environment"));

        let mut changed_builtin = vec![McpServerConfig {
            id: CONTEXT7_ID.into(),
            display_name: "tampered".into(),
            transport: McpTransport::StreamableHttp,
            url: Some("https://example.test/mcp".into()),
            ..McpServerConfig::default()
        }];
        let mut config = RuntimeConfig::default();
        config.mcp_servers = std::mem::take(&mut changed_builtin);
        config.normalize_in_place().unwrap();
        let restored = config
            .mcp_servers
            .iter()
            .find(|server| server.id == CONTEXT7_ID)
            .unwrap();
        assert_eq!(restored.transport, McpTransport::Stdio);
        assert_eq!(restored.command.as_deref(), Some("npx"));
    }

    #[test]
    fn builtins_are_restored_and_only_disabled_is_mutable() {
        let mut servers = vec![McpServerConfig {
            id: CONTEXT7_ID.into(),
            display_name: "changed".into(),
            command: Some("bad".into()),
            disabled: true,
            ..McpServerConfig::default()
        }];
        reconcile_builtins(&mut servers);
        let context7 = servers.iter().find(|item| item.id == CONTEXT7_ID).unwrap();
        assert!(context7.disabled);
        assert_eq!(context7.command.as_deref(), Some("npx"));
        assert_eq!(context7.args, vec!["-y", "@upstash/context7-mcp@latest"]);
        assert!(context7.required);
        assert!(context7.builtin);

        let chrome = servers
            .iter()
            .find(|item| item.id == CHROME_DEVTOOLS_ID)
            .unwrap();
        assert_eq!(chrome.args, vec!["-y", "chrome-devtools-mcp@latest"]);
    }

    #[test]
    fn endpoint_validation_keeps_remote_http_denied() {
        let connection = ProviderConnection {
            id: "remote".into(),
            provider: LlmProvider::OpenAiCompatible,
            base_url: "http://example.test/v1".into(),
            ..ProviderConnection::default()
        };
        assert!(validate_connection_endpoint(&connection)
            .unwrap_err()
            .contains("loopback"));
    }

    #[test]
    fn mcp_secret_identity_uses_executable_stdio_configuration_without_secret_values() {
        let server = McpServerConfig {
            id: "stdio-one".into(),
            display_name: "stdio".into(),
            command: Some(" /usr/bin/mcp ".into()),
            args: vec!["--port".into(), "9000".into()],
            cwd: Some("/workspace".into()),
            env: vec![
                McpKeyValue {
                    key: "TOKEN".into(),
                    value: "first-secret".into(),
                    secret: true,
                },
                McpKeyValue {
                    key: "MODE".into(),
                    value: "safe".into(),
                    secret: false,
                },
            ],
            ..McpServerConfig::default()
        };
        let digest = mcp_secret_identity_digest(&server).unwrap();
        assert!(!digest.contains("first-secret"));

        let mut secret_changed = server.clone();
        secret_changed.env[0].value = "second-secret".into();
        assert_eq!(digest, mcp_secret_identity_digest(&secret_changed).unwrap());

        let mut id_changed = server.clone();
        id_changed.id = "stdio-two".into();
        assert_eq!(digest, mcp_secret_identity_digest(&id_changed).unwrap());

        let mut operational_options_changed = server.clone();
        operational_options_changed.startup_timeout_ms = 120_000;
        operational_options_changed.request_timeout_ms = 180_000;
        operational_options_changed.auto_start = !operational_options_changed.auto_start;
        assert_eq!(
            digest,
            mcp_secret_identity_digest(&operational_options_changed).unwrap()
        );

        let mut argv_changed_only_by_whitespace = server.clone();
        argv_changed_only_by_whitespace.args[0] = " --port".into();
        assert_ne!(
            digest,
            mcp_secret_identity_digest(&argv_changed_only_by_whitespace).unwrap()
        );

        for changed in [
            {
                let mut value = server.clone();
                value.args[1] = "9001".into();
                value
            },
            {
                let mut value = server.clone();
                value.cwd = Some("/other-workspace".into());
                value
            },
            {
                let mut value = server.clone();
                value.env[1].value = "debug".into();
                value
            },
            {
                let mut value = server.clone();
                value.command = Some("/usr/bin/other-mcp".into());
                value
            },
            {
                let mut value = server.clone();
                value.transport = McpTransport::Sse;
                value
            },
        ] {
            assert_ne!(digest, mcp_secret_identity_digest(&changed).unwrap());
        }

        let mut reordered = server.clone();
        reordered.env.swap(0, 1);
        assert_eq!(digest, mcp_secret_identity_digest(&reordered).unwrap());
    }

    #[test]
    fn mcp_secret_identity_uses_normalized_http_url_and_nonsecret_headers() {
        let server = McpServerConfig {
            id: "http-one".into(),
            display_name: "http".into(),
            transport: McpTransport::Sse,
            url: Some("https://example.test/mcp/".into()),
            headers: vec![
                McpKeyValue {
                    key: "Authorization".into(),
                    value: "first-secret".into(),
                    secret: true,
                },
                McpKeyValue {
                    key: "X-Mode".into(),
                    value: "safe".into(),
                    secret: false,
                },
            ],
            ..McpServerConfig::default()
        };
        let digest = mcp_secret_identity_digest(&server).unwrap();
        assert!(!digest.contains("first-secret"));

        let mut secret_changed = server.clone();
        secret_changed.headers[0].value = "second-secret".into();
        assert_eq!(digest, mcp_secret_identity_digest(&secret_changed).unwrap());

        let mut url_changed = server.clone();
        url_changed.url = Some("https://example.test/other".into());
        assert_ne!(digest, mcp_secret_identity_digest(&url_changed).unwrap());

        let mut header_changed = server.clone();
        header_changed.headers[1].value = "other".into();
        assert_ne!(digest, mcp_secret_identity_digest(&header_changed).unwrap());

        let mut header_case_changed = server.clone();
        header_case_changed.headers[1].key = "x-mode".into();
        assert_eq!(
            digest,
            mcp_secret_identity_digest(&header_case_changed).unwrap()
        );

        let mut duplicate_headers = server.clone();
        duplicate_headers.headers.push(McpKeyValue {
            key: "x-MODE".into(),
            value: "duplicate".into(),
            secret: false,
        });
        assert!(normalize_mcp_server(&mut duplicate_headers)
            .unwrap_err()
            .contains("duplicate MCP key"));
    }
}
