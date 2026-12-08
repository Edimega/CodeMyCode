import { useEffect, useRef, useState } from "react";
import type { CSSProperties } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { Sidebar } from "./components/Sidebar";
import { AgentTracker } from "./components/AgentTracker";
import { ChatWindow } from "./components/ChatWindow";
import { useI18n } from "./i18n/I18nContext";
import { translateMessage, type MessageKey } from "./i18n/messages";
import {
  createChat,
  deleteChat,
  deleteChatToolPermissionRule,
  deleteDurableMemory,
  deleteProjectSkill,
  discoverConnectionModels,
  forkChatAtTurn,
  getAgentActivations,
  getChatRuntimeSettings,
  getChatState,
  getChatToolPermissionRules,
  getChats,
  getDurableMemories,
  getToolCalls,
  invalidateProjectSelection,
  listProjectSkills,
  listTurnCheckpointFileChanges,
  listenAgentEngineEvent,
  loadConfig,
  logoutCodex,
  renameChat,
  resolveToolApproval,
  restoreChatTurn,
  restoreCheckpointFile,
  rewindChatBeforeTurn,
  saveConfig,
  saveDurableMemory,
  saveProjectSkill,
  commitProjectSelection,
  selectProject,
  sendUserMessage,
  startCodexOAuthLogin,
  stopAgents,
  updateChatRuntimeSettings,
} from "./ipc/client";
import {
  type AgentActivation,
  type AgentState,
  type ChatBranch,
  type ChatMessage,
  type ChatRuntimeSettings,
  type ChatRuntimeSettingsPatch,
  type ChatSession,
  type ChatState,
  type ChatTurn,
  type CheckpointFileChange,
  type DurableMemory,
  type EngineEvent,
  type HistoryMode,
  type LlmConfig,
  type ModelCatalog,
  type ProjectSkill,
  type RunIdentity,
  type TokenMetrics,
  type TokenStats,
  type ToolApprovalRequest,
  type ToolCallRecord,
  type ToolPermissionRule,
  CODEMYCODE_SECRET_PLACEHOLDER,
  createDefaultChatRuntimeSettings,
  createDefaultLlmConfig,
  cloneLlmConfig,
  redactConfigForUi,
} from "./ipc/contracts";

const emptyTokenStats = (): TokenStats => ({
  calls: 0,
  prompt_tokens: 0,
  completion_tokens: 0,
  total_tokens: 0,
  caveman_calls: 0,
  caveman_completion_tokens: 0,
  estimated_saved_tokens: 0,
});

const addTokenMetrics = (stats: TokenStats, metrics: TokenMetrics): TokenStats => ({
  calls: stats.calls + 1,
  prompt_tokens: stats.prompt_tokens + metrics.prompt_tokens,
  completion_tokens: stats.completion_tokens + metrics.completion_tokens,
  total_tokens: stats.total_tokens + metrics.total_tokens,
  caveman_calls: stats.caveman_calls + (metrics.caveman_mode ? 1 : 0),
  caveman_completion_tokens: stats.caveman_completion_tokens + (metrics.caveman_mode ? metrics.completion_tokens : 0),
  estimated_saved_tokens: stats.estimated_saved_tokens + metrics.estimated_saved_tokens,
});

const errorMessage = (error: unknown): string => {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  if (typeof error === "object" && error !== null && "message" in error) {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string") return message;
  }
  try {
    return JSON.stringify(error) ?? String(error);
  } catch {
    return String(error);
  }
};

const errorCode = (error: unknown): string | null => {
  if (typeof error !== "object" || error === null || !("code" in error)) return null;
  const code = (error as { code?: unknown }).code;
  return typeof code === "string" ? code : null;
};

const isRevisionConflict = (error: unknown): boolean =>
  errorCode(error) === "revision_conflict" || errorCode(error) === "config_revision_conflict";

const isProjectSwitchError = (error: unknown): boolean =>
  errorCode(error) === "stale_project_generation" || errorCode(error) === "project_switch_in_progress";

const CHECKPOINT_STATUS_KEYS: Record<CheckpointFileChange["status"], MessageKey> = {
  created: "checkpoint.statusCreated",
  deleted: "checkpoint.statusDeleted",
  modified: "checkpoint.statusModified",
  unchanged: "checkpoint.statusUnchanged",
};

const permissionLabelKey = (value: string): MessageKey | null => {
  const normalized = value.toLowerCase();
  if (normalized === "allow") return "knowledge.permissionAllow";
  if (normalized === "deny") return "knowledge.permissionDeny";
  if (normalized === "ask") return "knowledge.permissionAsk";
  if (normalized === "exact") return "knowledge.scopeExact";
  if (normalized === "path_prefix") return "knowledge.scopePathPrefix";
  return null;
};

const displayAgentId = (agentId: string): string => agentId.replace(/[-_]/g, " ");

interface SettingsOperation {
  projectGeneration: number;
  chatId: string;
  version: number;
  settings: ChatRuntimeSettings;
  promise: Promise<void>;
  resolve: () => void;
  reject: (error: unknown) => void;
}

interface ChatSettingsQueue {
  projectGeneration: number;
  chatId: string;
  persisted: ChatRuntimeSettings;
  optimistic: ChatRuntimeSettings;
  operations: SettingsOperation[];
  nextVersion: number;
  running: boolean;
  failed: boolean;
}

const mergeChatRuntimeSettings = (
  current: ChatRuntimeSettings,
  patch: ChatRuntimeSettingsPatch,
): ChatRuntimeSettings => ({
  ...current,
  route: { ...current.route, ...(patch.route ?? {}) },
  policy: { ...current.policy, ...(patch.policy ?? {}) },
  language: patch.language ?? current.language,
  revision: current.revision,
});

const discoveryConnectionFingerprint = (connection: LlmConfig["runtime"]["connections"][number]): string => JSON.stringify({
  id: connection.id,
  provider: connection.provider,
  enabled: connection.enabled,
  base_url: connection.base_url,
  default_model: connection.default_model,
  discovery_mode: connection.discovery_mode,
  manual_models: connection.manual_models,
  credential_present: Boolean(connection.api_key),
});

interface DiscoveryIdentity {
  projectGeneration: number;
  configRevision: number;
  connectionId: string;
  fingerprint: string;
}

interface DiscoveryRequest {
  identity: DiscoveryIdentity;
  promise: Promise<void>;
}

const discoveryKey = (projectGeneration: number, connectionId: string): string =>
  `${projectGeneration}:${connectionId}`;

const sameDiscoveryIdentity = (left: DiscoveryIdentity | undefined, right: DiscoveryIdentity): boolean => Boolean(
  left
  && left.projectGeneration === right.projectGeneration
  && left.configRevision === right.configRevision
  && left.connectionId === right.connectionId
  && left.fingerprint === right.fingerprint,
);

interface RuntimeSettingsEntry {
  projectGeneration: number;
  settings: ChatRuntimeSettings;
}

interface ChatIntent {
  projectGeneration: number;
  epoch: number;
  chatId: string;
}

const settingsQueueKey = (projectGeneration: number, chatId: string): string =>
  `${projectGeneration}:${chatId}`;

const sameRunIdentity = (left: RunIdentity | undefined, right: RunIdentity): boolean => Boolean(
  left
  && left.project_generation === right.project_generation
  && left.chat_id === right.chat_id
  && left.run_id === right.run_id,
);

