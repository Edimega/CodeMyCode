import { useState, useEffect, useRef } from "react";
import type { CSSProperties } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";

import { Sidebar } from "./components/Sidebar";
import { ChatWindow } from "./components/ChatWindow";
import { AgentTracker, AgentState } from "./components/AgentTracker";

export type LlmProvider = "OpenAi" | "OpenRouter" | "Gemini" | "CodexOAuth";

export interface LlmConfig {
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
}

export interface ChatSession {
  id: string;
  title: string;
  created_at: string;
  active_branch_id?: string | null;
  active_turn_id?: number | null;
}

export interface ChatMessage {
  id?: number;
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
}

export interface ChatState {
  chat_id: string;
  active_branch_id?: string | null;
  active_turn_id?: number | null;
  branches: ChatBranch[];
  turns: ChatTurn[];
  messages: ChatMessage[];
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

export interface ToolCallRecord {
  id?: number;
  chat_id: string;
  turn_id?: number | null;
  agent_id: string;
  tool_name: string;
  input: string;
  output: string;
  status: string;
  timestamp: string;
}

export interface PendingToolApproval {
  tool_call_id: number;
  chat_id: string;
  agent_id: string;
  tool_name: string;
  input: string;
  risk: string;
  preview: string;
}

export interface DurableMemory {
  id?: number;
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

export interface ToolPermissionRule {
  id?: number;
  tool_name: string;
  input: string;
  scope: string;
  pattern: string;
  decision: string;
  created_at: string;
}

export interface CheckpointFileChange {
  relative_path: string;
  status: "created" | "deleted" | "modified" | "unchanged";
  before_byte_count?: number | null;
  after_byte_count?: number | null;
  before_sha256?: string | null;
  after_sha256?: string | null;
}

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

function App() {
  const [workspacePath, setWorkspacePath] = useState<string>("");
  const [chats, setChats] = useState<ChatSession[]>([]);
  const [activeChatId, setActiveChatId] = useState<string | null>(null);
  const [activeBranchId, setActiveBranchId] = useState<string | null>(null);
  const [activeTurnId, setActiveTurnId] = useState<number | null>(null);
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [branches, setBranches] = useState<ChatBranch[]>([]);
  const [turns, setTurns] = useState<ChatTurn[]>([]);
  const [processingChatIds, setProcessingChatIds] = useState<string[]>([]);
  const [cavemanMode, setCavemanMode] = useState<boolean>(true);
  const [historyMode, setHistoryMode] = useState<HistoryMode>("replace");
  const [agentStates, setAgentStates] = useState<AgentState[]>([]);
  const [logs, setLogs] = useState<string[]>([]);
  const [toolCalls, setToolCalls] = useState<ToolCallRecord[]>([]);
  const [tokenStats, setTokenStats] = useState<TokenStats>(emptyTokenStats);
  const [chatAgentStates, setChatAgentStates] = useState<Record<string, AgentState[]>>({});
  const [chatLogs, setChatLogs] = useState<Record<string, string[]>>({});
  const [chatToolCalls, setChatToolCalls] = useState<Record<string, ToolCallRecord[]>>({});
  const [chatTokenStats, setChatTokenStats] = useState<Record<string, TokenStats>>({});
  const [isCodexLoginBusy, setIsCodexLoginBusy] = useState<boolean>(false);
  const [pendingToolApproval, setPendingToolApproval] = useState<PendingToolApproval | null>(null);
  const [approvalBusy, setApprovalBusy] = useState<boolean>(false);
  const [rememberToolDecision, setRememberToolDecision] = useState<boolean>(false);
  const [rememberToolScope, setRememberToolScope] = useState<"exact" | "path_prefix">("exact");
  const [showKnowledge, setShowKnowledge] = useState<boolean>(false);
  const [knowledgeTab, setKnowledgeTab] = useState<"memory" | "skills" | "permissions">("memory");
  const [memories, setMemories] = useState<DurableMemory[]>([]);
  const [skills, setSkills] = useState<ProjectSkill[]>([]);
  const [permissionRules, setPermissionRules] = useState<ToolPermissionRule[]>([]);
  const [memoryDraft, setMemoryDraft] = useState<DurableMemory>({ agent_id: "ceo", key: "", observation: "", timestamp: "" });
  const [skillDraft, setSkillDraft] = useState<ProjectSkill>({ name: "", content: "", updated_at: "" });
  const [knowledgeBusy, setKnowledgeBusy] = useState<boolean>(false);
  const [showCheckpointFiles, setShowCheckpointFiles] = useState<boolean>(false);
  const [checkpointTurnId, setCheckpointTurnId] = useState<number | null>(null);
  const [checkpointFiles, setCheckpointFiles] = useState<CheckpointFileChange[]>([]);
  const [checkpointFilter, setCheckpointFilter] = useState<string>("");
  const [checkpointRestoreTarget, setCheckpointRestoreTarget] = useState<"before" | "after">("before");
  const [checkpointBusy, setCheckpointBusy] = useState<boolean>(false);
  const activeChatIdRef = useRef<string | null>(null);
  
  const [config, setConfig] = useState<LlmConfig>({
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
  });

  const activeChatProcessing = activeChatId ? processingChatIds.includes(activeChatId) : false;

  const addProcessingChat = (chatId: string) => {
    setProcessingChatIds(prev => prev.includes(chatId) ? prev : [...prev, chatId]);
  };

  const removeProcessingChat = (chatId: string) => {
    setProcessingChatIds(prev => prev.filter(id => id !== chatId));
  };

  const appendChatLog = (chatId: string, line: string) => {
    setChatLogs(prev => ({
      ...prev,
      [chatId]: [...(prev[chatId] ?? []), line],
    }));
    if (activeChatIdRef.current === chatId) {
      setLogs(prev => [...prev, line]);
    }
  };

  const applyChatState = (state: ChatState) => {
    activeChatIdRef.current = state.chat_id;
    setActiveChatId(state.chat_id);
    setActiveBranchId(state.active_branch_id ?? null);
    setActiveTurnId(state.active_turn_id ?? null);
    setBranches(state.branches);
    setTurns(state.turns);
    setMessages(state.messages);
  };

  useEffect(() => {
    activeChatIdRef.current = activeChatId;
  }, [activeChatId]);

  const openWorkspacePath = async (path: string, restored = false) => {
    const chatSessions: ChatSession[] = await invoke("select_project", { projectPath: path });
    setWorkspacePath(path);
    setChats(chatSessions);
    setConfig(prev => ({ ...prev, last_workspace_path: path }));
    setActiveBranchId(null);
    setActiveTurnId(null);
    setBranches([]);
    setTurns([]);
    setProcessingChatIds([]);
    setChatAgentStates({});
    setChatLogs({});
    setChatToolCalls({});
    setChatTokenStats({});
    setAgentStates([]);
    setToolCalls([]);
    setTokenStats(emptyTokenStats());
    setLogs([`${restored ? "Workspace restored" : "Workspace opened"}. Selected: ${path}`]);
    if (chatSessions.length > 0) {
      await handleSelectChat(chatSessions[0].id, false);
    } else {
      setActiveChatId(null);
      setMessages([]);
    }
  };

  // Load configuration on mount
  useEffect(() => {
    async function loadConfig() {
      try {
        const loaded: LlmConfig = await invoke("load_config");
        setConfig(loaded);
        if (loaded.last_workspace_path) {
          try {
            await openWorkspacePath(loaded.last_workspace_path, true);
          } catch (err) {
            console.error("Failed to reopen last workspace:", err);
            setLogs(["Could not reopen last workspace: " + err]);
          }
        }
      } catch (err) {
        console.error("Failed to load LLM config:", err);
      }
    }
    loadConfig();
  }, []);

  // Event listener for backend agent updates
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    
    async function setupListener() {
      unlisten = await listen("agent-engine-event", (event: any) => {
        const payload = event.payload; // EngineEvent struct
        const chatId = payload.chat_id as string;
        const activeAgents = (payload.active_agents ?? []) as AgentState[];
        const currentLog = payload.current_log as string;

        setChatAgentStates(prev => ({
          ...prev,
          [chatId]: activeAgents,
        }));
        setChatLogs(prev => ({
          ...prev,
          [chatId]: [...(prev[chatId] ?? []), currentLog],
        }));

        if (chatId === activeChatIdRef.current) {
          setAgentStates(activeAgents);
          setLogs(prev => [...prev, currentLog]);
        }

        if (payload.pending_tool_approval) {
          setPendingToolApproval(payload.pending_tool_approval as PendingToolApproval);
          setRememberToolDecision(false);
          setRememberToolScope("exact");
        }

        if (payload.token_metrics) {
          const metrics = payload.token_metrics as TokenMetrics;
          setChatTokenStats(prev => ({
            ...prev,
            [chatId]: addTokenMetrics(prev[chatId] ?? emptyTokenStats(), metrics),
          }));

          if (chatId === activeChatIdRef.current) {
            setTokenStats(prev => addTokenMetrics(prev, metrics));
          }
        }
      });
    }

    setupListener();

    return () => {
      if (unlisten) {
        unlisten();
      }
    };
  }, []);

