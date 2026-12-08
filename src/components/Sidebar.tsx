import { useEffect, useRef, useState } from "react";
import type { CSSProperties } from "react";
import codeMyCodeLogo from "../assets/codemycode-logo.svg";
import { useI18n } from "../i18n/I18nContext";
import { PROVIDER_LABEL_KEYS, type MessageKey } from "../i18n/messages";
import {
  CODEMYCODE_SECRET_PLACEHOLDER,
  canonicalMcpServers,
  cloneLlmConfig,
  cloneMcpServer,
  modelEntriesForConnection,
  redactConfigForUi,
  type ChatSession,
  type DiscoveryMode,
  type LlmConfig,
  type LlmProvider,
  type McpKeyValue,
  type McpServerConfig,
  type ModelCatalog,
  type ModelRoute,
  type ProviderConnection,
  type RuntimeConfig,
} from "../ipc/contracts";

type SettingsTab = "general" | "connections" | "agents" | "mcp";
type CredentialMode = "stored" | "replace" | "clear" | "new";

interface SidebarProps {
  chats: ChatSession[];
  activeChatId: string | null;
  processingChatIds: string[];
  onSelectChat: (id: string) => void;
  onNewChat: () => void;
  onRenameChat: (id: string, currentTitle: string) => void;
  onDeleteChat: (id: string) => void;
  workspacePath: string;
  projectGeneration: number | null;
  onSelectWorkspace: () => void;
  onOpenKnowledge: () => void;
  config: LlmConfig;
  onSaveConfig: (config: LlmConfig) => Promise<LlmConfig>;
  onStartCodexLogin: () => Promise<LlmConfig | null>;
  onLogoutCodex: () => Promise<LlmConfig | null>;
  isCodexLoginBusy: boolean;
  modelCatalogs: Record<string, ModelCatalog>;
  catalogLoading: Record<string, boolean>;
  catalogErrors: Record<string, string | null>;
  catalogStale: Record<string, boolean>;
  onDiscoverModels: (connectionId: string, projectGeneration?: number | null) => Promise<void>;
}

const AGENT_ROLES: ReadonlyArray<{ id: string }> = [
  { id: "cto" },
  { id: "cpo" },
  { id: "cmo" },
  { id: "customer-success-manager" },
  { id: "software-architect" },
  { id: "qa-engineer" },
  { id: "qa-automation-engineer" },
  { id: "tech-lead" },
  { id: "implementation-specialist" },
  { id: "backend-developer" },
  { id: "frontend-developer" },
  { id: "fullstack-developer" },
  { id: "mobile-developer" },
  { id: "devops-engineer" },
  { id: "security-engineer" },
  { id: "product-manager" },
  { id: "business-analyst" },
  { id: "product-owner" },
  { id: "ux-designer" },
  { id: "ui-designer" },
  { id: "technical-writer" },
  { id: "seo-specialist" },
  { id: "customer-support-specialist" },
];

const AGENT_ROLE_KEYS: Record<string, MessageKey> = {
  cto: "agentRole.cto",
  cpo: "agentRole.cpo",
  cmo: "agentRole.cmo",
  "customer-success-manager": "agentRole.customerSuccessManager",
  "software-architect": "agentRole.softwareArchitect",
  "qa-engineer": "agentRole.qaEngineer",
  "qa-automation-engineer": "agentRole.qaAutomationEngineer",
  "tech-lead": "agentRole.techLead",
  "implementation-specialist": "agentRole.implementationSpecialist",
  "backend-developer": "agentRole.backendDeveloper",
  "frontend-developer": "agentRole.frontendDeveloper",
  "fullstack-developer": "agentRole.fullstackDeveloper",
  "mobile-developer": "agentRole.mobileDeveloper",
  "devops-engineer": "agentRole.devopsEngineer",
  "security-engineer": "agentRole.securityEngineer",
  "product-manager": "agentRole.productManager",
  "business-analyst": "agentRole.businessAnalyst",
  "product-owner": "agentRole.productOwner",
  "ux-designer": "agentRole.uxDesigner",
  "ui-designer": "agentRole.uiDesigner",
  "technical-writer": "agentRole.technicalWriter",
  "seo-specialist": "agentRole.seoSpecialist",
  "customer-support-specialist": "agentRole.customerSupportSpecialist",
};

const PROTECTED_CONNECTION_IDS = new Set([
  "openai",
  "openrouter",
  "gemini",
  "anthropic",
  "codex-oauth",
  "local",
  "antigravity",
]);

const GENERATED_CONNECTION_NAMES = new Set(["Conexión OpenAI compatible", "Custom OpenAI-compatible"]);
const GENERATED_MCP_NAMES = new Set(["Servidor MCP personalizado", "Custom MCP"]);

const OFFICIAL_ENDPOINTS: Partial<Record<LlmProvider, string>> = {
  OpenAi: "https://api.openai.com/v1",
  OpenRouter: "https://openrouter.ai/api/v1",
  Anthropic: "https://api.anthropic.com/v1",
  Gemini: "https://generativelanguage.googleapis.com/v1beta",
};

const safeDomId = (value: string): string => value.replace(/[^a-zA-Z0-9_-]/g, "-");

const isLoopbackHost = (hostname: string): boolean => {
  const normalized = hostname.toLowerCase().replace(/^\[/, "").replace(/\]$/, "");
  if (normalized === "localhost" || normalized === "::1") return true;
  const octets = normalized.split(".");
  return octets.length === 4 && octets.every(octet => /^(?:0|[1-9]\d{0,2})$/.test(octet) && Number(octet) <= 255) && octets[0] === "127";
};

type Translate = (key: MessageKey, values?: Record<string, string | number>) => string;

const connectionDisplayName = (connection: ProviderConnection, t: Translate): string => {
  const name = connection.display_name.trim();
  if (name && name !== connection.id && !(connection.id === "local" && name === "Local OpenAI-compatible") && !(connection.provider === "OpenAiCompatible" && GENERATED_CONNECTION_NAMES.has(name))) return name;
  return connection.id === "local" ? t("sidebar.defaultLocalConnectionName") : t("sidebar.defaultConnectionName", { id: connection.id });
};

const mcpDisplayName = (server: McpServerConfig, t: Translate): string => {
  const name = server.display_name.trim();
  return name && name !== server.id && !(server.builtin === false && GENERATED_MCP_NAMES.has(name)) ? name : t("sidebar.defaultMcpName", { id: server.id });
};

const editableDisplayName = (value: string, fallback: string): string => value.trim() ? fallback : value;

const officialEndpointError = (connection: ProviderConnection, endpoint: string, t: Translate): string | null => {
  const value = connection.base_url.trim();
  if (!value) return null;
  try {
    const actual = new URL(value);
    const expected = new URL(endpoint);
    const allowedPaths = new Set(["", expected.pathname]);
    if (actual.protocol !== "https:" || actual.hostname.toLowerCase() !== expected.hostname.toLowerCase() || !allowedPaths.has(actual.pathname.replace(/\/$/, "")) || actual.username || actual.password || actual.search || actual.hash) {
      return t("sidebar.validationOfficialEndpoint", { name: connectionDisplayName(connection, t), endpoint });
    }
  } catch {
    return t("sidebar.validationOfficialUrl", { name: connectionDisplayName(connection, t) });
  }
  return null;
};

const customEndpointError = (connection: ProviderConnection, t: Translate): string | null => {
  const value = connection.base_url.trim();
  const name = connectionDisplayName(connection, t);
  if (!value) return t("sidebar.validationBaseRequired", { name });
  try {
    const url = new URL(value);
    if (url.protocol !== "http:" && url.protocol !== "https:") return t("sidebar.validationBaseProtocol", { name });
    if (!url.hostname || url.username || url.password || url.search || url.hash) return t("sidebar.validationBaseShape", { name });
    if (url.protocol === "http:" && !isLoopbackHost(url.hostname)) return t("sidebar.validationBaseLoopback", { name });
  } catch {
    return t("sidebar.validationBaseInvalid", { name });
  }
  return null;
};

interface ValidationIssue {
  message: string;
  serverId?: string;
  field?: MessageKey;
}

