import React, { useState, useRef, useEffect } from 'react';
import { ChatBranch, ChatMessage, ChatTurn, HistoryMode } from '../App';
import codeMyCodeLogo from '../assets/codemycode-logo.svg';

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
  onForkTurn: (turnId: number) => void;
  onSendMessage: (text: string) => void;
  isProcessing: boolean;
  workspacePath: string;
}

export const ChatWindow: React.FC<ChatWindowProps> = ({
  chatId,
  messages,
  turns,
  branches,
  activeTurnId,
  activeBranchId,
  historyMode,
  onHistoryModeChange,
  onRestoreTurn,
  onForkTurn,
  onSendMessage,
  isProcessing,
  workspacePath,
}) => {
  const [input, setInput] = useState('');
  const messagesEndRef = useRef<HTMLDivElement>(null);

  const handleSend = (e: React.FormEvent) => {
    e.preventDefault();
    if (!input.trim() || isProcessing) return;
    onSendMessage(input.trim());
    setInput('');
  };

  useEffect(() => {
    messagesEndRef.current?.scrollIntoView({ behavior: 'smooth' });
  }, [messages, isProcessing]);

  // Simple, ultra-fast Markdown-like parser for formatting code blocks and bold text
  const renderMessageContent = (content: string) => {
    const parts = content.split(/(```[\s\S]*?```)/g);
    return parts.map((part, index) => {
      if (part.startsWith('```')) {
        // Extract language and code
        const match = part.match(/```(\w*)\n([\s\S]*?)```/);
        const lang = match ? match[1] : '';
        const code = match ? match[2] : part.slice(3, -3);

        return (
          <div key={index} style={styles.codeContainer}>
            {lang && <div style={styles.codeHeader}>{lang}</div>}
            <pre style={styles.pre}>
              <code>{code.trim()}</code>
            </pre>
          </div>
        );
      } else {
        // Handle line breaks and basic formatting like bold (**text**)
        const lines = part.split('\n');
        return lines.map((line, lIdx) => {
          // Check for bold text
          const boldParts = line.split(/(\*\*.*?\*\*)/g);
          const formattedLine = boldParts.map((bp, bpIdx) => {
            if (bp.startsWith('**') && bp.endsWith('**')) {
              return <strong key={bpIdx} style={{ color: 'var(--text-primary)' }}>{bp.slice(2, -2)}</strong>;
            }
            return bp;
          });

          return (
            <div key={lIdx} style={styles.textLine}>
              {formattedLine}
            </div>
          );
        });
      }
    });
  };

  if (!chatId) {
    return (
      <div style={styles.emptyContainer}>
        <div style={styles.emptyWrapper}>
          <img src={codeMyCodeLogo} alt="" style={styles.emptyLogo} />
          <h2 style={styles.emptyTitle}>Welcome to CodeMyCode</h2>
          <p style={styles.emptySubtitle}>
            A fast, local, cascading agentic IDE companion. Select or create a chat session in the sidebar to start coding.
          </p>
          {workspacePath && (
            <div style={styles.workspaceNote}>
              Active workspace: <code style={styles.codeNote}>{workspacePath}</code>
            </div>
          )}
        </div>
      </div>
    );
  }

  return (
    <div style={styles.container}>
      <div style={styles.timelineHeader}>
        <div style={styles.branchSummary}>
          <span style={styles.branchLabel}>Branch</span>
          <span style={styles.branchName}>
            {branches.find((branch) => branch.id === activeBranchId)?.name || 'main'}
          </span>
        </div>
        <div style={styles.turnRail}>
          {turns.length === 0 ? (
            <span style={styles.turnEmpty}>No prompts yet</span>
          ) : (
            turns.map((turn) => (
              <button
                key={turn.id}
                type="button"
                style={{
                  ...styles.turnButton,
                  ...(activeTurnId === turn.id ? styles.turnButtonActive : {}),
                }}
                disabled={isProcessing}
                onClick={() => onRestoreTurn(turn.id)}
                title={`Restore prompt #${turn.ordinal}`}
              >
                {turn.ordinal}
              </button>
            ))
          )}
        </div>
        <div style={styles.historyControls}>
          <button
            type="button"
            className={`btn ${historyMode === 'replace' ? 'btn-primary' : 'btn-secondary'}`}
            style={styles.historyButton}
            onClick={() => onHistoryModeChange('replace')}
            disabled={isProcessing}
            title="When sending from an earlier prompt, replace later prompts on this branch."
          >
            Replace
          </button>
          <button
            type="button"
            className={`btn ${historyMode === 'fork' ? 'btn-primary' : 'btn-secondary'}`}
            style={styles.historyButton}
            onClick={() => onHistoryModeChange('fork')}
            disabled={isProcessing}
            title="When sending from an earlier prompt, preserve the old path and create a fork."
          >
            Fork
          </button>
          {activeTurnId && (
            <button
              type="button"
              className="btn btn-secondary"
              style={styles.historyButton}
              disabled={isProcessing}
              onClick={() => onForkTurn(activeTurnId)}
              title="Create an empty fork at the selected prompt."
            >
              New fork
            </button>
          )}
        </div>
      </div>

      {/* Messages Scroll Area */}
      <div style={styles.messagesContainer}>
        {messages.length === 0 ? (
          <div style={styles.welcomePrompt}>
            <h3>Ask the CEO anything about your project</h3>
            <p>E.g. "Create a plan to refactor login.ts" or "Explain how database connections are initialized".</p>
          </div>
        ) : (
          messages.map((msg, index) => {
            const isUser = msg.sender === 'user';
            return (
              <div
                key={msg.id ?? `${msg.sender}-${msg.timestamp}-${index}`}
                style={{
                  ...styles.messageRow,
                  justifyContent: isUser ? 'flex-end' : 'flex-start',
                }}
              >
                <div
                  style={{
                    ...styles.messageBubble,
                    backgroundColor: isUser ? 'var(--accent-color)' : 'var(--bg-card)',
                    border: isUser ? 'none' : '1px solid var(--border-color)',
                  }}
                >
                  <div style={styles.messageSender}>
                    {isUser ? 'You' : msg.sender.toUpperCase()}
                  </div>
                  <div style={styles.messageContent}>
                    {renderMessageContent(msg.content)}
                  </div>
                </div>
              </div>
            );
          })
        )}
        
        {isProcessing && (
          <div style={{ ...styles.messageRow, justifyContent: 'flex-start' }}>
            <div style={styles.thinkingBubble}>
              <span className="status-dot thinking" style={{ marginRight: '8px' }} />
              CEO is orchestrating subordinate agents...
            </div>
          </div>
        )}
        <div ref={messagesEndRef} />
      </div>

      {/* Input Tray */}
      <form onSubmit={handleSend} style={styles.inputForm}>
        <div style={styles.inputWrapper}>
            <input
            type="text"
            className="input-text"
            style={styles.input}
            placeholder={isProcessing ? "Processing tasks..." : "Ask agents to change, inspect, or explain this project..."}
            value={input}
            onChange={(e) => setInput(e.target.value)}
            disabled={isProcessing}
          />
          <button
            type="submit"
            className="btn btn-primary"
            style={styles.sendBtn}
            disabled={isProcessing || !input.trim()}
          >
            Send
          </button>
        </div>
      </form>
    </div>
  );
};

