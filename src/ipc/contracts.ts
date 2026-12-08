export type UiLanguage = "es" | "en";

export type LlmProvider =
  | "OpenAi"
  | "OpenRouter"
  | "Gemini"
  | "Antigravity"
  | "CodexOAuth"
  | "Anthropic"
  | "OpenAiCompatible";

export type DiscoveryMode = "auto" | "manual" | "auto_and_manual";
export type ModelSource = "Remote" | "Manual" | "Current";

export interface ModelRoute {
  connection_id: string;
  model: string;
}

export interface ProviderConnection {
  id: string;
  display_name: string;
  provider: LlmProvider;
  enabled: boolean;
  base_url: string;
  api_key: string;
  default_model: string;
  discovery_mode: DiscoveryMode;
  manual_models: string[];
}

export interface AgentModelOverride {
  agent_id: string;
  route: ModelRoute;
}

export interface AgentRuntimeTuning {
  agent_id: string;
  fallbacks: ModelRoute[];
  max_input_tokens: number;
  max_output_tokens: number;
  max_total_tokens: number;
  max_steps: number;
}

export interface RuntimeLimits {
  max_input_tokens: number;
  max_output_tokens: number;
  max_total_tokens: number;
  max_steps: number;
}

export type ExecutionMode = "Restrictive" | "Controlled" | "Autonomous";
export type CapabilityDecision = "Deny" | "Ask" | "Allow";

export type McpTransport = "stdio" | "streamable_http" | "sse";

export interface McpKeyValue {
  key: string;
  value: string;
  secret: boolean;
}

export interface McpServerConfig {
  id: string;
  display_name: string;
  transport: McpTransport;
  command: string | null;
  args: string[];
  cwd: string | null;
  env: McpKeyValue[];
  url: string | null;
  headers: McpKeyValue[];
  startup_timeout_ms: number;
  request_timeout_ms: number;
  auto_start: boolean;
  disabled: boolean;
  required: boolean;
  builtin: boolean;
}

export interface RuntimeConfig {
  schema_version: 3;
  connections: ProviderConnection[];
  new_chat_route: ModelRoute;
  default_fallbacks: ModelRoute[];
  agent_overrides: AgentModelOverride[];
  agent_tuning: AgentRuntimeTuning[];
  runtime_limits: RuntimeLimits;
  mcp_servers: McpServerConfig[];
}

export interface LlmConfig {
  config_revision: number;
  provider: LlmProvider;
  openai_key: string;
  openrouter_key: string;
  gemini_key: string;
  antigravity_key: string;
  codex_access_token: string;
  codex_refresh_token: string;
  codex_expires_at: number;
  codex_account_id: string;
  last_workspace_path: string;
  model: string;
  ui_language: UiLanguage;
  runtime: RuntimeConfig;
}

export interface ConfigEditPayload {
  expected_config_revision: number;
  expected_project_generation?: number;
  provider: LlmProvider;
  openai_key: string;
  openrouter_key: string;
  gemini_key: string;
  antigravity_key: string;
  model: string;
  ui_language: UiLanguage;
  runtime: RuntimeConfig;
}

export interface ProjectSelection {
  project_generation: number;
  path: string;
  chats: ChatSession[];
  config_revision: number;
  config: LlmConfig;
}

export interface RunIdentity {
  project_generation: number;
  chat_id: string;
  run_id: string;
}

export type IpcErrorCode =
  | "invalid_run_id"
  | "config_revision_conflict"
  | "missing_expected_revision"
  | "missing_expected_project_generation"
  | "missing_expected_run_id"
  | "stale_project_generation"
  | "project_switch_in_progress"
  | "connection_in_use"
  | "connection_origin_in_use"
  | "dangling_connection_route"
  | "credential_unavailable"
  | "discovery_protocol_error"
  | "capability_unavailable"
  | "config_transaction_in_progress"
  | "revision_conflict"
  | "internal";

export interface IpcError {
  code: IpcErrorCode | string;
  message: string;
}

export interface ModelCatalogEntry {
  id: string;
  display_name?: string | null;
  source: ModelSource;
}

export interface ModelCatalog {
  connection_id: string;
  entries: ModelCatalogEntry[];
  warning?: string | null;
  error_code?: "remote_unavailable" | "discovery_protocol_error" | null;
  automatic_supported: boolean;
  truncated: boolean;
}

export interface ChatSafetyPolicy {
  mode: ExecutionMode;
  filesystem: CapabilityDecision;
  shell: CapabilityDecision;
  network: CapabilityDecision;
}

