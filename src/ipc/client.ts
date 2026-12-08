import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen as tauriListen } from "@tauri-apps/api/event";
import type {
  AgentActivation,
  ApprovalScope,
  ChatRuntimeSettings,
  ChatSession,
  ChatState,
  CheckpointFileChange,
  CodexAuthStatus,
  DurableMemory,
  EngineEvent,
  HistoryMode,
  LlmConfig,
  ModelCatalog,
  ProjectSelection,
  ProjectSkill,
  ToolApprovalRequest,
  ToolCallRecord,
  ToolPermissionRule,
} from "./contracts";

interface ProjectScoped<T> {
  project_generation: number;
  value: T;
}

let activeProjectGeneration: number | null = null;

const staleProjectError = (message: string): { code: string; message: string } => ({
  code: "stale_project_generation",
  message,
});

const expectedGenerationFromArgs = (args?: Record<string, unknown>): number | undefined => {
  const expected = args?.expectedProjectGeneration ?? args?.expected_project_generation;
  return typeof expected === "number" ? expected : undefined;
};

const invokeProject = async <T>(command: string, args?: Record<string, unknown>): Promise<T> => {
  const dispatchedGeneration = activeProjectGeneration;
  if (dispatchedGeneration === null) {
    throw staleProjectError("No project is active for this operation.");
  }
  const expectedGeneration = expectedGenerationFromArgs(args);
  if (expectedGeneration !== undefined && expectedGeneration !== dispatchedGeneration) {
    throw staleProjectError("The operation was dispatched for an inactive project.");
  }
  const response = await tauriInvoke<ProjectScoped<T>>(command, args);
  if (
    response.project_generation !== dispatchedGeneration
    || activeProjectGeneration !== dispatchedGeneration
  ) {
    throw staleProjectError("Project response belongs to an inactive project.");
  }
  return response.value;
};

export const loadConfig = (): Promise<LlmConfig> => tauriInvoke<LlmConfig>("load_config");

export const saveConfig = (config: LlmConfig): Promise<LlmConfig> => {
  const dispatchedGeneration = activeProjectGeneration;
  const edit = {
    expected_config_revision: config.config_revision,
    expected_project_generation: dispatchedGeneration ?? undefined,
    provider: config.provider,
    openai_key: config.openai_key,
    openrouter_key: config.openrouter_key,
    gemini_key: config.gemini_key,
    antigravity_key: config.antigravity_key,
    model: config.model,
    ui_language: config.ui_language,
    runtime: config.runtime,
  };
  return tauriInvoke<LlmConfig>("save_config", { config: edit });
};

export const startCodexOAuthLogin = (): Promise<LlmConfig> =>
  tauriInvoke<LlmConfig>("start_codex_oauth_login");

export const getCodexAuthStatus = (): Promise<CodexAuthStatus> =>
  tauriInvoke<CodexAuthStatus>("get_codex_auth_status");

export const logoutCodex = (): Promise<LlmConfig> => tauriInvoke<LlmConfig>("logout_codex");

export const selectProject = (projectPath: string): Promise<ProjectSelection> =>
  tauriInvoke<ProjectSelection>("select_project", { projectPath });

export const commitProjectSelection = (projectGeneration: number): void => {
  if (activeProjectGeneration !== null && projectGeneration < activeProjectGeneration) {
    throw { code: "stale_project_generation", message: "Project selection response is stale." };
  }
  activeProjectGeneration = projectGeneration;
};

export const invalidateProjectSelection = (): void => {
  activeProjectGeneration = null;
};

export const getActiveProjectGeneration = (): number | null => activeProjectGeneration;

export const getChats = (): Promise<ChatSession[]> => invokeProject<ChatSession[]>("get_chats");

export const createChat = (id: string, title: string, expectedProjectGeneration: number): Promise<void> =>
  invokeProject<void>("create_chat", { id, title, expectedProjectGeneration });

export const renameChat = (id: string, title: string, expectedProjectGeneration: number): Promise<void> =>
  invokeProject<void>("rename_chat", { id, title, expectedProjectGeneration });

export const deleteChat = (id: string, expectedProjectGeneration: number): Promise<void> =>
  invokeProject<void>("delete_chat", { id, expectedProjectGeneration });

export const getChatState = (chatId: string): Promise<ChatState> =>
  invokeProject<ChatState>("get_chat_state", { chatId });

export const getChatRuntimeSettings = (chatId: string): Promise<ChatRuntimeSettings> =>
  invokeProject<ChatRuntimeSettings>("get_chat_runtime_settings", { chatId });