const styles: Record<string, React.CSSProperties> = {
  container: {
    flex: 1,
    display: 'flex',
    flexDirection: 'column',
    height: '100%',
    backgroundColor: 'var(--bg-primary)',
  },
  timelineHeader: {
    minHeight: '62px',
    padding: '12px 18px',
    borderBottom: '1px solid var(--border-color)',
    backgroundColor: 'rgba(12, 17, 29, 0.72)',
    display: 'grid',
    gridTemplateColumns: 'minmax(120px, 180px) 1fr auto',
    alignItems: 'center',
    gap: '12px',
  },
  branchSummary: {
    display: 'flex',
    flexDirection: 'column',
    gap: '3px',
    minWidth: 0,
  },
  branchLabel: {
    fontSize: '10px',
    fontWeight: 700,
    color: 'var(--text-muted)',
    textTransform: 'uppercase',
    letterSpacing: '0.04em',
  },
  branchName: {
    fontSize: '13px',
    color: 'var(--text-primary)',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  turnRail: {
    minWidth: 0,
    overflowX: 'auto',
    display: 'flex',
    alignItems: 'center',
    gap: '6px',
    paddingBottom: '2px',
  },
  turnEmpty: {
    fontSize: '12px',
    color: 'var(--text-muted)',
  },
  turnButton: {
    width: '32px',
    height: '32px',
    borderRadius: '8px',
    border: '1px solid var(--border-color)',
    background: 'transparent',
    color: 'var(--text-secondary)',
    cursor: 'pointer',
    fontFamily: 'var(--font-mono)',
    fontSize: '12px',
    flex: '0 0 auto',
  },
  turnButtonActive: {
    borderColor: 'var(--accent-color)',
    background: 'var(--accent-translucent)',
    color: 'var(--text-primary)',
  },
  historyControls: {
    display: 'flex',
    alignItems: 'center',
    gap: '6px',
  },
  historyButton: {
    height: '34px',
    padding: '0 10px',
    fontSize: '12px',
  },
  messagesContainer: {
    flex: 1,
    overflowY: 'auto',
    padding: '24px',
    display: 'flex',
    flexDirection: 'column',
    gap: '20px',
  },
  messageRow: {
    display: 'flex',
    width: '100%',
  },
  messageBubble: {
    maxWidth: '80%',
    borderRadius: '12px',
    padding: '14px 18px',
    display: 'flex',
    flexDirection: 'column',
    gap: '6px',
    boxShadow: '0 4px 6px -1px rgba(0,0,0,0.1)',
  },
  messageSender: {
    fontSize: '9px',
    fontWeight: '700',
    textTransform: 'uppercase',
    letterSpacing: '0.05em',
    color: 'rgba(255, 255, 255, 0.5)',
  },
  messageContent: {
    fontSize: '14px',
    lineHeight: '1.5',
    color: 'var(--text-primary)',
  },
  textLine: {
    minHeight: '20px',
    marginBottom: '4px',
  },
  codeContainer: {
    margin: '12px 0',
    border: '1px solid var(--border-color)',
    borderRadius: '8px',
    overflow: 'hidden',
  },
  codeHeader: {
    backgroundColor: 'rgba(255,255,255,0.03)',
    borderBottom: '1px solid var(--border-color)',
    padding: '6px 12px',
    fontSize: '11px',
    color: 'var(--text-muted)',
    fontFamily: 'var(--font-mono)',
  },
  pre: {
    margin: 0,
    border: 'none',
    borderRadius: 0,
    backgroundColor: 'rgba(0,0,0,0.15)',
  },
  thinkingBubble: {
    display: 'flex',
    alignItems: 'center',
    backgroundColor: 'var(--bg-card)',
    border: '1px solid var(--border-color)',
    color: 'var(--text-secondary)',
    borderRadius: '12px',
    padding: '12px 18px',
    fontSize: '13px',
    boxShadow: '0 4px 6px -1px rgba(0,0,0,0.1)',
  },
  inputForm: {
    padding: '16px 24px 24px 24px',
    borderTop: '1px solid var(--border-color)',
    backgroundColor: 'rgba(12, 17, 29, 0.4)',
  },
  inputWrapper: {
    display: 'flex',
    gap: '12px',
    alignItems: 'center',
  },
  input: {
    flex: 1,
    height: '44px',
  },
  sendBtn: {
    height: '44px',
    padding: '0 24px',
  },
  emptyContainer: {
    flex: 1,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: 'var(--bg-primary)',
    padding: '40px',
  },
  emptyWrapper: {
    maxWidth: '440px',
    textAlign: 'center',
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    gap: '16px',
  },
  emptyLogo: {
    width: '72px',
    height: '72px',
    marginBottom: '8px',
    borderRadius: '16px',
    animation: 'pulse 3s infinite',
  },
  emptyTitle: {
    fontSize: '24px',
    fontWeight: '700',
    fontFamily: 'var(--font-title)',
    color: 'var(--text-primary)',
  },
  emptySubtitle: {
    fontSize: '14px',
    color: 'var(--text-secondary)',
    lineHeight: '1.6',
  },
  workspaceNote: {
    fontSize: '12px',
    color: 'var(--text-muted)',
    marginTop: '12px',
    display: 'flex',
    alignItems: 'center',
    gap: '6px',
  },
  codeNote: {
    backgroundColor: 'var(--bg-secondary)',
    padding: '2px 6px',
    borderRadius: '4px',
    border: '1px solid var(--border-color)',
  },
  welcomePrompt: {
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    justifyContent: 'center',
    height: '100%',
    color: 'var(--text-muted)',
    textAlign: 'center',
    padding: '40px',
    gap: '10px',
  },
};