export interface ChatRuntimeSettings {
  chat_id: string;
  route: ModelRoute;
  policy: ChatSafetyPolicy;
  language: UiLanguage;
  revision: number;
  updated_at: string;
}

export interface ChatRuntimeSettingsPatch {
  route?: Partial<ModelRoute>;
  policy?: Partial<ChatSafetyPolicy>;
  language?: UiLanguage;
}

export interface ChatSession {
  id: string;
  title: string;
  created_at: string;
  active_branch_id?: string | null;
  active_turn_id?: number | null;
  runtime_settings: ChatRuntimeSettings;
}

export interface ChatMessage {
  id?: number | null;
  chat_id: string;
  turn_id?: number | null;
  sender: string;
  content: string;
  timestamp: string;
}

export interface ChatBranch {
  id: string;
  chat_id: string;
  name: string;
  created_from_turn_id?: number | null;
  head_turn_id?: number | null;
  is_active: boolean;
  created_at: string;
}

export interface ChatTurn {
  id: number;
  chat_id: string;
  branch_id: string;
  parent_turn_id?: number | null;
  ordinal: number;
  user_prompt: string;
  assistant_response: string;
  status: string;
  checkpoint_before_id?: string | null;
  checkpoint_after_id?: string | null;
  created_at: string;
  completed_at?: string | null;
  route_connection_id: string;
  route_model: string;
  policy_revision: number;
  snapshot_mode: string;
  snapshot_filesystem: string;
  snapshot_shell: string;
  snapshot_network: string;
  snapshot_language: UiLanguage;
}

export interface ChatState {
  chat_id: string;
  active_branch_id?: string | null;
  active_turn_id?: number | null;
  branches: ChatBranch[];
  turns: ChatTurn[];
  messages: ChatMessage[];
  runtime_settings: ChatRuntimeSettings;
}

export type HistoryMode = "replace" | "fork";

export interface TokenMetrics {
  agent_id: string;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  caveman_mode: boolean;
  estimated_saved_tokens: number;
  savings_percent: number;
}

export interface TokenStats {
  calls: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  caveman_calls: number;
  caveman_completion_tokens: number;
  estimated_saved_tokens: number;
}

export interface AgentReviewVerdict {
  child_id: string;
  verdict: string;
  notes: string;
}

export interface AgentState {
  agent_id: string;
  display_name: string;
  status: string;
  activation_count: number;
  last_action: string;
  activated_by?: string | null;
  depth?: number;
  activation_order?: number;
  connection_id?: string | null;
  provider?: string | null;
  model?: string | null;
  max_input_tokens?: number | null;
  max_output_tokens?: number | null;
  max_total_tokens?: number | null;
  used_tokens?: number | null;
  review_verdicts?: AgentReviewVerdict[];
}

export interface ToolCallRecord {
  id?: number | null;
  chat_id: string;
  turn_id?: number | null;
  agent_id: string;
  tool_name: string;
  input: string;
  output: string;
  status: string;
  timestamp: string;
}

export interface ToolApprovalRequest {
  approval_id: string;
  tool_call_id: number;
  project_generation: number;
  run_id: string;
  chat_id: string;
  turn_id: number;
  policy_revision: number;
  agent_id: string;
  tool_name: string;
  input: string;
  risk: string;
  preview: string;
}

export type ApprovalScope = "exact" | "path_prefix";

export interface ToolPermissionRule {
  id?: number | null;
  chat_id: string;
  tool_name: string;
  input: string;
  scope: string;
  pattern: string;
  decision: string;
  created_at: string;
}

export interface AgentActivation {
  id?: number | null;
  chat_id: string;
  turn_id?: number | null;
  agent_id: string;
  activated_by: string;
  input_task: string;
  output_response: string;
  status: string;
  timestamp: string;
}

export interface DurableMemory {
  id?: number | null;
  agent_id: string;
  key: string;
  observation: string;
  timestamp: string;
}

export interface ProjectSkill {
  name: string;
  content: string;
  updated_at: string;
}

export interface CheckpointFileChange {
  relative_path: string;
  status: "created" | "deleted" | "modified" | "unchanged";
  before_byte_count?: number | null;
  after_byte_count?: number | null;
  before_sha256?: string | null;
  after_sha256?: string | null;
}

export interface EngineEvent {
  project_generation: number;
  run_id: string;
  chat_id: string;
  active_agents: AgentState[];
  current_log: string;
  token_metrics?: TokenMetrics | null;
  pending_tool_approval?: ToolApprovalRequest | null;
}