const MCP_ID_PATTERN = /^[A-Za-z0-9._-]{1,100}$/;
const MCP_ENV_KEY_PATTERN = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;
const MCP_HEADER_KEY_PATTERN = /^[A-Za-z0-9!#$%&'*+\-.^_`|~]{1,128}$/;
const MCP_MIN_TIMEOUT_MS = 100;
const MCP_MAX_TIMEOUT_MS = 300_000;

const issue = (message: string): ValidationIssue => ({ message });
const mcpIssue = (serverId: string, field: MessageKey, message: string): ValidationIssue => ({ message, serverId, field });

const validateRuntimeConfig = (runtime: RuntimeConfig, t: Translate): ValidationIssue[] => {
  const errors: ValidationIssue[] = [];
  if (runtime.schema_version !== 3) errors.push(issue(t("sidebar.validationSchema", { version: runtime.schema_version })));
  const connections = new Map<string, ProviderConnection>();
  runtime.connections.forEach((connection, index) => {
    const id = connection.id.trim();
    if (!id) errors.push(issue(t("sidebar.validationConnectionId", { index: index + 1 })));
    if (connection.id !== id) errors.push(issue(t("sidebar.validationConnectionWhitespace", { id })));
    if (connections.has(id)) errors.push(issue(t("sidebar.validationConnectionDuplicate", { id })));
    connections.set(id, connection);
    const endpoint = OFFICIAL_ENDPOINTS[connection.provider];
    const endpointError = endpoint ? officialEndpointError(connection, endpoint, t) : connection.provider === "OpenAiCompatible" ? customEndpointError(connection, t) : connection.base_url.trim() ? t("sidebar.validationCustomBase", { name: connectionDisplayName(connection, t) }) : null;
    if (endpointError) errors.push(issue(endpointError));
  });
  const validateRoute = (route: ModelRoute, label: string) => {
    if (!route.connection_id.trim()) errors.push(issue(t("sidebar.validationRouteConnection", { label })));
    if (!route.model.trim()) errors.push(issue(t("sidebar.validationRouteModel", { label })));
    const connection = connections.get(route.connection_id);
    if (!connection && route.connection_id.trim()) errors.push(issue(t("sidebar.validationRouteUnknown", { label, id: route.connection_id })));
    else if (connection && !connection.enabled) errors.push(issue(t("sidebar.validationRouteDisabled", { label, id: route.connection_id })));
  };
  validateRoute(runtime.new_chat_route, t("sidebar.newChatRouteDescription"));
  const overrideIds = new Set<string>();
  runtime.agent_overrides.forEach(override => {
    if (!override.agent_id.trim() || override.agent_id === "ceo") errors.push(issue(t("sidebar.validationOverrideRole")));
    if (!AGENT_ROLES.some(role => role.id === override.agent_id)) errors.push(issue(t("sidebar.validationOverrideUnknown", { id: override.agent_id })));
    if (overrideIds.has(override.agent_id)) errors.push(issue(t("sidebar.validationOverrideDuplicate", { id: override.agent_id })));
    overrideIds.add(override.agent_id);
    validateRoute(override.route, t("sidebar.agentOverrideLabel", { id: override.agent_id }));
  });
  const serverIds = new Set<string>();
  runtime.mcp_servers.forEach(server => {
    const id = server.id.trim();
    if (!id) errors.push(mcpIssue(server.id, "sidebar.mcpId", t("sidebar.validationMcpEmpty")));
    if (!MCP_ID_PATTERN.test(id)) errors.push(mcpIssue(id || server.id, "sidebar.mcpId", t("sidebar.validationMcpIdInvalid")));
    const normalizedId = id.toLowerCase();
    if (serverIds.has(normalizedId)) errors.push(mcpIssue(id, "sidebar.mcpId", t("sidebar.validationMcpDuplicate", { id })));
    serverIds.add(normalizedId);
    if (!server.display_name.trim()) errors.push(mcpIssue(id, "sidebar.displayName", t("sidebar.validationMcpDisplayName")));
    if (!Number.isFinite(server.startup_timeout_ms) || !Number.isInteger(server.startup_timeout_ms) || server.startup_timeout_ms < MCP_MIN_TIMEOUT_MS || server.startup_timeout_ms > MCP_MAX_TIMEOUT_MS) errors.push(mcpIssue(id, "sidebar.startupTimeout", t("sidebar.validationMcpTimeout")));
    if (!Number.isFinite(server.request_timeout_ms) || !Number.isInteger(server.request_timeout_ms) || server.request_timeout_ms < MCP_MIN_TIMEOUT_MS || server.request_timeout_ms > MCP_MAX_TIMEOUT_MS) errors.push(mcpIssue(id, "sidebar.requestTimeout", t("sidebar.validationMcpTimeout")));
    if (!server.builtin && server.required && server.disabled) errors.push(mcpIssue(id, "common.disabled", t("sidebar.validationMcpRequiredDisabled")));

    const validateKeyValues = (values: McpKeyValue[], environment: boolean) => {
      const seenKeys = new Set<string>();
      const pattern = environment ? MCP_ENV_KEY_PATTERN : MCP_HEADER_KEY_PATTERN;
      values.forEach(item => {
        const key = item.key.trim();
        if (!key || !pattern.test(key)) errors.push(mcpIssue(id, "sidebar.key", t("sidebar.validationMcpKey")));
        const normalizedKey = key.toLowerCase();
        if (key && seenKeys.has(normalizedKey)) errors.push(mcpIssue(id, "sidebar.key", t("sidebar.validationMcpDuplicateKey")));
        seenKeys.add(normalizedKey);
        const savedSecret = item.secret && item.value === CODEMYCODE_SECRET_PLACEHOLDER;
        const value = item.value === CODEMYCODE_SECRET_PLACEHOLDER ? "" : item.value;
        if (item.value === CODEMYCODE_SECRET_PLACEHOLDER && !item.secret) errors.push(mcpIssue(id, "sidebar.secret", t("sidebar.validationMcpSecret")));
        else if (!savedSecret && !value.trim()) errors.push(mcpIssue(id, item.secret ? "sidebar.secret" : "sidebar.value", item.secret ? t("sidebar.validationMcpSecret") : t("sidebar.validationMcpValue")));
        if (/[\u0000-\u001f\u007f]/.test(item.value)) errors.push(mcpIssue(id, "sidebar.value", t("sidebar.validationMcpValue")));
      });
    };

    const isStdio = server.transport === "stdio";
    if (isStdio) {
      const command = server.command?.trim() ?? "";
      if (!command) errors.push(mcpIssue(id, "sidebar.command", t("sidebar.validationMcpCommand")));
      else if (!(command === "npx" || command.startsWith("/") || /^[A-Za-z]:[\\/]/.test(command) || command.startsWith("\\\\"))) errors.push(mcpIssue(id, "sidebar.command", t("sidebar.validationMcpCommandUnsafe")));
      if (server.args.some(argument => !argument.trim() || /[\u0000-\u001f\u007f]/.test(argument))) errors.push(mcpIssue(id, "sidebar.arguments", t("sidebar.validationMcpArgs")));
      if (server.url?.trim() || server.headers.length > 0) errors.push(mcpIssue(id, "sidebar.mcpTransport", t("sidebar.validationMcpTransportFields")));
      validateKeyValues(server.env, true);
    } else {
      const rawUrl = server.url?.trim() ?? "";
      let validUrl = false;
      try {
        const url = new URL(rawUrl);
        validUrl = Boolean(url.hostname) && (url.protocol === "http:" || url.protocol === "https:") && !url.username && !url.password && !url.search && !url.hash;
        if (validUrl && url.protocol === "http:" && !isLoopbackHost(url.hostname)) errors.push(mcpIssue(id, "sidebar.url", t("sidebar.validationMcpUrlRemoteHttp")));
      } catch {
        validUrl = false;
      }
      if (!validUrl) errors.push(mcpIssue(id, "sidebar.url", t("sidebar.validationMcpUrl")));
      if (server.command?.trim() || server.args.length > 0 || server.cwd?.trim() || server.env.length > 0) errors.push(mcpIssue(id, "sidebar.mcpTransport", t("sidebar.validationMcpTransportFields")));
      validateKeyValues(server.headers, false);
    }
  });
  return errors;
};

const normalizeMcpServerForSave = (server: McpServerConfig): McpServerConfig => {
  const normalized: McpServerConfig = {
    ...cloneMcpServer(server),
    id: server.id.trim(),
    display_name: server.display_name.trim(),
    args: server.args.map(argument => argument.trim()),
    env: server.env.map(item => ({ ...item, key: item.key.trim() })),
    headers: server.headers.map(item => ({ ...item, key: item.key.trim() })),
    command: server.command?.trim() || null,
    cwd: server.cwd?.trim() || null,
    url: server.url?.trim() || null,
  };
  return normalized.transport === "stdio"
    ? { ...normalized, url: null, headers: [] }
    : { ...normalized, command: null, args: [], cwd: null, env: [] };
};

const normalizeGeneratedDisplayNames = (config: LlmConfig): LlmConfig => ({
  ...config,
  runtime: {
    ...config.runtime,
    connections: config.runtime.connections.map(connection => connection.provider === "OpenAiCompatible" && GENERATED_CONNECTION_NAMES.has(connection.display_name.trim())
      ? { ...connection, display_name: connection.id }
      : connection),
    mcp_servers: config.runtime.mcp_servers.map(server => !server.builtin && GENERATED_MCP_NAMES.has(server.display_name.trim())
      ? { ...cloneMcpServer(server), display_name: server.id }
      : server),
  },
});

const splitLines = (value: string): string[] => value.split(/\r?\n/).map(line => line.trim()).filter(Boolean);

interface ModelInputProps {
  id: string;
  value: string;
  connection: ProviderConnection | undefined;
  catalog: ModelCatalog | undefined;
  placeholder: string;
  onChange: (value: string) => void;
}

const ModelInput = ({ id, value, connection, catalog, placeholder, onChange }: ModelInputProps) => {
  const { t } = useI18n();
  const entries = modelEntriesForConnection(connection, catalog, value);
  const sourceLabel = (source: ModelCatalog["entries"][number]["source"]): string => source === "Remote" ? t("sidebar.modelSourceRemote") : source === "Manual" ? t("sidebar.modelSourceManual") : t("sidebar.modelSourceCurrent");
  return (
    <>
      <input id={id} type="text" list={`${id}-models`} style={styles.input} value={value} placeholder={placeholder} onChange={event => onChange(event.target.value)} />
      <datalist id={`${id}-models`}>
        {entries.map(entry => <option key={`${entry.id}-${entry.source}`} value={entry.id} label={entry.display_name || sourceLabel(entry.source)} />)}
      </datalist>
    </>
  );
};

interface KeyValueEditorProps {
  title: string;
  items: McpKeyValue[];
  onChange: (items: McpKeyValue[]) => void;
  onAdd: () => void;
}

const KeyValueEditor = ({ title, items, onChange, onAdd }: KeyValueEditorProps) => {
  const { t } = useI18n();
  const update = (index: number, changes: Partial<McpKeyValue>) => onChange(items.map((item, itemIndex) => itemIndex === index ? { ...item, ...changes } : { ...item }));
  return (
    <div style={styles.fieldGroup}>
      <div style={styles.fieldHeader}><span style={styles.fieldLabel}>{title}</span><button type="button" className="btn btn-secondary" onClick={onAdd}>{t("sidebar.addVariable")}</button></div>
      {items.map((item, index) => {
        const value = item.secret && item.value === CODEMYCODE_SECRET_PLACEHOLDER ? "" : item.value;
        return <div key={`${index}-${item.key}`} style={styles.keyValueRow}>
          <input className="input-text" style={styles.input} placeholder={t("sidebar.key")} value={item.key} onChange={event => update(index, { key: event.target.value })} />
          <input className="input-text" style={styles.input} type={item.secret ? "password" : "text"} placeholder={item.secret ? t("sidebar.transientSecret") : t("sidebar.value")} value={value} onChange={event => update(index, { value: event.target.value })} />
          <label style={styles.checkboxLabel}><input type="checkbox" checked={item.secret} onChange={event => { const secret = event.target.checked; const value = !secret && item.value === CODEMYCODE_SECRET_PLACEHOLDER ? "" : item.value; update(index, { secret, value }); }} />{t("sidebar.secret")}</label>
          <button type="button" className="btn btn-secondary" onClick={() => onChange(items.filter((_, itemIndex) => itemIndex !== index))}>{t("common.delete")}</button>
        </div>;
      })}
    </div>
  );
};

interface McpEditorProps {
  index: number;
  server: McpServerConfig;
  onChange: (changes: Partial<McpServerConfig>) => void;
  onDelete?: () => void;
  disabled: boolean;
}

const McpEditor = ({ index, server, onChange, onDelete, disabled }: McpEditorProps) => {
  const { t } = useI18n();
  if (server.builtin) {
    return <section style={styles.mcpCard}>
      <div style={styles.connectionHeader}><div><div style={styles.connectionTitle}>{server.display_name}</div><code style={styles.idBadge}>{server.id}</code></div><span style={styles.inheritBadge}>{t("sidebar.builtin")}</span></div>
      <div style={styles.mutedText}>{t("sidebar.onlyDisabledBuiltin")}</div>
      <div style={styles.builtinDetails}><span>{server.transport === "stdio" ? t("sidebar.mcpStdio") : server.transport === "streamable_http" ? t("sidebar.mcpHttp") : t("sidebar.mcpSse")}</span><code>{server.command ?? server.url ?? "—"} {server.args.join(" ")}</code></div>
      <label style={styles.checkboxLabel}><input type="checkbox" checked={!server.disabled} onChange={event => onChange({ disabled: !event.target.checked })} disabled={disabled} />{server.disabled ? t("common.disabled") : t("common.enabled")}</label>
    </section>;
  }
  const isStdio = server.transport === "stdio";
  return <section style={styles.mcpCard}>
    <div style={styles.connectionHeader}><div><div style={styles.connectionTitle}>{mcpDisplayName(server, t)}</div><code style={styles.idBadge}>{server.id}</code></div><button type="button" className="btn btn-secondary" onClick={onDelete} disabled={disabled}>{t("sidebar.deleteMcp")}</button></div>
      <div style={styles.mcpFields}>
      <div style={styles.fieldGroup}><label htmlFor={`mcp-${index}-${safeDomId(server.id)}-id`} style={styles.fieldLabel}>{t("sidebar.mcpId")}</label><input id={`mcp-${index}-${safeDomId(server.id)}-id`} className="input-text" style={styles.input} value={server.id} onChange={event => onChange({ id: event.target.value })} disabled={disabled} /></div>
      <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.displayName")}</label><input className="input-text" style={styles.input} value={editableDisplayName(server.display_name, mcpDisplayName(server, t))} onChange={event => onChange({ display_name: event.target.value })} disabled={disabled} /></div>
      <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.mcpTransport")}</label><select className="input-text" style={styles.input} value={server.transport} onChange={event => { const transport = event.target.value as McpServerConfig["transport"]; const stdio = transport === "stdio"; onChange({ transport, command: stdio ? server.command ?? "" : null, args: stdio ? server.args : [], cwd: stdio ? server.cwd : null, env: stdio ? server.env : [], url: stdio ? null : server.url ?? "", headers: stdio ? [] : server.headers }); }} disabled={disabled}><option value="stdio">{t("sidebar.mcpStdio")}</option><option value="streamable_http">{t("sidebar.mcpHttp")}</option><option value="sse">{t("sidebar.mcpSse")}</option></select></div>
      {isStdio ? <>
        <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.command")}</label><input className="input-text" style={styles.input} value={server.command ?? ""} onChange={event => onChange({ command: event.target.value })} disabled={disabled} /></div>
        <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.arguments")}</label><textarea style={styles.textarea} value={server.args.join("\n")} onChange={event => onChange({ args: splitLines(event.target.value) })} disabled={disabled} /></div>
        <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.cwd")}</label><input className="input-text" style={styles.input} value={server.cwd ?? ""} onChange={event => onChange({ cwd: event.target.value || null })} disabled={disabled} /></div>
        <KeyValueEditor title={t("sidebar.environment")} items={server.env} onChange={env => onChange({ env })} onAdd={() => onChange({ env: [...server.env, { key: "", value: "", secret: false }] })} />
      </> : <>
        <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.url")}</label><input className="input-text" style={styles.input} type="url" value={server.url ?? ""} onChange={event => onChange({ url: event.target.value })} disabled={disabled} /></div>
        <KeyValueEditor title={t("sidebar.headers")} items={server.headers} onChange={headers => onChange({ headers })} onAdd={() => onChange({ headers: [...server.headers, { key: "", value: "", secret: false }] })} />
      </>}
      <div style={styles.mcpOptions}>
        <label style={styles.fieldGroup}><span style={styles.fieldLabel}>{t("sidebar.startupTimeout")}</span><input className="input-text" style={styles.input} type="number" min={100} value={Number.isFinite(server.startup_timeout_ms) ? server.startup_timeout_ms : ""} onChange={event => onChange({ startup_timeout_ms: Number(event.target.value) })} disabled={disabled} /></label>
        <label style={styles.fieldGroup}><span style={styles.fieldLabel}>{t("sidebar.requestTimeout")}</span><input className="input-text" style={styles.input} type="number" min={100} value={Number.isFinite(server.request_timeout_ms) ? server.request_timeout_ms : ""} onChange={event => onChange({ request_timeout_ms: Number(event.target.value) })} disabled={disabled} /></label>
      </div>
      <label style={styles.checkboxLabel}><input type="checkbox" checked={server.auto_start} onChange={event => onChange({ auto_start: event.target.checked })} disabled={disabled} />{t("sidebar.autoStart")}</label>
      <label style={styles.checkboxLabel}><input type="checkbox" checked={server.required} onChange={event => onChange({ required: event.target.checked })} disabled={disabled} />{t("sidebar.required")}</label>
      <label style={styles.checkboxLabel}><input type="checkbox" checked={server.disabled} onChange={event => onChange({ disabled: event.target.checked })} disabled={disabled} />{t("common.disabled")}</label>
    </div>
  </section>;
};

export const Sidebar = ({
  chats,
  activeChatId,
  processingChatIds,
  onSelectChat,
  onNewChat,
  onRenameChat,
  onDeleteChat,
  workspacePath,
  projectGeneration,
  onSelectWorkspace,
  onOpenKnowledge,
  config,
  onSaveConfig,
  onStartCodexLogin,
  onLogoutCodex,
  isCodexLoginBusy,
  modelCatalogs,
  catalogLoading,
  catalogErrors,
  catalogStale,
  onDiscoverModels,
}: SidebarProps) => {
  const { t } = useI18n();
  const [showSettings, setShowSettings] = useState(false);
  const [settingsTab, setSettingsTab] = useState<SettingsTab>("general");
  const [projectExpanded, setProjectExpanded] = useState(true);
  const [editedConfig, setEditedConfig] = useState<LlmConfig>(() => redactConfigForUi(config));
  const [credentialModes, setCredentialModes] = useState<Record<string, CredentialMode>>({});
  const [credentialDrafts, setCredentialDrafts] = useState<Record<string, string>>({});
  const [validationErrors, setValidationErrors] = useState<ValidationIssue[]>([]);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [isSaving, setIsSaving] = useState(false);
  const automaticCatalogRequests = useRef<Set<string>>(new Set());
  const settingsProjectGenerationRef = useRef<number | null>(projectGeneration);
  const settingsEpochRef = useRef(0);
  const saveRequestIdRef = useRef(0);

  useEffect(() => {
    if (settingsProjectGenerationRef.current === projectGeneration) return;
    settingsProjectGenerationRef.current = projectGeneration;
    settingsEpochRef.current += 1;
    automaticCatalogRequests.current.clear();
    setShowSettings(false);
    setSettingsTab("general");
    setEditedConfig(redactConfigForUi(config));
    setCredentialModes({});
    setCredentialDrafts({});
    setValidationErrors([]);
    setSaveError(null);
  }, [config, projectGeneration]);

  useEffect(() => {
    if (!showSettings) setEditedConfig(redactConfigForUi(config));
  }, [config, showSettings]);

  useEffect(() => {
    if (!showSettings || hasUnsavedConfig()) {
      automaticCatalogRequests.current.clear();
      return;
    }
    for (const connection of config.runtime.connections) {
      const stale = Boolean(catalogStale[connection.id]);
      const codexUnauthenticated = connection.provider === "CodexOAuth"
        && !editedConfig.codex_access_token
        && !editedConfig.codex_refresh_token
        && connection.api_key !== CODEMYCODE_SECRET_PLACEHOLDER;
      if (!connection.enabled || connection.discovery_mode === "manual" || codexUnauthenticated || (!stale && modelCatalogs[connection.id]) || catalogLoading[connection.id] || automaticCatalogRequests.current.has(connection.id)) continue;
      automaticCatalogRequests.current.add(connection.id);
      void onDiscoverModels(connection.id, projectGeneration);
    }
  }, [catalogLoading, catalogStale, config.runtime.connections, credentialDrafts, credentialModes, editedConfig, modelCatalogs, onDiscoverModels, projectGeneration, showSettings]);

  const updateRuntime = (update: (runtime: RuntimeConfig) => RuntimeConfig) => {
    setEditedConfig(previous => ({ ...previous, runtime: update(cloneLlmConfig(previous).runtime) }));
    setValidationErrors([]);
    setSaveError(null);
  };

  const resetSettingsDraft = () => {
    setEditedConfig(redactConfigForUi(config));
    setCredentialModes({});
    setCredentialDrafts({});
    setValidationErrors([]);
    setSaveError(null);
  };

  const openSettings = () => {
    resetSettingsDraft();
    setSettingsTab("general");
    setShowSettings(true);
  };

  const closeSettings = () => {
    if (isSaving) return;
    resetSettingsDraft();
    setShowSettings(false);
  };

  const updateConnection = (id: string, changes: Partial<ProviderConnection>) => updateRuntime(runtime => ({ ...runtime, connections: runtime.connections.map(connection => connection.id === id ? { ...connection, ...changes } : connection) }));

  const addConnection = () => {
    const usedIds = new Set(editedConfig.runtime.connections.map(connection => connection.id));
    let suffix = 1;
    let id = `custom-openai-compatible-${suffix}`;
    while (usedIds.has(id)) { suffix += 1; id = `custom-openai-compatible-${suffix}`; }
    const connection: ProviderConnection = { id, display_name: id, provider: "OpenAiCompatible", enabled: false, base_url: "http://localhost:11434/v1", api_key: "", default_model: "", discovery_mode: "auto_and_manual", manual_models: [] };
    updateRuntime(runtime => ({ ...runtime, connections: [...runtime.connections, connection] }));
    setCredentialModes(previous => ({ ...previous, [id]: "new" }));
  };

  const connectionIsReferenced = (id: string): boolean => {
    const runtime = editedConfig.runtime;
    return runtime.new_chat_route.connection_id === id
      || runtime.default_fallbacks.some(route => route.connection_id === id)
      || runtime.agent_overrides.some(override => override.route.connection_id === id)
      || runtime.agent_tuning.some(tuning => tuning.fallbacks.some(route => route.connection_id === id))
      || chats.some(chat => chat.runtime_settings?.route.connection_id === id);
  };

  const deleteConnection = (connection: ProviderConnection) => {
    if (connection.provider !== "OpenAiCompatible" || PROTECTED_CONNECTION_IDS.has(connection.id) || connectionIsReferenced(connection.id)) return;
    if (!window.confirm(t("confirm.deleteConnection", { name: connectionDisplayName(connection, t) }))) return;
    updateRuntime(runtime => ({ ...runtime, connections: runtime.connections.filter(candidate => candidate.id !== connection.id) }));
  };

  const updateNewChatRoute = (changes: Partial<ModelRoute>) => updateRuntime(runtime => ({ ...runtime, new_chat_route: { ...runtime.new_chat_route, ...changes } }));

  const selectNewChatConnection = (connectionId: string) => updateRuntime(runtime => {
    const connection = runtime.connections.find(item => item.id === connectionId);
    return {
      ...runtime,
      new_chat_route: {
        connection_id: connectionId,
        model: connection?.default_model || runtime.new_chat_route.model,
      },
    };
  });

  const toggleAgentOverride = (agentId: string, enabled: boolean) => updateRuntime(runtime => {
    if (!enabled) return { ...runtime, agent_overrides: runtime.agent_overrides.filter(override => override.agent_id !== agentId) };
    if (runtime.agent_overrides.some(override => override.agent_id === agentId)) return runtime;
    const connection = runtime.connections.find(item => item.enabled) ?? runtime.connections[0];
    const route: ModelRoute = { connection_id: connection?.id ?? "", model: connection?.default_model ?? "" };
    return { ...runtime, agent_overrides: [...runtime.agent_overrides, { agent_id: agentId, route }] };
  });

  const updateAgentOverride = (agentId: string, changes: Partial<ModelRoute>) => updateRuntime(runtime => ({ ...runtime, agent_overrides: runtime.agent_overrides.map(override => override.agent_id === agentId ? { ...override, route: { ...override.route, ...changes } } : override) }));

  const selectAgentConnection = (agentId: string, connectionId: string) => updateRuntime(runtime => {
    const connection = runtime.connections.find(item => item.id === connectionId);
    return {
      ...runtime,
      agent_overrides: runtime.agent_overrides.map(override => override.agent_id === agentId ? {
        ...override,
        route: {
          connection_id: connectionId,
          model: connection?.default_model || override.route.model,
        },
      } : override),
    };
  });

  const updateMcpServer = (index: number, changes: Partial<McpServerConfig>) => updateRuntime(runtime => ({
    ...runtime,
    mcp_servers: runtime.mcp_servers.map((server, serverIndex) => {
      if (serverIndex !== index) return cloneMcpServer(server);
      const next = { ...server, ...changes };
      if (changes.id !== undefined && server.display_name.trim() === server.id) next.display_name = changes.id;
      return next;
    }),
  }));

  const addMcpServer = () => {
    const usedIds = new Set(editedConfig.runtime.mcp_servers.map(server => server.id.toLowerCase()));
    let suffix = 1;
    let id = `custom-mcp-${suffix}`;
    while (usedIds.has(id.toLowerCase())) { suffix += 1; id = `custom-mcp-${suffix}`; }
    const server: McpServerConfig = { id, display_name: id, transport: "stdio", command: "", args: [], cwd: null, env: [], url: null, headers: [], startup_timeout_ms: 30_000, request_timeout_ms: 60_000, auto_start: false, disabled: false, required: false, builtin: false };
    updateRuntime(runtime => ({ ...runtime, mcp_servers: [...runtime.mcp_servers, server] }));
  };

  const deleteMcpServer = (index: number) => updateRuntime(runtime => ({ ...runtime, mcp_servers: runtime.mcp_servers.filter((_, serverIndex) => serverIndex !== index) }));

  const beginCredentialReplacement = (id: string) => {
    setCredentialModes(previous => ({ ...previous, [id]: "replace" }));
    setCredentialDrafts(previous => ({ ...previous, [id]: "" }));
  };

  const clearCredential = (id: string) => {
    setCredentialModes(previous => ({ ...previous, [id]: "clear" }));
    setCredentialDrafts(previous => ({ ...previous, [id]: "" }));
  };

  const cancelCredentialReplacement = (connection: ProviderConnection) => {
    setCredentialModes(previous => ({ ...previous, [connection.id]: connection.api_key ? "stored" : "new" }));
    setCredentialDrafts(previous => { const next = { ...previous }; delete next[connection.id]; return next; });
  };

  const handleCodexLogin = async () => {
    const settingsEpoch = settingsEpochRef.current;
    const dispatchedGeneration = projectGeneration;
    const updated = await onStartCodexLogin();
    if (
      updated
      && settingsEpochRef.current === settingsEpoch
      && settingsProjectGenerationRef.current === dispatchedGeneration
    ) {
      updated.runtime.connections
        .filter(connection => connection.provider === "CodexOAuth")
        .forEach(connection => automaticCatalogRequests.current.delete(connection.id));
      setEditedConfig(redactConfigForUi(updated));
    }
  };

  const handleCodexLogout = async () => {
    const settingsEpoch = settingsEpochRef.current;
    const dispatchedGeneration = projectGeneration;
    const updated = await onLogoutCodex();
    if (
      updated
      && settingsEpochRef.current === settingsEpoch
      && settingsProjectGenerationRef.current === dispatchedGeneration
    ) {
      updated.runtime.connections
        .filter(connection => connection.provider === "CodexOAuth")
        .forEach(connection => automaticCatalogRequests.current.delete(connection.id));
      setEditedConfig(redactConfigForUi(updated));
    }
  };

  const hasUnsavedConfig = (): boolean => {
    const savedUiConfig = redactConfigForUi(config);
    const hasCredentialDraft = Object.entries(credentialModes).some(([id, mode]) => mode === "replace" || mode === "clear" || Boolean(credentialDrafts[id]));
    return JSON.stringify(editedConfig) !== JSON.stringify(savedUiConfig) || hasCredentialDraft;
  };

  const handleSave = async (): Promise<LlmConfig | null> => {
    const draft = normalizeGeneratedDisplayNames(cloneLlmConfig(editedConfig));
    draft.runtime.mcp_servers = draft.runtime.mcp_servers.map(normalizeMcpServerForSave);
    const errors = validateRuntimeConfig(draft.runtime, t);
    if (errors.length > 0) { setValidationErrors(errors); return null; }
    const settingsEpoch = settingsEpochRef.current;
    const dispatchedGeneration = projectGeneration;
    const saveRequestId = ++saveRequestIdRef.current;
    const isCurrentSettings = (): boolean =>
      settingsEpochRef.current === settingsEpoch && settingsProjectGenerationRef.current === dispatchedGeneration;
    setIsSaving(true);
    setSaveError(null);
    try {
      const payload = draft;
      payload.runtime.mcp_servers = canonicalMcpServers(payload.runtime.mcp_servers);
      payload.runtime.connections = payload.runtime.connections.map(connection => {
        const mode = credentialModes[connection.id] ?? (connection.api_key ? "stored" : "new");
        const draft = credentialDrafts[connection.id] ?? "";
        const apiKey = mode === "replace" || mode === "new" ? draft : mode === "clear" ? "" : connection.api_key;
        return { ...connection, api_key: apiKey };
      });
      const saved = await onSaveConfig(payload);
      if (!isCurrentSettings()) return saved;
      setEditedConfig(redactConfigForUi(saved));
      setCredentialModes({});
      setCredentialDrafts({});
      setShowSettings(false);
      return saved;
    } catch (error) {
      if (isCurrentSettings()) setSaveError(t("app.failedSaveConfig", { error: error instanceof Error ? error.message : String(error) }));
      return null;
    } finally {
      if (saveRequestIdRef.current === saveRequestId) setIsSaving(false);
    }
  };

  const handleDiscoverConnectionModels = async (connectionId: string): Promise<void> => {
    if (isSaving) return;
    const settingsEpoch = settingsEpochRef.current;
    const dispatchedGeneration = projectGeneration;
    const isCurrentSettings = (): boolean =>
      settingsEpochRef.current === settingsEpoch && settingsProjectGenerationRef.current === dispatchedGeneration;
    if (hasUnsavedConfig()) {
      const saved = await handleSave();
      if (!saved || !isCurrentSettings()) return;
    }
    if (isCurrentSettings()) await onDiscoverModels(connectionId, dispatchedGeneration);
  };

  const tabLabels: Record<SettingsTab, string> = { general: t("sidebar.general"), connections: t("sidebar.connections"), agents: t("sidebar.agents"), mcp: t("sidebar.mcp") };
  const connectionForNewChat = editedConfig.runtime.connections.find(connection => connection.id === editedConfig.runtime.new_chat_route.connection_id);

  return <>
    <aside style={styles.sidebar}>
      <div style={styles.brand}><img src={codeMyCodeLogo} alt="CodeMyCode" style={styles.logo} /><div><div style={styles.brandTitle}>CodeMyCode</div><div style={styles.brandSubtitle}>{t("sidebar.runtime")}</div></div></div>
      <div style={styles.projectSection}>
        <button type="button" style={styles.projectHeader} onClick={() => setProjectExpanded(previous => !previous)}><span>{t("sidebar.project")}</span><span>{projectExpanded ? "⌄" : "›"}</span></button>
        {projectExpanded && <div style={styles.projectBody}>
          {workspacePath ? <><div style={styles.workspacePath} title={workspacePath}>{workspacePath}</div><button type="button" className="btn btn-secondary" style={styles.fullButton} onClick={onSelectWorkspace}>{t("sidebar.changeFolder")}</button></> : <><div style={styles.mutedText}>{t("sidebar.openProjectFirst")}</div><button type="button" className="btn btn-primary" style={styles.fullButton} onClick={onSelectWorkspace}>{t("sidebar.openFolder")}</button></>}
        </div>}
      </div>
      <div style={styles.chatToolbar}><span style={styles.sectionLabel}>{t("sidebar.newChat")}</span><button type="button" className="btn btn-primary" style={styles.newChatButton} onClick={onNewChat}>{t("sidebar.newChat")}</button></div>
      <div style={styles.chatList}>
        {!workspacePath ? <div style={styles.emptyText}>{t("sidebar.openProjectFirst")}</div> : chats.length === 0 ? <div style={styles.emptyText}>{t("sidebar.noChats")}</div> : chats.map(chat => {
          const isActive = activeChatId === chat.id;
          const isProcessing = processingChatIds.includes(chat.id);
          const model = chat.runtime_settings?.route.model || "—";
          return <div key={chat.id} style={{ ...styles.chatItem, ...(isActive ? styles.chatItemActive : {}) }}>
            <button type="button" style={styles.chatSelect} onClick={() => onSelectChat(chat.id)}><span style={styles.chatTitle}>{chat.title}</span><span style={styles.chatMeta}>{model}</span><span style={styles.chatMeta}>{chat.created_at.slice(0, 16)}</span></button>
            <div style={styles.chatActions}><span className={`status-dot ${isProcessing ? "thinking" : "idle"}`} /><button type="button" className="btn-icon" onClick={() => onRenameChat(chat.id, chat.title)} title={t("sidebar.renameChat")} aria-label={t("sidebar.renameChat")}>✎</button><button type="button" className="btn-icon" onClick={() => onDeleteChat(chat.id)} title={t("sidebar.deleteChat")} aria-label={t("sidebar.deleteChat")}>×</button></div>
          </div>;
        })}
      </div>
      <div style={styles.bottomActions}><button type="button" className="btn btn-secondary" style={styles.fullButton} onClick={onOpenKnowledge} disabled={!workspacePath}>{t("sidebar.knowledge")}</button><button type="button" className="btn-icon" onClick={openSettings} title={t("sidebar.settings")} aria-label={t("sidebar.settings")}>⚙</button></div>
    </aside>

    {showSettings && <div style={styles.overlay}><div style={styles.modal}>
      <div style={styles.modalHeader}><div><div style={styles.eyebrow}>{t("sidebar.settings")}</div><h2 style={styles.modalTitle}>{t("sidebar.settingsTitle")}</h2></div><button type="button" className="btn-icon" onClick={closeSettings} disabled={isSaving} aria-label={t("common.close")}>×</button></div>
      <div style={styles.tabs}>{(Object.keys(tabLabels) as SettingsTab[]).map(tab => <button key={tab} type="button" className={`btn ${settingsTab === tab ? "btn-primary" : "btn-secondary"}`} onClick={() => setSettingsTab(tab)}>{tabLabels[tab]}</button>)}</div>
      <div style={styles.modalBody}>
        {validationErrors.length > 0 && <div style={styles.errorPanel}><strong>{t("common.status")}</strong><ul>{validationErrors.map((error, index) => <li key={`${error.serverId ?? "general"}-${error.field ?? "message"}-${index}`}>{error.serverId && error.field ? t("sidebar.validationMcpField", { server: error.serverId, field: t(error.field), error: error.message }) : error.message}</li>)}</ul></div>}
        {saveError && <div style={styles.errorPanel}>{saveError}</div>}
        {settingsTab === "general" && <div style={styles.tabContent}><div style={styles.tabIntro}><div style={styles.tabHeading}>{t("sidebar.generalTitle")}</div><div style={styles.mutedText}>{t("sidebar.generalDescription")}</div></div><div style={styles.card}><label style={styles.fieldLabel}>{t("common.language")}</label><select className="input-text" style={styles.input} value={editedConfig.ui_language} onChange={event => setEditedConfig(previous => ({ ...previous, ui_language: event.target.value === "en" ? "en" : "es" }))}><option value="es">{t("common.spanish")}</option><option value="en">{t("common.english")}</option></select><div style={styles.fieldHint}>{t("sidebar.internalCompression")}</div></div></div>}
        {settingsTab === "connections" && <div style={styles.tabContent}><div style={styles.tabIntro}><div style={styles.tabHeading}>{t("sidebar.connections")}</div><div style={styles.mutedText}>{t("sidebar.connectionDescription")}</div></div><section style={styles.card}><div style={styles.cardHeader}><div><div style={styles.connectionTitle}>{t("sidebar.newChat")}</div><div style={styles.mutedText}>{t("sidebar.newChatRouteDescription")}</div></div></div><div style={styles.routeRow}><div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("common.connection")}</label><select className="input-text" style={styles.input} value={editedConfig.runtime.new_chat_route.connection_id} onChange={event => selectNewChatConnection(event.target.value)}>{editedConfig.runtime.connections.map(connection => <option key={connection.id} value={connection.id} disabled={!connection.enabled}>{connectionDisplayName(connection, t)} · {t(PROVIDER_LABEL_KEYS[connection.provider])}</option>)}</select></div><div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("common.model")}</label><ModelInput id="new-chat-model" value={editedConfig.runtime.new_chat_route.model} connection={connectionForNewChat} catalog={modelCatalogs[connectionForNewChat?.id ?? ""]} placeholder={t("common.model")} onChange={model => updateNewChatRoute({ model })} /></div></div></section><div style={styles.connectionList}>{editedConfig.runtime.connections.length === 0 ? <div style={styles.emptyPanel}>{t("sidebar.noConnections")}</div> : editedConfig.runtime.connections.map(connection => {
          const domId = safeDomId(connection.id);
          const endpoint = OFFICIAL_ENDPOINTS[connection.provider];
          const isLegacy = connection.provider === "CodexOAuth" || connection.provider === "Antigravity";
          const isCustom = connection.provider === "OpenAiCompatible" && !PROTECTED_CONNECTION_IDS.has(connection.id);
          const storedCredential = connection.api_key === CODEMYCODE_SECRET_PLACEHOLDER || Boolean(connection.api_key);
          const credentialMode = credentialModes[connection.id] ?? (storedCredential ? "stored" : "new");
          const catalog = modelCatalogs[connection.id];
          const savedConnection = config.runtime.connections.find(item => item.id === connection.id);
          const hasUnsavedConnection = !savedConnection || JSON.stringify(savedConnection) !== JSON.stringify(connection);
          const catalogIsStale = Boolean(catalogStale[connection.id]) || hasUnsavedConnection;
          const codexConnected = Boolean(editedConfig.codex_access_token || editedConfig.codex_refresh_token || connection.api_key === CODEMYCODE_SECRET_PLACEHOLDER);
          return <section key={connection.id} style={styles.connectionCard}><div style={styles.connectionHeader}><div style={styles.connectionTitleBlock}><div style={styles.connectionTitle}>{connectionDisplayName(connection, t)}</div><div style={styles.connectionMeta}><span style={styles.providerBadge}>{t(PROVIDER_LABEL_KEYS[connection.provider])}</span><code style={styles.idBadge}>{connection.id}</code></div></div><label style={styles.checkboxLabel}><input id={`${domId}-enabled`} type="checkbox" checked={connection.enabled} onChange={event => updateConnection(connection.id, { enabled: event.target.checked })} disabled={isLegacy} />{isLegacy ? t("sidebar.legacyUnavailable") : t("sidebar.enabled")}</label></div>
            <div style={styles.connectionFields}><div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.displayName")}</label><input className="input-text" style={styles.input} value={editableDisplayName(connection.display_name, connectionDisplayName(connection, t))} onChange={event => updateConnection(connection.id, { display_name: event.target.value })} disabled={isLegacy} /></div><div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.defaultModel")}</label><ModelInput id={`${domId}-default-model`} value={connection.default_model} connection={connection} catalog={catalog} placeholder={t("common.model")} onChange={model => updateConnection(connection.id, { default_model: model })} /></div><div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.baseUrl")}</label>{endpoint ? <input className="input-text" style={styles.input} value={endpoint} readOnly /> : isLegacy ? <input className="input-text" style={styles.input} value={t("sidebar.managedByRuntime")} readOnly /> : <input className="input-text" style={styles.input} type="url" value={connection.base_url} onChange={event => updateConnection(connection.id, { base_url: event.target.value })} />}</div></div>
            <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.discoveryMode")}</label><select className="input-text" style={styles.input} value={connection.discovery_mode} onChange={event => updateConnection(connection.id, { discovery_mode: event.target.value as DiscoveryMode })}><option value="auto">{t("sidebar.discoveryAuto")}</option><option value="manual">{t("sidebar.discoveryManual")}</option><option value="auto_and_manual">{t("sidebar.discoveryCombined")}</option></select></div>
            <div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("sidebar.manualModels")}</label><textarea style={styles.textareaSmall} value={connection.manual_models.join("\n")} onChange={event => updateConnection(connection.id, { manual_models: splitLines(event.target.value) })} /><div style={styles.fieldHint}>{t("sidebar.currentModelKept")}</div></div>
            <div style={styles.catalogToolbar}><button type="button" className="btn btn-secondary" onClick={() => void handleDiscoverConnectionModels(connection.id)} disabled={catalogLoading[connection.id] || isSaving}>{catalogLoading[connection.id] ? t("sidebar.discoveringModels") : hasUnsavedConfig() ? t("sidebar.discoverySave") : t("sidebar.discoverModels")}</button><span style={styles.fieldHint}>{catalog?.entries.filter(entry => entry.source === "Remote").length ?? 0} {t("sidebar.remoteModels")} · {connection.manual_models.length} {t("sidebar.manualModelsCount")}</span></div>
            {catalogIsStale && connection.discovery_mode !== "manual" && <div style={styles.warningPanel}>{t("sidebar.catalogStale")}</div>}{catalog?.automatic_supported === false && <div style={styles.warningPanel}>{t("sidebar.autoUnsupported")}</div>}{catalog?.warning && <div style={styles.warningPanel}>{t("sidebar.catalogWarning", { warning: catalog.warning })}</div>}{catalog?.truncated && <div style={styles.warningPanel}>{t("sidebar.catalogTruncated")}</div>}{catalogErrors[connection.id] && <div style={styles.errorPanel}>{catalogErrors[connection.id]}</div>}
            {connection.provider === "CodexOAuth" ? <div style={styles.oauthPanel}><div style={styles.oauthStatus}><span className={`status-dot ${codexConnected ? "done" : "blocked"}`} /><span>{codexConnected ? t("sidebar.codexConnected") : t("sidebar.codexNotConnected")}</span></div><div style={styles.inlineActions}><button type="button" className="btn btn-primary" onClick={() => void handleCodexLogin()} disabled={isCodexLoginBusy || isSaving}>{isCodexLoginBusy ? t("sidebar.waitingLogin") : t("sidebar.connectChatGPT")}</button>{codexConnected && <button type="button" className="btn btn-secondary" onClick={() => void handleCodexLogout()} disabled={isCodexLoginBusy || isSaving}>{t("sidebar.disconnect")}</button>}</div><div style={styles.fieldHint}>{t("sidebar.oauthHint")}</div></div> : !isLegacy && <div style={styles.fieldGroup}><div style={styles.fieldHeader}><span style={styles.fieldLabel}>{t("sidebar.credential")}</span><span style={styles.credentialStatus}>{credentialMode === "clear" ? t("sidebar.clearCredential") : storedCredential ? t("sidebar.credentialStored") : t("sidebar.credentialMissing")}</span></div>{credentialMode === "replace" || credentialMode === "new" ? <><input className="input-text" style={styles.input} type="password" autoComplete="new-password" value={credentialDrafts[connection.id] ?? ""} placeholder={storedCredential ? t("sidebar.credentialPlaceholder") : t("sidebar.newCredentialPlaceholder")} onChange={event => setCredentialDrafts(previous => ({ ...previous, [connection.id]: event.target.value }))} /><div style={styles.inlineActions}>{storedCredential && <button type="button" className="btn btn-secondary" onClick={() => clearCredential(connection.id)}>{t("sidebar.clearCredential")}</button>}{credentialMode === "replace" && <button type="button" className="btn btn-secondary" onClick={() => cancelCredentialReplacement(connection)}>{t("sidebar.cancelCredential")}</button>}</div></> : credentialMode === "clear" ? <button type="button" className="btn btn-secondary" onClick={() => cancelCredentialReplacement(connection)}>{t("sidebar.cancelCredential")}</button> : <button type="button" className="btn btn-secondary" onClick={() => beginCredentialReplacement(connection.id)}>{t("sidebar.replaceCredential")}</button>}</div>}
            {isCustom && <div style={styles.connectionFooter}><button type="button" className="btn btn-secondary" onClick={() => deleteConnection(connection)} disabled={isSaving || connectionIsReferenced(connection.id)}>{t("sidebar.deleteConnection")}</button>{connectionIsReferenced(connection.id) && <span style={styles.fieldHint}>{t("sidebar.referencedConnection")}</span>}</div>}
          </section>;
        })}</div><button type="button" className="btn btn-secondary" onClick={addConnection} disabled={isSaving}>{t("sidebar.addConnection")}</button></div>}
        {settingsTab === "agents" && <div style={styles.tabContent}><div style={styles.tabIntro}><div style={styles.tabHeading}>{t("sidebar.agents")}</div><div style={styles.mutedText}>{t("sidebar.agentsDescription")}</div><div style={styles.phaseNotice}>{t("sidebar.ceoChatModel")}</div></div><div style={styles.agentList}>{AGENT_ROLES.map(role => { const override = editedConfig.runtime.agent_overrides.find(item => item.agent_id === role.id); const connection = editedConfig.runtime.connections.find(item => item.id === override?.route.connection_id); return <section key={role.id} style={styles.agentCard}><div style={styles.profileCardHeader}><div><div style={styles.connectionTitle}>{t(AGENT_ROLE_KEYS[role.id])}</div><code style={styles.idBadge}>{role.id}</code></div><label style={styles.checkboxLabel}><input type="checkbox" checked={Boolean(override)} onChange={event => toggleAgentOverride(role.id, event.target.checked)} />{t("sidebar.agentOverride")}</label></div>{override ? <div style={styles.routeRow}><div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("common.connection")}</label><select className="input-text" style={styles.input} value={override.route.connection_id} onChange={event => selectAgentConnection(role.id, event.target.value)}>{editedConfig.runtime.connections.map(item => <option key={item.id} value={item.id} disabled={!item.enabled}>{connectionDisplayName(item, t)} · {t(PROVIDER_LABEL_KEYS[item.provider])}</option>)}</select></div><div style={styles.fieldGroup}><label style={styles.fieldLabel}>{t("common.model")}</label><ModelInput id={`agent-${safeDomId(role.id)}-model`} value={override.route.model} connection={connection} catalog={modelCatalogs[connection?.id ?? ""]} placeholder={t("common.model")} onChange={model => updateAgentOverride(role.id, { model })} /></div></div> : <div style={styles.inheritsText}>{t("sidebar.noOverride")}</div>}</section>; })}</div></div>}
        {settingsTab === "mcp" && <div style={styles.tabContent}><div style={styles.tabIntro}><div style={styles.tabHeading}>{t("sidebar.mcp")}</div><div style={styles.mutedText}>{t("sidebar.mcpDescription")}</div></div><div style={styles.mcpList}>{editedConfig.runtime.mcp_servers.map((server, index) => <McpEditor key={`${server.builtin ? "builtin" : "custom"}-${index}`} index={index} server={server} onChange={changes => updateMcpServer(index, changes)} onDelete={server.builtin ? undefined : () => deleteMcpServer(index)} disabled={isSaving} />)}</div><button type="button" className="btn btn-secondary" onClick={addMcpServer} disabled={isSaving}>{t("sidebar.addMcp")}</button></div>}
      </div>
      <div style={styles.modalFooter}><button type="button" className="btn btn-secondary" onClick={closeSettings} disabled={isSaving}>{t("common.cancel")}</button><button type="button" className="btn btn-primary" onClick={() => void handleSave()} disabled={isSaving}>{isSaving ? t("common.saving") : t("common.saveChanges")}</button></div>
    </div></div>}
  </>;
};