export const updateChatRuntimeSettings = (args: {
  chatId: string;
  settings: ChatRuntimeSettings;
  expectedRevision: number;
  expectedProjectGeneration: number;
}): Promise<ChatRuntimeSettings> =>
  invokeProject<ChatRuntimeSettings>("update_chat_runtime_settings", args);

export const discoverConnectionModels = (connectionId: string): Promise<ModelCatalog> =>
  invokeProject<ModelCatalog>("discover_connection_models", {
    connectionId,
  });

export const sendUserMessage = (args: {
  chatId: string;
  workspacePath: string;
  userInput: string;
  historyMode: HistoryMode;
  expectedProjectGeneration: number;
  runId: string;
}): Promise<ChatState> => invokeProject<ChatState>("send_user_message", args);

export const stopAgents = (args: {
  chatId: string;
  expectedProjectGeneration: number;
  expectedRunId: string;
}): Promise<boolean> => invokeProject<boolean>("stop_agents", args);

export const restoreChatTurn = (chatId: string, turnId: number, expectedProjectGeneration: number): Promise<ChatState> =>
  invokeProject<ChatState>("restore_chat_turn", { chatId, turnId, expectedProjectGeneration });

export const listTurnCheckpointFileChanges = (
  chatId: string,
  turnId: number,
): Promise<CheckpointFileChange[]> =>
  invokeProject<CheckpointFileChange[]>("list_turn_checkpoint_file_changes", { chatId, turnId });

export const restoreCheckpointFile = (args: {
  chatId: string;
  turnId: number;
  relativePath: string;
  checkpointKind: "before" | "after";
  expectedProjectGeneration: number;
}): Promise<void> => invokeProject<void>("restore_checkpoint_file", args);

export const forkChatAtTurn = (chatId: string, turnId: number, expectedProjectGeneration: number): Promise<ChatState> =>
  invokeProject<ChatState>("fork_chat_at_turn", { chatId, turnId, expectedProjectGeneration });

export const rewindChatBeforeTurn = (chatId: string, turnId: number, expectedProjectGeneration: number): Promise<ChatState> =>
  invokeProject<ChatState>("rewind_chat_before_turn", { chatId, turnId, expectedProjectGeneration });

export const getAgentActivations = (chatId: string): Promise<AgentActivation[]> =>
  invokeProject<AgentActivation[]>("get_agent_activations", { chatId });

export const getToolCalls = (chatId: string): Promise<ToolCallRecord[]> =>
  invokeProject<ToolCallRecord[]>("get_tool_calls", { chatId });

export const resolveToolApproval = (args: {
  approvalId: string;
  chatId: string;
  turnId: number;
  policyRevision: number;
  approved: boolean;
  remember: boolean;
  scope: ApprovalScope;
  expectedProjectGeneration: number;
  expectedRunId: string;
}): Promise<boolean> => invokeProject<boolean>("resolve_tool_approval", args);

export const getChatToolPermissionRules = (chatId: string): Promise<ToolPermissionRule[]> =>
  invokeProject<ToolPermissionRule[]>("get_chat_tool_permission_rules", { chatId });

export const deleteChatToolPermissionRule = (chatId: string, id: number, expectedProjectGeneration: number): Promise<void> =>
  invokeProject<void>("delete_chat_tool_permission_rule", { chatId, id, expectedProjectGeneration });

export const getDurableMemories = (): Promise<DurableMemory[]> =>
  invokeProject<DurableMemory[]>("get_durable_memories");

export const saveDurableMemory = (args: {
  id: number | null;
  agentId: string;
  key: string;
  observation: string;
  expectedProjectGeneration: number;
}): Promise<void> => invokeProject<void>("save_durable_memory", args);

export const deleteDurableMemory = (id: number, expectedProjectGeneration: number): Promise<void> =>
  invokeProject<void>("delete_durable_memory", { id, expectedProjectGeneration });

export const listProjectSkills = (workspacePath: string): Promise<ProjectSkill[]> =>
  invokeProject<ProjectSkill[]>("list_project_skills", { workspacePath });

export const saveProjectSkill = (args: {
  workspacePath: string;
  name: string;
  content: string;
  expectedProjectGeneration: number;
}): Promise<void> => invokeProject<void>("save_project_skill", args);

export const deleteProjectSkill = (workspacePath: string, name: string, expectedProjectGeneration: number): Promise<void> =>
  invokeProject<void>("delete_project_skill", { workspacePath, name, expectedProjectGeneration });

export const listenAgentEngineEvent = (
  handler: (event: EngineEvent) => void,
): Promise<() => void> =>
  tauriListen<EngineEvent>("agent-engine-event", event => handler(event.payload));

export type { ToolApprovalRequest };