const App = () => {
  const { t, setLanguage, isLoading: isI18nLoading } = useI18n();
  const [workspacePath, setWorkspacePath] = useState("");
  const [chats, setChats] = useState<ChatSession[]>([]);
  const [activeChatId, setActiveChatId] = useState<string | null>(null);
  const [activeBranchId, setActiveBranchId] = useState<string | null>(null);
  const [activeTurnId, setActiveTurnId] = useState<number | null>(null);
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [branches, setBranches] = useState<ChatBranch[]>([]);
  const [turns, setTurns] = useState<ChatTurn[]>([]);
  const [runtimeSettings, setRuntimeSettings] = useState<ChatRuntimeSettings | null>(null);
  const [processingRunsByChat, setProcessingRunsByChat] = useState<Record<string, RunIdentity>>({});
  const [historyMode, setHistoryMode] = useState<HistoryMode>("replace");
  const [agentStates, setAgentStates] = useState<AgentState[]>([]);
  const [logs, setLogs] = useState<string[]>([]);
  const [toolCalls, setToolCalls] = useState<ToolCallRecord[]>([]);
  const [tokenStats, setTokenStats] = useState<TokenStats>(emptyTokenStats);
  const [chatAgentStates, setChatAgentStates] = useState<Record<string, AgentState[]>>({});
  const [chatLogs, setChatLogs] = useState<Record<string, string[]>>({});
  const [chatToolCalls, setChatToolCalls] = useState<Record<string, ToolCallRecord[]>>({});
  const [chatTokenStats, setChatTokenStats] = useState<Record<string, TokenStats>>({});
  const [config, setConfig] = useState<LlmConfig>(createDefaultLlmConfig);
  const [isCodexLoginBusy, setIsCodexLoginBusy] = useState(false);
  const [modelCatalogs, setModelCatalogs] = useState<Record<string, ModelCatalog>>({});
  const [catalogLoading, setCatalogLoading] = useState<Record<string, boolean>>({});
  const [catalogErrors, setCatalogErrors] = useState<Record<string, string | null>>({});
  const [catalogStale, setCatalogStale] = useState<Record<string, boolean>>({});
  const [settingsBusyByChat, setSettingsBusyByChat] = useState<Record<string, boolean>>({});
  const [settingsErrorsByChat, setSettingsErrorsByChat] = useState<Record<string, string | null>>({});
  const [pendingToolApprovals, setPendingToolApprovals] = useState<Record<string, ToolApprovalRequest>>({});
  const [activeApprovalId, setActiveApprovalId] = useState<string | null>(null);
  const [approvalBusy, setApprovalBusy] = useState(false);
  const [rememberToolDecision, setRememberToolDecision] = useState(false);
  const [rememberToolScope, setRememberToolScope] = useState<"exact" | "path_prefix">("exact");
  const [showKnowledge, setShowKnowledge] = useState(false);
  const [knowledgeTab, setKnowledgeTab] = useState<"memory" | "skills" | "permissions">("memory");
  const [memories, setMemories] = useState<DurableMemory[]>([]);
  const [skills, setSkills] = useState<ProjectSkill[]>([]);
  const [permissionRules, setPermissionRules] = useState<ToolPermissionRule[]>([]);
  const [memoryDraft, setMemoryDraft] = useState<DurableMemory>({ agent_id: "ceo", key: "", observation: "", timestamp: "" });
  const [skillDraft, setSkillDraft] = useState<ProjectSkill>({ name: "", content: "", updated_at: "" });
  const [knowledgeBusy, setKnowledgeBusy] = useState(false);
  const [showCheckpointFiles, setShowCheckpointFiles] = useState(false);
  const [checkpointTurnId, setCheckpointTurnId] = useState<number | null>(null);
  const [checkpointFiles, setCheckpointFiles] = useState<CheckpointFileChange[]>([]);
  const [checkpointFilter, setCheckpointFilter] = useState("");
  const [checkpointRestoreTarget, setCheckpointRestoreTarget] = useState<"before" | "after">("before");
  const [checkpointBusy, setCheckpointBusy] = useState(false);
  const activeChatIdRef = useRef<string | null>(null);
  const workspacePathRef = useRef("");
  const projectGenerationRef = useRef<number | null>(null);
  const projectSelectionEpochRef = useRef(0);
  const chatSelectionEpochRef = useRef(0);
  const explicitWorkspaceRequestEpochRef = useRef<number | null>(null);
  const chatIntentRef = useRef<ChatIntent | null>(null);
  const projectSelectionQueueRef = useRef<Promise<void>>(Promise.resolve());
  const configRevisionRef = useRef(0);
  const canonicalConfigRef = useRef<LlmConfig>(createDefaultLlmConfig());
  const runtimeSettingsRef = useRef<ChatRuntimeSettings | null>(null);
  const chatRuntimeSettingsRef = useRef<Map<string, RuntimeSettingsEntry>>(new Map());
  const settingsQueuesRef = useRef<Map<string, ChatSettingsQueue>>(new Map());
  const discoveryInFlightRef = useRef<Map<string, DiscoveryRequest>>(new Map());
  const discoveryLatestRef = useRef<Map<string, DiscoveryIdentity>>(new Map());
  const oauthOperationIdRef = useRef(0);
  const oauthBusyOperationRef = useRef<number | null>(null);
  const knowledgeLoadEpochRef = useRef(0);
  const processingRunsRef = useRef<Record<string, RunIdentity>>({});
  const bootstrapConfigPromiseRef = useRef<Promise<LlmConfig> | null>(null);
  const bootstrapResultEpochRef = useRef<number | null>(null);

  const processingChatIds = Object.keys(processingRunsByChat);

  const isProjectGenerationActive = (projectGeneration: number): boolean =>
    projectGenerationRef.current === projectGeneration;

  const isCurrentProjectWorkspace = (projectGeneration: number, expectedWorkspacePath: string): boolean =>
    isProjectGenerationActive(projectGeneration) && workspacePathRef.current === expectedWorkspacePath;

  const isCurrentChatOperation = (
    projectGeneration: number,
    chatId: string,
    selectionEpoch: number,
    expectedWorkspacePath?: string,
  ): boolean =>
    isProjectGenerationActive(projectGeneration)
    && (expectedWorkspacePath === undefined || workspacePathRef.current === expectedWorkspacePath)
    && activeChatIdRef.current === chatId
    && chatSelectionEpochRef.current === selectionEpoch
    && chatIntentRef.current?.projectGeneration === projectGeneration
    && chatIntentRef.current?.epoch === selectionEpoch
    && chatIntentRef.current?.chatId === chatId;

  const isCurrentChatIntent = (intent: ChatIntent): boolean =>
    isProjectGenerationActive(intent.projectGeneration)
    && chatSelectionEpochRef.current === intent.epoch
    && chatIntentRef.current?.projectGeneration === intent.projectGeneration
    && chatIntentRef.current?.epoch === intent.epoch
    && chatIntentRef.current?.chatId === intent.chatId;

  const currentProjectGeneration = (): number | null => projectGenerationRef.current;

  const sameProjectContext = (dispatchedGeneration: number | null): boolean =>
    dispatchedGeneration === currentProjectGeneration();

  const activeProjectForEffects = (dispatchedGeneration: number | null): boolean =>
    dispatchedGeneration !== null && isProjectGenerationActive(dispatchedGeneration);

  const rejectSettingsQueues = (message: string): void => {
    const error = new Error(message);
    settingsQueuesRef.current.forEach(queue => {
      queue.operations.splice(0).forEach(operation => operation.reject(error));
      queue.failed = true;
    });
    settingsQueuesRef.current.clear();
  };

  const clearProjectScopedState = (): void => {
    chatSelectionEpochRef.current += 1;
    chatIntentRef.current = null;
    knowledgeLoadEpochRef.current += 1;
    rejectSettingsQueues("The project changed while chat settings were being saved.");
    invalidateProjectSelection();
    projectGenerationRef.current = null;
    activeChatIdRef.current = null;
    workspacePathRef.current = "";
    processingRunsRef.current = {};
    setProcessingRunsByChat({});
    runtimeSettingsRef.current = null;
    chatRuntimeSettingsRef.current.clear();
    settingsQueuesRef.current.clear();
    discoveryInFlightRef.current.clear();
    discoveryLatestRef.current.clear();

    setActiveChatId(null);
    setWorkspacePath("");
    setChats([]);
    setActiveBranchId(null);
    setActiveTurnId(null);
    setMessages([]);
    setBranches([]);
    setTurns([]);
    setRuntimeSettings(null);
    setHistoryMode("replace");
    setAgentStates([]);
    setLogs([]);
    setToolCalls([]);
    setTokenStats(emptyTokenStats());
    setChatAgentStates({});
    setChatLogs({});
    setChatToolCalls({});
    setChatTokenStats({});
    setModelCatalogs({});
    setCatalogLoading({});
    setCatalogErrors({});
    setCatalogStale({});
    setSettingsBusyByChat({});
    setSettingsErrorsByChat({});
    setPendingToolApprovals({});
    setActiveApprovalId(null);
    setApprovalBusy(false);
    setRememberToolDecision(false);
    setRememberToolScope("exact");
    setMemories([]);
    setSkills([]);
    setPermissionRules([]);
    setMemoryDraft({ agent_id: "ceo", key: "", observation: "", timestamp: "" });
    setSkillDraft({ name: "", content: "", updated_at: "" });
    setKnowledgeBusy(false);
    setShowKnowledge(false);
    setShowCheckpointFiles(false);
    setCheckpointTurnId(null);
    setCheckpointFiles([]);
    setCheckpointFilter("");
    setCheckpointRestoreTarget("before");
    setCheckpointBusy(false);
  };

  const resetChatScopedStateForIntent = (): void => {
    knowledgeLoadEpochRef.current += 1;
    setPermissionRules([]);
    setShowKnowledge(false);
    setKnowledgeBusy(false);
    setShowCheckpointFiles(false);
    setCheckpointTurnId(null);
    setCheckpointFiles([]);
    setCheckpointFilter("");
    setCheckpointRestoreTarget("before");
    setCheckpointBusy(false);
    setActiveApprovalId(null);
    setApprovalBusy(false);
    setRememberToolDecision(false);
    setRememberToolScope("exact");
  };

  const reconcileDiscoveryStateForConfigChange = (previous: LlmConfig, candidate: LlmConfig): void => {
    const projectGeneration = currentProjectGeneration();
    if (projectGeneration === null) return;

    const previousConnections = new Map(previous.runtime.connections.map(connection => [connection.id, discoveryConnectionFingerprint(connection)]));
    const currentConnections = new Map(candidate.runtime.connections.map(connection => [connection.id, connection]));
    const changedConnectionIds = new Set<string>();
    new Set([...previousConnections.keys(), ...currentConnections.keys()]).forEach(id => {
      const current = currentConnections.get(id);
      if (!current || discoveryConnectionFingerprint(current) !== previousConnections.get(id)) changedConnectionIds.add(id);
    });

    for (const [key, identity] of discoveryLatestRef.current) {
      if (identity.projectGeneration !== projectGeneration) continue;
      const current = currentConnections.get(identity.connectionId);
      if (!current || changedConnectionIds.has(identity.connectionId)) discoveryLatestRef.current.delete(key);
    }

    const validConnectionIds = new Set(currentConnections.keys());
    setModelCatalogs(previousCatalogs => Object.fromEntries(
      Object.entries(previousCatalogs).filter(([id]) => validConnectionIds.has(id) && !changedConnectionIds.has(id)),
    ));
    setCatalogLoading(previousLoading => Object.fromEntries(
      Object.entries(previousLoading).filter(([id]) => validConnectionIds.has(id) && !changedConnectionIds.has(id)),
    ));
    setCatalogErrors(previousErrors => Object.fromEntries(
      Object.entries(previousErrors).filter(([id]) => validConnectionIds.has(id) && !changedConnectionIds.has(id)),
    ));
    setCatalogStale(previousStale => {
      const next = Object.fromEntries(
        Object.entries(previousStale).filter(([id]) => validConnectionIds.has(id) && !changedConnectionIds.has(id)),
      );
      candidate.runtime.connections.forEach(connection => {
        if (changedConnectionIds.has(connection.id)) next[connection.id] = true;
      });
      return next;
    });
  };

  const invalidateDiscoveryConnections = (connectionIds: Iterable<string>): void => {
    const ids = new Set(connectionIds);
    const projectGeneration = currentProjectGeneration();
    if (projectGeneration === null || ids.size === 0) return;

    for (const [key, identity] of discoveryLatestRef.current) {
      if (identity.projectGeneration === projectGeneration && ids.has(identity.connectionId)) discoveryLatestRef.current.delete(key);
    }
    for (const [key, request] of discoveryInFlightRef.current) {
      if (request.identity.projectGeneration === projectGeneration && ids.has(request.identity.connectionId)) discoveryInFlightRef.current.delete(key);
    }

    const validConnectionIds = new Set(canonicalConfigRef.current.runtime.connections.map(connection => connection.id));
    setModelCatalogs(previous => Object.fromEntries(Object.entries(previous).filter(([id]) => !ids.has(id))));
    setCatalogLoading(previous => Object.fromEntries(Object.entries(previous).filter(([id]) => !ids.has(id))));
    setCatalogErrors(previous => Object.fromEntries(Object.entries(previous).filter(([id]) => !ids.has(id))));
    setCatalogStale(previous => {
      const next = { ...previous };
      ids.forEach(id => {
        if (validConnectionIds.has(id)) next[id] = true;
        else delete next[id];
      });
      return next;
    });
  };

  const acceptConfigSnapshot = (candidate: LlmConfig): boolean => {
    if (candidate.config_revision < configRevisionRef.current) return false;
    const previous = canonicalConfigRef.current;
    configRevisionRef.current = candidate.config_revision;
    canonicalConfigRef.current = candidate;
    reconcileDiscoveryStateForConfigChange(previous, candidate);
    setConfig(candidate);
    setLanguage(candidate.ui_language);
    return true;
  };

  const reconcileGlobalConfig = async (candidate?: LlmConfig): Promise<LlmConfig> => {
    if (candidate && acceptConfigSnapshot(redactConfigForUi(candidate))) return canonicalConfigRef.current;
    try {
      const loaded = redactConfigForUi(await loadConfig());
      if (acceptConfigSnapshot(loaded)) return canonicalConfigRef.current;
    } catch {
      // The caller decides whether an unavailable reconciliation is user-visible.
    }
    return canonicalConfigRef.current;
  };

  const activeChatProcessing = activeChatId ? processingChatIds.includes(activeChatId) : false;
  const settingsBusy = activeChatId ? Boolean(settingsBusyByChat[activeChatId]) : false;
  const settingsError = activeChatId ? settingsErrorsByChat[activeChatId] ?? null : null;

  const addProcessingRun = (identity: RunIdentity) => {
    processingRunsRef.current = { ...processingRunsRef.current, [identity.chat_id]: identity };
    setProcessingRunsByChat(previous => ({ ...previous, [identity.chat_id]: identity }));
  };

  const removeProcessingRun = (identity: RunIdentity) => {
    if (!sameRunIdentity(processingRunsRef.current[identity.chat_id], identity)) return;
    const next = { ...processingRunsRef.current };
    delete next[identity.chat_id];
    processingRunsRef.current = next;
    setProcessingRunsByChat(previous => {
      if (!sameRunIdentity(previous[identity.chat_id], identity)) return previous;
      const updated = { ...previous };
      delete updated[identity.chat_id];
      return updated;
    });
  };

  const appendChatLog = (chatId: string, line: string, projectGeneration = projectGenerationRef.current) => {
    if (projectGeneration === null || !isProjectGenerationActive(projectGeneration)) return;
    setChatLogs(previous => ({ ...previous, [chatId]: [...(previous[chatId] ?? []), line] }));
    if (activeChatIdRef.current === chatId) setLogs(previous => [...previous, line]);
  };

  const applyRuntimeSettings = (settings: ChatRuntimeSettings, projectGeneration = projectGenerationRef.current) => {
    if (projectGeneration === null || !isProjectGenerationActive(projectGeneration)) return;
    chatRuntimeSettingsRef.current.set(settings.chat_id, { projectGeneration, settings });
    runtimeSettingsRef.current = settings;
    if (activeChatIdRef.current === settings.chat_id) setRuntimeSettings(settings);
    setChats(previous => previous.map(chat => chat.id === settings.chat_id ? { ...chat, runtime_settings: settings } : chat));
  };

  const applyChatState = (state: ChatState, projectGeneration: number): boolean => {
    if (!isProjectGenerationActive(projectGeneration)) return false;
    const backendSettings = state.runtime_settings ?? createDefaultChatRuntimeSettings(state.chat_id);
    const queuedSettings = settingsQueuesRef.current.get(settingsQueueKey(projectGeneration, state.chat_id));
    const settings = queuedSettings && (queuedSettings.running || queuedSettings.operations.length > 0 || queuedSettings.failed)
      ? queuedSettings.optimistic
      : backendSettings;
    chatRuntimeSettingsRef.current.set(state.chat_id, { projectGeneration, settings });
    activeChatIdRef.current = state.chat_id;
    runtimeSettingsRef.current = settings;
    setActiveChatId(state.chat_id);
    setActiveBranchId(state.active_branch_id ?? null);
    setActiveTurnId(state.active_turn_id ?? null);
    setBranches(state.branches);
    setTurns(state.turns);
    setMessages(state.messages);
    setRuntimeSettings(settings);
    return true;
  };

  useEffect(() => {
    activeChatIdRef.current = activeChatId;
  }, [activeChatId]);

  const openWorkspacePath = async (
    path: string,
    restored = false,
    requestedEpoch?: number,
  ) => {
    const selectionEpoch = requestedEpoch ?? projectSelectionEpochRef.current + 1;
    if (requestedEpoch === undefined) projectSelectionEpochRef.current = selectionEpoch;
    const runSelection = async () => {
      if (selectionEpoch !== projectSelectionEpochRef.current) return;
      let selection;
      try {
        selection = await selectProject(path);
      } catch (error) {
        if (selectionEpoch !== projectSelectionEpochRef.current) return;
        try {
          const reconciled = redactConfigForUi(await loadConfig());
          if (selectionEpoch === projectSelectionEpochRef.current) acceptConfigSnapshot(reconciled);
        } catch {
          // Preserve the original selection error; recovery is best effort.
        }
        throw error;
      }

      // The host has committed this selection. Fence the old project before applying the
      // snapshot so a stale config revision can never leave the renderer on A while the host is B.
      clearProjectScopedState();
      commitProjectSelection(selection.project_generation);
      projectGenerationRef.current = selection.project_generation;
      const chatSessions = selection.chats;
      const selectedConfig = redactConfigForUi(selection.config);
      if (
        selectedConfig.config_revision === selection.config_revision
        && selectedConfig.config_revision >= configRevisionRef.current
      ) {
        acceptConfigSnapshot(selectedConfig);
      } else {
        try {
          const reconciled = redactConfigForUi(await loadConfig());
          if (isProjectGenerationActive(selection.project_generation)) acceptConfigSnapshot(reconciled);
        } catch (error) {
          if (isProjectGenerationActive(selection.project_generation)) {
            setLogs([t("app.failedLoadConfig", { error: errorMessage(error) })]);
          }
        }
      }
      if (!isProjectGenerationActive(selection.project_generation)) return;
      workspacePathRef.current = selection.path;
      setWorkspacePath(selection.path);
      setChats(chatSessions);
      setLogs([restored ? t("app.workspaceRestored", { path: selection.path }) : t("app.workspaceOpened", { path: selection.path })]);
      if (chatSessions.length > 0) {
        await handleSelectChat(chatSessions[0].id, false, selection.project_generation);
      } else {
        setActiveChatId(null);
        activeChatIdRef.current = null;
        setMessages([]);
      }
    };

    // The host rejects overlapping switches while the first target is being prepared. Queue
    // local requests and re-check the intent before dispatch; every successful host response
    // still commits its canonical selection before the newer queued intent continues.
    const queued = projectSelectionQueueRef.current.then(runSelection, runSelection);
    projectSelectionQueueRef.current = queued.catch(() => undefined);
    return queued;
  };

  useEffect(() => {
    if (isI18nLoading) return;
    let disposed = false;
    const bootstrapEpoch = projectSelectionEpochRef.current;
    const configPromise = bootstrapConfigPromiseRef.current ?? (bootstrapConfigPromiseRef.current = loadConfig()
      .then(loaded => redactConfigForUi(loaded)));
    void configPromise.then(async loaded => {
      if (
        disposed
        || projectSelectionEpochRef.current !== bootstrapEpoch
        || explicitWorkspaceRequestEpochRef.current !== null
        || bootstrapResultEpochRef.current === bootstrapEpoch
      ) return;
      bootstrapResultEpochRef.current = bootstrapEpoch;
      acceptConfigSnapshot(loaded);
      if (!loaded.last_workspace_path) return;
      const autoEpoch = projectSelectionEpochRef.current + 1;
      projectSelectionEpochRef.current = autoEpoch;
      try {
        await openWorkspacePath(loaded.last_workspace_path, true, autoEpoch);
      } catch (error) {
        if (!disposed && projectSelectionEpochRef.current === autoEpoch) {
          setLogs([t("app.failedReopenWorkspace", { error: errorMessage(error) })]);
        }
      }
    }).catch(error => {
      if (!disposed && projectSelectionEpochRef.current === bootstrapEpoch) {
        setLogs([t("app.failedLoadConfig", { error: errorMessage(error) })]);
      }
    });
    return () => { disposed = true; };
  }, [isI18nLoading]);

  useEffect(() => {
    if (isI18nLoading) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    const setup = async () => {
      try {
        const cleanup = await listenAgentEngineEvent((payload: EngineEvent) => {
          const chatId = payload.chat_id;
          if (!isProjectGenerationActive(payload.project_generation)) return;
          const processing = processingRunsRef.current[chatId];
          if (!processing || !sameRunIdentity(processing, {
            project_generation: payload.project_generation,
            chat_id: chatId,
            run_id: payload.run_id,
          })) return;
          setChatAgentStates(previous => ({ ...previous, [chatId]: payload.active_agents }));
          setChatLogs(previous => ({ ...previous, [chatId]: [...(previous[chatId] ?? []), payload.current_log] }));
          if (chatId === activeChatIdRef.current) {
            setAgentStates(payload.active_agents);
            setLogs(previous => [...previous, payload.current_log]);
          }
          const approval = payload.pending_tool_approval;
          if (approval) {
            setPendingToolApprovals(previous => ({ ...previous, [approval.approval_id]: approval }));
            setActiveApprovalId(previous => previous ?? approval.approval_id);
          }
          if (payload.token_metrics) {
            const metrics = payload.token_metrics;
            setChatTokenStats(previous => ({
              ...previous,
              [chatId]: addTokenMetrics(previous[chatId] ?? emptyTokenStats(), metrics),
            }));
            if (chatId === activeChatIdRef.current) setTokenStats(previous => addTokenMetrics(previous, metrics));
          }
        });
        if (disposed) cleanup();
        else unlisten = cleanup;
      } catch (error) {
        if (!disposed) setLogs(previous => [...previous, t("app.failedListenEvents", { error: errorMessage(error) })]);
      }
    };
    void setup();
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [isI18nLoading]);

  const handleSelectWorkspace = async () => {
    const requestEpoch = projectSelectionEpochRef.current + 1;
    projectSelectionEpochRef.current = requestEpoch;
    explicitWorkspaceRequestEpochRef.current = requestEpoch;
    const selected = await open({
      directory: true,
      multiple: false,
      title: t("app.workspaceSelectTitle"),
      ...(workspacePath ? { defaultPath: workspacePath } : {}),
    });
    const path = Array.isArray(selected) ? selected[0] : selected;
    if (!path) return;
    try {
      await openWorkspacePath(path, false, requestEpoch);
    } catch (error) {
      if (projectSelectionEpochRef.current === requestEpoch) {
        window.alert(t("app.failedOpenWorkspace", { error: errorMessage(error) }));
      }
    }
  };

  const handleNewChat = async () => {
    if (!workspacePath) {
      await handleSelectWorkspace();
      return;
    }
    const projectGeneration = currentProjectGeneration();
    if (projectGeneration === null) return;
    const selectionEpoch = chatSelectionEpochRef.current;
    const id = `chat_${Date.now()}`;
    try {
      await createChat(id, t("app.newChatTitle", { count: chats.length + 1 }), projectGeneration);
      if (!isProjectGenerationActive(projectGeneration)) return;
      const updated = await getChats();
      if (!isProjectGenerationActive(projectGeneration)) return;
      setChats(updated);
      if (chatSelectionEpochRef.current !== selectionEpoch) return;
      await handleSelectChat(id, true, projectGeneration);
    } catch (error) {
      if (isProjectGenerationActive(projectGeneration)) {
        window.alert(t("app.failedCreateChat", { error: errorMessage(error) }));
      }
    }
  };

  const handleRenameChat = async (id: string, currentTitle: string) => {
    const nextTitle = window.prompt(t("sidebar.renameChat"), currentTitle)?.trim();
    if (!nextTitle || nextTitle === currentTitle) return;
    const projectGeneration = currentProjectGeneration();
    if (projectGeneration === null) return;
    try {
      await renameChat(id, nextTitle, projectGeneration);
      if (!isProjectGenerationActive(projectGeneration)) return;
      const updated = await getChats();
      if (!isProjectGenerationActive(projectGeneration)) return;
      setChats(updated);
    } catch (error) {
      if (isProjectGenerationActive(projectGeneration)) {
        window.alert(t("app.failedRenameChat", { error: errorMessage(error) }));
      }
    }
  };

  const handleDeleteChat = async (id: string) => {
    if (!window.confirm(t("confirm.deleteChat"))) return;
    const projectGeneration = currentProjectGeneration();
    if (projectGeneration === null) return;
    const selectionEpoch = chatSelectionEpochRef.current;
    try {
      await deleteChat(id, projectGeneration);
      if (!isProjectGenerationActive(projectGeneration)) return;
      const updated = await getChats();
      if (!isProjectGenerationActive(projectGeneration)) return;
      setChats(updated);
      const processing = processingRunsRef.current[id];
      if (processing) removeProcessingRun(processing);
      setChatAgentStates(previous => { const next = { ...previous }; delete next[id]; return next; });
      setChatLogs(previous => { const next = { ...previous }; delete next[id]; return next; });
      setChatToolCalls(previous => { const next = { ...previous }; delete next[id]; return next; });
      setChatTokenStats(previous => { const next = { ...previous }; delete next[id]; return next; });
      setPendingToolApprovals(previous => Object.fromEntries(Object.entries(previous).filter(([, approval]) =>
        approval.chat_id !== id || approval.project_generation !== projectGeneration)));
      if (activeChatIdRef.current === id && chatSelectionEpochRef.current === selectionEpoch) {
        if (updated.length > 0) await handleSelectChat(updated[0].id, true, projectGeneration);
        else {
          activeChatIdRef.current = null;
          runtimeSettingsRef.current = null;
          setActiveChatId(null);
          setRuntimeSettings(null);
          setActiveBranchId(null);
          setActiveTurnId(null);
          setMessages([]);
          setBranches([]);
          setTurns([]);
          setAgentStates([]);
          setToolCalls([]);
          setTokenStats(emptyTokenStats());
          setLogs([t("app.allChatsDeleted")]);
        }
      }
    } catch (error) {
      if (isProjectGenerationActive(projectGeneration)) {
        window.alert(t("app.failedDeleteChat", { error: errorMessage(error) }));
      }
    }
  };

  const handleSelectChat = async (
    id: string,
    useCachedProgress = true,
    expectedProjectGeneration?: number,
  ) => {
    const projectGeneration = expectedProjectGeneration ?? currentProjectGeneration();
    if (projectGeneration === null) return;
    const intent: ChatIntent = {
      projectGeneration,
      epoch: chatSelectionEpochRef.current + 1,
      chatId: id,
    };
    chatSelectionEpochRef.current = intent.epoch;
    chatIntentRef.current = intent;
    activeChatIdRef.current = null;
    runtimeSettingsRef.current = null;
    setActiveChatId(null);
    setActiveBranchId(null);
    setActiveTurnId(null);
    setMessages([]);
    setBranches([]);
    setTurns([]);
    setRuntimeSettings(null);
    setAgentStates([]);
    setLogs([]);
    setToolCalls([]);
    setTokenStats(emptyTokenStats());
    resetChatScopedStateForIntent();
    try {
      const [state, activations, persistedToolCalls] = await Promise.all([
        getChatState(id),
        getAgentActivations(id),
        getToolCalls(id),
      ]);
      if (!isCurrentChatIntent(intent)) return;
      const counts: Record<string, {
        count: number;
        status: string;
        activatedBy?: string;
        depth: number;
        activationOrder: number;
      }> = {};
      activations.forEach((activation: AgentActivation, index) => {
        const agentId = activation.agent_id;
        const existing = counts[agentId];
        if (!existing) {
          counts[agentId] = {
            count: 0,
            status: "done",
            depth: 0,
            activationOrder: index + 1,
          };
        }
        const item = counts[agentId];
        item.count += 1;
        item.status = activation.status === "running" ? "blocked" : activation.status;
        if (activation.activated_by && activation.activated_by !== "user") {
          item.activatedBy = activation.activated_by;
          item.depth = (counts[activation.activated_by]?.depth ?? 0) + 1;
        }
      });
      const restoredStates: AgentState[] = Object.entries(counts).map(([agentId, data]) => ({
        agent_id: agentId,
        display_name: displayAgentId(agentId),
        status: data.status,
        activation_count: data.count,
        last_action: t("agentTracker.loadedHistory"),
        activated_by: data.activatedBy ?? null,
        depth: data.depth,
        activation_order: data.activationOrder,
      }));
      const cachedAgents = useCachedProgress ? chatAgentStates[id] ?? restoredStates : restoredStates;
      const cachedTokens = useCachedProgress ? chatTokenStats[id] ?? emptyTokenStats() : emptyTokenStats();
      const cachedLogs = useCachedProgress ? chatLogs[id] ?? [t("app.chatLoaded", { id })] : [t("app.chatLoaded", { id })];
      const cachedTools = useCachedProgress ? chatToolCalls[id] ?? persistedToolCalls : persistedToolCalls;
      if (!isCurrentChatIntent(intent)) return;
      if (!applyChatState(state, projectGeneration)) return;
      setAgentStates(cachedAgents);
      setTokenStats(cachedTokens);
      setLogs(cachedLogs);
      setToolCalls(cachedTools);
      setChatAgentStates(previous => ({ ...previous, [id]: cachedAgents }));
      setChatTokenStats(previous => ({ ...previous, [id]: cachedTokens }));
      setChatLogs(previous => ({ ...previous, [id]: cachedLogs }));
      setChatToolCalls(previous => ({ ...previous, [id]: cachedTools }));
    } catch (error) {
      if (isCurrentChatIntent(intent)) {
        window.alert(t("app.failedSelectChat", { error: errorMessage(error) }));
      }
    }
  };

  const setChatSettingsBusy = (chatId: string, projectGeneration: number, busy: boolean) => {
    if (!isProjectGenerationActive(projectGeneration)) return;
    setSettingsBusyByChat(previous => ({ ...previous, [chatId]: busy }));
  };

  const setChatSettingsError = (chatId: string, projectGeneration: number, error: string | null) => {
    if (!isProjectGenerationActive(projectGeneration)) return;
    setSettingsErrorsByChat(previous => ({ ...previous, [chatId]: error }));
  };

  const createSettingsOperation = (
    projectGeneration: number,
    chatId: string,
    version: number,
    settings: ChatRuntimeSettings,
  ): SettingsOperation => {
    let resolve: () => void = () => undefined;
    let reject: (error: unknown) => void = () => undefined;
    const promise = new Promise<void>((resolvePromise, rejectPromise) => {
      resolve = resolvePromise;
      reject = rejectPromise;
    });
    return { projectGeneration, chatId, version, settings, promise, resolve, reject };
  };

  const drainSettingsQueue = async (projectGeneration: number, chatId: string): Promise<void> => {
    const key = settingsQueueKey(projectGeneration, chatId);
    const queue = settingsQueuesRef.current.get(key);
    if (!queue || queue.running) return;
    queue.running = true;
    const isQueueActive = (): boolean =>
      settingsQueuesRef.current.get(key) === queue
      && isProjectGenerationActive(projectGeneration);
    setChatSettingsBusy(chatId, projectGeneration, true);
    try {
      while (queue.operations.length > 0) {
        if (!isQueueActive()) {
          const stale = new Error("The chat settings queue belongs to an inactive project.");
          queue.operations.splice(0).forEach(operation => operation.reject(stale));
          return;
        }
        const operation = queue.operations[0];
        try {
          const expectedRevision = queue.persisted.revision;
          const saved = await updateChatRuntimeSettings({
            chatId,
            settings: { ...operation.settings, revision: expectedRevision },
            expectedRevision,
            expectedProjectGeneration: projectGeneration,
          });
          if (!isQueueActive()) {
            operation.reject(new Error("The chat settings response belongs to an inactive project."));
            return;
          }
          queue.persisted = saved;
          queue.operations.shift();
          if (queue.operations.length === 0 && operation.version === queue.nextVersion) {
            queue.optimistic = saved;
            applyRuntimeSettings(saved, projectGeneration);
            setChatSettingsError(chatId, projectGeneration, null);
          }
          operation.resolve();
        } catch (error) {
          if (!isQueueActive()) {
            const stale = new Error("The chat settings operation belongs to an inactive project.");
            queue.operations.splice(0).forEach(operation => operation.reject(stale));
            return;
          }
          let errorText = isRevisionConflict(error)
            ? t("app.settingsConflict")
            : t("app.settingsUpdateFailed", { error: errorMessage(error) });
          if (isRevisionConflict(error)) {
            try {
              queue.persisted = await getChatRuntimeSettings(chatId);
              if (!isQueueActive()) {
                const stale = new Error("The settings reconciliation belongs to an inactive project.");
                queue.operations.splice(0).forEach(operation => operation.reject(stale));
                return;
              }
            } catch (reconcileError) {
              if (!isQueueActive()) {
                const stale = new Error("The settings reconciliation belongs to an inactive project.");
                queue.operations.splice(0).forEach(operation => operation.reject(stale));
                return;
              }
              errorText = t("app.settingsReconcileFailed", { error: errorMessage(reconcileError) });
            }
          }
          queue.failed = true;
          setChatSettingsError(chatId, projectGeneration, errorText);
          const rejectedOperations = queue.operations.splice(0);
          rejectedOperations.forEach(pending => pending.reject(error));
          break;
        }
      }
    } finally {
      queue.running = false;
      if (isQueueActive()) setChatSettingsBusy(chatId, projectGeneration, false);
    }
  };

  const enqueueSettingsSnapshot = (chatId: string, settings: ChatRuntimeSettings): Promise<void> => {
    const projectGeneration = currentProjectGeneration();
    if (projectGeneration === null) return Promise.reject(new Error("No project is active."));
    const key = settingsQueueKey(projectGeneration, chatId);
    const knownEntry = chatRuntimeSettingsRef.current.get(chatId);
    const knownSettings = (knownEntry?.projectGeneration === projectGeneration ? knownEntry.settings : null)
      ?? (activeChatIdRef.current === chatId ? runtimeSettingsRef.current : null)
      ?? createDefaultChatRuntimeSettings(chatId);
    const queue = settingsQueuesRef.current.get(key) ?? {
      projectGeneration,
      chatId,
      persisted: knownSettings,
      optimistic: knownSettings,
      operations: [],
      nextVersion: 0,
      running: false,
      failed: false,
    } satisfies ChatSettingsQueue;
    settingsQueuesRef.current.set(key, queue);
    queue.optimistic = settings;
    queue.failed = false;
    queue.nextVersion += 1;
    const operation = createSettingsOperation(projectGeneration, chatId, queue.nextVersion, settings);
    queue.operations.push(operation);
    setChatSettingsError(chatId, projectGeneration, null);
    setChatSettingsBusy(chatId, projectGeneration, true);
    void drainSettingsQueue(projectGeneration, chatId);
    return operation.promise;
  };

  const flushChatSettings = async (chatId: string, projectGeneration: number): Promise<void> => {
    const key = settingsQueueKey(projectGeneration, chatId);
    for (;;) {
      if (!isProjectGenerationActive(projectGeneration)) {
        throw new Error("The chat settings belong to an inactive project.");
      }
      const queue = settingsQueuesRef.current.get(key);
      if (!queue) return;
      if (queue.failed) throw new Error("chat settings need reconciliation");
      const latest = queue.operations[queue.operations.length - 1];
      if (latest) {
        await latest.promise;
        if (!isProjectGenerationActive(projectGeneration)) {
          throw new Error("The chat settings belong to an inactive project.");
        }
        continue;
      }
      if (!queue.running) return;
      await Promise.resolve();
    }
  };

  const handleRetryChatSettings = async (): Promise<void> => {
    const chatId = activeChatIdRef.current;
    const projectGeneration = currentProjectGeneration();
    if (!chatId || projectGeneration === null) return;
    const queue = settingsQueuesRef.current.get(settingsQueueKey(projectGeneration, chatId));
    if (!queue || !queue.failed) return;
    try {
      await enqueueSettingsSnapshot(chatId, queue.optimistic);
    } catch {
      // The queue owns the localized error state and keeps the draft for another retry.
    }
  };

  const handleSendMessage = async (text: string): Promise<boolean> => {
    const chatId = activeChatIdRef.current;
    const projectGeneration = currentProjectGeneration();
    if (!chatId || projectGeneration === null || processingRunsRef.current[chatId]) return false;
    const runId = globalThis.crypto.randomUUID();
    const identity: RunIdentity = {
      project_generation: projectGeneration,
      chat_id: chatId,
      run_id: runId,
    };
    const sentWorkspacePath = workspacePath;
    const sentHistoryMode = historyMode;
    try {
      await flushChatSettings(chatId, projectGeneration);
    } catch {
      if (isProjectGenerationActive(projectGeneration)) {
        setChatSettingsError(chatId, projectGeneration, t("app.settingsSendBlocked"));
        appendChatLog(chatId, t("app.settingsSendBlocked"), projectGeneration);
      }
      return false;
    }
    if (!isProjectGenerationActive(projectGeneration) || activeChatIdRef.current !== chatId) return false;
    addProcessingRun(identity);
    appendChatLog(chatId, `${t("app.userLabel")}: ${text}`, projectGeneration);
    try {
      const state = await sendUserMessage({
        chatId,
        workspacePath: sentWorkspacePath,
        userInput: text,
        historyMode: sentHistoryMode,
        expectedProjectGeneration: projectGeneration,
        runId,
      });
      if (!sameRunIdentity(processingRunsRef.current[chatId], identity)) return false;
      if (activeChatIdRef.current === chatId) applyChatState(state, projectGeneration);
      const updatedToolCalls = await getToolCalls(chatId);
      if (!sameRunIdentity(processingRunsRef.current[chatId], identity)) return false;
      setChatToolCalls(previous => ({ ...previous, [chatId]: updatedToolCalls }));
      if (activeChatIdRef.current === chatId) setToolCalls(updatedToolCalls);
      appendChatLog(chatId, t("app.ceoCompleted"), projectGeneration);
    } catch (error) {
      if (!sameRunIdentity(processingRunsRef.current[chatId], identity)) return false;
      appendChatLog(chatId, t("app.executionError", { error: errorMessage(error) }), projectGeneration);
      try {
        const state = await getChatState(chatId);
        const updatedToolCalls = await getToolCalls(chatId);
        if (!sameRunIdentity(processingRunsRef.current[chatId], identity)) return false;
        setChatToolCalls(previous => ({ ...previous, [chatId]: updatedToolCalls }));
        if (activeChatIdRef.current === chatId) {
          applyChatState(state, projectGeneration);
          setToolCalls(updatedToolCalls);
        }
      } catch (reloadError) {
        if (sameRunIdentity(processingRunsRef.current[chatId], identity)) {
          appendChatLog(chatId, t("app.reloadError", { error: errorMessage(reloadError) }), projectGeneration);
        }
      }
      return false;
    } finally {
      if (sameRunIdentity(processingRunsRef.current[chatId], identity)) {
        setPendingToolApprovals(previous => Object.fromEntries(Object.entries(previous).filter(([, approval]) =>
          !sameRunIdentity({
            project_generation: approval.project_generation,
            chat_id: approval.chat_id,
            run_id: approval.run_id,
          }, identity))));
      }
      removeProcessingRun(identity);
    }
    return true;
  };

  const handleStopAgents = async () => {
    if (!activeChatId) return;
    const identity = processingRunsRef.current[activeChatId];
    if (!identity || !isProjectGenerationActive(identity.project_generation)) {
      appendChatLog(activeChatId, t("app.noActiveRun"), currentProjectGeneration());
      return;
    }
    try {
      const stopped = await stopAgents({
        chatId: identity.chat_id,
        expectedProjectGeneration: identity.project_generation,
        expectedRunId: identity.run_id,
      });
      if (!sameRunIdentity(processingRunsRef.current[identity.chat_id], identity)) return;
      appendChatLog(identity.chat_id, stopped ? t("app.stopRequested") : t("app.noActiveRun"), identity.project_generation);
    } catch (error) {
      if (sameRunIdentity(processingRunsRef.current[identity.chat_id], identity)) {
        appendChatLog(identity.chat_id, t("app.stopFailed", { error: errorMessage(error) }), identity.project_generation);
      }
    }
  };

  const handleRestoreTurn = async (turnId: number) => {
    const projectGeneration = currentProjectGeneration();
    if (!activeChatId || projectGeneration === null || activeChatProcessing) return;
    const chatId = activeChatId;
    const identity: RunIdentity = {
      project_generation: projectGeneration,
      chat_id: chatId,
      run_id: globalThis.crypto.randomUUID(),
    };
    addProcessingRun(identity);
    appendChatLog(chatId, t("app.restoringCheckpoint", { turn: turnId }), projectGeneration);
    try {
      const state = await restoreChatTurn(chatId, turnId, projectGeneration);
      if (!sameRunIdentity(processingRunsRef.current[chatId], identity)) return;
      if (activeChatIdRef.current === chatId) applyChatState(state, projectGeneration);
      const updatedToolCalls = await getToolCalls(chatId);
      if (!sameRunIdentity(processingRunsRef.current[chatId], identity)) return;
      setChatToolCalls(previous => ({ ...previous, [chatId]: updatedToolCalls }));
      if (activeChatIdRef.current === chatId) setToolCalls(updatedToolCalls);
      appendChatLog(chatId, t("app.checkpointRestored"), projectGeneration);
    } catch (error) {
      if (sameRunIdentity(processingRunsRef.current[chatId], identity)) {
        window.alert(t("app.restoreFailed", { error: errorMessage(error) }));
        appendChatLog(chatId, t("app.restoreFailed", { error: errorMessage(error) }), projectGeneration);
      }
    } finally {
      removeProcessingRun(identity);
    }
  };

  const handleOpenCheckpointFiles = async (turnId: number) => {
    const projectGeneration = currentProjectGeneration();
    if (!activeChatId || projectGeneration === null || activeChatProcessing) return;
    const chatId = activeChatId;
    const selectionEpoch = chatSelectionEpochRef.current;
    const isCurrentCheckpointIntent = (): boolean =>
      isProjectGenerationActive(projectGeneration)
      && activeChatIdRef.current === chatId
      && chatSelectionEpochRef.current === selectionEpoch;
    setCheckpointBusy(true);
    setCheckpointTurnId(turnId);
    setShowCheckpointFiles(true);
    setCheckpointFilter("");
    setCheckpointRestoreTarget("before");
    try {
      const files = await listTurnCheckpointFileChanges(chatId, turnId);
      if (!isCurrentCheckpointIntent()) return;
      setCheckpointFiles(files);
    } catch (error) {
      if (!isCurrentCheckpointIntent()) return;
      setCheckpointFiles([]);
      window.alert(t("app.checkpointListFailed", { error: errorMessage(error) }));
    } finally {
      if (isCurrentCheckpointIntent()) setCheckpointBusy(false);
    }
  };

  const handleRestoreCheckpointFile = async (relativePath: string) => {
    const projectGeneration = currentProjectGeneration();
    if (!activeChatId || projectGeneration === null || checkpointTurnId === null || checkpointBusy) return;
    const chatId = activeChatId;
    const turnId = checkpointTurnId;
    const restoreTarget = checkpointRestoreTarget;
    const selectionEpoch = chatSelectionEpochRef.current;
    const isCurrentCheckpointIntent = (): boolean =>
      isProjectGenerationActive(projectGeneration)
      && activeChatIdRef.current === chatId
      && chatSelectionEpochRef.current === selectionEpoch;
    if (!window.confirm(t("checkpoint.restoreConfirm", {
      path: relativePath,
      kind: restoreTarget,
      turn: turnId,
    }))) return;
    setCheckpointBusy(true);
    try {
      await restoreCheckpointFile({
        chatId,
        turnId,
        relativePath,
        checkpointKind: restoreTarget,
        expectedProjectGeneration: projectGeneration,
      });
      if (!isCurrentCheckpointIntent()) return;
      appendChatLog(chatId, t("app.checkpointFileRestored", {
        path: relativePath,
        kind: restoreTarget,
        turn: turnId,
      }), projectGeneration);
    } catch (error) {
      if (isCurrentCheckpointIntent()) window.alert(t("app.checkpointFileFailed", { error: errorMessage(error) }));
    } finally {
      if (isCurrentCheckpointIntent()) setCheckpointBusy(false);
    }
  };

  const handleForkTurn = async (turnId: number) => {
    const projectGeneration = currentProjectGeneration();
    if (!activeChatId || projectGeneration === null || activeChatProcessing) return;
    const chatId = activeChatId;
    const selectionEpoch = chatSelectionEpochRef.current;
    try {
      const state = await forkChatAtTurn(chatId, turnId, projectGeneration);
      if (!isProjectGenerationActive(projectGeneration) || chatSelectionEpochRef.current !== selectionEpoch || activeChatIdRef.current !== chatId) return;
      applyChatState(state, projectGeneration);
      setHistoryMode("replace");
      appendChatLog(chatId, t("app.forkCreated", { turn: turnId }), projectGeneration);
    } catch (error) {
      if (isProjectGenerationActive(projectGeneration) && chatSelectionEpochRef.current === selectionEpoch && activeChatIdRef.current === chatId) {
        window.alert(t("app.forkFailed", { error: errorMessage(error) }));
      }
    }
  };

  const handleReusePrompt = async (turnId: number, prompt: string): Promise<string | null> => {
    const projectGeneration = currentProjectGeneration();
    if (!activeChatId || projectGeneration === null || activeChatProcessing) return null;
    const chatId = activeChatId;
    const selectionEpoch = chatSelectionEpochRef.current;
    const isCurrentReuse = (): boolean =>
      isProjectGenerationActive(projectGeneration)
      && chatSelectionEpochRef.current === selectionEpoch
      && activeChatIdRef.current === chatId;
    try {
      const state = await rewindChatBeforeTurn(chatId, turnId, projectGeneration);
      if (!isCurrentReuse()) return null;
      applyChatState(state, projectGeneration);
      setHistoryMode("replace");
      setChatAgentStates(previous => ({ ...previous, [chatId]: [] }));
      setChatTokenStats(previous => ({ ...previous, [chatId]: emptyTokenStats() }));
      setAgentStates([]);
      setTokenStats(emptyTokenStats());
      appendChatLog(chatId, t("app.promptReused", { turn: turnId }), projectGeneration);
      const updatedToolCalls = await getToolCalls(chatId);
      if (!isCurrentReuse()) return null;
      setChatToolCalls(previous => ({ ...previous, [chatId]: updatedToolCalls }));
      if (activeChatIdRef.current === chatId) setToolCalls(updatedToolCalls);
      return prompt;
    } catch (error) {
      if (isCurrentReuse()) window.alert(t("app.promptReuseFailed", { error: errorMessage(error) }));
      return null;
    }
  };

  const handleSaveConfig = async (nextConfig: LlmConfig): Promise<LlmConfig> => {
    const dispatchedGeneration = currentProjectGeneration();
    const isCurrentConfigOperation = (): boolean => sameProjectContext(dispatchedGeneration);
    const isCurrentProjectOperation = (): boolean => activeProjectForEffects(dispatchedGeneration);
    const previousConfig = cloneLlmConfig(canonicalConfigRef.current);
    const credentialMutationIds = new Set<string>();
    nextConfig.runtime.connections.forEach(connection => {
      const previous = previousConfig.runtime.connections.find(candidate => candidate.id === connection.id);
      const previousRedactedCredential = previous?.api_key ? CODEMYCODE_SECRET_PLACEHOLDER : "";
      if (connection.api_key !== previousRedactedCredential) credentialMutationIds.add(connection.id);
    });
    try {
      const saved = await reconcileGlobalConfig(redactConfigForUi(await saveConfig(cloneLlmConfig(nextConfig))));
      invalidateDiscoveryConnections(credentialMutationIds);
      if (!isCurrentProjectOperation()) return saved;
      setLogs(previous => [...previous, translateMessage(saved.ui_language, "app.configurationUpdated")]);
      const previousConnections = new Map(previousConfig.runtime.connections.map(connection => [connection.id, discoveryConnectionFingerprint(connection)]));
      const discoveryIds = saved.runtime.connections
        .filter(connection => connection.enabled && connection.discovery_mode !== "manual")
        .filter(connection => credentialMutationIds.has(connection.id) || previousConnections.get(connection.id) !== discoveryConnectionFingerprint(connection))
        .map(connection => connection.id);
      const savedConnectionIds = new Set(saved.runtime.connections.map(connection => connection.id));
      setCatalogStale(previous => {
        const next = Object.fromEntries(Object.entries(previous).filter(([id]) => savedConnectionIds.has(id)));
        discoveryIds.forEach(id => { next[id] = true; });
        return next;
      });
      setCatalogErrors(previous => {
        const next = { ...previous };
        discoveryIds.forEach(id => { next[id] = null; });
        return next;
      });
      discoveryIds.forEach(id => { void handleDiscoverModels(id, dispatchedGeneration); });
      return saved;
    } catch (error) {
      const reconciled = await reconcileGlobalConfig();
      invalidateDiscoveryConnections(credentialMutationIds);
      if (!isCurrentConfigOperation() || isProjectSwitchError(error)) return reconciled;
      window.alert(t("app.failedSaveConfig", { error: errorMessage(error) }));
      throw error;
    }
  };

  const beginOAuthOperation = (): number | null => {
    if (oauthBusyOperationRef.current !== null) return null;
    const operationId = ++oauthOperationIdRef.current;
    oauthBusyOperationRef.current = operationId;
    setIsCodexLoginBusy(true);
    return operationId;
  };

  const finishOAuthOperation = (operationId: number): void => {
    if (oauthBusyOperationRef.current !== operationId) return;
    oauthBusyOperationRef.current = null;
    setIsCodexLoginBusy(false);
  };

  const handleStartCodexLogin = async (): Promise<LlmConfig | null> => {
    const dispatchedGeneration = currentProjectGeneration();
    const operationId = beginOAuthOperation();
    if (operationId === null) return null;
    const isCurrentProjectOperation = (): boolean => activeProjectForEffects(dispatchedGeneration);
    const isCurrentContext = (): boolean => sameProjectContext(dispatchedGeneration);
    const isLatestOperation = (): boolean => oauthBusyOperationRef.current === operationId;
    if (isCurrentProjectOperation()) setLogs(previous => [...previous, t("app.codexLoginOpening")]);
    try {
      const updated = await reconcileGlobalConfig(await startCodexOAuthLogin());
      invalidateDiscoveryConnections(canonicalConfigRef.current.runtime.connections
        .filter(connection => connection.provider === "CodexOAuth")
        .map(connection => connection.id));
      if (isLatestOperation() && isCurrentProjectOperation()) setLogs(previous => [...previous, t("app.codexConnected")]);
      return updated;
    } catch (error) {
      const reconciled = await reconcileGlobalConfig();
      invalidateDiscoveryConnections(canonicalConfigRef.current.runtime.connections
        .filter(connection => connection.provider === "CodexOAuth")
        .map(connection => connection.id));
      if (isLatestOperation() && isCurrentContext()) {
        if (isCurrentProjectOperation()) setLogs(previous => [...previous, t("app.codexLoginFailed", { error: errorMessage(error) })]);
        window.alert(t("app.codexLoginFailed", { error: errorMessage(error) }));
      }
      return isCurrentContext() ? null : reconciled;
    } finally {
      finishOAuthOperation(operationId);
    }
  };

  const handleLogoutCodex = async (): Promise<LlmConfig | null> => {
    const dispatchedGeneration = currentProjectGeneration();
    const operationId = beginOAuthOperation();
    if (operationId === null) return null;
    const isCurrentProjectOperation = (): boolean => activeProjectForEffects(dispatchedGeneration);
    const isCurrentContext = (): boolean => sameProjectContext(dispatchedGeneration);
    const isLatestOperation = (): boolean => oauthBusyOperationRef.current === operationId;
    try {
      const updated = await reconcileGlobalConfig(await logoutCodex());
      invalidateDiscoveryConnections(canonicalConfigRef.current.runtime.connections
        .filter(connection => connection.provider === "CodexOAuth")
        .map(connection => connection.id));
      if (isLatestOperation() && isCurrentProjectOperation()) setLogs(previous => [...previous, t("app.codexDisconnected")]);
      return updated;
    } catch (error) {
      const reconciled = await reconcileGlobalConfig();
      invalidateDiscoveryConnections(canonicalConfigRef.current.runtime.connections
        .filter(connection => connection.provider === "CodexOAuth")
        .map(connection => connection.id));
      if (isLatestOperation() && isCurrentContext()) window.alert(t("app.codexDisconnectFailed", { error: errorMessage(error) }));
      return isCurrentContext() ? null : reconciled;
    } finally {
      finishOAuthOperation(operationId);
    }
  };

  const handleDiscoverModels = async (
    connectionId: string,
    requestedGeneration = currentProjectGeneration(),
  ): Promise<void> => {
    if (requestedGeneration === null) return;
    const key = discoveryKey(requestedGeneration, connectionId);
    const configSnapshot = canonicalConfigRef.current;
    const connection = configSnapshot.runtime.connections.find(candidate => candidate.id === connectionId);
    if (!connection) {
      discoveryLatestRef.current.delete(key);
      return;
    }

    const identity: DiscoveryIdentity = {
      projectGeneration: requestedGeneration,
      configRevision: configSnapshot.config_revision,
      connectionId,
      fingerprint: discoveryConnectionFingerprint(connection),
    };
    const existingRequest = discoveryInFlightRef.current.get(key);
    if (
      existingRequest
      && sameDiscoveryIdentity(existingRequest.identity, identity)
      && sameDiscoveryIdentity(discoveryLatestRef.current.get(key), identity)
    ) {
      await existingRequest.promise;
      return;
    }
    discoveryLatestRef.current.set(key, identity);
    const isCurrentDiscovery = (): boolean => {
      if (!isProjectGenerationActive(requestedGeneration)) return false;
      if (!sameDiscoveryIdentity(discoveryLatestRef.current.get(key), identity)) return false;
      const currentConnection = canonicalConfigRef.current.runtime.connections.find(candidate => candidate.id === connectionId);
      return Boolean(currentConnection && discoveryConnectionFingerprint(currentConnection) === identity.fingerprint);
    };
    if (!isCurrentDiscovery()) return;
    setCatalogLoading(previous => ({ ...previous, [connectionId]: true }));
    setCatalogErrors(previous => ({ ...previous, [connectionId]: null }));
    const request = (async () => {
      try {
        const catalog = await discoverConnectionModels(connectionId);
        if (!isCurrentDiscovery()) return;
        setModelCatalogs(previous => ({ ...previous, [connectionId]: catalog }));
        setCatalogStale(previous => ({ ...previous, [connectionId]: false }));
      } catch (error) {
        if (!isCurrentDiscovery()) return;
        setCatalogStale(previous => ({ ...previous, [connectionId]: true }));
        setCatalogErrors(previous => ({ ...previous, [connectionId]: t("sidebar.catalogFailed", { error: errorMessage(error) }) }));
      } finally {
        if (isCurrentDiscovery()) setCatalogLoading(previous => ({ ...previous, [connectionId]: false }));
      }
    })();
    const requestEntry: DiscoveryRequest = { identity, promise: request };
    discoveryInFlightRef.current.set(key, requestEntry);
    try {
      await request;
    } finally {
      if (discoveryInFlightRef.current.get(key)?.promise === request) discoveryInFlightRef.current.delete(key);
    }
  };

  const loadKnowledge = async (
    requestedGeneration = currentProjectGeneration(),
    requestedChatId = activeChatIdRef.current,
    requestedWorkspacePath = workspacePathRef.current,
  ) => {
    if (requestedGeneration === null || !requestedWorkspacePath) return;
    const selectionEpoch = chatSelectionEpochRef.current;
    const loadEpoch = ++knowledgeLoadEpochRef.current;
    const isCurrentKnowledgeLoad = (): boolean =>
      isCurrentProjectWorkspace(requestedGeneration, requestedWorkspacePath)
      && knowledgeLoadEpochRef.current === loadEpoch;
    const isCurrentRulesLoad = (): boolean =>
      requestedChatId !== null
      && isCurrentChatOperation(requestedGeneration, requestedChatId, selectionEpoch, requestedWorkspacePath);
    setKnowledgeBusy(true);
    try {
      const rulesPromise = requestedChatId ? getChatToolPermissionRules(requestedChatId) : Promise.resolve([] as ToolPermissionRule[]);
      const [loadedMemories, loadedSkills, loadedRules] = await Promise.all([
        getDurableMemories(),
        listProjectSkills(requestedWorkspacePath),
        rulesPromise,
      ]);
      if (!isCurrentKnowledgeLoad()) return;
      setMemories(loadedMemories);
      setSkills(loadedSkills);
      if (requestedChatId === null || isCurrentRulesLoad()) setPermissionRules(loadedRules);
    } catch (error) {
      if (isCurrentKnowledgeLoad() && (requestedChatId === null || isCurrentRulesLoad())) {
        window.alert(t("app.failedLoadKnowledge", { error: errorMessage(error) }));
      }
    } finally {
      if (isCurrentKnowledgeLoad()) setKnowledgeBusy(false);
    }
  };

  const handleOpenKnowledge = async () => {
    const projectGeneration = currentProjectGeneration();
    const chatId = activeChatIdRef.current;
    const currentWorkspacePath = workspacePathRef.current;
    if (projectGeneration === null || !currentWorkspacePath) return;
    setShowKnowledge(true);
    await loadKnowledge(projectGeneration, chatId, currentWorkspacePath);
  };

  const handleSaveMemory = async () => {
    const projectGeneration = currentProjectGeneration();
    const chatId = activeChatIdRef.current;
    const currentWorkspacePath = workspacePathRef.current;
    if (projectGeneration === null || !currentWorkspacePath) return;
    try {
      await saveDurableMemory({
        id: memoryDraft.id ?? null,
        agentId: memoryDraft.agent_id,
        key: memoryDraft.key,
        observation: memoryDraft.observation,
        expectedProjectGeneration: projectGeneration,
      });
      if (!isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) return;
      setMemoryDraft({ agent_id: "ceo", key: "", observation: "", timestamp: "" });
      await loadKnowledge(projectGeneration, chatId, currentWorkspacePath);
    } catch (error) {
      if (isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) {
        window.alert(t("app.failedSaveMemory", { error: errorMessage(error) }));
      }
    }
  };

  const handleDeleteMemory = async (id: number | null | undefined) => {
    if (id == null || !window.confirm(t("knowledge.deleteMemoryConfirm"))) return;
    const projectGeneration = currentProjectGeneration();
    const chatId = activeChatIdRef.current;
    const currentWorkspacePath = workspacePathRef.current;
    if (projectGeneration === null || !currentWorkspacePath) return;
    try {
      await deleteDurableMemory(id, projectGeneration);
      if (!isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) return;
      await loadKnowledge(projectGeneration, chatId, currentWorkspacePath);
    } catch (error) {
      if (isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) {
        window.alert(t("app.failedDeleteMemory", { error: errorMessage(error) }));
      }
    }
  };

  const handleSaveSkill = async () => {
    const projectGeneration = currentProjectGeneration();
    const chatId = activeChatIdRef.current;
    const currentWorkspacePath = workspacePathRef.current;
    if (projectGeneration === null || !currentWorkspacePath) return;
    try {
      await saveProjectSkill({
        workspacePath: currentWorkspacePath,
        name: skillDraft.name,
        content: skillDraft.content,
        expectedProjectGeneration: projectGeneration,
      });
      if (!isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) return;
      setSkillDraft({ name: "", content: "", updated_at: "" });
      await loadKnowledge(projectGeneration, chatId, currentWorkspacePath);
    } catch (error) {
      if (isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) {
        window.alert(t("app.failedSaveSkill", { error: errorMessage(error) }));
      }
    }
  };

  const handleDeleteSkill = async (name: string) => {
    if (!name || !window.confirm(t("knowledge.deleteSkillConfirm", { name }))) return;
    const projectGeneration = currentProjectGeneration();
    const chatId = activeChatIdRef.current;
    const currentWorkspacePath = workspacePathRef.current;
    if (projectGeneration === null || !currentWorkspacePath) return;
    try {
      await deleteProjectSkill(currentWorkspacePath, name, projectGeneration);
      if (!isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) return;
      await loadKnowledge(projectGeneration, chatId, currentWorkspacePath);
    } catch (error) {
      if (isCurrentProjectWorkspace(projectGeneration, currentWorkspacePath)) {
        window.alert(t("app.failedDeleteSkill", { error: errorMessage(error) }));
      }
    }
  };

  const handleDeletePermissionRule = async (id: number | null | undefined) => {
    if (!activeChatId || id == null || !window.confirm(t("knowledge.deletePermissionConfirm"))) return;
    const projectGeneration = currentProjectGeneration();
    const chatId = activeChatId;
    const selectionEpoch = chatSelectionEpochRef.current;
    const currentWorkspacePath = workspacePathRef.current;
    if (projectGeneration === null || !currentWorkspacePath) return;
    const isCurrentPermissionOperation = (): boolean =>
      isCurrentChatOperation(projectGeneration, chatId, selectionEpoch, currentWorkspacePath);
    try {
      await deleteChatToolPermissionRule(chatId, id, projectGeneration);
      if (!isCurrentPermissionOperation()) return;
      await loadKnowledge(projectGeneration, chatId, currentWorkspacePath);
    } catch (error) {
      if (isCurrentPermissionOperation()) {
        window.alert(t("app.failedDeletePermission", { error: errorMessage(error) }));
      }
    }
  };

  const handleChatSettingsChange = async (patch: ChatRuntimeSettingsPatch) => {
    const chatId = activeChatIdRef.current;
    const projectGeneration = currentProjectGeneration();
    const currentEntry = chatId ? chatRuntimeSettingsRef.current.get(chatId) : null;
    const current = currentEntry && projectGeneration !== null && currentEntry.projectGeneration === projectGeneration
      ? currentEntry.settings
      : null;
    if (!chatId || projectGeneration === null || !current) return;
    const next = mergeChatRuntimeSettings(current, patch);
    chatRuntimeSettingsRef.current.set(chatId, { projectGeneration, settings: next });
    applyRuntimeSettings(next, projectGeneration);
    try {
      await enqueueSettingsSnapshot(chatId, next);
    } catch {
      // The queue keeps the optimistic draft and exposes the localized retry state.
    }
  };

  const activeApprovals = Object.values(pendingToolApprovals)
    .filter(approval => approval.chat_id === activeChatId
      && approval.project_generation === projectGenerationRef.current
      && sameRunIdentity(processingRunsRef.current[approval.chat_id], {
        project_generation: approval.project_generation,
        chat_id: approval.chat_id,
        run_id: approval.run_id,
      }))
    .sort((left, right) => left.approval_id.localeCompare(right.approval_id));
  const selectedApproval = activeApprovals.find(approval => approval.approval_id === activeApprovalId) ?? activeApprovals[0] ?? null;

  useEffect(() => {
    if (!selectedApproval && activeApprovals.length === 0) {
      setActiveApprovalId(null);
    } else if (selectedApproval && activeApprovalId !== selectedApproval.approval_id) {
      setActiveApprovalId(selectedApproval.approval_id);
    }
  }, [activeApprovalId, activeApprovals.length, selectedApproval]);

  const handleResolveToolApproval = async (approved: boolean) => {
    if (!selectedApproval || approvalBusy) return;
    const projectGeneration = currentProjectGeneration();
    const approval = selectedApproval;
    const processing = processingRunsRef.current[approval.chat_id];
    if (projectGeneration === null || approval.project_generation !== projectGeneration || !sameRunIdentity(processing, {
      project_generation: approval.project_generation,
      chat_id: approval.chat_id,
      run_id: approval.run_id,
    })) return;
    setApprovalBusy(true);
    try {
      const resolved = await resolveToolApproval({
        approvalId: approval.approval_id,
        chatId: approval.chat_id,
        turnId: approval.turn_id,
        policyRevision: approval.policy_revision,
        approved,
        remember: rememberToolDecision,
        scope: rememberToolScope,
        expectedProjectGeneration: projectGeneration,
        expectedRunId: approval.run_id,
      });
      if (!sameRunIdentity(processingRunsRef.current[approval.chat_id], {
        project_generation: approval.project_generation,
        chat_id: approval.chat_id,
        run_id: approval.run_id,
      })) return;
      if (!resolved) appendChatLog(approval.chat_id, t("app.approvalAlreadyResolved"), projectGeneration);
      else appendChatLog(approval.chat_id, t("app.approvalResolved", {
        decision: approved ? t("approval.approve") : t("approval.reject"),
        tool: approval.tool_name,
        agent: approval.agent_id,
      }), projectGeneration);
      setPendingToolApprovals(previous => {
        const next = { ...previous };
        delete next[approval.approval_id];
        return next;
      });
      setActiveApprovalId(null);
      setRememberToolDecision(false);
      setRememberToolScope("exact");
    } catch (error) {
      if (isProjectGenerationActive(projectGeneration) && sameRunIdentity(processingRunsRef.current[approval.chat_id], {
        project_generation: approval.project_generation,
        chat_id: approval.chat_id,
        run_id: approval.run_id,
      })) {
        window.alert(t("app.failedResolveApproval", { error: errorMessage(error) }));
      }
    } finally {
      if (isProjectGenerationActive(projectGeneration)
        && sameRunIdentity(processingRunsRef.current[approval.chat_id], {
          project_generation: approval.project_generation,
          chat_id: approval.chat_id,
          run_id: approval.run_id,
        })) setApprovalBusy(false);
    }
  };

  const formatApprovalInput = (input: string): string => {
    try {
      return JSON.stringify(JSON.parse(input), null, 2);
    } catch {
      return input;
    }
  };

  const visibleCheckpointFiles = checkpointFiles.filter(file =>
    file.relative_path.toLowerCase().includes(checkpointFilter.toLowerCase()) ||
    file.status.toLowerCase().includes(checkpointFilter.toLowerCase()),
  );

  const checkpointSizeLabel = (file: CheckpointFileChange): string => {
    const before = file.before_byte_count == null ? t("checkpoint.missing") : `${file.before_byte_count.toLocaleString()} B`;
    const after = file.after_byte_count == null ? t("checkpoint.missing") : `${file.after_byte_count.toLocaleString()} B`;
    return `${before} → ${after}`;
  };

  const checkpointActionLabel = (file: CheckpointFileChange): string => {
    const shouldDelete = checkpointRestoreTarget === "before"
      ? file.before_byte_count == null && file.after_byte_count != null
      : file.after_byte_count == null && file.before_byte_count != null;
    return shouldDelete ? t("checkpoint.delete") : t("checkpoint.restore");
  };

  const renderApprovalPreview = (preview: string) => preview.split("\n").map((line, index) => {
    const isHeader = line.startsWith("--- ") || line.startsWith("+++ ");
    const isAdded = line.startsWith("+ ") && !isHeader;
    const isRemoved = line.startsWith("- ") && !isHeader;
    return <div key={`${index}-${line}`} style={{
      ...approvalStyles.diffLine,
      ...(isHeader ? approvalStyles.diffHeader : {}),
      ...(isAdded ? approvalStyles.diffAdded : {}),
      ...(isRemoved ? approvalStyles.diffRemoved : {}),
    }}>{line || " "}</div>;
  });

  return (
    <div className="app-container">
      <Sidebar
        chats={chats}
        activeChatId={activeChatId}
        processingChatIds={processingChatIds}
        onSelectChat={handleSelectChat}
        onNewChat={handleNewChat}
        onRenameChat={handleRenameChat}
        onDeleteChat={handleDeleteChat}
        workspacePath={workspacePath}
        projectGeneration={projectGenerationRef.current}
        onSelectWorkspace={handleSelectWorkspace}
        onOpenKnowledge={handleOpenKnowledge}
        config={config}
        onSaveConfig={handleSaveConfig}
        onStartCodexLogin={handleStartCodexLogin}
        onLogoutCodex={handleLogoutCodex}
        isCodexLoginBusy={isCodexLoginBusy}
        modelCatalogs={modelCatalogs}
        catalogLoading={catalogLoading}
        catalogErrors={catalogErrors}
        catalogStale={catalogStale}
        onDiscoverModels={handleDiscoverModels}
      />
      <ChatWindow
        chatId={activeChatId}
        messages={messages}
        turns={turns}
        branches={branches}
        activeTurnId={activeTurnId}
        activeBranchId={activeBranchId}
        historyMode={historyMode}
        onHistoryModeChange={setHistoryMode}
        onRestoreTurn={handleRestoreTurn}
        onOpenCheckpointFiles={handleOpenCheckpointFiles}
        onForkTurn={handleForkTurn}
        onReusePrompt={handleReusePrompt}
        onStopAgents={handleStopAgents}
        onCreateChat={handleNewChat}
        onSendMessage={handleSendMessage}
        isProcessing={activeChatProcessing}
        workspacePath={workspacePath}
        config={config}
        runtimeSettings={runtimeSettings}
        settingsBusy={settingsBusy}
        settingsError={settingsError}
        onRuntimeSettingsChange={handleChatSettingsChange}
        onRuntimeSettingsRetry={handleRetryChatSettings}
        modelCatalogs={modelCatalogs}
        catalogLoading={catalogLoading}
        onDiscoverModels={handleDiscoverModels}
      />
      <AgentTracker agents={agentStates} logs={logs} toolCalls={toolCalls} tokenStats={tokenStats} />

      {showCheckpointFiles && (
        <div style={checkpointStyles.overlay}>
          <div style={checkpointStyles.modal}>
            <div style={checkpointStyles.header}>
              <div>
                <div style={checkpointStyles.eyebrow}>{t("checkpoint.title")}</div>
                <h3 style={checkpointStyles.title}>{t("checkpoint.turn", { turn: checkpointTurnId ?? "—" })}</h3>
              </div>
              <button className="btn btn-secondary" onClick={() => setShowCheckpointFiles(false)} disabled={checkpointBusy}>{t("common.close")}</button>
            </div>
            <div style={checkpointStyles.toolbar}>
              <div style={checkpointStyles.segmented}>
                {(["before", "after"] as const).map(target => (
                  <button key={target} type="button" className={`btn ${checkpointRestoreTarget === target ? "btn-primary" : "btn-secondary"}`} onClick={() => setCheckpointRestoreTarget(target)} disabled={checkpointBusy}>
                    {target === "before" ? t("checkpoint.before") : t("checkpoint.after")}
                  </button>
                ))}
              </div>
              <input className="input-text" style={checkpointStyles.search} placeholder={t("checkpoint.filter")} value={checkpointFilter} onChange={event => setCheckpointFilter(event.target.value)} />
              <span style={checkpointStyles.count}>{t("checkpoint.fileCount", { visible: visibleCheckpointFiles.length, total: checkpointFiles.length })}</span>
            </div>
            <div style={checkpointStyles.list}>
              {checkpointBusy && checkpointFiles.length === 0 ? <div style={checkpointStyles.empty}>{t("checkpoint.loading")}</div> : visibleCheckpointFiles.length === 0 ? <div style={checkpointStyles.empty}>{t("checkpoint.noMatch")}</div> : visibleCheckpointFiles.map(file => (
                  <div key={file.relative_path} style={checkpointStyles.row}>
                  <div style={checkpointStyles.fileInfo}><strong>{file.relative_path}</strong><span><span style={checkpointStyles.status}>{t(CHECKPOINT_STATUS_KEYS[file.status])}</span>{checkpointSizeLabel(file)}</span></div>
                  <button type="button" className="btn btn-secondary" onClick={() => handleRestoreCheckpointFile(file.relative_path)} disabled={checkpointBusy}>{checkpointActionLabel(file)}</button>
                </div>
              ))}
            </div>
          </div>
        </div>
      )}

      {showKnowledge && (
        <div style={knowledgeStyles.overlay}>
          <div style={knowledgeStyles.modal}>
            <div style={knowledgeStyles.header}>
              <div><div style={knowledgeStyles.eyebrow}>{t("knowledge.title")}</div><h3 style={knowledgeStyles.title}>{t(`knowledge.${knowledgeTab}`)}</h3></div>
              <button className="btn btn-secondary" onClick={() => setShowKnowledge(false)}>{t("common.close")}</button>
            </div>
            <div style={knowledgeStyles.tabs}>
              {(["memory", "skills", "permissions"] as const).map(tab => <button key={tab} type="button" className={`btn ${knowledgeTab === tab ? "btn-primary" : "btn-secondary"}`} onClick={() => setKnowledgeTab(tab)}>{t(`knowledge.${tab}`)}</button>)}
              <button className="btn btn-secondary" onClick={() => void loadKnowledge()} disabled={knowledgeBusy}>{t("common.refresh")}</button>
            </div>
            <div style={knowledgeStyles.body}>
              {knowledgeTab === "memory" && <div style={knowledgeStyles.grid}>
                <div style={knowledgeStyles.list}>{memories.length === 0 ? <div style={knowledgeStyles.empty}>{t("knowledge.noMemories")}</div> : memories.map(memory => <button key={memory.id} type="button" style={knowledgeStyles.item} onClick={() => setMemoryDraft(memory)}><strong>{memory.key}</strong><span>{memory.agent_id}</span><p>{memory.observation}</p></button>)}</div>
                <div style={knowledgeStyles.editor}>
                  <input className="input-text" placeholder={t("knowledge.agentId")} value={memoryDraft.agent_id} onChange={event => setMemoryDraft({ ...memoryDraft, agent_id: event.target.value })} />
                  <input className="input-text" placeholder={t("knowledge.memoryKey")} value={memoryDraft.key} onChange={event => setMemoryDraft({ ...memoryDraft, key: event.target.value })} />
                  <textarea style={knowledgeStyles.textarea} placeholder={t("knowledge.observation")} value={memoryDraft.observation} onChange={event => setMemoryDraft({ ...memoryDraft, observation: event.target.value })} />
                  <div style={knowledgeStyles.actions}><button className="btn btn-secondary" onClick={() => setMemoryDraft({ agent_id: "ceo", key: "", observation: "", timestamp: "" })}>{t("common.new")}</button><button className="btn btn-secondary" onClick={() => handleDeleteMemory(memoryDraft.id)} disabled={memoryDraft.id == null}>{t("common.delete")}</button><button className="btn btn-primary" onClick={handleSaveMemory}>{t("knowledge.saveMemory")}</button></div>
                </div>
              </div>}
              {knowledgeTab === "skills" && <div style={knowledgeStyles.grid}>
                <div style={knowledgeStyles.list}>{skills.length === 0 ? <div style={knowledgeStyles.empty}>{t("knowledge.noSkills")}</div> : skills.map(skill => <button key={skill.name} type="button" style={knowledgeStyles.item} onClick={() => setSkillDraft(skill)}><strong>{skill.name}</strong><p>{skill.content.slice(0, 180)}</p></button>)}</div>
                <div style={knowledgeStyles.editor}><input className="input-text" placeholder={t("knowledge.skillName")} value={skillDraft.name} onChange={event => setSkillDraft({ ...skillDraft, name: event.target.value })} /><textarea style={knowledgeStyles.textareaLarge} placeholder={t("knowledge.skillContent")} value={skillDraft.content} onChange={event => setSkillDraft({ ...skillDraft, content: event.target.value })} /><div style={knowledgeStyles.actions}><button className="btn btn-secondary" onClick={() => setSkillDraft({ name: "", content: "", updated_at: "" })}>{t("common.new")}</button><button className="btn btn-secondary" onClick={() => handleDeleteSkill(skillDraft.name)} disabled={!skillDraft.name}>{t("common.delete")}</button><button className="btn btn-primary" onClick={handleSaveSkill}>{t("knowledge.saveSkill")}</button></div></div>
              </div>}
              {knowledgeTab === "permissions" && <div style={knowledgeStyles.ruleList}>{permissionRules.length === 0 ? <div style={knowledgeStyles.empty}>{t("knowledge.noPermissions")}</div> : permissionRules.map(rule => <div key={rule.id} style={knowledgeStyles.ruleRow}><div><strong>{rule.tool_name}</strong><span style={knowledgeStyles.ruleDecision}>{permissionLabelKey(rule.decision) ? t(permissionLabelKey(rule.decision) as MessageKey) : rule.decision}</span><span style={knowledgeStyles.ruleDecision}>{permissionLabelKey(rule.scope) ? t(permissionLabelKey(rule.scope) as MessageKey) : rule.scope}</span>{rule.pattern && <span style={knowledgeStyles.ruleDecision}>{rule.pattern}</span>}<pre style={knowledgeStyles.ruleInput}>{formatApprovalInput(rule.input)}</pre></div><button className="btn btn-secondary" onClick={() => handleDeletePermissionRule(rule.id)}>{t("common.delete")}</button></div>)}</div>}
            </div>
          </div>
        </div>
      )}

      {selectedApproval && (
        <div style={approvalStyles.overlay}>
          <div style={approvalStyles.modal}>
            <div style={approvalStyles.header}>
              <div><div style={approvalStyles.eyebrow}>{t("approval.title")}</div><h3 style={approvalStyles.title}>{selectedApproval.tool_name}</h3><div style={approvalStyles.pending}>{t("approval.pendingCount", { count: activeApprovals.length })}</div></div>
              <span style={approvalStyles.agentBadge}>{selectedApproval.agent_id}</span>
            </div>
            {activeApprovals.length > 1 && <div style={approvalStyles.queueControls}><button className="btn btn-secondary" onClick={() => { const index = activeApprovals.findIndex(item => item.approval_id === selectedApproval.approval_id); setActiveApprovalId(activeApprovals[(index - 1 + activeApprovals.length) % activeApprovals.length].approval_id); }}>{t("approval.previous")}</button><button className="btn btn-secondary" onClick={() => { const index = activeApprovals.findIndex(item => item.approval_id === selectedApproval.approval_id); setActiveApprovalId(activeApprovals[(index + 1) % activeApprovals.length].approval_id); }}>{t("approval.next")}</button></div>}
            <p style={approvalStyles.risk}>{selectedApproval.risk}</p>
            {selectedApproval.preview && <div style={approvalStyles.previewBlock}><div style={approvalStyles.previewTitle}>{t("approval.preview")}</div><div style={approvalStyles.preview}>{renderApprovalPreview(selectedApproval.preview)}</div></div>}
            <label style={approvalStyles.rememberRow}><input type="checkbox" checked={rememberToolDecision} onChange={event => setRememberToolDecision(event.target.checked)} disabled={approvalBusy} /><span>{t("approval.remember")}</span></label>
            {rememberToolDecision && <select style={approvalStyles.scopeSelect} value={rememberToolScope} onChange={event => setRememberToolScope(event.target.value as "exact" | "path_prefix")} disabled={approvalBusy}><option value="exact">{t("approval.exact")}</option>{["create_dir", "create_file", "write_file", "append_file", "edit_file"].includes(selectedApproval.tool_name) && <option value="path_prefix">{t("approval.pathPrefix")}</option>}</select>}
            <pre style={approvalStyles.input}>{formatApprovalInput(selectedApproval.input)}</pre>
            <div style={approvalStyles.actions}><button type="button" className="btn btn-secondary" onClick={() => handleResolveToolApproval(false)} disabled={approvalBusy}>{t("approval.reject")}</button><button type="button" className="btn btn-primary" onClick={() => handleResolveToolApproval(true)} disabled={approvalBusy}>{t("approval.approve")}</button></div>
          </div>
        </div>
      )}
    </div>
  );
};

const checkpointStyles: Record<string, CSSProperties> = {
  overlay: { position: "fixed", inset: 0, background: "rgba(2, 6, 23, 0.72)", backdropFilter: "blur(10px)", zIndex: 46, display: "flex", alignItems: "center", justifyContent: "center", padding: "24px" },
  modal: { width: "min(820px, 100%)", height: "min(680px, 86vh)", background: "var(--bg-secondary)", border: "1px solid var(--border-color)", borderRadius: "8px", boxShadow: "0 24px 80px rgba(0,0,0,0.42)", display: "flex", flexDirection: "column", overflow: "hidden" },
  header: { padding: "18px 20px", borderBottom: "1px solid var(--border-color)", display: "flex", alignItems: "center", justifyContent: "space-between", gap: "16px" },
  eyebrow: { fontSize: "11px", color: "var(--text-muted)", textTransform: "uppercase", fontWeight: 700 },
  title: { margin: "4px 0 0", fontSize: "18px", fontFamily: "var(--font-title)" },
  toolbar: { padding: "12px 20px", borderBottom: "1px solid var(--border-color)", display: "flex", alignItems: "center", gap: "12px" },
  segmented: { display: "flex", alignItems: "center", gap: "6px" },
  search: { flex: 1, minWidth: 0 },
  count: { color: "var(--text-muted)", fontSize: "12px", whiteSpace: "nowrap" },
  list: { flex: 1, minHeight: 0, overflowY: "auto", padding: "14px 20px", display: "flex", flexDirection: "column", gap: "8px" },
  row: { display: "flex", alignItems: "center", justifyContent: "space-between", gap: "14px", padding: "12px", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)" },
  fileInfo: { minWidth: 0, display: "flex", flexDirection: "column", gap: "4px", color: "var(--text-primary)", overflowWrap: "anywhere" },
  status: { display: "inline-block", minWidth: "76px", marginRight: "8px", color: "var(--text-muted)", textTransform: "uppercase", fontSize: "11px", fontWeight: 700 },
  empty: { color: "var(--text-muted)", border: "1px dashed var(--border-color)", borderRadius: "8px", padding: "18px", textAlign: "center" },
};

const approvalStyles: Record<string, CSSProperties> = {
  overlay: { position: "fixed", inset: 0, background: "rgba(2, 6, 23, 0.72)", backdropFilter: "blur(10px)", zIndex: 50, display: "flex", alignItems: "center", justifyContent: "center", padding: "24px" },
  modal: { width: "min(620px, 100%)", maxHeight: "80vh", overflow: "hidden", background: "var(--bg-secondary)", border: "1px solid var(--border-color)", borderRadius: "8px", boxShadow: "0 24px 80px rgba(0,0,0,0.42)", display: "flex", flexDirection: "column" },
  header: { padding: "18px 20px", borderBottom: "1px solid var(--border-color)", display: "flex", alignItems: "center", justifyContent: "space-between", gap: "16px" },
  eyebrow: { fontSize: "11px", color: "var(--text-muted)", textTransform: "uppercase", fontWeight: 700 },
  title: { margin: "4px 0 0", fontSize: "18px", fontFamily: "var(--font-title)" },
  pending: { marginTop: "5px", color: "var(--text-muted)", fontSize: "11px" },
  agentBadge: { fontSize: "12px", color: "var(--text-secondary)", background: "var(--bg-card)", border: "1px solid var(--border-color)", borderRadius: "999px", padding: "5px 10px" },
  queueControls: { display: "flex", gap: "8px", padding: "10px 20px 0" },
  risk: { margin: 0, padding: "16px 20px 0", color: "var(--text-secondary)", fontSize: "13px", lineHeight: 1.5 },
  previewBlock: { margin: "16px 20px 0", border: "1px solid var(--border-color)", borderRadius: "8px", overflow: "hidden", background: "rgba(15,23,42,0.55)" },
  previewTitle: { padding: "9px 12px", borderBottom: "1px solid var(--border-color)", color: "var(--text-muted)", fontSize: "11px", fontWeight: 700, textTransform: "uppercase" },
  preview: { margin: 0, padding: "12px", maxHeight: "260px", overflow: "auto", color: "var(--text-primary)", fontFamily: "var(--font-mono)", fontSize: "12px", whiteSpace: "pre" },
  diffLine: { minHeight: "18px", padding: "1px 6px", borderRadius: "4px" },
  diffHeader: { color: "var(--text-muted)", fontWeight: 700, background: "rgba(255,255,255,0.04)" },
  diffAdded: { color: "#b7f7c2", background: "rgba(34, 197, 94, 0.16)" },
  diffRemoved: { color: "#fecaca", background: "rgba(239, 68, 68, 0.16)" },
  rememberRow: { display: "flex", alignItems: "center", gap: "10px", margin: "14px 20px 0", color: "var(--text-secondary)", fontSize: "12px" },
  scopeSelect: { margin: "10px 20px 0", height: "34px", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)", color: "var(--text-primary)", padding: "0 10px", fontSize: "12px" },
  input: { margin: "16px 20px", padding: "14px", maxHeight: "300px", overflow: "auto", background: "rgba(0,0,0,0.28)", border: "1px solid var(--border-color)", borderRadius: "8px", color: "var(--text-primary)", fontFamily: "var(--font-mono)", fontSize: "12px", whiteSpace: "pre-wrap" },
  actions: { padding: "16px 20px", borderTop: "1px solid var(--border-color)", display: "flex", justifyContent: "flex-end", gap: "10px" },
};

const knowledgeStyles: Record<string, CSSProperties> = {
  overlay: { position: "fixed", inset: 0, background: "rgba(2, 6, 23, 0.72)", backdropFilter: "blur(10px)", zIndex: 45, display: "flex", alignItems: "center", justifyContent: "center", padding: "24px" },
  modal: { width: "min(980px, 100%)", height: "min(760px, 88vh)", background: "var(--bg-secondary)", border: "1px solid var(--border-color)", borderRadius: "8px", boxShadow: "0 24px 80px rgba(0,0,0,0.42)", display: "flex", flexDirection: "column", overflow: "hidden" },
  header: { padding: "18px 20px", borderBottom: "1px solid var(--border-color)", display: "flex", alignItems: "center", justifyContent: "space-between" },
  eyebrow: { fontSize: "11px", color: "var(--text-muted)", textTransform: "uppercase", fontWeight: 700 },
  title: { margin: "4px 0 0", fontSize: "18px", textTransform: "capitalize", fontFamily: "var(--font-title)" },
  tabs: { padding: "12px 20px", borderBottom: "1px solid var(--border-color)", display: "flex", gap: "8px" },
  body: { flex: 1, overflow: "hidden", padding: "20px" },
  grid: { display: "grid", gridTemplateColumns: "minmax(260px, 0.8fr) minmax(360px, 1.2fr)", gap: "16px", height: "100%" },
  list: { minHeight: 0, overflowY: "auto", display: "flex", flexDirection: "column", gap: "8px" },
  item: { textAlign: "left", padding: "12px", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)", color: "var(--text-primary)", cursor: "pointer" },
  editor: { minHeight: 0, display: "flex", flexDirection: "column", gap: "10px" },
  textarea: { minHeight: "180px", resize: "vertical", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)", color: "var(--text-primary)", padding: "12px", fontFamily: "var(--font-mono)" },
  textareaLarge: { flex: 1, minHeight: "320px", resize: "none", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)", color: "var(--text-primary)", padding: "12px", fontFamily: "var(--font-mono)" },
  actions: { display: "flex", justifyContent: "flex-end", gap: "8px" },
  empty: { color: "var(--text-muted)", border: "1px dashed var(--border-color)", borderRadius: "8px", padding: "18px", textAlign: "center" },
  ruleList: { height: "100%", overflowY: "auto", display: "flex", flexDirection: "column", gap: "10px" },
  ruleRow: { display: "flex", alignItems: "flex-start", justifyContent: "space-between", gap: "16px", padding: "12px", borderRadius: "8px", border: "1px solid var(--border-color)", background: "var(--bg-card)" },
  ruleDecision: { marginLeft: "8px", color: "var(--text-muted)", fontSize: "12px" },
  ruleInput: { margin: "8px 0 0", maxHeight: "120px", overflow: "auto", whiteSpace: "pre-wrap", color: "var(--text-secondary)", fontFamily: "var(--font-mono)", fontSize: "11px" },
};

export default App;
