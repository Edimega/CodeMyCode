import { useEffect, useRef, useState } from "react";
import type { CSSProperties, FormEvent, ReactNode } from "react";
import codeMyCodeLogo from "../assets/codemycode-logo.svg";
import { useI18n } from "../i18n/I18nContext";
import { PROVIDER_LABEL_KEYS, type MessageKey } from "../i18n/messages";
import {
  modelEntriesForConnection,
  type CapabilityDecision,
  type ChatBranch,
  type ChatMessage,
  type ChatRuntimeSettings,
  type ChatRuntimeSettingsPatch,
  type ChatTurn,
  type ExecutionMode,
  type HistoryMode,
  type LlmConfig,
  type ModelCatalog,
  type ProviderConnection,
} from "../ipc/contracts";

const safeExternalHref = (value: string): string | null => {
  try {
    const url = new URL(value);
    return url.protocol === "https:" || url.protocol === "http:" ? url.toString() : null;
  } catch {
    return null;
  }
};

interface ChatWindowProps {
  chatId: string | null;
  messages: ChatMessage[];
  turns: ChatTurn[];
  branches: ChatBranch[];
  activeTurnId: number | null;
  activeBranchId: string | null;
  historyMode: HistoryMode;
  onHistoryModeChange: (mode: HistoryMode) => void;
  onRestoreTurn: (turnId: number) => void;
  onOpenCheckpointFiles: (turnId: number) => void;
  onForkTurn: (turnId: number) => void;
  onReusePrompt: (turnId: number, prompt: string) => Promise<string | null>;
  onStopAgents: () => void;
  onCreateChat: () => void;
  onSendMessage: (text: string) => Promise<boolean>;
  isProcessing: boolean;
  workspacePath: string;
  config: LlmConfig;
  runtimeSettings: ChatRuntimeSettings | null;
  settingsBusy: boolean;
  settingsError: string | null;
  onRuntimeSettingsChange: (patch: ChatRuntimeSettingsPatch) => Promise<void>;
  onRuntimeSettingsRetry: () => Promise<void>;
  modelCatalogs: Record<string, ModelCatalog>;
  catalogLoading: Record<string, boolean>;
  onDiscoverModels: (connectionId: string) => Promise<void>;
}

