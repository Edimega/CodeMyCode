import React, { useState } from 'react';
import { LlmConfig, LlmProvider, WorkspaceFileEntry } from '../App';
import codeMyCodeLogo from '../assets/codemycode-logo.svg';

interface ChatSession {
  id: String;
  title: String;
  created_at: String;
}

interface SidebarProps {
  chats: ChatSession[];
  activeChatId: string | null;
  onSelectChat: (id: string) => void;
  onNewChat: () => void;
  onDeleteChat: (id: string) => void;
  workspacePath: string;
  workspaceFiles: WorkspaceFileEntry[];
  onSelectWorkspace: () => void;
  config: LlmConfig;
  onSaveConfig: (cfg: LlmConfig) => void;
  onStartCodexLogin: () => Promise<LlmConfig | null>;
  onLogoutCodex: () => Promise<LlmConfig | null>;
  isCodexLoginBusy: boolean;
  cavemanMode: boolean;
  onToggleCaveman: () => void;
}

export const Sidebar: React.FC<SidebarProps> = ({
  chats,
  activeChatId,
  onSelectChat,
  onNewChat,
  onDeleteChat,
  workspacePath,
  workspaceFiles,
  onSelectWorkspace,
  config,
  onSaveConfig,
  onStartCodexLogin,
  onLogoutCodex,
  isCodexLoginBusy,
  cavemanMode,
  onToggleCaveman,
}) => {
  const [showSettings, setShowSettings] = useState(false);
  const [editedConfig, setEditedConfig] = useState<LlmConfig>({ ...config });

  const handleSave = () => {
    onSaveConfig(editedConfig);
    setShowSettings(false);
  };

  const handleProviderChange = (provider: LlmProvider) => {
    const model = provider === 'CodexOAuth'
      ? (editedConfig.model.startsWith('gpt-5.3-codex') ? editedConfig.model : 'gpt-5.3-codex')
      : editedConfig.model;
    setEditedConfig({ ...editedConfig, provider, model });
  };

  const codexConnected = Boolean(editedConfig.codex_access_token);

  const getWorkspaceBasename = (path: string) => {
    if (!path) return "No Workspace Selected";
    return path.split(/[/\\]/).pop() || path;
  };

  return (
    <div style={styles.sidebar}>
      {/* Workspace Selection Section */}
      <div
        style={styles.workspaceHeader}
        onClick={onSelectWorkspace}
        title="Open Workspace Directory"
      >
        <div style={styles.workspaceTitle}>
          <img src={codeMyCodeLogo} alt="" style={styles.workspaceLogo} />
          <div style={styles.workspaceInfo}>
            <div style={styles.workspaceName}>{getWorkspaceBasename(workspacePath)}</div>
            <div style={styles.workspaceSubtitle} title={workspacePath}>
              {workspacePath ? "Active Workspace" : "Select folder..."}
            </div>
          </div>
        </div>
      </div>

      {/* Action Controls */}
      <div style={styles.actions}>
        <button className="btn btn-primary" style={styles.newChatBtn} onClick={onNewChat} disabled={!workspacePath}>
          <span style={styles.btnIcon}>+</span> New session
        </button>
        <button
          className={`btn ${cavemanMode ? 'btn-primary' : 'btn-secondary'}`}
          onClick={onToggleCaveman}
          title="Toggle Token Compression (Caveman Mode)"
          style={{ width: '40px', padding: '0', display: 'flex', alignItems: 'center', justifyContent: 'center' }}
        >
          🍖
        </button>
      </div>

      {/* Workspace File Explorer */}
      <div style={styles.fileExplorer}>
        <div style={styles.sectionTitle}>Files</div>
        {!workspacePath ? (
          <div style={styles.fileEmptyText}>Open a workspace to browse files.</div>
        ) : workspaceFiles.length === 0 ? (
          <div style={styles.fileEmptyText}>No files found.</div>
        ) : (
          <div style={styles.fileList}>
            {workspaceFiles.map((file) => (
              <div
                key={file.relative_path}
                style={{ ...styles.fileRow, paddingLeft: `${8 + file.depth * 14}px` }}
                title={file.relative_path}
              >
                <span style={styles.fileGlyph}>{file.is_dir ? '▸' : '•'}</span>
                <span style={{ ...styles.fileName, color: file.is_dir ? 'var(--text-primary)' : 'var(--text-secondary)' }}>
                  {file.name}
                </span>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* Chat Session List */}
      <div style={styles.chatListContainer}>
        <div style={styles.sectionTitle}>Conversations</div>
        {chats.length === 0 ? (
          <div style={styles.emptyText}>No sessions found. Select a workspace to start.</div>
        ) : (
          <div style={styles.chatList}>
            {chats.map((chat) => (
              <div
                key={chat.id as string}
                style={{
                  ...styles.chatItem,
                  backgroundColor: activeChatId === chat.id ? 'var(--accent-translucent)' : 'transparent',
                  borderColor: activeChatId === chat.id ? 'var(--accent-color)' : 'transparent',
                }}
                onClick={() => onSelectChat(chat.id as string)}
              >
                <div style={styles.chatTextContainer}>
                  <div style={styles.chatTitle}>{chat.title}</div>
                  <div style={styles.chatMeta}>{chat.created_at.slice(0, 16)}</div>
                </div>
                <button
                  style={styles.deleteBtn}
                  onClick={(e) => {
                    e.stopPropagation();
                    onDeleteChat(chat.id as string);
                  }}
                  title="Delete chat session"
                >
                  ✕
                </button>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* Settings Footer */}
      <div style={styles.footer}>
        <div style={styles.configSummary}>
          <span style={styles.providerBadge}>{config.provider}</span>
          <span style={styles.modelName} title={config.model}>{config.model.split('/').pop()}</span>
        </div>
        <button className="btn-icon" onClick={() => { setEditedConfig({ ...config }); setShowSettings(true); }} title="Global Settings">
          🛠️
        </button>
      </div>

      {/* Settings Modal Dialog */}
      {showSettings && (
        <div style={styles.modalOverlay}>
          <div style={styles.modal}>
            <div style={styles.modalHeader}>
              <h3 style={styles.modalTitle}>Global Settings</h3>
              <button style={styles.closeBtn} onClick={() => setShowSettings(false)}>✕</button>
            </div>
            <div style={styles.modalBody}>
              <div className="flex-col" style={{ gap: '16px' }}>
                
                {/* Provider Select */}
                <div className="flex-col" style={{ gap: '6px' }}>
                  <label style={styles.label}>LLM Provider</label>
                  <select
                    style={styles.select}
                    value={editedConfig.provider}
                    onChange={(e) => handleProviderChange(e.target.value as LlmProvider)}
                  >
                    <option value="OpenRouter">OpenRouter</option>
                    <option value="OpenAi">OpenAI Platform</option>
                    <option value="CodexOAuth">ChatGPT Codex OAuth</option>
                    <option value="Gemini">Google Gemini</option>
                  </select>
                </div>

                {/* Model Input */}
                {editedConfig.provider === 'CodexOAuth' ? (
                  <div className="flex-col" style={{ gap: '6px' }}>
                    <label style={styles.label}>Codex Model</label>
                    <select
                      style={styles.select}
                      value={editedConfig.model}
                      onChange={(e) => setEditedConfig({ ...editedConfig, model: e.target.value })}
                    >
                      <option value="gpt-5.3-codex">gpt-5.3-codex</option>
                      <option value="gpt-5.3-codex-spark">gpt-5.3-codex-spark</option>
                    </select>
                  </div>
                ) : (
                  <div className="flex-col" style={{ gap: '6px' }}>
                    <label style={styles.label}>Model Identifier</label>
                    <input
                      type="text"
                      className="input-text"
                      placeholder="e.g. google/gemini-2.0-flash-exp"
                      value={editedConfig.model}
                      onChange={(e) => setEditedConfig({ ...editedConfig, model: e.target.value })}
                    />
                  </div>
                )}

                {/* Dynamic API Keys depending on selection */}
                {editedConfig.provider === 'OpenRouter' && (
                  <div className="flex-col" style={{ gap: '6px' }}>
                    <label style={styles.label}>OpenRouter API Token</label>
                    <input
                      type="password"
                      className="input-text"
                      placeholder="sk-or-..."
                      value={editedConfig.openrouter_key}
                      onChange={(e) => setEditedConfig({ ...editedConfig, openrouter_key: e.target.value })}
                    />
                  </div>
                )}

                {editedConfig.provider === 'OpenAi' && (
                  <div className="flex-col" style={{ gap: '6px' }}>
                    <label style={styles.label}>OpenAI API Key</label>
                    <input
                      type="password"
                      className="input-text"
                      placeholder="sk-..."
                      value={editedConfig.openai_key}
                      onChange={(e) => setEditedConfig({ ...editedConfig, openai_key: e.target.value })}
                    />
                  </div>
                )}

                {editedConfig.provider === 'CodexOAuth' && (
                  <div style={styles.codexPanel}>
                    <div style={styles.codexStatusRow}>
                      <span className={`status-dot ${codexConnected ? 'done' : 'blocked'}`} />
                      <div style={styles.codexStatusText}>
                        <div style={styles.codexStatusTitle}>
                          {codexConnected ? 'ChatGPT connected' : 'ChatGPT not connected'}
                        </div>
                        <div style={styles.codexStatusMeta}>
                          {editedConfig.codex_account_id || 'Uses your ChatGPT Codex plan limits'}
                        </div>
                      </div>
                    </div>
                    <div style={styles.codexActions}>
                      <button
                        className="btn btn-primary"
                        type="button"
                        disabled={isCodexLoginBusy}
                        onClick={async () => {
                          const updated = await onStartCodexLogin();
                          if (updated) {
                            setEditedConfig(updated);
                          }
                        }}
                      >
                        {isCodexLoginBusy ? 'Waiting for login...' : 'Connect ChatGPT'}
                      </button>
                      {codexConnected && (
                        <button
                          className="btn btn-secondary"
                          type="button"
                          onClick={async () => {
                            const updated = await onLogoutCodex();
                            if (updated) {
                              setEditedConfig(updated);
                            }
                          }}
                        >
                          Disconnect
                        </button>
                      )}
                    </div>
                  </div>
                )}

                {editedConfig.provider === 'Gemini' && (
                  <div className="flex-col" style={{ gap: '6px' }}>
                    <label style={styles.label}>Google Gemini Key</label>
                    <input
                      type="password"
                      className="input-text"
                      placeholder="AIzaSy..."
                      value={editedConfig.gemini_key}
                      onChange={(e) => setEditedConfig({ ...editedConfig, gemini_key: e.target.value })}
                    />
                  </div>
                )}

              </div>
            </div>
            <div style={styles.modalFooter}>
              <button className="btn btn-secondary" onClick={() => setShowSettings(false)}>Cancel</button>
              <button className="btn btn-primary" onClick={handleSave}>Save changes</button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};

const styles: Record<string, React.CSSProperties> = {
  sidebar: {
    width: '280px',
    backgroundColor: 'var(--bg-secondary)',
    borderRight: '1px solid var(--border-color)',
    display: 'flex',
    flexDirection: 'column',
    height: '100%',
  },
  workspaceHeader: {
    padding: '16px',
    borderBottom: '1px solid var(--border-color)',
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: '8px',
    cursor: 'pointer',
  },
  workspaceTitle: {
    display: 'flex',
    alignItems: 'center',
    gap: '10px',
    flex: 1,
    overflow: 'hidden',
  },
  workspaceLogo: {
    width: '34px',
    height: '34px',
    flex: '0 0 auto',
    borderRadius: '8px',
  },
  workspaceInfo: {
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
  },
  workspaceName: {
    fontSize: '14px',
    fontWeight: '600',
    color: 'var(--text-primary)',
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    fontFamily: 'var(--font-title)',
  },
  workspaceSubtitle: {
    fontSize: '11px',
    color: 'var(--text-muted)',
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
  },
  actions: {
    padding: '16px',
    display: 'flex',
    gap: '8px',
  },
  newChatBtn: {
    flex: 1,
    height: '40px',
  },
  btnIcon: {
    fontSize: '18px',
    lineHeight: '1',
  },
  chatListContainer: {
    flex: 1,
    overflowY: 'auto',
    padding: '0 16px',
    display: 'flex',
    flexDirection: 'column',
    gap: '12px',
  },
  fileExplorer: {
    maxHeight: '220px',
    overflow: 'hidden',
    padding: '0 16px 14px 16px',
    display: 'flex',
    flexDirection: 'column',
    gap: '10px',
    borderBottom: '1px solid var(--border-color)',
  },
  fileList: {
    display: 'flex',
    flexDirection: 'column',
    gap: '2px',
    overflowY: 'auto',
    paddingRight: '4px',
  },
  fileRow: {
    minHeight: '24px',
    display: 'flex',
    alignItems: 'center',
    gap: '7px',
    borderRadius: '6px',
    paddingTop: '3px',
    paddingRight: '8px',
    paddingBottom: '3px',
  },
  fileGlyph: {
    width: '10px',
    color: 'var(--text-muted)',
    fontSize: '10px',
    fontFamily: 'var(--font-mono)',
  },
  fileName: {
    minWidth: 0,
    fontSize: '12px',
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
  },
  fileEmptyText: {
    fontSize: '12px',
    color: 'var(--text-muted)',
    lineHeight: '1.4',
    padding: '4px 0 10px 0',
  },
  sectionTitle: {
    fontSize: '11px',
    fontWeight: '700',
    textTransform: 'uppercase',
    color: 'var(--text-muted)',
    letterSpacing: '0.05em',
  },
  emptyText: {
    fontSize: '13px',
    color: 'var(--text-muted)',
    textAlign: 'center',
    padding: '24px 8px',
    lineHeight: '1.4',
  },
  chatList: {
    display: 'flex',
    flexDirection: 'column',
    gap: '6px',
  },
  chatItem: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    padding: '10px 12px',
    borderRadius: '8px',
    border: '1px solid transparent',
    cursor: 'pointer',
    transition: 'var(--transition-fast)',
  },
  chatTextContainer: {
    flex: 1,
    overflow: 'hidden',
    display: 'flex',
    flexDirection: 'column',
    gap: '2px',
  },
  chatTitle: {
    fontSize: '13px',
    fontWeight: '500',
    color: 'var(--text-primary)',
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
  },
  chatMeta: {
    fontSize: '10px',
    color: 'var(--text-muted)',
  },
  deleteBtn: {
    background: 'transparent',
    border: 'none',
    color: 'var(--text-muted)',
    cursor: 'pointer',
    fontSize: '11px',
    padding: '4px',
    borderRadius: '4px',
    transition: 'var(--transition-fast)',
    marginLeft: '6px',
  },
  footer: {
    padding: '16px',
    borderTop: '1px solid var(--border-color)',
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
  },
  configSummary: {
    display: 'flex',
    flexDirection: 'column',
    gap: '4px',
    overflow: 'hidden',
    flex: 1,
  },
  providerBadge: {
    fontSize: '9px',
    fontWeight: '700',
    textTransform: 'uppercase',
    color: 'var(--accent-color)',
    background: 'var(--accent-translucent)',
    alignSelf: 'flex-start',
    padding: '2px 6px',
    borderRadius: '4px',
  },
  modelName: {
    fontSize: '11px',
    color: 'var(--text-secondary)',
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
  },
  modalOverlay: {
    position: 'fixed',
    top: 0,
    left: 0,
    right: 0,
    bottom: 0,
    backgroundColor: 'rgba(0, 0, 0, 0.6)',
    backdropFilter: 'blur(4px)',
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    zIndex: 1000,
  },
  modal: {
    width: '420px',
    backgroundColor: 'var(--bg-secondary)',
    borderRadius: '12px',
    border: '1px solid var(--border-color)',
    boxShadow: '0 20px 25px -5px rgba(0,0,0,0.5)',
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
  },
  modalHeader: {
    padding: '16px 20px',
    borderBottom: '1px solid var(--border-color)',
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
  },
  modalTitle: {
    fontSize: '16px',
    fontWeight: '600',
    fontFamily: 'var(--font-title)',
  },
  closeBtn: {
    background: 'transparent',
    border: 'none',
    color: 'var(--text-muted)',
    fontSize: '16px',
    cursor: 'pointer',
  },
  modalBody: {
    padding: '20px',
  },
  label: {
    fontSize: '12px',
    fontWeight: '600',
    color: 'var(--text-secondary)',
  },
  select: {
    backgroundColor: 'var(--bg-input)',
    border: '1px solid var(--border-color)',
    color: 'var(--text-primary)',
    borderRadius: '8px',
    padding: '10px',
    outline: 'none',
    fontFamily: 'var(--font-sans)',
    fontSize: '14px',
  },
  modalFooter: {
    padding: '16px 20px',
    borderTop: '1px solid var(--border-color)',
    display: 'flex',
    justifyContent: 'flex-end',
    gap: '10px',
    backgroundColor: 'rgba(255,255,255,0.01)',
  },
  codexPanel: {
    backgroundColor: 'var(--bg-card)',
    border: '1px solid var(--border-color)',
    borderRadius: '8px',
    padding: '12px',
    display: 'flex',
    flexDirection: 'column',
    gap: '12px',
  },
  codexStatusRow: {
    display: 'flex',
    alignItems: 'center',
    gap: '10px',
  },
  codexStatusText: {
    display: 'flex',
    flexDirection: 'column',
    gap: '2px',
    minWidth: 0,
  },
  codexStatusTitle: {
    fontSize: '13px',
    fontWeight: '600',
    color: 'var(--text-primary)',
  },
  codexStatusMeta: {
    fontSize: '11px',
    color: 'var(--text-muted)',
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
  },
  codexActions: {
    display: 'flex',
    gap: '8px',
    flexWrap: 'wrap',
  },
};
