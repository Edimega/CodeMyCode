import React from 'react';
import { TokenStats, ToolCallRecord } from '../App';

export interface AgentState {
  agent_id: string;
  display_name: string;
  status: string; // "idle", "thinking", "waiting_for_child", "done", "blocked"
  activation_count: number;
  last_action: string;
  activated_by?: string | null;
  depth?: number;
  activation_order?: number;
}

interface AgentTrackerProps {
  agents: AgentState[];
  logs: string[];
  toolCalls: ToolCallRecord[];
  tokenStats: TokenStats;
  cavemanMode: boolean;
}

export const AgentTracker: React.FC<AgentTrackerProps> = ({ agents, logs, toolCalls, tokenStats, cavemanMode }) => {
  const sortByCascadeOrder = (items: AgentState[]) => [...items].sort((a, b) => {
    const orderA = a.activation_order ?? Number.MAX_SAFE_INTEGER;
    const orderB = b.activation_order ?? Number.MAX_SAFE_INTEGER;
    if (orderA !== orderB) return orderA - orderB;
    const depthA = a.depth ?? 0;
    const depthB = b.depth ?? 0;
    if (depthA !== depthB) return depthA - depthB;
    return a.display_name.localeCompare(b.display_name);
  });
  const isActiveStatus = (status: string) => status === 'thinking' || status === 'waiting_for_child';
  const activeAgents = agents.filter(a => isActiveStatus(a.status));
  const cascadeAgents = sortByCascadeOrder(agents.filter(a => a.activation_count > 0 || isActiveStatus(a.status)));
  const activatedHistory = sortByCascadeOrder(agents.filter(a => a.activation_count > 0));
  const recentToolCalls = toolCalls.slice(-8).reverse();
  const estimatedUncompressedOutput = tokenStats.caveman_completion_tokens + tokenStats.estimated_saved_tokens;
  const aggregateSavings = estimatedUncompressedOutput > 0
    ? Math.round((tokenStats.estimated_saved_tokens / estimatedUncompressedOutput) * 100)
    : 0;

  const getStatusColor = (status: string) => {
    switch (status) {
      case 'thinking': return 'var(--status-thinking)';
      case 'waiting_for_child': return 'var(--status-waiting)';
      case 'done': return 'var(--status-done)';
      case 'blocked': return 'var(--status-blocked)';
      default: return 'var(--status-idle)';
    }
  };

  return (
    <div style={styles.container}>
      {/* Title Header */}
      <div style={styles.header}>
        <span style={styles.headerIcon}>⚙️</span>
        <h3 style={styles.headerTitle}>Agent Network</h3>
      </div>

      {/* Token Budget Section */}
      <div style={styles.section}>
        <div style={styles.sectionHeader}>
          <span style={styles.sectionTitle}>Token Budget</span>
        </div>
        <div style={styles.tokenPanel}>
          <div style={styles.tokenTopRow}>
            <span style={styles.tokenMode}>{cavemanMode ? 'Caveman on' : 'Caveman off'}</span>
            <span style={styles.tokenCalls}>{tokenStats.calls} calls</span>
          </div>
          <div style={styles.tokenGrid}>
            <div style={styles.tokenMetric}>
              <span style={styles.tokenValue}>{tokenStats.total_tokens.toLocaleString()}</span>
              <span style={styles.tokenLabel}>total</span>
            </div>
            <div style={styles.tokenMetric}>
              <span style={styles.tokenValue}>{tokenStats.completion_tokens.toLocaleString()}</span>
              <span style={styles.tokenLabel}>output</span>
            </div>
            <div style={styles.tokenMetric}>
              <span style={styles.tokenValue}>{tokenStats.estimated_saved_tokens.toLocaleString()}</span>
              <span style={styles.tokenLabel}>saved</span>
            </div>
          </div>
          <div style={styles.savingsBarTrack}>
            <div style={{ ...styles.savingsBarFill, width: `${Math.min(aggregateSavings, 100)}%` }} />
          </div>
          <div style={styles.savingsCaption}>
            {aggregateSavings > 0 ? `~${aggregateSavings}% output reduction estimate` : 'Savings appear after compressed calls'}
          </div>
        </div>
      </div>

      {/* Active Cascade Section */}
      <div style={styles.section}>
        <div style={styles.sectionHeader}>
          <span style={styles.sectionTitle}>Active Cascade</span>
        </div>
        {cascadeAgents.length === 0 ? (
          <div style={styles.emptyText}>Cascade is idle. Waiting for user input.</div>
        ) : (
          <div style={styles.cascadeFlow}>
            {activeAgents.length === 0 && (
              <div style={styles.cascadeStateText}>Last cascade completed.</div>
            )}
            {cascadeAgents.map((agent, index) => {
              const depth = Math.min(agent.depth ?? 0, 4);
              return (
              <div
                key={agent.agent_id}
                style={{
                  ...styles.cascadeCardWrapper,
                  paddingLeft: `${depth * 14}px`,
                }}
              >
                {index > 0 && <div style={styles.cascadeLink}>▼</div>}
                <div style={{ ...styles.cascadeCard, borderLeftColor: getStatusColor(agent.status) }}>
                  <div style={styles.cardHeader}>
                    <span style={styles.cardTitle}>{agent.display_name}</span>
                    <span style={{ ...styles.statusBadge, color: getStatusColor(agent.status) }}>
                      {agent.status.toUpperCase().replace('_', ' ')}
                    </span>
                  </div>
                  <div style={styles.cardAction} title={agent.last_action}>
                    {agent.last_action || "Idle"}
                  </div>
                  {agent.activated_by && (
                    <div style={styles.cardParent}>from {agent.activated_by}</div>
                  )}
                </div>
              </div>
              );
            })}
          </div>
        )}
      </div>

      {/* Activation Counters Section */}
      <div style={styles.section}>
        <div style={styles.sectionHeader}>
          <span style={styles.sectionTitle}>Activation Counters</span>
        </div>
        {activatedHistory.length === 0 ? (
          <div style={styles.emptyText}>No agents activated yet.</div>
        ) : (
          <div style={styles.countersList}>
            {activatedHistory.map((agent) => (
              <div key={agent.agent_id} style={styles.counterRow}>
                <div style={styles.counterAgentInfo}>
                  <span className={`status-dot ${agent.status}`} />
                  <span style={styles.counterName}>{agent.display_name}</span>
                </div>
                <div style={styles.counterBadge}>
                  {agent.activation_count}
                </div>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* Execution Logs Section */}
      <div style={styles.section}>
        <div style={styles.sectionHeader}>
          <span style={styles.sectionTitle}>Tool Calls</span>
        </div>
        {recentToolCalls.length === 0 ? (
          <div style={styles.emptyText}>No tools used yet.</div>
        ) : (
          <div style={styles.toolList}>
            {recentToolCalls.map((call) => (
              <div key={call.id ?? `${call.agent_id}-${call.timestamp}`} style={styles.toolRow}>
                <div style={styles.toolTopRow}>
                  <span style={styles.toolName}>{call.tool_name}</span>
                  <span style={{
                    ...styles.toolStatus,
                    color: call.status === 'done' ? 'var(--status-done)' : call.status === 'blocked' ? 'var(--status-blocked)' : 'var(--status-thinking)',
                  }}>
                    {call.status}
                  </span>
                </div>
                <div style={styles.toolMeta}>{call.agent_id}</div>
              </div>
            ))}
          </div>
        )}
      </div>

      <div style={{ ...styles.section, flex: 1, display: 'flex', flexDirection: 'column' }}>
        <div style={styles.sectionHeader}>
          <span style={styles.sectionTitle}>Execution Logs</span>
        </div>
        <div style={styles.logBox}>
          {logs.length === 0 ? (
            <div style={styles.emptyText}>Log terminal is empty.</div>
          ) : (
            logs.map((log, idx) => (
              <div key={idx} style={styles.logLine}>
                {log}
              </div>
            ))
          )}
        </div>
      </div>
    </div>
  );
};

const styles: Record<string, React.CSSProperties> = {
  container: {
    width: '320px',
    minWidth: '320px',
    backgroundColor: 'var(--bg-secondary)',
    borderLeft: '1px solid var(--border-color)',
    display: 'flex',
    flexDirection: 'column',
    height: '100%',
    minHeight: 0,
    overflowY: 'auto',
    overflowX: 'hidden',
  },
  header: {
    padding: '16px 20px',
    borderBottom: '1px solid var(--border-color)',
    display: 'flex',
    alignItems: 'center',
    gap: '10px',
    height: '64px',
  },
  headerIcon: {
    fontSize: '18px',
  },
  headerTitle: {
    fontSize: '15px',
    fontWeight: '600',
    fontFamily: 'var(--font-title)',
  },
  section: {
    padding: '16px 20px',
    borderBottom: '1px solid var(--border-color)',
    minWidth: 0,
  },
  sectionHeader: {
    marginBottom: '12px',
  },
  sectionTitle: {
    fontSize: '11px',
    fontWeight: '700',
    textTransform: 'uppercase',
    color: 'var(--text-muted)',
    letterSpacing: '0.05em',
  },
  emptyText: {
    fontSize: '12px',
    color: 'var(--text-muted)',
    textAlign: 'center',
    padding: '16px 8px',
  },
  cascadeFlow: {
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    gap: '4px',
  },
  cascadeStateText: {
    fontSize: '11px',
    color: 'var(--text-muted)',
    alignSelf: 'flex-start',
    marginBottom: '6px',
  },
  cascadeCardWrapper: {
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    width: '100%',
    boxSizing: 'border-box',
  },
  cascadeLink: {
    fontSize: '10px',
    color: 'var(--text-muted)',
    margin: '4px 0',
  },
  cascadeCard: {
    width: '100%',
    backgroundColor: 'var(--bg-card)',
    border: '1px solid var(--border-color)',
    borderLeftWidth: '4px',
    borderRadius: '8px',
    padding: '10px 12px',
    display: 'flex',
    flexDirection: 'column',
    gap: '6px',
    boxShadow: '0 2px 4px rgba(0,0,0,0.1)',
  },
  cardHeader: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: '8px',
    minWidth: 0,
  },
  cardTitle: {
    fontSize: '12px',
    fontWeight: '600',
    color: 'var(--text-primary)',
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  statusBadge: {
    fontSize: '8px',
    fontWeight: '700',
    whiteSpace: 'nowrap',
  },
  cardAction: {
    fontSize: '11px',
    color: 'var(--text-secondary)',
    whiteSpace: 'pre-wrap',
    overflowWrap: 'anywhere',
    wordBreak: 'break-word',
  },
  cardParent: {
    fontSize: '10px',
    color: 'var(--text-muted)',
    overflowWrap: 'anywhere',
  },
  countersList: {
    display: 'flex',
    flexDirection: 'column',
    gap: '6px',
    maxHeight: '180px',
    overflowY: 'auto',
  },
  counterRow: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    padding: '8px 12px',
    backgroundColor: 'var(--bg-card)',
    borderRadius: '6px',
    border: '1px solid var(--border-color)',
  },
  counterAgentInfo: {
    display: 'flex',
    alignItems: 'center',
    gap: '8px',
    minWidth: 0,
  },
  counterName: {
    fontSize: '12px',
    color: 'var(--text-secondary)',
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  counterBadge: {
    fontSize: '11px',
    fontWeight: '700',
    color: '#fff',
    backgroundColor: 'var(--accent-color)',
    padding: '2px 8px',
    borderRadius: '10px',
  },
  toolList: {
    display: 'flex',
    flexDirection: 'column',
    gap: '8px',
    maxHeight: '220px',
    overflowY: 'auto',
  },
  toolRow: {
    backgroundColor: 'var(--bg-card)',
    border: '1px solid var(--border-color)',
    borderRadius: '8px',
    padding: '9px 10px',
    minWidth: 0,
  },
  toolTopRow: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: '8px',
  },
  toolName: {
    fontSize: '12px',
    fontWeight: '700',
    color: 'var(--text-primary)',
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  toolStatus: {
    fontSize: '10px',
    fontWeight: '700',
    textTransform: 'uppercase',
  },
  toolMeta: {
    marginTop: '4px',
    fontSize: '11px',
    color: 'var(--text-muted)',
    overflowWrap: 'anywhere',
  },
  logBox: {
    flex: 1,
    minHeight: 0,
    minWidth: 0,
    backgroundColor: 'rgba(0, 0, 0, 0.25)',
    border: '1px solid var(--border-color)',
    borderRadius: '8px',
    padding: '10px',
    fontFamily: 'var(--font-mono)',
    fontSize: '11px',
    color: 'var(--text-secondary)',
    overflowY: 'auto',
    overflowX: 'hidden',
    maxHeight: '220px',
    display: 'flex',
    flexDirection: 'column',
    gap: '4px',
  },
  logLine: {
    lineHeight: '1.4',
    borderBottom: '1px solid rgba(255,255,255,0.02)',
    paddingBottom: '2px',
    whiteSpace: 'pre-wrap',
    overflowWrap: 'anywhere',
    wordBreak: 'break-word',
    maxWidth: '100%',
  },
  tokenPanel: {
    backgroundColor: 'var(--bg-card)',
    border: '1px solid var(--border-color)',
    borderRadius: '8px',
    padding: '12px',
    display: 'flex',
    flexDirection: 'column',
    gap: '10px',
  },
  tokenTopRow: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: '8px',
  },
  tokenMode: {
    fontSize: '11px',
    fontWeight: '700',
    color: 'var(--text-primary)',
  },
  tokenCalls: {
    fontSize: '10px',
    color: 'var(--text-muted)',
  },
  tokenGrid: {
    display: 'grid',
    gridTemplateColumns: 'repeat(3, minmax(0, 1fr))',
    gap: '8px',
  },
  tokenMetric: {
    minWidth: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: '2px',
  },
  tokenValue: {
    fontFamily: 'var(--font-mono)',
    fontSize: '13px',
    fontWeight: '700',
    color: 'var(--text-primary)',
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
  },
  tokenLabel: {
    fontSize: '9px',
    color: 'var(--text-muted)',
    textTransform: 'uppercase',
    letterSpacing: '0.05em',
  },
  savingsBarTrack: {
    width: '100%',
    height: '6px',
    backgroundColor: 'rgba(255,255,255,0.06)',
    borderRadius: '999px',
    overflow: 'hidden',
  },
  savingsBarFill: {
    height: '100%',
    backgroundColor: 'var(--status-done)',
    borderRadius: '999px',
    transition: 'width var(--transition-normal)',
  },
  savingsCaption: {
    fontSize: '10px',
    color: 'var(--text-muted)',
    lineHeight: '1.4',
  },
};