export interface CodexAuthStatus {
  connected: boolean;
  expires_at: number;
  account_id: string;
}

export const CODEMYCODE_SECRET_PLACEHOLDER = "__CODEMYCODE_SECRET_SAVED__";

const BUILTIN_MCP_DEFAULTS: McpServerConfig[] = [
  {
    id: "context7",
    display_name: "Context7",
    transport: "stdio",
    command: "npx",
    args: ["-y", "@upstash/context7-mcp@latest"],
    cwd: null,
    env: [],
    url: null,
    headers: [],
    startup_timeout_ms: 30_000,
    request_timeout_ms: 60_000,
    auto_start: true,
    disabled: false,
    required: true,
    builtin: true,
  },
  {
    id: "chrome-devtools",
    display_name: "Chrome DevTools",
    transport: "stdio",
    command: "npx",
    args: ["-y", "chrome-devtools-mcp@latest"],
    cwd: null,
    env: [],
    url: null,
    headers: [],
    startup_timeout_ms: 30_000,
    request_timeout_ms: 60_000,
    auto_start: true,
    disabled: false,
    required: true,
    builtin: true,
  },
];

const cloneKeyValues = (items: McpKeyValue[] | undefined): McpKeyValue[] =>
  (items ?? []).map(item => ({ ...item }));

const cloneModelRoute = (route: ModelRoute | undefined): ModelRoute => ({
  connection_id: route?.connection_id ?? "",
  model: route?.model ?? "",
});

const cloneAgentRuntimeTuning = (tuning: AgentRuntimeTuning): AgentRuntimeTuning => ({
  agent_id: tuning.agent_id,
  fallbacks: (tuning.fallbacks ?? []).map(cloneModelRoute),
  max_input_tokens: tuning.max_input_tokens,
  max_output_tokens: tuning.max_output_tokens,
  max_total_tokens: tuning.max_total_tokens,
  max_steps: tuning.max_steps,
});

export const cloneMcpServer = (server: McpServerConfig): McpServerConfig => ({
  ...server,
  args: [...(server.args ?? [])],
  env: cloneKeyValues(server.env),
  headers: cloneKeyValues(server.headers),
});

export const cloneRuntimeConfig = (runtime: RuntimeConfig): RuntimeConfig => ({
  schema_version: 3,
  connections: (runtime.connections ?? []).map(connection => ({
    ...connection,
    manual_models: [...(connection.manual_models ?? [])],
  })),
  new_chat_route: cloneModelRoute(runtime.new_chat_route),
  default_fallbacks: (runtime.default_fallbacks ?? []).map(cloneModelRoute),
  agent_overrides: (runtime.agent_overrides ?? []).map(override => ({
    ...override,
    route: cloneModelRoute(override.route),
  })),
  agent_tuning: (runtime.agent_tuning ?? []).map(cloneAgentRuntimeTuning),
  runtime_limits: {
    max_input_tokens: runtime.runtime_limits?.max_input_tokens ?? 24_000,
    max_output_tokens: runtime.runtime_limits?.max_output_tokens ?? 4_096,
    max_total_tokens: runtime.runtime_limits?.max_total_tokens ?? 60_000,
    max_steps: runtime.runtime_limits?.max_steps ?? 10,
  },
  mcp_servers: (runtime.mcp_servers ?? []).map(cloneMcpServer),
});

export const canonicalMcpServers = (servers: McpServerConfig[] | undefined): McpServerConfig[] => {
  const input = servers ?? [];
  const builtins = BUILTIN_MCP_DEFAULTS.map(defaultServer => {
    const loaded = input.find(server => server.id === defaultServer.id);
    return loaded
      ? { ...cloneMcpServer(defaultServer), disabled: loaded.disabled }
      : cloneMcpServer(defaultServer);
  });
  const builtinIds = new Set(builtins.map(server => server.id));
  const custom = input
    .filter(server => !builtinIds.has(server.id))
    .map(server => ({ ...cloneMcpServer(server), builtin: false }));
  return [...builtins, ...custom];
};

export const cloneLlmConfig = (config: LlmConfig): LlmConfig => ({
  ...config,
  runtime: cloneRuntimeConfig(config.runtime),
});