export const ChatWindow = ({
  chatId,
  messages,
  turns,
  branches,
  activeTurnId,
  activeBranchId,
  historyMode,
  onHistoryModeChange,
  onRestoreTurn,
  onOpenCheckpointFiles,
  onForkTurn,
  onReusePrompt,
  onStopAgents,
  onCreateChat,
  onSendMessage,
  isProcessing,
  workspacePath,
  config,
  runtimeSettings,
  settingsBusy,
  settingsError,
  onRuntimeSettingsChange,
  onRuntimeSettingsRetry,
  modelCatalogs,
  catalogLoading,
  onDiscoverModels,
}: ChatWindowProps) => {
  const { t } = useI18n();
  const connectionLabel = (connection: ProviderConnection): string => {
    const displayName = connection.display_name.trim();
    if (displayName && displayName !== connection.id && !(connection.id === "local" && displayName === "Local OpenAI-compatible") && !(connection.provider === "OpenAiCompatible" && ["Conexión OpenAI compatible", "Custom OpenAI-compatible"].includes(displayName))) return displayName;
    return connection.id === "local"
      ? t("sidebar.defaultLocalConnectionName")
      : t("sidebar.defaultConnectionName", { id: connection.id });
  };
  const [input, setInput] = useState("");
  const [modelDraft, setModelDraft] = useState(runtimeSettings?.route.model ?? "");
  const [showSafety, setShowSafety] = useState(false);
  const messagesEndRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    setModelDraft(runtimeSettings?.route.model ?? "");
  }, [runtimeSettings?.route.model]);

  useEffect(() => {
    messagesEndRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [messages, isProcessing]);

  const handleSend = async (event: FormEvent) => {
    event.preventDefault();
    if (!input.trim() || !runtimeSettings || !modelDraft.trim() || isProcessing || settingsBusy) return;
    const accepted = await onSendMessage(input.trim());
    if (accepted) setInput("");
  };

  const handleReusePrompt = async (turnId: number, prompt: string) => {
    if (isProcessing) return;
    const reused = await onReusePrompt(turnId, prompt);
    if (reused) setInput(reused);
  };

  const handleModelBlur = () => {
    const model = modelDraft.trim();
    if (!runtimeSettings || !model) return;
    if (model !== runtimeSettings.route.model) void onRuntimeSettingsChange({ route: { model } });
  };

  const handleModelChange = (value: string) => {
    setModelDraft(value);
    const model = value.trim();
    if (runtimeSettings && model && model !== runtimeSettings.route.model) {
      void onRuntimeSettingsChange({ route: { model } });
    }
  };

  const handleConnectionChange = (connectionId: string) => {
    const connection = config.runtime.connections.find(item => item.id === connectionId);
    const model = connection?.default_model || runtimeSettings?.route.model || "";
    setModelDraft(model);
    void onRuntimeSettingsChange({ route: { connection_id: connectionId, model } });
  };

  const senderLabel = (sender: string): string => {
    if (sender === "user") return t("app.userLabel");
    if (sender === "assistant") return t("chat.assistantLabel");
    return sender;
  };

  const selectedConnection = config.runtime.connections.find(connection => connection.id === runtimeSettings?.route.connection_id);
  const modelEntries = modelEntriesForConnection(selectedConnection, selectedConnection ? modelCatalogs[selectedConnection.id] : undefined, modelDraft);

  const renderInlineMarkdown = (text: string): ReactNode[] => {
    const nodes: ReactNode[] = [];
    const tokenPattern = /(`[^`]+`|\*\*[^*]+\*\*|\*[^*]+\*|\[[^\]]+\]\([^)]+\))/g;
    let lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = tokenPattern.exec(text)) !== null) {
      if (match.index > lastIndex) nodes.push(text.slice(lastIndex, match.index));
      const token = match[0];
      const key = `${match.index}-${token}`;
      if (token.startsWith("`")) nodes.push(<code key={key} style={styles.inlineCode}>{token.slice(1, -1)}</code>);
      else if (token.startsWith("**")) nodes.push(<strong key={key}>{token.slice(2, -2)}</strong>);
      else if (token.startsWith("*")) nodes.push(<em key={key}>{token.slice(1, -1)}</em>);
      else {
        const link = token.match(/^\[([^\]]+)\]\(([^)]+)\)$/);
        const href = link ? safeExternalHref(link[2]) : null;
        nodes.push(link && href ? <a key={key} href={href} target="_blank" rel="noreferrer" style={styles.link}>{link[1]}</a> : link?.[1] ?? token);
      }
      lastIndex = tokenPattern.lastIndex;
    }
    if (lastIndex < text.length) nodes.push(text.slice(lastIndex));
    return nodes;
  };

  const renderMarkdownBlocks = (content: string, keyPrefix: string): ReactNode[] => {
    const lines = content.split("\n");
    const blocks: React.ReactNode[] = [];
    let index = 0;
    while (index < lines.length) {
      const line = lines[index];
      if (!line.trim()) { blocks.push(<div key={`${keyPrefix}-spacer-${index}`} style={styles.markdownSpacer} />); index += 1; continue; }
      const heading = line.match(/^(#{1,4})\s+(.+)$/);
      if (heading) { const headingStyle = heading[1].length <= 2 ? styles.markdownHeadingLarge : styles.markdownHeading; blocks.push(<div key={`${keyPrefix}-heading-${index}`} style={headingStyle}>{renderInlineMarkdown(heading[2])}</div>); index += 1; continue; }
      if (/^\s*[-*]\s+/.test(line)) {
        const items: string[] = [];
        while (index < lines.length && /^\s*[-*]\s+/.test(lines[index])) { items.push(lines[index].replace(/^\s*[-*]\s+/, "")); index += 1; }
        blocks.push(<ul key={`${keyPrefix}-ul-${index}`} style={styles.markdownList}>{items.map((item, itemIndex) => <li key={itemIndex}>{renderInlineMarkdown(item)}</li>)}</ul>);
        continue;
      }
      if (/^\s*\d+\.\s+/.test(line)) {
        const items: string[] = [];
        while (index < lines.length && /^\s*\d+\.\s+/.test(lines[index])) { items.push(lines[index].replace(/^\s*\d+\.\s+/, "")); index += 1; }
        blocks.push(<ol key={`${keyPrefix}-ol-${index}`} style={styles.markdownList}>{items.map((item, itemIndex) => <li key={itemIndex}>{renderInlineMarkdown(item)}</li>)}</ol>);
        continue;
      }
      if (/^>\s?/.test(line)) {
        const quoteLines: string[] = [];
        while (index < lines.length && /^>\s?/.test(lines[index])) { quoteLines.push(lines[index].replace(/^>\s?/, "")); index += 1; }
        blocks.push(<blockquote key={`${keyPrefix}-quote-${index}`} style={styles.blockquote}>{quoteLines.map((quote, quoteIndex) => <div key={quoteIndex}>{renderInlineMarkdown(quote)}</div>)}</blockquote>);
        continue;
      }
      const paragraphLines = [line];
      index += 1;
      while (index < lines.length && lines[index].trim() && !/^(#{1,4})\s+/.test(lines[index]) && !/^\s*[-*]\s+/.test(lines[index]) && !/^\s*\d+\.\s+/.test(lines[index]) && !/^>\s?/.test(lines[index])) { paragraphLines.push(lines[index]); index += 1; }
      blocks.push(<p key={`${keyPrefix}-p-${index}`} style={styles.paragraph}>{renderInlineMarkdown(paragraphLines.join(" "))}</p>);
    }
    return blocks;
  };

  const renderMessageContent = (content: string) => content.split(/(```[\s\S]*?```)/g).map((part, index) => {
    if (!part.startsWith("```")) return renderMarkdownBlocks(part, `part-${index}`);
    const match = part.match(/```([\w-]*)\n?([\s\S]*?)```/);
    const languageLabel = match?.[1] ?? "";
    const code = match?.[2] ?? part.slice(3, -3);
    return <div key={index} style={styles.codeContainer}>{languageLabel && <div style={styles.codeHeader}>{languageLabel}</div>}<pre style={styles.pre}><code>{code.trim()}</code></pre></div>;
  });

  if (!chatId) return <div style={styles.emptyContainer}><div style={styles.emptyWrapper}><img src={codeMyCodeLogo} alt="" style={styles.emptyLogo} /><h2 style={styles.emptyTitle}>{t("chat.welcomeTitle")}</h2><p style={styles.emptySubtitle}>{t("chat.welcomeDescription")}</p>{workspacePath && <div style={styles.workspaceNote}>{t("chat.activeWorkspace")}: <code style={styles.codeNote}>{workspacePath}</code></div>}<button className="btn btn-primary" style={styles.emptyActionBtn} onClick={onCreateChat}>{workspacePath ? t("chat.createChat") : t("chat.openFolder")}</button></div></div>;

  const branchName = branches.find(branch => branch.id === activeBranchId)?.name;

  return <div style={styles.container}>
    <div style={styles.timelineHeader}>
      <div style={styles.branchSummary}><span style={styles.branchLabel}>{t("chat.conversationBranch")}</span><span style={styles.branchName}>{branchName === "main" || !branchName ? t("chat.mainBranch") : branchName}</span></div>
      <div style={styles.runtimeControls}>
        <label style={styles.compactField}><span>{t("chat.chatModel")}</span><select className="input-text" style={styles.compactSelect} value={runtimeSettings?.route.connection_id ?? ""} onChange={event => handleConnectionChange(event.target.value)} disabled={!runtimeSettings}><option value="">{t("common.connection")}</option>{config.runtime.connections.map(connection => <option key={connection.id} value={connection.id} disabled={!connection.enabled}>{connectionLabel(connection)} · {t(PROVIDER_LABEL_KEYS[connection.provider])}</option>)}</select></label>
        <div style={styles.compactModel}><ModelInput value={modelDraft} entries={modelEntries} onChange={handleModelChange} onBlur={handleModelBlur} disabled={!runtimeSettings} id="chat-model-input" /></div>
        <button type="button" className="btn btn-icon" onClick={() => selectedConnection && void onDiscoverModels(selectedConnection.id)} disabled={!selectedConnection || catalogLoading[selectedConnection.id]} title={t("chat.refreshModels")} aria-label={t("chat.refreshModels")}>{catalogLoading[selectedConnection?.id ?? ""] ? "…" : "↻"}</button>
        <label style={styles.compactField}><span>{t("chat.chatLanguage")}</span><select className="input-text" style={styles.languageSelect} value={runtimeSettings?.language ?? "es"} onChange={event => void onRuntimeSettingsChange({ language: event.target.value === "en" ? "en" : "es" })} disabled={!runtimeSettings}><option value="es">{t("common.spanish")}</option><option value="en">{t("common.english")}</option></select></label>
        <button type="button" className={`btn ${showSafety ? "btn-primary" : "btn-secondary"}`} style={styles.safetyButton} onClick={() => setShowSafety(previous => !previous)} disabled={!runtimeSettings}>{t("chat.safety")}</button>
      </div>
      <div style={styles.turnRail}>{turns.length === 0 ? <span style={styles.turnEmpty}>{t("chat.noPrompts")}</span> : turns.map(turn => <button key={turn.id} type="button" style={{ ...styles.turnButton, ...(activeTurnId === turn.id ? styles.turnButtonActive : {}) }} disabled={isProcessing} onClick={() => onRestoreTurn(turn.id)} title={t("chat.restorePromptTitle", { turn: turn.ordinal })}>{turn.ordinal}</button>)}</div>
      <div style={styles.historyControls}><button type="button" className={`btn ${historyMode === "replace" ? "btn-primary" : "btn-secondary"}`} style={styles.historyButton} onClick={() => onHistoryModeChange("replace")} disabled={isProcessing} title={t("chat.replaceHint")}>{t("chat.replace")}</button><button type="button" className={`btn ${historyMode === "fork" ? "btn-primary" : "btn-secondary"}`} style={styles.historyButton} onClick={() => onHistoryModeChange("fork")} disabled={isProcessing} title={t("chat.forkHint")}>{t("chat.fork")}</button>{activeTurnId !== null && <button type="button" className="btn btn-secondary" style={styles.historyButton} disabled={isProcessing} onClick={() => onOpenCheckpointFiles(activeTurnId)} title={t("chat.restoreFilesHint")}>{t("chat.files")}</button>}{activeTurnId !== null && <button type="button" className="btn btn-secondary" style={styles.historyButton} disabled={isProcessing} onClick={() => onForkTurn(activeTurnId)} title={t("chat.createForkHint")}>{t("chat.newFork")}</button>}</div>
    </div>
    {settingsBusy && <div style={styles.settingsStatus}>{t("chat.savingSettings")}</div>}
    {settingsError && <div style={styles.settingsError}><span>{settingsError}</span><button type="button" className="btn btn-secondary" onClick={() => void onRuntimeSettingsRetry()} disabled={settingsBusy}>{t("chat.retrySettings")}</button></div>}
    {showSafety && runtimeSettings && <div style={styles.safetyPanel}><div style={styles.safetyPanelHeader}><div><strong>{t("chat.safetyTitle")}</strong><div style={styles.fieldHint}>{t("chat.safetyDescription")}</div></div><button type="button" className="btn btn-secondary" onClick={() => setShowSafety(false)}>{t("common.close")}</button></div><div style={styles.safetyGrid}><SafetySelect label={t("chat.executionMode")} value={runtimeSettings.policy.mode} options={["Restrictive", "Controlled", "Autonomous"]} disabled={false} onChange={value => void onRuntimeSettingsChange({ policy: { mode: value as ExecutionMode } })} /><SafetySelect label={t("chat.filesystem")} value={runtimeSettings.policy.filesystem} options={["Deny", "Ask", "Allow"]} disabled={false} onChange={value => void onRuntimeSettingsChange({ policy: { filesystem: value as CapabilityDecision } })} /><SafetySelect label={t("chat.shell")} value={runtimeSettings.policy.shell} options={["Deny", "Ask", "Allow"]} disabled={false} onChange={value => void onRuntimeSettingsChange({ policy: { shell: value as CapabilityDecision } })} /><SafetySelect label={t("chat.network")} value={runtimeSettings.policy.network} options={["Deny", "Ask", "Allow"]} disabled={false} onChange={value => void onRuntimeSettingsChange({ policy: { network: value as CapabilityDecision } })} /></div><div style={styles.safetyNote}>{isProcessing ? t("app.settingsNextTurn") : t("chat.snapshotNote")}</div></div>}
    {isProcessing && <div style={styles.nextTurnBanner}>{t("app.settingsNextTurn")}</div>}
    <div style={styles.messagesContainer}>{messages.length === 0 ? <div style={styles.welcomePrompt}><h3>{t("chat.askTitle")}</h3><p>{t("chat.askDescription")}</p></div> : messages.map((message, index) => { const isUser = message.sender === "user"; const canReuse = isUser && typeof message.turn_id === "number"; return <div key={message.id ?? `${message.sender}-${message.timestamp}-${index}`} style={{ ...styles.messageRow, justifyContent: isUser ? "flex-end" : "flex-start" }}><div style={{ ...styles.messageBubble, backgroundColor: isUser ? "var(--accent-color)" : "var(--bg-card)", border: isUser ? "none" : "1px solid var(--border-color)" }}><div style={styles.messageSender} title={message.sender}>{senderLabel(message.sender)}</div><div style={styles.messageContent}>{renderMessageContent(message.content)}</div>{canReuse && <div style={styles.messageActions}><button type="button" style={styles.reuseButton} disabled={isProcessing || settingsBusy} onClick={() => void handleReusePrompt(message.turn_id as number, message.content)} title={t("chat.reuse")}>↻ {t("chat.reuse")}</button></div>}</div></div>; })}{isProcessing && <div style={{ ...styles.messageRow, justifyContent: "flex-start" }}><div style={styles.thinkingBubble}><span className="status-dot thinking" style={{ marginRight: "8px" }} />{t("chat.ceoOrchestrating")}</div></div>}<div ref={messagesEndRef} /></div>
    <form onSubmit={handleSend} style={styles.inputForm}><div style={styles.inputWrapper}><input type="text" className="input-text" style={styles.input} placeholder={isProcessing ? t("chat.processing") : t("chat.inputPlaceholder")} value={input} onChange={event => setInput(event.target.value)} disabled={isProcessing} /><button type="submit" className="btn btn-primary" style={styles.sendBtn} disabled={isProcessing || settingsBusy || !runtimeSettings || !modelDraft.trim() || !input.trim()}>{t("chat.send")}</button>{isProcessing && <button type="button" className="btn btn-secondary" style={styles.stopBtn} onClick={onStopAgents}>{t("chat.stop")}</button>}</div></form>
  </div>;
};

interface ModelInputSmallProps { id: string; value: string; entries: ReturnType<typeof modelEntriesForConnection>; onChange: (value: string) => void; onBlur: () => void; disabled: boolean; }
const ModelInput = ({ id, value, entries, onChange, onBlur, disabled }: ModelInputSmallProps) => {
  const { t } = useI18n();
  const sourceLabel = (source: "Remote" | "Manual" | "Current"): string => source === "Remote" ? t("sidebar.modelSourceRemote") : source === "Manual" ? t("sidebar.modelSourceManual") : t("sidebar.modelSourceCurrent");
  return <><input id={id} type="text" list={`${id}-models`} className="input-text" style={styles.modelInput} value={value} onChange={event => onChange(event.target.value)} onBlur={onBlur} disabled={disabled} placeholder={t("chat.modelPlaceholder")} /><datalist id={`${id}-models`}>{entries.map(entry => <option key={`${entry.id}-${entry.source}`} value={entry.id} label={entry.display_name || sourceLabel(entry.source)} />)}</datalist></>;
};

interface SafetySelectProps { label: string; value: string; options: string[]; disabled: boolean; onChange: (value: string) => void; }
const SafetySelect = ({ label, value, options, disabled, onChange }: SafetySelectProps) => {
  const { t } = useI18n();
  const labels: Record<string, MessageKey> = { Restrictive: "chat.modeRestrictive", Controlled: "chat.modeControlled", Autonomous: "chat.modeAutonomous", Deny: "chat.policyDeny", Ask: "chat.policyAsk", Allow: "chat.policyAllow" };
  return <label style={styles.safetyField}><span>{label}</span><select className="input-text" style={styles.input} value={value} onChange={event => onChange(event.target.value)} disabled={disabled}>{options.map(option => <option key={option} value={option}>{labels[option] ? t(labels[option]) : option}</option>)}</select></label>;
};

const styles: Record<string, CSSProperties> = {
  container: { flex: 1, minWidth: 0, background: "var(--bg-primary)", display: "flex", flexDirection: "column", height: "100%", minHeight: 0 },
  emptyContainer: { flex: 1, display: "flex", justifyContent: "center", alignItems: "center", background: "var(--bg-primary)", padding: "32px" },
  emptyWrapper: { maxWidth: "560px", textAlign: "center", display: "flex", flexDirection: "column", alignItems: "center", gap: "14px" },
  emptyLogo: { width: "68px", height: "68px", opacity: .9 },
  emptyTitle: { fontFamily: "var(--font-title)", fontSize: "28px" },
  emptySubtitle: { color: "var(--text-secondary)", lineHeight: 1.6 },
  workspaceNote: { color: "var(--text-muted)", fontSize: "12px", maxWidth: "100%", overflowWrap: "anywhere" },
  codeNote: { color: "var(--text-secondary)" },
  emptyActionBtn: { marginTop: "4px" },
  timelineHeader: { padding: "10px 16px", borderBottom: "1px solid var(--border-color)", display: "grid", gridTemplateColumns: "minmax(150px, .65fr) minmax(420px, 1.6fr) auto auto", alignItems: "center", gap: "12px", background: "rgba(12,17,29,.7)", backdropFilter: "blur(12px)" },
  branchSummary: { display: "flex", flexDirection: "column", gap: "3px", minWidth: 0 },
  branchLabel: { color: "var(--text-muted)", textTransform: "uppercase", fontSize: "9px", fontWeight: 700, letterSpacing: ".06em" },
  branchName: { color: "var(--text-primary)", fontSize: "12px", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  runtimeControls: { display: "flex", alignItems: "end", gap: "7px", minWidth: 0 },
  compactField: { minWidth: 0, display: "flex", flexDirection: "column", gap: "3px", color: "var(--text-muted)", fontSize: "9px", textTransform: "uppercase", fontWeight: 700 },
  compactSelect: { height: "32px", minWidth: "160px", padding: "5px 8px", fontSize: "11px" },
  compactModel: { minWidth: "130px", flex: 1 },
  modelInput: { width: "100%", height: "32px", padding: "5px 8px", fontSize: "11px" },
  languageSelect: { height: "32px", width: "58px", padding: "5px 7px", fontSize: "11px" },
  safetyButton: { height: "32px", padding: "5px 9px", fontSize: "11px" },
  turnRail: { display: "flex", alignItems: "center", gap: "4px", minWidth: 0, overflowX: "auto" },
  turnEmpty: { color: "var(--text-muted)", fontSize: "11px", whiteSpace: "nowrap" },
  turnButton: { width: "26px", height: "26px", flex: "0 0 auto", borderRadius: "6px", border: "1px solid var(--border-color)", background: "transparent", color: "var(--text-muted)", cursor: "pointer", fontSize: "11px" },
  turnButtonActive: { background: "var(--accent-translucent)", color: "var(--text-primary)", borderColor: "var(--accent-color)" },
  historyControls: { display: "flex", gap: "5px", justifyContent: "flex-end" },
  historyButton: { padding: "6px 8px", fontSize: "10px", whiteSpace: "nowrap" },
  safetyPanel: { padding: "12px 16px", borderBottom: "1px solid var(--border-color)", background: "rgba(139,92,246,.07)", display: "flex", flexDirection: "column", gap: "10px" },
  safetyPanelHeader: { display: "flex", justifyContent: "space-between", alignItems: "flex-start", gap: "12px", color: "var(--text-primary)", fontSize: "13px" },
  safetyGrid: { display: "grid", gridTemplateColumns: "repeat(4, minmax(120px, 1fr))", gap: "8px" },
  safetyField: { display: "flex", flexDirection: "column", gap: "4px", color: "var(--text-muted)", fontSize: "10px", textTransform: "uppercase", fontWeight: 700 },
  safetyNote: { color: "var(--text-secondary)", fontSize: "11px" },
  settingsStatus: { padding: "6px 16px", color: "var(--text-muted)", background: "rgba(148,163,184,.06)", borderBottom: "1px solid var(--border-color)", fontSize: "11px" },
  settingsError: { padding: "8px 16px", color: "#fecaca", background: "rgba(239,68,68,.09)", borderBottom: "1px solid rgba(239,68,68,.25)", fontSize: "11px", display: "flex", alignItems: "center", justifyContent: "space-between", gap: "10px" },
  nextTurnBanner: { padding: "7px 16px", color: "#fcd34d", background: "rgba(245,158,11,.07)", borderBottom: "1px solid rgba(245,158,11,.22)", fontSize: "11px" },
  messagesContainer: { flex: 1, minHeight: 0, overflowY: "auto", padding: "24px clamp(18px, 6vw, 80px)", display: "flex", flexDirection: "column", gap: "16px" },
  welcomePrompt: { margin: "auto", textAlign: "center", maxWidth: "520px", color: "var(--text-secondary)", display: "flex", flexDirection: "column", gap: "8px" },
  messageRow: { display: "flex", width: "100%" },
  messageBubble: { maxWidth: "min(840px, 88%)", padding: "14px 16px", borderRadius: "10px", color: "var(--text-primary)", lineHeight: 1.55, overflowWrap: "anywhere" },
  messageSender: { fontSize: "10px", color: "var(--text-muted)", textTransform: "uppercase", fontWeight: 700, marginBottom: "8px" },
  messageContent: { minWidth: 0 },
  messageActions: { marginTop: "9px", borderTop: "1px solid var(--border-color)", paddingTop: "8px" },
  reuseButton: { border: 0, background: "transparent", color: "var(--text-muted)", cursor: "pointer", fontSize: "11px", padding: 0 },
  thinkingBubble: { padding: "10px 13px", borderRadius: "8px", background: "var(--bg-card)", border: "1px solid var(--border-color)", color: "var(--text-secondary)", fontSize: "12px" },
  inputForm: { padding: "14px clamp(18px, 6vw, 80px) 18px", borderTop: "1px solid var(--border-color)", background: "var(--bg-secondary)" },
  inputWrapper: { display: "flex", gap: "8px" },
  input: { flex: 1, minWidth: 0 },
  sendBtn: { minWidth: "72px" },
  stopBtn: { minWidth: "72px" },
  inlineCode: { color: "var(--accent-hover)" },
  link: { color: "var(--accent-hover)" },
  markdownSpacer: { height: "6px" },
  markdownHeadingLarge: { fontFamily: "var(--font-title)", fontSize: "18px", fontWeight: 700, margin: "14px 0 8px" },
  markdownHeading: { fontFamily: "var(--font-title)", fontSize: "15px", fontWeight: 700, margin: "12px 0 6px" },
  markdownList: { paddingLeft: "22px", margin: "8px 0", display: "flex", flexDirection: "column", gap: "4px" },
  blockquote: { borderLeft: "3px solid var(--accent-color)", paddingLeft: "12px", color: "var(--text-secondary)", margin: "10px 0" },
  paragraph: { margin: "7px 0" },
  codeContainer: { margin: "10px 0" },
  codeHeader: { color: "var(--text-muted)", fontSize: "10px", textTransform: "uppercase", marginBottom: "-12px", padding: "8px 14px", position: "relative", zIndex: 1 },
  pre: { margin: 0 },
  fieldHint: { color: "var(--text-muted)", fontSize: "10px", lineHeight: 1.35, fontWeight: 400, textTransform: "none" },
};