  // Select project directory/workspace
  const handleSelectWorkspace = async () => {
    const dialogOptions: Parameters<typeof open>[0] = {
      directory: true,
      multiple: false,
      title: "Select CodeMyCode workspace",
    };
    if (workspacePath) {
      dialogOptions.defaultPath = workspacePath;
    }
    const selected = await open(dialogOptions);
    const path = Array.isArray(selected) ? selected[0] : selected;
    if (!path) return;

    try {
      await openWorkspacePath(path);
    } catch (err) {
      alert("Error: " + err);
    }
  };

  // Create new chat in the active project.
  const handleNewChat = async () => {
    if (!workspacePath) {
      await handleSelectWorkspace();
      return;
    }

    const id = "chat_" + Date.now();
    const title = "Chat " + (chats.length + 1);
    try {
      await invoke("create_chat", { id, title });
      const updated: ChatSession[] = await invoke("get_chats");
      setChats(updated);
      await handleSelectChat(id);
    } catch (err) {
      alert("Failed to create chat: " + err);
    }
  };

  const handleRenameChat = async (id: string, currentTitle: string) => {
    const nextTitle = window.prompt("Rename chat:", currentTitle);
    const title = nextTitle?.trim();
    if (!title || title === currentTitle) return;

    try {
      await invoke("rename_chat", { id, title });
      const updated: ChatSession[] = await invoke("get_chats");
      setChats(updated);
    } catch (err) {
      alert("Failed to rename chat: " + err);
    }
  };

