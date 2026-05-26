import { useState, useEffect } from "react";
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
  model: string;
}

export interface ChatSession {
  id: String;
  title: String;
  created_at: String;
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

export interface WorkspaceFileEntry {
  name: string;
  relative_path: string;
  is_dir: boolean;
  depth: number;
}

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

const emptyTokenStats = (): TokenStats => ({
  calls: 0,
  prompt_tokens: 0,
  completion_tokens: 0,
  total_tokens: 0,
  caveman_calls: 0,
  caveman_completion_tokens: 0,
  estimated_saved_tokens: 0,
});

function App() {
  const [workspacePath, setWorkspacePath] = useState<string>("");
  const [chats, setChats] = useState<ChatSession[]>([]);
  const [workspaceFiles, setWorkspaceFiles] = useState<WorkspaceFileEntry[]>([]);
  const [activeChatId, setActiveChatId] = useState<string | null>(null);
  const [activeBranchId, setActiveBranchId] = useState<string | null>(null);
  const [activeTurnId, setActiveTurnId] = useState<number | null>(null);
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [branches, setBranches] = useState<ChatBranch[]>([]);
  const [turns, setTurns] = useState<ChatTurn[]>([]);
  const [isProcessing, setIsProcessing] = useState<boolean>(false);
  const [cavemanMode, setCavemanMode] = useState<boolean>(true);
  const [historyMode, setHistoryMode] = useState<HistoryMode>("replace");
  const [agentStates, setAgentStates] = useState<AgentState[]>([]);
  const [logs, setLogs] = useState<string[]>([]);
  const [tokenStats, setTokenStats] = useState<TokenStats>(emptyTokenStats);
  const [isCodexLoginBusy, setIsCodexLoginBusy] = useState<boolean>(false);
  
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
    model: "google/gemini-2.5-flash",
  });

  const applyChatState = (state: ChatState) => {
    setActiveChatId(state.chat_id);
    setActiveBranchId(state.active_branch_id ?? null);
    setActiveTurnId(state.active_turn_id ?? null);
    setBranches(state.branches);
    setTurns(state.turns);
    setMessages(state.messages);
  };

  // Load configuration on mount
  useEffect(() => {
    async function loadConfig() {
      try {
        const loaded: LlmConfig = await invoke("load_config");
        setConfig(loaded);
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
        if (payload.chat_id === activeChatId) {
          setAgentStates(payload.active_agents);
          setLogs(prev => [...prev, payload.current_log]);
          if (payload.token_metrics) {
            const metrics = payload.token_metrics as TokenMetrics;
            setTokenStats(prev => ({
              calls: prev.calls + 1,
              prompt_tokens: prev.prompt_tokens + metrics.prompt_tokens,
              completion_tokens: prev.completion_tokens + metrics.completion_tokens,
              total_tokens: prev.total_tokens + metrics.total_tokens,
              caveman_calls: prev.caveman_calls + (metrics.caveman_mode ? 1 : 0),
              caveman_completion_tokens: prev.caveman_completion_tokens + (metrics.caveman_mode ? metrics.completion_tokens : 0),
              estimated_saved_tokens: prev.estimated_saved_tokens + metrics.estimated_saved_tokens,
            }));
          }
        }
      });
    }

    if (activeChatId) {
      setupListener();
    }

    return () => {
      if (unlisten) {
        unlisten();
      }
    };
  }, [activeChatId]);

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
      const chatSessions: ChatSession[] = await invoke("select_project", { projectPath: path });
      const files: WorkspaceFileEntry[] = await invoke("list_workspace_files", { workspacePath: path });
      setWorkspacePath(path);
      setChats(chatSessions);
      setWorkspaceFiles(files);
      setActiveBranchId(null);
      setActiveTurnId(null);
      setBranches([]);
      setTurns([]);
      setAgentStates([]);
      setTokenStats(emptyTokenStats());
      setLogs(["Workspace opened. Selected: " + path]);
      if (chatSessions.length > 0) {
        await handleSelectChat(chatSessions[0].id as string);
      } else {
        setActiveChatId(null);
        setMessages([]);
      }
    } catch (err) {
      alert("Error: " + err);
    }
  };

  // Create new session
  const handleNewChat = async () => {
    if (!workspacePath) return;
    const title = window.prompt("Enter session title:", "Session " + (chats.length + 1));
    if (!title) return;

    const id = "chat_" + Date.now();
    try {
      await invoke("create_chat", { id, title });
      // Reload sessions list
      const updated: ChatSession[] = await invoke("get_chats");
      setChats(updated);
      handleSelectChat(id);
    } catch (err) {
      alert("Failed to create chat: " + err);
    }
  };

  // Delete session
  const handleDeleteChat = async (id: string) => {
    if (!window.confirm("Are you sure you want to delete this session?")) return;
    try {
      await invoke("delete_chat", { id });
      const updated: ChatSession[] = await invoke("get_chats");
      setChats(updated);
      if (activeChatId === id) {
        setActiveChatId(null);
        setActiveBranchId(null);
        setActiveTurnId(null);
        setMessages([]);
        setBranches([]);
        setTurns([]);
        setAgentStates([]);
        setTokenStats(emptyTokenStats());
      }
    } catch (err) {
      alert("Failed to delete chat: " + err);
    }
  };

  // Select session
  const handleSelectChat = async (id: string) => {
    try {
      const state: ChatState = await invoke("get_chat_state", { chatId: id });
      applyChatState(state);

      // Hydrate counters from DB
      const activations: any[] = await invoke("get_agent_activations", { chatId: id });
      
      // Calculate counts and statuses
      const counts: Record<string, { count: number; status: string; display_name: string }> = {};
      
      // Map initial state list
      activations.forEach(act => {
        const agentId = act.agent_id;
        if (!counts[agentId]) {
          counts[agentId] = {
            count: 0,
            status: "done",
            display_name: agentId.replace("-", " ").toUpperCase(),
          };
        }
        counts[agentId].count += 1;
        counts[agentId].status = act.status;
      });

      const restoredStates = Object.entries(counts).map(([agentId, data]) => ({
        agent_id: agentId,
        display_name: data.display_name,
        status: data.status,
        activation_count: data.count,
        last_action: "Loaded from history",
      }));

      setAgentStates(restoredStates);
      setTokenStats(emptyTokenStats());
      setLogs(["Session loaded: " + id]);
    } catch (err) {
      alert("Failed to select chat: " + err);
    }
  };

  // Send message
  const handleSendMessage = async (text: string) => {
    if (!activeChatId || isProcessing) return;
    setIsProcessing(true);
    setLogs(prev => [...prev, "User: " + text]);

    try {
      const state: ChatState = await invoke("send_user_message", {
        chatId: activeChatId,
        workspacePath,
        userInput: text,
        config,
        cavemanMode,
        historyMode,
      });
      applyChatState(state);
      const files: WorkspaceFileEntry[] = await invoke("list_workspace_files", { workspacePath });
      setWorkspaceFiles(files);
      setLogs(prev => [...prev, "CEO: Task completed."]);
    } catch (err) {
      setLogs(prev => [...prev, "Execution Error: " + err]);
      try {
        const state: ChatState = await invoke("get_chat_state", { chatId: activeChatId });
        applyChatState(state);
      } catch {
        // Keep the visible state unchanged if reloading the failed turn also fails.
      }
    } finally {
      setIsProcessing(false);
    }
  };

  const handleRestoreTurn = async (turnId: number) => {
    if (!activeChatId || isProcessing) return;
    setIsProcessing(true);
    setLogs(prev => [...prev, "Restoring checkpoint for turn #" + turnId]);
    try {
      const state: ChatState = await invoke("restore_chat_turn", { chatId: activeChatId, turnId });
      applyChatState(state);
      if (workspacePath) {
        const files: WorkspaceFileEntry[] = await invoke("list_workspace_files", { workspacePath });
        setWorkspaceFiles(files);
      }
      setLogs(prev => [...prev, "Checkpoint restored."]);
    } catch (err) {
      alert("Failed to restore turn: " + err);
      setLogs(prev => [...prev, "Restore failed: " + err]);
    } finally {
      setIsProcessing(false);
    }
  };

  const handleForkTurn = async (turnId: number) => {
    if (!activeChatId || isProcessing) return;
    try {
      const state: ChatState = await invoke("fork_chat_at_turn", { chatId: activeChatId, turnId });
      applyChatState(state);
      setHistoryMode("replace");
      setLogs(prev => [...prev, "Fork created from turn #" + turnId]);
    } catch (err) {
      alert("Failed to fork turn: " + err);
    }
  };

  // Save config settings
  const handleSaveConfig = async (newConfig: LlmConfig) => {
    try {
      await invoke("save_config", { config: newConfig });
      setConfig(newConfig);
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

  return (
    <div className="app-container">
      {/* 1. Left Sidebar panel */}
      <Sidebar
        chats={chats}
        activeChatId={activeChatId}
        onSelectChat={handleSelectChat}
        onNewChat={handleNewChat}
        onDeleteChat={handleDeleteChat}
        workspacePath={workspacePath}
        workspaceFiles={workspaceFiles}
        onSelectWorkspace={handleSelectWorkspace}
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
        onForkTurn={handleForkTurn}
        onSendMessage={handleSendMessage}
        isProcessing={isProcessing}
        workspacePath={workspacePath}
      />

      {/* 3. Right Agent Tracker panel */}
      <AgentTracker
        agents={agentStates}
        logs={logs}
        tokenStats={tokenStats}
        cavemanMode={cavemanMode}
      />
    </div>
  );
}

export default App;