const styles: Record<string, CSSProperties> = {
  sidebar: { width: "280px", minWidth: "280px", height: "100%", background: "var(--bg-secondary)", borderRight: "1px solid var(--border-color)", display: "flex", flexDirection: "column", minHeight: 0 },
  brand: { height: "64px", padding: "14px 16px", display: "flex", alignItems: "center", gap: "10px", borderBottom: "1px solid var(--border-color)" },
  logo: { width: "34px", height: "34px" },
  brandTitle: { fontFamily: "var(--font-title)", fontWeight: 700, fontSize: "15px" },
  brandSubtitle: { color: "var(--text-muted)", fontSize: "10px", marginTop: "2px" },
  projectSection: { borderBottom: "1px solid var(--border-color)" },
  projectHeader: { width: "100%", display: "flex", justifyContent: "space-between", alignItems: "center", padding: "12px 16px", background: "transparent", border: 0, color: "var(--text-secondary)", textTransform: "uppercase", fontSize: "11px", fontWeight: 700, cursor: "pointer" },
  projectBody: { padding: "0 16px 14px", display: "flex", flexDirection: "column", gap: "8px" },
  workspacePath: { color: "var(--text-primary)", fontFamily: "var(--font-mono)", fontSize: "11px", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  fullButton: { width: "100%" },
  chatToolbar: { padding: "12px 16px 8px", display: "flex", justifyContent: "space-between", alignItems: "center", gap: "8px" },
  sectionLabel: { color: "var(--text-muted)", fontSize: "11px", textTransform: "uppercase", fontWeight: 700 },
  newChatButton: { padding: "6px 10px", fontSize: "12px" },
  chatList: { flex: 1, minHeight: 0, overflowY: "auto", padding: "0 10px 10px", display: "flex", flexDirection: "column", gap: "5px" },
  chatItem: { display: "flex", alignItems: "center", borderRadius: "8px", border: "1px solid transparent", minWidth: 0 },
  chatItemActive: { background: "var(--accent-translucent)", borderColor: "rgba(139, 92, 246, 0.35)" },
  chatSelect: { flex: 1, minWidth: 0, textAlign: "left", padding: "10px", background: "transparent", border: 0, color: "var(--text-primary)", cursor: "pointer", display: "flex", flexDirection: "column", gap: "4px" },
  chatTitle: { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", fontSize: "13px" },
  chatMeta: { color: "var(--text-muted)", fontFamily: "var(--font-mono)", fontSize: "10px", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  chatActions: { display: "flex", alignItems: "center", gap: "3px", paddingRight: "5px" },
  bottomActions: { padding: "12px 14px", borderTop: "1px solid var(--border-color)", display: "flex", alignItems: "center", gap: "8px" },
  emptyText: { color: "var(--text-muted)", textAlign: "center", padding: "20px 12px", fontSize: "12px" },
  overlay: { position: "fixed", inset: 0, zIndex: 40, background: "rgba(2, 6, 23, 0.78)", backdropFilter: "blur(10px)", display: "flex", justifyContent: "center", alignItems: "center", padding: "24px" },
  modal: { width: "min(1120px, 100%)", height: "min(860px, 92vh)", display: "flex", flexDirection: "column", background: "var(--bg-secondary)", border: "1px solid var(--border-color)", borderRadius: "10px", overflow: "hidden", boxShadow: "0 24px 100px rgba(0,0,0,.55)" },
  modalHeader: { display: "flex", justifyContent: "space-between", alignItems: "center", padding: "18px 20px", borderBottom: "1px solid var(--border-color)" },
  eyebrow: { color: "var(--text-muted)", textTransform: "uppercase", fontSize: "10px", fontWeight: 700, letterSpacing: ".08em" },
  modalTitle: { marginTop: "4px", fontFamily: "var(--font-title)", fontSize: "20px" },
  tabs: { display: "flex", gap: "8px", padding: "12px 20px", borderBottom: "1px solid var(--border-color)", overflowX: "auto" },
  modalBody: { flex: 1, minHeight: 0, overflowY: "auto", padding: "20px" },
  modalFooter: { display: "flex", justifyContent: "flex-end", gap: "10px", padding: "14px 20px", borderTop: "1px solid var(--border-color)" },
  tabContent: { display: "flex", flexDirection: "column", gap: "14px" },
  tabIntro: { display: "flex", flexDirection: "column", gap: "5px" },
  tabHeading: { fontFamily: "var(--font-title)", fontSize: "17px", fontWeight: 600 },
  phaseNotice: { padding: "10px 12px", border: "1px solid rgba(59,130,246,.25)", borderRadius: "8px", color: "var(--text-secondary)", background: "rgba(59,130,246,.07)", fontSize: "12px" },
  card: { padding: "14px", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)", display: "flex", flexDirection: "column", gap: "10px" },
  connectionList: { display: "flex", flexDirection: "column", gap: "12px" },
  connectionCard: { padding: "14px", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)", display: "flex", flexDirection: "column", gap: "12px" },
  connectionHeader: { display: "flex", justifyContent: "space-between", alignItems: "flex-start", gap: "12px" },
  connectionTitleBlock: { minWidth: 0 },
  connectionTitle: { color: "var(--text-primary)", fontWeight: 700, fontSize: "14px" },
  connectionMeta: { display: "flex", alignItems: "center", gap: "7px", flexWrap: "wrap", marginTop: "5px" },
  providerBadge: { color: "var(--accent-hover)", fontSize: "11px" },
  idBadge: { color: "var(--text-muted)", fontSize: "10px" },
  inheritBadge: { color: "var(--status-waiting)", border: "1px solid rgba(56,189,248,.25)", padding: "4px 8px", borderRadius: "999px", fontSize: "10px" },
  checkboxLabel: { display: "flex", alignItems: "center", gap: "7px", color: "var(--text-secondary)", fontSize: "12px", whiteSpace: "nowrap" },
  connectionFields: { display: "grid", gridTemplateColumns: "repeat(3, minmax(0, 1fr))", gap: "10px" },
  routeRow: { display: "grid", gridTemplateColumns: "minmax(0, 1fr) minmax(0, 1fr)", gap: "10px" },
  fieldGroup: { display: "flex", flexDirection: "column", gap: "6px", minWidth: 0 },
  fieldHeader: { display: "flex", justifyContent: "space-between", alignItems: "center", gap: "8px" },
  fieldLabel: { color: "var(--text-secondary)", fontSize: "11px", fontWeight: 700 },
  fieldHint: { color: "var(--text-muted)", fontSize: "10px", lineHeight: 1.35 },
  input: { width: "100%", minWidth: 0 },
  textarea: { minHeight: "80px", resize: "vertical", background: "var(--bg-input)", border: "1px solid var(--border-color)", borderRadius: "8px", color: "var(--text-primary)", padding: "10px", fontFamily: "var(--font-mono)", fontSize: "12px" },
  textareaSmall: { minHeight: "64px", resize: "vertical", background: "var(--bg-input)", border: "1px solid var(--border-color)", borderRadius: "8px", color: "var(--text-primary)", padding: "10px", fontFamily: "var(--font-mono)", fontSize: "12px" },
  catalogToolbar: { display: "flex", alignItems: "center", gap: "10px", flexWrap: "wrap" },
  warningPanel: { padding: "9px 11px", borderRadius: "7px", color: "#fcd34d", background: "rgba(245,158,11,.08)", border: "1px solid rgba(245,158,11,.25)", fontSize: "11px" },
  errorPanel: { padding: "9px 11px", borderRadius: "7px", color: "#fecaca", background: "rgba(239,68,68,.09)", border: "1px solid rgba(239,68,68,.25)", fontSize: "12px" },
  inlineActions: { display: "flex", gap: "8px", flexWrap: "wrap" },
  credentialStatus: { color: "var(--text-muted)", fontSize: "10px" },
  oauthPanel: { display: "flex", flexDirection: "column", gap: "9px", padding: "12px", border: "1px solid var(--border-color)", borderRadius: "8px", background: "rgba(0,0,0,.12)" },
  oauthStatus: { display: "flex", alignItems: "center", gap: "8px", color: "var(--text-secondary)", fontSize: "12px" },
  connectionFooter: { display: "flex", alignItems: "center", gap: "10px", flexWrap: "wrap" },
  agentList: { display: "flex", flexDirection: "column", gap: "9px" },
  agentCard: { padding: "12px", border: "1px solid var(--border-color)", borderRadius: "8px", background: "var(--bg-card)", display: "flex", flexDirection: "column", gap: "10px" },
  profileCardHeader: { display: "flex", justifyContent: "space-between", alignItems: "center", gap: "10px" },
  inheritsText: { color: "var(--text-muted)", fontSize: "12px", padding: "7px 0" },
  mcpList: { display: "flex", flexDirection: "column", gap: "12px" },
  mcpCard: { padding: "14px", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)", display: "flex", flexDirection: "column", gap: "12px" },
  mcpFields: { display: "flex", flexDirection: "column", gap: "11px" },
  mcpOptions: { display: "grid", gridTemplateColumns: "1fr 1fr", gap: "10px" },
  builtinDetails: { display: "flex", flexDirection: "column", gap: "4px", color: "var(--text-muted)", fontSize: "11px" },
  keyValueRow: { display: "grid", gridTemplateColumns: "minmax(100px, .8fr) minmax(140px, 1.2fr) auto auto", alignItems: "center", gap: "8px" },
  emptyPanel: { padding: "18px", border: "1px dashed var(--border-color)", borderRadius: "8px", color: "var(--text-muted)", textAlign: "center" },
  mutedText: { color: "var(--text-muted)", fontSize: "12px", lineHeight: 1.45 },
};