  // Delete session
  const handleDeleteChat = async (id: string) => {
    if (!window.confirm("Are you sure you want to delete this session?")) return;
    try {
      await invoke("delete_chat", { id });
      const updated: ChatSession[] = await invoke("get_chats");
      setChats(updated);
      setProcessingChatIds(prev => prev.filter(chatId => chatId !== id));
      setChatAgentStates(prev => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
      setChatLogs(prev => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
      setChatToolCalls(prev => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
      setChatTokenStats(prev => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
      if (activeChatId === id) {
        if (updated.length > 0) {
          await handleSelectChat(updated[0].id);
        } else {
          setActiveChatId(null);
          setActiveBranchId(null);
          setActiveTurnId(null);
          setMessages([]);
          setBranches([]);
          setTurns([]);
          setAgentStates([]);
          setToolCalls([]);
          setTokenStats(emptyTokenStats());
          setLogs(["All chats deleted. Create a new chat to continue."]);
        }
      }
    } catch (err) {
      alert("Failed to delete chat: " + err);
    }
  };

  // Select session
  const handleSelectChat = async (id: string, useCachedProgress = true) => {
    try {
      const state: ChatState = await invoke("get_chat_state", { chatId: id });
      applyChatState(state);

      // Hydrate counters from DB
      const activations: any[] = await invoke("get_agent_activations", { chatId: id });
      const persistedToolCalls: ToolCallRecord[] = await invoke("get_tool_calls", { chatId: id });
      
      // Calculate counts and statuses
      const counts: Record<string, {
        count: number;
        status: string;
        display_name: string;
        activated_by?: string | null;
        depth: number;
        activation_order: number;
      }> = {};
      
      // Map initial state list
      activations.forEach(act => {
        const agentId = act.agent_id;
        if (!counts[agentId]) {
          counts[agentId] = {
            count: 0,
            status: "done",
            display_name: agentId.replace("-", " ").toUpperCase(),
            activated_by: null,
            depth: 0,
            activation_order: 0,
          };
        }
        counts[agentId].count += 1;
        counts[agentId].status = act.status === "running" ? "blocked" : act.status;
        counts[agentId].activation_order = counts[agentId].activation_order || Object.keys(counts).length;
        if (act.activated_by && act.activated_by !== "user") {
          counts[agentId].activated_by = act.activated_by;
          counts[agentId].depth = (counts[act.activated_by]?.depth ?? 0) + 1;
        }
      });

      const restoredStates = Object.entries(counts).map(([agentId, data]) => ({
        agent_id: agentId,
        display_name: data.display_name,
        status: data.status,
        activation_count: data.count,
        last_action: "Loaded from history",
        activated_by: data.activated_by,
        depth: data.depth,
        activation_order: data.activation_order,
      }));

      const cachedAgentStates = useCachedProgress ? chatAgentStates[id] ?? restoredStates : restoredStates;
      const cachedTokenStats = useCachedProgress ? chatTokenStats[id] ?? emptyTokenStats() : emptyTokenStats();
      const cachedLogs = useCachedProgress ? chatLogs[id] ?? ["Chat loaded: " + id] : ["Chat loaded: " + id];
      const cachedToolCalls = useCachedProgress ? chatToolCalls[id] ?? persistedToolCalls : persistedToolCalls;

      setAgentStates(cachedAgentStates);
      setTokenStats(cachedTokenStats);
      setLogs(cachedLogs);
      setToolCalls(cachedToolCalls);

      if (!useCachedProgress || !chatAgentStates[id]) {
        setChatAgentStates(prev => ({ ...prev, [id]: restoredStates }));
      }
      if (!useCachedProgress || !chatTokenStats[id]) {
        setChatTokenStats(prev => ({ ...prev, [id]: emptyTokenStats() }));
      }
      if (!useCachedProgress || !chatLogs[id]) {
        setChatLogs(prev => ({ ...prev, [id]: cachedLogs }));
      }
      if (!useCachedProgress || !chatToolCalls[id]) {
        setChatToolCalls(prev => ({ ...prev, [id]: cachedToolCalls }));
      }
    } catch (err) {
      alert("Failed to select chat: " + err);
    }
  };

  // Send message
  const handleSendMessage = async (text: string) => {
    if (!activeChatId || processingChatIds.includes(activeChatId)) return;

    const chatId = activeChatId;
    addProcessingChat(chatId);
    appendChatLog(chatId, "User: " + text);

    try {
      const state: ChatState = await invoke("send_user_message", {
        chatId,
        workspacePath,
        userInput: text,
        config,
        cavemanMode,
        historyMode,
      });
      if (activeChatIdRef.current === chatId) {
        applyChatState(state);
      }
      const updatedToolCalls: ToolCallRecord[] = await invoke("get_tool_calls", { chatId });
      setChatToolCalls(prev => ({ ...prev, [chatId]: updatedToolCalls }));
      if (activeChatIdRef.current === chatId) {
        setToolCalls(updatedToolCalls);
      }
      appendChatLog(chatId, "CEO: Task completed.");
    } catch (err) {
      appendChatLog(chatId, "Execution Error: " + err);
      try {
        const state: ChatState = await invoke("get_chat_state", { chatId });
        if (activeChatIdRef.current === chatId) {
          applyChatState(state);
        }
        const updatedToolCalls: ToolCallRecord[] = await invoke("get_tool_calls", { chatId });
        setChatToolCalls(prev => ({ ...prev, [chatId]: updatedToolCalls }));
        if (activeChatIdRef.current === chatId) {
          setToolCalls(updatedToolCalls);
        }
      } catch {
        // Keep the visible state unchanged if reloading the failed turn also fails.
      }
    } finally {
      removeProcessingChat(chatId);
    }
  };

  const handleStopAgents = async () => {
    if (!activeChatId || !activeChatProcessing) return;
    try {
      const stopped: boolean = await invoke("stop_agents", { chatId: activeChatId });
      appendChatLog(
        activeChatId,
        stopped ? "Stop requested. Waiting for active agents to halt..." : "No active agent run to stop.",
      );
    } catch (err) {
      appendChatLog(activeChatId, "Stop failed: " + err);
    }
  };

  const handleRestoreTurn = async (turnId: number) => {
    if (!activeChatId || activeChatProcessing) return;

    const chatId = activeChatId;
    addProcessingChat(chatId);
    appendChatLog(chatId, "Restoring checkpoint for turn #" + turnId);
    try {
      const state: ChatState = await invoke("restore_chat_turn", { chatId, turnId });
      if (activeChatIdRef.current === chatId) {
        applyChatState(state);
      }
      const updatedToolCalls: ToolCallRecord[] = await invoke("get_tool_calls", { chatId });
      setChatToolCalls(prev => ({ ...prev, [chatId]: updatedToolCalls }));
      if (activeChatIdRef.current === chatId) {
        setToolCalls(updatedToolCalls);
      }
      appendChatLog(chatId, "Checkpoint restored.");
    } catch (err) {
      alert("Failed to restore turn: " + err);
      appendChatLog(chatId, "Restore failed: " + err);
    } finally {
      removeProcessingChat(chatId);
    }
  };

  const handleOpenCheckpointFiles = async (turnId: number) => {
    if (!activeChatId || activeChatProcessing) return;
    setCheckpointBusy(true);
    setCheckpointTurnId(turnId);
    setShowCheckpointFiles(true);
    setCheckpointFilter("");
    setCheckpointRestoreTarget("before");
    try {
      const files = await invoke<CheckpointFileChange[]>("list_turn_checkpoint_file_changes", {
        chatId: activeChatId,
        turnId,
      });
      setCheckpointFiles(files);
    } catch (err) {
      setCheckpointFiles([]);
      alert("Failed to list checkpoint files: " + err);
    } finally {
      setCheckpointBusy(false);
    }
  };

  const handleRestoreCheckpointFile = async (relativePath: string) => {
    if (!activeChatId || !checkpointTurnId || checkpointBusy) return;
    if (!window.confirm(`Restore ${relativePath} to the ${checkpointRestoreTarget} state of turn #${checkpointTurnId}?`)) return;
    setCheckpointBusy(true);
    try {
      await invoke("restore_checkpoint_file", {
        chatId: activeChatId,
        turnId: checkpointTurnId,
        relativePath,
        checkpointKind: checkpointRestoreTarget,
      });
      appendChatLog(activeChatId, `Restored ${relativePath} to ${checkpointRestoreTarget} checkpoint #${checkpointTurnId}.`);
    } catch (err) {
      alert("Failed to restore checkpoint file: " + err);
    } finally {
      setCheckpointBusy(false);
    }
  };

  const handleForkTurn = async (turnId: number) => {
    if (!activeChatId || activeChatProcessing) return;
    try {
      const state: ChatState = await invoke("fork_chat_at_turn", { chatId: activeChatId, turnId });
      applyChatState(state);
      setHistoryMode("replace");
      appendChatLog(activeChatId, "Fork created from turn #" + turnId);
    } catch (err) {
      alert("Failed to fork turn: " + err);
    }
  };

  const handleReusePrompt = async (turnId: number, prompt: string) => {
    if (!activeChatId || activeChatProcessing) return;

    const chatId = activeChatId;
    try {
      const state: ChatState = await invoke("rewind_chat_before_turn", { chatId, turnId });
      if (activeChatIdRef.current === chatId) {
        applyChatState(state);
      }
      setHistoryMode("replace");
      setChatAgentStates(prev => ({ ...prev, [chatId]: [] }));
      setChatTokenStats(prev => ({ ...prev, [chatId]: emptyTokenStats() }));
      appendChatLog(chatId, "Prompt loaded for reuse from turn #" + turnId);
      const updatedToolCalls: ToolCallRecord[] = await invoke("get_tool_calls", { chatId });
      setChatToolCalls(prev => ({ ...prev, [chatId]: updatedToolCalls }));
      if (activeChatIdRef.current === chatId) {
        setAgentStates([]);
        setTokenStats(emptyTokenStats());
        setToolCalls(updatedToolCalls);
      }
      return prompt;
    } catch (err) {
      alert("Failed to reuse prompt: " + err);
      return null;
    }
  };

  // Save config settings
  const handleSaveConfig = async (newConfig: LlmConfig) => {
    try {
      const savedConfig = await invoke<LlmConfig>("save_config", { config: newConfig });
      setConfig(savedConfig);
      setLogs(prev => [...prev, "Configuration updated successfully."]);
    } catch (err) {
      alert("Failed to save config: " + err);
    }
  };

  const handleStartCodexLogin = async () => {
    setIsCodexLoginBusy(true);
    setLogs(prev => [...prev, "Opening ChatGPT login for Codex OAuth..."]);
    try {
      const updated: LlmConfig = await invoke("start_codex_oauth_login");
      setConfig(updated);
      setLogs(prev => [...prev, "ChatGPT Codex OAuth connected."]);
      return updated;
    } catch (err) {
      setLogs(prev => [...prev, "ChatGPT Codex OAuth failed: " + err]);
      alert("ChatGPT Codex OAuth failed: " + err);
      return null;
    } finally {
      setIsCodexLoginBusy(false);
    }
  };

  const handleLogoutCodex = async () => {
    try {
      const updated: LlmConfig = await invoke("logout_codex");
      setConfig(updated);
      setLogs(prev => [...prev, "ChatGPT Codex OAuth disconnected."]);
      return updated;
    } catch (err) {
      alert("Failed to disconnect ChatGPT Codex: " + err);
      return null;
    }
  };

  const loadKnowledge = async () => {
    if (!workspacePath) return;
    setKnowledgeBusy(true);
    try {
      const [loadedMemories, loadedSkills, loadedRules] = await Promise.all([
        invoke<DurableMemory[]>("get_durable_memories"),
        invoke<ProjectSkill[]>("list_project_skills", { workspacePath }),
        invoke<ToolPermissionRule[]>("get_tool_permission_rules"),
      ]);
      setMemories(loadedMemories);
      setSkills(loadedSkills);
      setPermissionRules(loadedRules);
    } catch (err) {
      alert("Failed to load project knowledge: " + err);
    } finally {
      setKnowledgeBusy(false);
    }
  };

  const handleOpenKnowledge = async () => {
    if (!workspacePath) return;
    setShowKnowledge(true);
    await loadKnowledge();
  };

  const handleSaveMemory = async () => {
    try {
      await invoke("save_durable_memory", {
        id: memoryDraft.id ?? null,
        agentId: memoryDraft.agent_id,
        key: memoryDraft.key,
        observation: memoryDraft.observation,
      });
      setMemoryDraft({ agent_id: "ceo", key: "", observation: "", timestamp: "" });
      await loadKnowledge();
    } catch (err) {
      alert("Failed to save memory: " + err);
    }
  };

  const handleDeleteMemory = async (id?: number) => {
    if (!id || !window.confirm("Delete this memory?")) return;
    try {
      await invoke("delete_durable_memory", { id });
      await loadKnowledge();
    } catch (err) {
      alert("Failed to delete memory: " + err);
    }
  };

  const handleSaveSkill = async () => {
    try {
      await invoke("save_project_skill", {
        workspacePath,
        name: skillDraft.name,
        content: skillDraft.content,
      });
      setSkillDraft({ name: "", content: "", updated_at: "" });
      await loadKnowledge();
    } catch (err) {
      alert("Failed to save skill: " + err);
    }
  };

  const handleDeleteSkill = async (name: string) => {
    if (!window.confirm(`Delete skill ${name}?`)) return;
    try {
      await invoke("delete_project_skill", { workspacePath, name });
      await loadKnowledge();
    } catch (err) {
      alert("Failed to delete skill: " + err);
    }
  };

  const handleDeletePermissionRule = async (id?: number) => {
    if (!id || !window.confirm("Delete this permission rule?")) return;
    try {
      await invoke("delete_tool_permission_rule", { id });
      await loadKnowledge();
    } catch (err) {
      alert("Failed to delete permission rule: " + err);
    }
  };

  const formatApprovalInput = (input: string) => {
    try {
      return JSON.stringify(JSON.parse(input), null, 2);
    } catch {
      return input;
    }
  };

  const visibleCheckpointFiles = checkpointFiles.filter((file) =>
    file.relative_path.toLowerCase().includes(checkpointFilter.toLowerCase()) ||
    file.status.toLowerCase().includes(checkpointFilter.toLowerCase())
  );

  const checkpointSizeLabel = (file: CheckpointFileChange) => {
    const before = file.before_byte_count == null ? "missing" : `${file.before_byte_count.toLocaleString()} B`;
    const after = file.after_byte_count == null ? "missing" : `${file.after_byte_count.toLocaleString()} B`;
    return `${before} -> ${after}`;
  };

  const checkpointActionLabel = (file: CheckpointFileChange) => {
    if (checkpointRestoreTarget === "before" && file.before_byte_count == null && file.after_byte_count != null) {
      return "Delete";
    }
    if (checkpointRestoreTarget === "after" && file.after_byte_count == null && file.before_byte_count != null) {
      return "Delete";
    }
    return "Restore";
  };

  const renderApprovalPreview = (preview: string) => {
    return preview.split("\n").map((line, index) => {
      const isHeader = line.startsWith("--- ") || line.startsWith("+++ ");
      const isAdded = line.startsWith("+ ") && !isHeader;
      const isRemoved = line.startsWith("- ") && !isHeader;
      return (
        <div
          key={`${index}-${line}`}
          style={{
            ...approvalStyles.diffLine,
            ...(isHeader ? approvalStyles.diffHeader : {}),
            ...(isAdded ? approvalStyles.diffAdded : {}),
            ...(isRemoved ? approvalStyles.diffRemoved : {}),
          }}
        >
          {line || " "}
        </div>
      );
    });
  };

  const handleResolveToolApproval = async (approved: boolean) => {
    if (!pendingToolApproval || approvalBusy) return;
    setApprovalBusy(true);
    const approval = pendingToolApproval;
    try {
      await invoke("resolve_tool_approval", {
        toolCallId: approval.tool_call_id,
        approved,
        remember: rememberToolDecision,
        scope: rememberToolScope,
      });
      appendChatLog(
        approval.chat_id,
        `${approved ? "Approved" : "Rejected"} ${approval.tool_name} for ${approval.agent_id}.`,
      );
      setPendingToolApproval(null);
      setRememberToolDecision(false);
      setRememberToolScope("exact");
    } catch (err) {
      alert("Failed to resolve tool approval: " + err);
    } finally {
      setApprovalBusy(false);
    }
  };

  return (
    <div className="app-container">
      {/* 1. Left Sidebar panel */}
      <Sidebar
        chats={chats}
        activeChatId={activeChatId}
        processingChatIds={processingChatIds}
        onSelectChat={handleSelectChat}
        onNewChat={handleNewChat}
        onRenameChat={handleRenameChat}
        onDeleteChat={handleDeleteChat}
        workspacePath={workspacePath}
        onSelectWorkspace={handleSelectWorkspace}
        onOpenKnowledge={handleOpenKnowledge}
        config={config}
        onSaveConfig={handleSaveConfig}
        onStartCodexLogin={handleStartCodexLogin}
        onLogoutCodex={handleLogoutCodex}
        isCodexLoginBusy={isCodexLoginBusy}
        cavemanMode={cavemanMode}
        onToggleCaveman={() => setCavemanMode(prev => !prev)}
      />

      {/* 2. Central chat window */}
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
      />

      {/* 3. Right Agent Tracker panel */}
      <AgentTracker
      agents={agentStates}
      logs={logs}
      toolCalls={toolCalls}
      tokenStats={tokenStats}
      cavemanMode={cavemanMode}
      />
      {showCheckpointFiles && (
        <div style={checkpointStyles.overlay}>
          <div style={checkpointStyles.modal}>
            <div style={checkpointStyles.header}>
              <div>
                <div style={checkpointStyles.eyebrow}>Checkpoint files</div>
                <h3 style={checkpointStyles.title}>Turn #{checkpointTurnId}</h3>
              </div>
              <button
                className="btn btn-secondary"
                onClick={() => setShowCheckpointFiles(false)}
                disabled={checkpointBusy}
              >
                Close
              </button>
            </div>
            <div style={checkpointStyles.toolbar}>
              <div style={checkpointStyles.segmented}>
                {(["before", "after"] as const).map((target) => (
                  <button
                    key={target}
                    type="button"
                    className={`btn ${checkpointRestoreTarget === target ? "btn-primary" : "btn-secondary"}`}
                    onClick={() => setCheckpointRestoreTarget(target)}
                    disabled={checkpointBusy}
                  >
                    {target}
                  </button>
                ))}
              </div>
              <input
                className="input-text"
                style={checkpointStyles.search}
                placeholder="Filter files or status..."
                value={checkpointFilter}
                onChange={(event) => setCheckpointFilter(event.target.value)}
              />
              <span style={checkpointStyles.count}>{visibleCheckpointFiles.length} / {checkpointFiles.length} files</span>
            </div>
            <div style={checkpointStyles.list}>
              {checkpointBusy && checkpointFiles.length === 0 ? (
                <div style={checkpointStyles.empty}>Loading checkpoint files...</div>
              ) : visibleCheckpointFiles.length === 0 ? (
                <div style={checkpointStyles.empty}>No checkpoint files match the current filter.</div>
              ) : visibleCheckpointFiles.map((file) => (
                  <div key={file.relative_path} style={checkpointStyles.row}>
                    <div style={checkpointStyles.fileInfo}>
                      <strong>{file.relative_path}</strong>
                      <span>
                        <span style={checkpointStyles.status}>{file.status}</span>
                        {checkpointSizeLabel(file)}
                      </span>
                    </div>
                    <button
                      type="button"
                      className="btn btn-secondary"
                      onClick={() => handleRestoreCheckpointFile(file.relative_path)}
                      disabled={checkpointBusy}
                    >
                      {checkpointActionLabel(file)}
                    </button>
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
              <div>
                <div style={knowledgeStyles.eyebrow}>Project knowledge</div>
                <h3 style={knowledgeStyles.title}>{knowledgeTab}</h3>
              </div>
              <button className="btn btn-secondary" onClick={() => setShowKnowledge(false)}>Close</button>
            </div>
            <div style={knowledgeStyles.tabs}>
              {(["memory", "skills", "permissions"] as const).map((tab) => (
                <button
                  key={tab}
                  type="button"
                  className={`btn ${knowledgeTab === tab ? "btn-primary" : "btn-secondary"}`}
                  onClick={() => setKnowledgeTab(tab)}
                >
                  {tab}
                </button>
              ))}
              <button className="btn btn-secondary" onClick={loadKnowledge} disabled={knowledgeBusy}>Refresh</button>
            </div>
            <div style={knowledgeStyles.body}>
              {knowledgeTab === "memory" && (
                <div style={knowledgeStyles.grid}>
                  <div style={knowledgeStyles.list}>
                    {memories.length === 0 ? (
                      <div style={knowledgeStyles.empty}>No durable memories saved.</div>
                    ) : memories.map((memory) => (
                      <button
                        key={memory.id}
                        type="button"
                        style={knowledgeStyles.item}
                        onClick={() => setMemoryDraft(memory)}
                      >
                        <strong>{memory.key}</strong>
                        <span>{memory.agent_id}</span>
                        <p>{memory.observation}</p>
                      </button>
                    ))}
                  </div>
                  <div style={knowledgeStyles.editor}>
                    <input
                      className="input-text"
                      placeholder="Agent id"
                      value={memoryDraft.agent_id}
                      onChange={(e) => setMemoryDraft({ ...memoryDraft, agent_id: e.target.value })}
                    />
                    <input
                      className="input-text"
                      placeholder="Memory key"
                      value={memoryDraft.key}
                      onChange={(e) => setMemoryDraft({ ...memoryDraft, key: e.target.value })}
                    />
                    <textarea
                      style={knowledgeStyles.textarea}
                      placeholder="Observation"
                      value={memoryDraft.observation}
                      onChange={(e) => setMemoryDraft({ ...memoryDraft, observation: e.target.value })}
                    />
                    <div style={knowledgeStyles.actions}>
                      <button className="btn btn-secondary" onClick={() => setMemoryDraft({ agent_id: "ceo", key: "", observation: "", timestamp: "" })}>New</button>
                      <button className="btn btn-secondary" onClick={() => handleDeleteMemory(memoryDraft.id)} disabled={!memoryDraft.id}>Delete</button>
                      <button className="btn btn-primary" onClick={handleSaveMemory}>Save memory</button>
                    </div>
                  </div>
                </div>
              )}
              {knowledgeTab === "skills" && (
                <div style={knowledgeStyles.grid}>
                  <div style={knowledgeStyles.list}>
                    {skills.length === 0 ? (
                      <div style={knowledgeStyles.empty}>No project skills in .codemycode/skills.</div>
                    ) : skills.map((skill) => (
                      <button
                        key={skill.name}
                        type="button"
                        style={knowledgeStyles.item}
                        onClick={() => setSkillDraft(skill)}
                      >
                        <strong>{skill.name}</strong>
                        <p>{skill.content.slice(0, 180)}</p>
                      </button>
                    ))}
                  </div>
                  <div style={knowledgeStyles.editor}>
                    <input
                      className="input-text"
                      placeholder="skill-name"
                      value={skillDraft.name}
                      onChange={(e) => setSkillDraft({ ...skillDraft, name: e.target.value })}
                    />
                    <textarea
                      style={knowledgeStyles.textareaLarge}
                      placeholder={"---\nwhen_to_use: React, Rust, auth\n---\nSkill instructions..."}
                      value={skillDraft.content}
                      onChange={(e) => setSkillDraft({ ...skillDraft, content: e.target.value })}
                    />
                    <div style={knowledgeStyles.actions}>
                      <button className="btn btn-secondary" onClick={() => setSkillDraft({ name: "", content: "", updated_at: "" })}>New</button>
                      <button className="btn btn-secondary" onClick={() => handleDeleteSkill(skillDraft.name)} disabled={!skillDraft.name}>Delete</button>
                      <button className="btn btn-primary" onClick={handleSaveSkill}>Save skill</button>
                    </div>
                  </div>
                </div>
              )}
              {knowledgeTab === "permissions" && (
                <div style={knowledgeStyles.ruleList}>
                  {permissionRules.length === 0 ? (
                    <div style={knowledgeStyles.empty}>No remembered tool permission rules.</div>
                  ) : permissionRules.map((rule) => (
                    <div key={rule.id} style={knowledgeStyles.ruleRow}>
                      <div>
                        <strong>{rule.tool_name}</strong>
                        <span style={knowledgeStyles.ruleDecision}>{rule.decision}</span>
                        <span style={knowledgeStyles.ruleDecision}>{rule.scope}</span>
                        {rule.pattern && <span style={knowledgeStyles.ruleDecision}>{rule.pattern}</span>}
                        <pre style={knowledgeStyles.ruleInput}>{formatApprovalInput(rule.input)}</pre>
                      </div>
                      <button className="btn btn-secondary" onClick={() => handleDeletePermissionRule(rule.id)}>Delete</button>
                    </div>
                  ))}
                </div>
              )}
            </div>
          </div>
        </div>
      )}
      {pendingToolApproval && (
        <div style={approvalStyles.overlay}>
          <div style={approvalStyles.modal}>
            <div style={approvalStyles.header}>
              <div>
                <div style={approvalStyles.eyebrow}>Tool approval</div>
                <h3 style={approvalStyles.title}>{pendingToolApproval.tool_name}</h3>
              </div>
              <span style={approvalStyles.agentBadge}>{pendingToolApproval.agent_id}</span>
            </div>
            <p style={approvalStyles.risk}>{pendingToolApproval.risk}</p>
            {pendingToolApproval.preview && (
              <div style={approvalStyles.previewBlock}>
                <div style={approvalStyles.previewTitle}>Preview</div>
                <div style={approvalStyles.preview}>{renderApprovalPreview(pendingToolApproval.preview)}</div>
              </div>
            )}
            <label style={approvalStyles.rememberRow}>
              <input
                type="checkbox"
                checked={rememberToolDecision}
                onChange={(event) => setRememberToolDecision(event.target.checked)}
                disabled={approvalBusy}
              />
              <span>Remember this decision</span>
            </label>
            {rememberToolDecision && (
              <select
                style={approvalStyles.scopeSelect}
                value={rememberToolScope}
                onChange={(event) => setRememberToolScope(event.target.value as "exact" | "path_prefix")}
                disabled={approvalBusy}
              >
                <option value="exact">Exact tool input only</option>
                {["create_dir", "create_file", "write_file", "append_file", "edit_file"].includes(pendingToolApproval.tool_name) && (
                  <option value="path_prefix">Same target directory</option>
                )}
              </select>
            )}
            <pre style={approvalStyles.input}>{formatApprovalInput(pendingToolApproval.input)}</pre>
            <div style={approvalStyles.actions}>
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => handleResolveToolApproval(false)}
                disabled={approvalBusy}
              >
                Reject
              </button>
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => handleResolveToolApproval(true)}
                disabled={approvalBusy}
              >
                Approve
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

const checkpointStyles: Record<string, CSSProperties> = {
  overlay: {
    position: "fixed",
    inset: 0,
    background: "rgba(2, 6, 23, 0.72)",
    backdropFilter: "blur(10px)",
    zIndex: 46,
    display: "flex",
    alignItems: "center",
    justifyContent: "center",
    padding: "24px",
  },
  modal: {
    width: "min(820px, 100%)",
    height: "min(680px, 86vh)",
    background: "var(--bg-secondary)",
    border: "1px solid var(--border-color)",
    borderRadius: "8px",
    boxShadow: "0 24px 80px rgba(0,0,0,0.42)",
    display: "flex",
    flexDirection: "column",
    overflow: "hidden",
  },
  header: {
    padding: "18px 20px",
    borderBottom: "1px solid var(--border-color)",
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "16px",
  },
  eyebrow: {
    fontSize: "11px",
    color: "var(--text-muted)",
    textTransform: "uppercase",
    fontWeight: 700,
  },
  title: {
    margin: "4px 0 0",
    fontSize: "18px",
    fontFamily: "var(--font-title)",
  },
  toolbar: {
    padding: "12px 20px",
    borderBottom: "1px solid var(--border-color)",
    display: "flex",
    alignItems: "center",
    gap: "12px",
  },
  segmented: {
    display: "flex",
    alignItems: "center",
    gap: "6px",
  },
  search: {
    flex: 1,
    minWidth: 0,
  },
  count: {
    color: "var(--text-muted)",
    fontSize: "12px",
    whiteSpace: "nowrap",
  },
  list: {
    flex: 1,
    minHeight: 0,
    overflowY: "auto",
    padding: "14px 20px",
    display: "flex",
    flexDirection: "column",
    gap: "8px",
  },
  row: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "14px",
    padding: "12px",
    borderRadius: "8px",
    border: "1px solid var(--border-color)",
    background: "var(--bg-card)",
  },
  fileInfo: {
    minWidth: 0,
    display: "flex",
    flexDirection: "column",
    gap: "4px",
    color: "var(--text-primary)",
    overflowWrap: "anywhere",
  },
  status: {
    display: "inline-block",
    minWidth: "76px",
    marginRight: "8px",
    color: "var(--text-muted)",
    textTransform: "uppercase",
    fontSize: "11px",
    fontWeight: 700,
  },
  empty: {
    color: "var(--text-muted)",
    border: "1px dashed var(--border-color)",
    borderRadius: "8px",
    padding: "18px",
    textAlign: "center",
  },
};

const approvalStyles: Record<string, CSSProperties> = {
  overlay: {
    position: "fixed",
    inset: 0,
    background: "rgba(2, 6, 23, 0.72)",
    backdropFilter: "blur(10px)",
    zIndex: 50,
    display: "flex",
    alignItems: "center",
    justifyContent: "center",
    padding: "24px",
  },
  modal: {
    width: "min(620px, 100%)",
    maxHeight: "80vh",
    overflow: "hidden",
    background: "var(--bg-secondary)",
    border: "1px solid var(--border-color)",
    borderRadius: "8px",
    boxShadow: "0 24px 80px rgba(0,0,0,0.42)",
    display: "flex",
    flexDirection: "column",
  },
  header: {
    padding: "18px 20px",
    borderBottom: "1px solid var(--border-color)",
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "16px",
  },
  eyebrow: {
    fontSize: "11px",
    color: "var(--text-muted)",
    textTransform: "uppercase",
    fontWeight: 700,
  },
  title: {
    margin: "4px 0 0",
    fontSize: "18px",
    fontFamily: "var(--font-title)",
  },
  agentBadge: {
    fontSize: "12px",
    color: "var(--text-secondary)",
    background: "var(--bg-card)",
    border: "1px solid var(--border-color)",
    borderRadius: "999px",
    padding: "5px 10px",
  },
  risk: {
    margin: 0,
    padding: "16px 20px 0",
    color: "var(--text-secondary)",
    fontSize: "13px",
    lineHeight: 1.5,
  },
  previewBlock: {
    margin: "16px 20px 0",
    border: "1px solid var(--border-color)",
    borderRadius: "8px",
    overflow: "hidden",
    background: "rgba(15,23,42,0.55)",
  },
  previewTitle: {
    padding: "9px 12px",
    borderBottom: "1px solid var(--border-color)",
    color: "var(--text-muted)",
    fontSize: "11px",
    fontWeight: 700,
    textTransform: "uppercase",
  },
  preview: {
    margin: 0,
    padding: "12px",
    maxHeight: "260px",
    overflow: "auto",
    color: "var(--text-primary)",
    fontFamily: "var(--font-mono)",
    fontSize: "12px",
    whiteSpace: "pre",
  },
  diffLine: {
    minHeight: "18px",
    padding: "1px 6px",
    borderRadius: "4px",
  },
  diffHeader: {
    color: "var(--text-muted)",
    fontWeight: 700,
    background: "rgba(255,255,255,0.04)",
  },
  diffAdded: {
    color: "#b7f7c2",
    background: "rgba(34, 197, 94, 0.16)",
  },
  diffRemoved: {
    color: "#fecaca",
    background: "rgba(239, 68, 68, 0.16)",
  },
  rememberRow: {
    display: "flex",
    alignItems: "center",
    gap: "10px",
    margin: "14px 20px 0",
    color: "var(--text-secondary)",
    fontSize: "12px",
  },
  scopeSelect: {
    margin: "10px 20px 0",
    height: "34px",
    borderRadius: "8px",
    border: "1px solid var(--border-color)",
    background: "var(--bg-card)",
    color: "var(--text-primary)",
    padding: "0 10px",
    fontSize: "12px",
  },
  input: {
    margin: "16px 20px",
    padding: "14px",
    maxHeight: "300px",
    overflow: "auto",
    background: "rgba(0,0,0,0.28)",
    border: "1px solid var(--border-color)",
    borderRadius: "8px",
    color: "var(--text-primary)",
    fontFamily: "var(--font-mono)",
    fontSize: "12px",
    whiteSpace: "pre-wrap",
  },
  actions: {
    padding: "16px 20px",
    borderTop: "1px solid var(--border-color)",
    display: "flex",
    justifyContent: "flex-end",
    gap: "10px",
  },
};

const knowledgeStyles: Record<string, CSSProperties> = {
  overlay: {
    position: "fixed",
    inset: 0,
    background: "rgba(2, 6, 23, 0.72)",
    backdropFilter: "blur(10px)",
    zIndex: 45,
    display: "flex",
    alignItems: "center",
    justifyContent: "center",
    padding: "24px",
  },
  modal: {
    width: "min(980px, 100%)",
    height: "min(760px, 88vh)",
    background: "var(--bg-secondary)",
    border: "1px solid var(--border-color)",
    borderRadius: "8px",
    boxShadow: "0 24px 80px rgba(0,0,0,0.42)",
    display: "flex",
    flexDirection: "column",
    overflow: "hidden",
  },
  header: {
    padding: "18px 20px",
    borderBottom: "1px solid var(--border-color)",
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
  },
  eyebrow: {
    fontSize: "11px",
    color: "var(--text-muted)",
    textTransform: "uppercase",
    fontWeight: 700,
  },
  title: {
    margin: "4px 0 0",
    fontSize: "18px",
    textTransform: "capitalize",
    fontFamily: "var(--font-title)",
  },
  tabs: {
    padding: "12px 20px",
    borderBottom: "1px solid var(--border-color)",
    display: "flex",
    gap: "8px",
  },
  body: {
    flex: 1,
    overflow: "hidden",
    padding: "20px",
  },
  grid: {
    display: "grid",
    gridTemplateColumns: "minmax(260px, 0.8fr) minmax(360px, 1.2fr)",
    gap: "16px",
    height: "100%",
  },
  list: {
    minHeight: 0,
    overflowY: "auto",
    display: "flex",
    flexDirection: "column",
    gap: "8px",
  },
  item: {
    textAlign: "left",
    padding: "12px",
    borderRadius: "8px",
    border: "1px solid var(--border-color)",
    background: "var(--bg-card)",
    color: "var(--text-primary)",
    cursor: "pointer",
  },
  editor: {
    minHeight: 0,
    display: "flex",
    flexDirection: "column",
    gap: "10px",
  },
  textarea: {
    minHeight: "180px",
    resize: "vertical",
    borderRadius: "8px",
    border: "1px solid var(--border-color)",
    background: "var(--bg-card)",
    color: "var(--text-primary)",
    padding: "12px",
    fontFamily: "var(--font-mono)",
  },
  textareaLarge: {
    flex: 1,
    minHeight: "320px",
    resize: "none",
    borderRadius: "8px",
    border: "1px solid var(--border-color)",
    background: "var(--bg-card)",
    color: "var(--text-primary)",
    padding: "12px",
    fontFamily: "var(--font-mono)",
  },
  actions: {
    display: "flex",
    justifyContent: "flex-end",
    gap: "8px",
  },
  empty: {
    color: "var(--text-muted)",
    border: "1px dashed var(--border-color)",
    borderRadius: "8px",
    padding: "18px",
    textAlign: "center",
  },
  ruleList: {
    height: "100%",
    overflowY: "auto",
    display: "flex",
    flexDirection: "column",
    gap: "10px",
  },
  ruleRow: {
    display: "flex",
    alignItems: "flex-start",
    justifyContent: "space-between",
    gap: "16px",
    padding: "12px",
    borderRadius: "8px",
    border: "1px solid var(--border-color)",
    background: "var(--bg-card)",
  },
  ruleDecision: {
    marginLeft: "8px",
    color: "var(--text-muted)",
    fontSize: "12px",
  },
  ruleInput: {
    margin: "8px 0 0",
    maxHeight: "120px",
    overflow: "auto",
    whiteSpace: "pre-wrap",
    color: "var(--text-secondary)",
    fontFamily: "var(--font-mono)",
    fontSize: "11px",
  },
};

export default App;