export const redactConfigForUi = (config: LlmConfig): LlmConfig => {
  const cloned = cloneLlmConfig(config);
  cloned.openai_key = cloned.openai_key ? CODEMYCODE_SECRET_PLACEHOLDER : "";
  cloned.openrouter_key = cloned.openrouter_key ? CODEMYCODE_SECRET_PLACEHOLDER : "";
  cloned.gemini_key = cloned.gemini_key ? CODEMYCODE_SECRET_PLACEHOLDER : "";
  cloned.antigravity_key = cloned.antigravity_key ? CODEMYCODE_SECRET_PLACEHOLDER : "";
  cloned.codex_access_token = cloned.codex_access_token ? CODEMYCODE_SECRET_PLACEHOLDER : "";
  cloned.codex_refresh_token = cloned.codex_refresh_token ? CODEMYCODE_SECRET_PLACEHOLDER : "";
  cloned.runtime.connections = cloned.runtime.connections.map(connection => ({
    ...connection,
    api_key: connection.api_key ? CODEMYCODE_SECRET_PLACEHOLDER : "",
  }));
  cloned.runtime.mcp_servers = canonicalMcpServers(cloned.runtime.mcp_servers).map(server => ({
    ...server,
    env: server.env.map(item => item.secret && item.value ? { ...item, value: CODEMYCODE_SECRET_PLACEHOLDER } : item),
    headers: server.headers.map(item => item.secret && item.value ? { ...item, value: CODEMYCODE_SECRET_PLACEHOLDER } : item),
  }));
  return cloned;
};

export const createDefaultRuntimeConfig = (): RuntimeConfig => ({
  schema_version: 3,
  connections: [
    {
      id: "openrouter",
      display_name: "OpenRouter",
      provider: "OpenRouter",
      enabled: true,
      base_url: "https://openrouter.ai/api/v1",
      api_key: "",
      default_model: "google/gemini-2.5-flash",
      discovery_mode: "auto_and_manual",
      manual_models: [],
    },
    {
      id: "anthropic",
      display_name: "Anthropic",
      provider: "Anthropic",
      enabled: false,
      base_url: "https://api.anthropic.com/v1",
      api_key: "",
      default_model: "claude-3-5-sonnet-latest",
      discovery_mode: "auto_and_manual",
      manual_models: [],
    },
    {
      id: "local",
      display_name: "Local OpenAI-compatible",
      provider: "OpenAiCompatible",
      enabled: false,
      base_url: "http://localhost:11434/v1",
      api_key: "",
      default_model: "llama3",
      discovery_mode: "auto_and_manual",
      manual_models: [],
    },
  ],
  new_chat_route: {
    connection_id: "openrouter",
    model: "google/gemini-2.5-flash",
  },
  default_fallbacks: [],
  agent_overrides: [],
  agent_tuning: [],
  runtime_limits: {
    max_input_tokens: 24_000,
    max_output_tokens: 4_096,
    max_total_tokens: 60_000,
    max_steps: 10,
  },
  mcp_servers: canonicalMcpServers([]),
});

export const createDefaultLlmConfig = (): LlmConfig => ({
  config_revision: 0,
  provider: "OpenRouter",
  openai_key: "",
  openrouter_key: "",
  gemini_key: "",
  antigravity_key: "",
  codex_access_token: "",
  codex_refresh_token: "",
  codex_expires_at: 0,
  codex_account_id: "",
  last_workspace_path: "",
  model: "google/gemini-2.5-flash",
  ui_language: "es",
  runtime: createDefaultRuntimeConfig(),
});

export const createDefaultChatRuntimeSettings = (chatId: string): ChatRuntimeSettings => ({
  chat_id: chatId,
  route: { connection_id: "openrouter", model: "google/gemini-2.5-flash" },
  policy: {
    mode: "Controlled",
    filesystem: "Ask",
    shell: "Ask",
    network: "Ask",
  },
  language: "es",
  revision: 0,
  updated_at: "",
});

export const modelEntriesForConnection = (
  connection: ProviderConnection | undefined,
  catalog: ModelCatalog | undefined,
  currentModel = "",
): ModelCatalogEntry[] => {
  if (!connection) return currentModel ? [{ id: currentModel, source: "Current" }] : [];
  const entries = new Map<string, ModelCatalogEntry>();
  if (connection.discovery_mode !== "manual") {
    for (const entry of catalog?.entries ?? []) entries.set(entry.id, { ...entry });
  }
  for (const model of connection.manual_models ?? []) {
    const id = model.trim();
    if (id && !entries.has(id)) entries.set(id, { id, source: "Manual" });
  }
  const selected = currentModel.trim();
  if (selected && !entries.has(selected)) entries.set(selected, { id: selected, source: "Current" });
  return [...entries.values()].sort((left, right) => left.id.localeCompare(right.id));
};
