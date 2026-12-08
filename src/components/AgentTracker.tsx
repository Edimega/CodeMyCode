import type { CSSProperties } from "react";
import { useI18n } from "../i18n/I18nContext";
import type { MessageKey } from "../i18n/messages";
import type { AgentState, TokenStats, ToolCallRecord } from "../ipc/contracts";

interface AgentTrackerProps {
  agents: AgentState[];
  logs: string[];
  toolCalls: ToolCallRecord[];
  tokenStats: TokenStats;
}

const STATUS_KEYS: Record<string, MessageKey> = {
  idle: "status.idle",
  thinking: "status.thinking",
  waiting_for_child: "status.waitingForChild",
  done: "status.done",
  blocked: "status.blocked",
  failed: "status.failed",
  cancelled: "status.cancelled",
  interrupted: "status.interrupted",
  needs_review: "status.needsReview",
  running: "status.running",
  pending: "status.running",
  denied: "status.denied",
  succeeded: "status.succeeded",
  failed_exit: "status.failedExit",
  failed_signal: "status.failedSignal",
  failed_unknown: "status.failedUnknown",
  failed_unknown_cleanup_best_effort_no_observed_processes: "status.failedCleanupUnconfirmed",
  timed_out: "status.timedOut",
  succeeded_cleanup_best_effort_no_observed_processes: "status.succeededCleanupUnconfirmed",
  failed_exit_cleanup_best_effort_no_observed_processes: "status.failedExitCleanupUnconfirmed",
  failed_signal_cleanup_best_effort_no_observed_processes: "status.failedSignalCleanupUnconfirmed",
  failed_cleanup_best_effort_no_observed_processes: "status.failedCleanupUnconfirmed",
  timed_out_cleanup_best_effort_no_observed_processes: "status.timedOutCleanupUnconfirmed",
  cancelled_cleanup_best_effort_no_observed_processes: "status.cancelledCleanupUnconfirmed",
  succeeded_cleanup_unconfirmed: "status.succeededCleanupUnconfirmed",
  failed_exit_cleanup_unconfirmed: "status.failedExitCleanupUnconfirmed",
  failed_signal_cleanup_unconfirmed: "status.failedSignalCleanupUnconfirmed",
  failed_cleanup_unconfirmed: "status.failedCleanupUnconfirmed",
  failed_unknown_cleanup_unconfirmed: "status.failedCleanupUnconfirmed",
  timed_out_cleanup_unconfirmed: "status.timedOutCleanupUnconfirmed",
  cancelled_cleanup_unconfirmed: "status.cancelledCleanupUnconfirmed",
  succeeded_cleanup_failed: "status.succeededCleanupFailed",
  failed_exit_cleanup_failed: "status.failedExitCleanupFailed",
  failed_signal_cleanup_failed: "status.failedSignalCleanupFailed",
  failed_cleanup_failed: "status.failedCleanupFailed",
  failed_unknown_cleanup_failed: "status.failedCleanupFailed",
  timed_out_cleanup_failed: "status.timedOutCleanupFailed",
  cancelled_cleanup_failed: "status.cancelledCleanupFailed",
  canceled: "status.cancelled",
  canceled_cleanup_best_effort_no_observed_processes: "status.cancelledCleanupUnconfirmed",
  canceled_cleanup_unconfirmed: "status.cancelledCleanupUnconfirmed",
  canceled_cleanup_failed: "status.cancelledCleanupFailed",
  spawn_failed: "status.spawnFailed",
  sandbox_failed: "status.sandboxFailed",
  capability_unavailable: "status.capabilityUnavailable",
  rejected: "status.rejected",
  unknown: "status.unknown",
};

const VERDICT_KEYS: Record<string, MessageKey> = {
  accept: "verdict.accept",
  correct: "verdict.correct",
  reject: "verdict.reject",
  unknown: "verdict.unknown",
};

const AGENT_ROLE_KEYS: Record<string, MessageKey> = {
  ceo: "agentRole.ceo",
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

export const AgentTracker = ({ agents, logs, toolCalls, tokenStats }: AgentTrackerProps) => {
  const { t } = useI18n();
  const sortByCascadeOrder = (items: AgentState[]) => [...items].sort((left, right) => {
    const leftOrder = left.activation_order ?? Number.MAX_SAFE_INTEGER;
    const rightOrder = right.activation_order ?? Number.MAX_SAFE_INTEGER;
    if (leftOrder !== rightOrder) return leftOrder - rightOrder;
    const leftDepth = left.depth ?? 0;
    const rightDepth = right.depth ?? 0;
    if (leftDepth !== rightDepth) return leftDepth - rightDepth;
    return left.display_name.localeCompare(right.display_name);
  });
  const isActiveStatus = (status: string) => status === "thinking" || status === "waiting_for_child" || status === "running";
  const activeAgents = agents.filter(agent => isActiveStatus(agent.status));
  const cascadeAgents = sortByCascadeOrder(agents.filter(agent => agent.activation_count > 0 || isActiveStatus(agent.status) || agent.status === "needs_review"));
  const activatedHistory = sortByCascadeOrder(agents.filter(agent => agent.activation_count > 0));
  const recentToolCalls = toolCalls.slice(-8).reverse();
  const hasReviewPending = cascadeAgents.some(agent => agent.status === "needs_review");
  const isTerminalIssueStatus = (status: string): boolean => ["blocked", "failed", "cancelled", "canceled", "interrupted", "timed_out", "spawn_failed", "sandbox_failed", "capability_unavailable", "rejected"].includes(status) || status.includes("_cleanup_failed") || status.includes("failed_");
  const hasTerminalIssue = cascadeAgents.some(agent => isTerminalIssueStatus(agent.status));
  const estimatedUncompressedOutput = tokenStats.caveman_completion_tokens + tokenStats.estimated_saved_tokens;
  const aggregateSavings = estimatedUncompressedOutput > 0 ? Math.round((tokenStats.estimated_saved_tokens / estimatedUncompressedOutput) * 100) : 0;
  const statusLabel = (status: string): string => t(STATUS_KEYS[status] ?? "status.unknown");
  const verdictLabel = (verdict: string): string => t(VERDICT_KEYS[verdict] ?? "verdict.unknown");
  const statusTitle = (status: string): string | undefined => STATUS_KEYS[status] ? undefined : status;
  const verdictTitle = (verdict: string): string | undefined => VERDICT_KEYS[verdict] ? undefined : verdict;
  const agentName = (agentId: string): string => AGENT_ROLE_KEYS[agentId] ? t(AGENT_ROLE_KEYS[agentId]) : agentId;
  const agentLabel = (agent: AgentState): string => AGENT_ROLE_KEYS[agent.agent_id] ? t(AGENT_ROLE_KEYS[agent.agent_id]) : agent.display_name;
  const statusColor = (status: string): string => {
    if (isTerminalIssueStatus(status)) return "var(--status-blocked)";
    if (status.includes("_cleanup_unconfirmed")) return "var(--status-waiting)";
    switch (status) {
      case "thinking": return "var(--status-thinking)";
      case "waiting_for_child": return "var(--status-waiting)";
      case "done": return "var(--status-done)";
      case "succeeded": return "var(--status-done)";
      case "blocked":
      case "failed":
      case "cancelled":
      case "interrupted": return "var(--status-blocked)";
      case "needs_review": return "var(--status-waiting)";
      case "timed_out":
      case "spawn_failed":
      case "sandbox_failed":
      case "capability_unavailable":
      case "rejected": return "var(--status-blocked)";
      default: return "var(--status-idle)";
    }
  };

  return <div style={styles.container}>
    <div style={styles.header}><span style={styles.headerIcon}>⚙️</span><h3 style={styles.headerTitle}>{t("agentTracker.title")}</h3></div>
    <div style={styles.section}><div style={styles.sectionHeader}><span style={styles.sectionTitle}>{t("agentTracker.tokenBudget")}</span></div><div style={styles.tokenPanel}><div style={styles.tokenTopRow}><span style={styles.tokenMode}>{t("agentTracker.compressionAlwaysOn")}</span><span style={styles.tokenCalls}>{t("agentTracker.calls", { count: tokenStats.calls })}</span></div><div style={styles.compressionNote}>{t("agentTracker.finalNatural")}</div><div style={styles.compressionNote}>{t("agentTracker.sessionScoped")}</div><div style={styles.tokenGrid}><div style={styles.tokenMetric}><span style={styles.tokenValue}>{tokenStats.total_tokens.toLocaleString()}</span><span style={styles.tokenLabel}>{t("agentTracker.total")}</span></div><div style={styles.tokenMetric}><span style={styles.tokenValue}>{tokenStats.completion_tokens.toLocaleString()}</span><span style={styles.tokenLabel}>{t("agentTracker.output")}</span></div><div style={styles.tokenMetric}><span style={styles.tokenValue}>{tokenStats.estimated_saved_tokens.toLocaleString()}</span><span style={styles.tokenLabel}>{t("agentTracker.saved")}</span></div></div><div style={styles.savingsBarTrack}><div style={{ ...styles.savingsBarFill, width: `${Math.min(aggregateSavings, 100)}%` }} /></div><div style={styles.savingsCaption}>{aggregateSavings > 0 ? t("agentTracker.reduction", { percent: aggregateSavings }) : t("agentTracker.savingsPending")}</div></div></div>
    <div style={styles.section}><div style={styles.sectionHeader}><span style={styles.sectionTitle}>{t("agentTracker.activeCascade")}</span></div>{cascadeAgents.length === 0 ? <div style={styles.emptyText}>{t("agentTracker.idle")}</div> : <div style={styles.cascadeFlow}>{activeAgents.length === 0 && <div style={styles.cascadeStateText}>{hasReviewPending ? t("agentTracker.reviewRequired") : hasTerminalIssue ? t("agentTracker.unresolved") : t("agentTracker.completed")}</div>}{cascadeAgents.map((agent, index) => { const depth = Math.min(agent.depth ?? 0, 4); const needsReview = agent.status === "needs_review"; return <div key={agent.agent_id} style={{ ...styles.cascadeCardWrapper, paddingLeft: `${depth * 14}px` }}>{index > 0 && <div style={styles.cascadeLink}>▼</div>}<div style={{ ...styles.cascadeCard, borderLeftColor: statusColor(agent.status), ...(needsReview ? styles.needsReviewCard : {}) }}><div style={styles.cardHeader}><span style={styles.cardTitle}>{agentLabel(agent)}</span><span title={statusTitle(agent.status)} style={{ ...styles.statusBadge, color: statusColor(agent.status), ...(needsReview ? styles.needsReviewBadge : {}) }}>{statusLabel(agent.status)}</span></div><div style={styles.cardAction} title={agent.last_action}>{agent.last_action || t("status.idle")}</div>{agent.activated_by && <div style={styles.cardParent}>{t("agentTracker.from", { agent: agentName(agent.activated_by) })}</div>}{(agent.connection_id || agent.provider || agent.model) && <div style={styles.runtimeDetails}><span style={styles.runtimeLabel}>{t("agentTracker.route")}</span><span style={styles.runtimeValue}>{[agent.connection_id, agent.provider, agent.model].filter(Boolean).join(" / ") || t("agentTracker.notResolved")}</span></div>}{(agent.used_tokens != null || agent.max_total_tokens != null) && <div style={styles.runtimeDetails}><span style={styles.runtimeLabel}>{t("agentTracker.totalBudget")}</span><span style={styles.runtimeValue}>{agent.used_tokens != null ? agent.used_tokens.toLocaleString() : "—"} / {agent.max_total_tokens != null ? agent.max_total_tokens.toLocaleString() : "—"} {t("agentTracker.usedMax")}</span></div>}{(agent.max_input_tokens != null || agent.max_output_tokens != null) && <div style={styles.runtimeDetails}><span style={styles.runtimeLabel}>{t("agentTracker.inputOutputMax")}</span><span style={styles.runtimeValue}>{agent.max_input_tokens != null ? agent.max_input_tokens.toLocaleString() : "—"} / {agent.max_output_tokens != null ? agent.max_output_tokens.toLocaleString() : "—"}</span></div>}{agent.review_verdicts && agent.review_verdicts.length > 0 && <div style={styles.reviewList}><span style={styles.runtimeLabel}>{t("agentTracker.superiorReviews")}</span>{agent.review_verdicts.map((review, reviewIndex) => <div key={`${review.child_id}-${reviewIndex}`} style={styles.reviewItem}><div style={styles.reviewTopRow}><span style={styles.reviewChild}>{agentName(review.child_id)}</span><span style={{ ...styles.reviewVerdict, color: review.verdict === "accept" || review.verdict === "correct" ? "var(--status-done)" : "var(--status-waiting)" }} title={verdictTitle(review.verdict)}>{verdictLabel(review.verdict)}</span></div><div style={styles.reviewNotes}>{review.notes}</div></div>)}</div>}</div></div>; })}</div>}</div>
    <div style={styles.section}><div style={styles.sectionHeader}><span style={styles.sectionTitle}>{t("agentTracker.activationCounters")}</span></div>{activatedHistory.length === 0 ? <div style={styles.emptyText}>{t("agentTracker.noAgents")}</div> : <div style={styles.countersList}>{activatedHistory.map(agent => <div key={agent.agent_id} style={styles.counterRow}><div style={styles.counterAgentInfo}><span title={statusTitle(agent.status)} className={`status-dot ${agent.status}`} style={{ backgroundColor: statusColor(agent.status) }} /><span style={styles.counterName}>{agentLabel(agent)}</span></div><div style={styles.counterBadge}>{agent.activation_count}</div></div>)}</div>}</div>
    <div style={styles.section}><div style={styles.sectionHeader}><span style={styles.sectionTitle}>{t("agentTracker.toolCalls")}</span></div>{recentToolCalls.length === 0 ? <div style={styles.emptyText}>{t("agentTracker.noTools")}</div> : <div style={styles.toolList}>{recentToolCalls.map(call => <div key={call.id ?? `${call.agent_id}-${call.timestamp}`} style={styles.toolRow}><div style={styles.toolTopRow}><span style={styles.toolName}>{call.tool_name}</span><span title={statusTitle(call.status)} style={{ ...styles.toolStatus, color: call.status === "done" ? "var(--status-done)" : call.status === "blocked" ? "var(--status-blocked)" : "var(--status-thinking)" }}>{statusLabel(call.status)}</span></div><div style={styles.toolMeta}>{agentName(call.agent_id)}</div></div>)}</div>}</div>
    <div style={{ ...styles.section, flex: 1, display: "flex", flexDirection: "column" }}><div style={styles.sectionHeader}><span style={styles.sectionTitle}>{t("agentTracker.executionLogs")}</span></div><div style={styles.logBox}>{logs.length === 0 ? <div style={styles.emptyText}>{t("agentTracker.emptyLogs")}</div> : logs.map((log, index) => <div key={`${index}-${log}`} style={styles.logLine}>{log}</div>)}</div></div>
  </div>;
};

const styles: Record<string, CSSProperties> = {
  container: { width: "320px", minWidth: "320px", backgroundColor: "var(--bg-secondary)", borderLeft: "1px solid var(--border-color)", display: "flex", flexDirection: "column", height: "100%", minHeight: 0, overflowY: "auto", overflowX: "hidden" },
  header: { padding: "16px 20px", borderBottom: "1px solid var(--border-color)", display: "flex", alignItems: "center", gap: "10px", height: "64px" },
  headerIcon: { fontSize: "18px" },
  headerTitle: { fontSize: "15px", fontWeight: 600, fontFamily: "var(--font-title)" },
  section: { padding: "16px 20px", borderBottom: "1px solid var(--border-color)", minWidth: 0 },
  sectionHeader: { marginBottom: "12px" },
  sectionTitle: { fontSize: "11px", fontWeight: 700, textTransform: "uppercase", color: "var(--text-muted)", letterSpacing: "0.05em" },
  emptyText: { fontSize: "12px", color: "var(--text-muted)", textAlign: "center", padding: "16px 8px" },
  cascadeFlow: { display: "flex", flexDirection: "column", alignItems: "center", gap: "4px" },
  cascadeStateText: { fontSize: "11px", color: "var(--text-muted)", alignSelf: "flex-start", marginBottom: "6px" },
  cascadeCardWrapper: { display: "flex", flexDirection: "column", alignItems: "center", width: "100%", boxSizing: "border-box" },
  cascadeLink: { fontSize: "10px", color: "var(--text-muted)", margin: "4px 0" },
  cascadeCard: { width: "100%", backgroundColor: "var(--bg-card)", border: "1px solid var(--border-color)", borderLeftWidth: "4px", borderRadius: "8px", padding: "10px 12px", display: "flex", flexDirection: "column", gap: "6px", boxShadow: "0 2px 4px rgba(0,0,0,0.1)" },
  cardHeader: { display: "flex", alignItems: "center", justifyContent: "space-between", gap: "8px", minWidth: 0 },
  cardTitle: { fontSize: "12px", fontWeight: 600, color: "var(--text-primary)", minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  statusBadge: { fontSize: "9px", fontWeight: 700, whiteSpace: "nowrap" },
  needsReviewCard: { backgroundColor: "rgba(251, 191, 36, 0.1)", borderTopColor: "rgba(251, 191, 36, 0.5)", borderRightColor: "rgba(251, 191, 36, 0.5)", borderBottomColor: "rgba(251, 191, 36, 0.5)" },
  needsReviewBadge: { backgroundColor: "rgba(251, 191, 36, 0.16)", borderRadius: "4px", padding: "3px 5px" },
  cardAction: { fontSize: "11px", color: "var(--text-secondary)", whiteSpace: "pre-wrap", overflowWrap: "anywhere", wordBreak: "break-word" },
  cardParent: { fontSize: "10px", color: "var(--text-muted)", overflowWrap: "anywhere" },
  runtimeDetails: { display: "flex", flexDirection: "column", gap: "2px", paddingTop: "4px", borderTop: "1px solid rgba(255,255,255,0.05)" },
  runtimeLabel: { fontSize: "9px", color: "var(--text-muted)", textTransform: "uppercase", letterSpacing: "0.04em" },
  runtimeValue: { fontSize: "10px", color: "var(--text-secondary)", overflowWrap: "anywhere" },
  reviewList: { display: "flex", flexDirection: "column", gap: "6px", paddingTop: "6px", borderTop: "1px solid rgba(255,255,255,0.05)" },
  reviewItem: { backgroundColor: "rgba(255,255,255,0.035)", borderRadius: "5px", padding: "6px 7px", minWidth: 0 },
  reviewTopRow: { display: "flex", alignItems: "center", justifyContent: "space-between", gap: "8px" },
  reviewChild: { fontSize: "10px", fontWeight: 700, color: "var(--text-secondary)", overflowWrap: "anywhere" },
  reviewVerdict: { fontSize: "9px", fontWeight: 800, whiteSpace: "nowrap" },
  reviewNotes: { marginTop: "3px", fontSize: "10px", lineHeight: 1.35, color: "var(--text-muted)", overflowWrap: "anywhere" },
  countersList: { display: "flex", flexDirection: "column", gap: "6px", maxHeight: "180px", overflowY: "auto" },
  counterRow: { display: "flex", alignItems: "center", justifyContent: "space-between", padding: "8px 12px", backgroundColor: "var(--bg-card)", borderRadius: "6px", border: "1px solid var(--border-color)" },
  counterAgentInfo: { display: "flex", alignItems: "center", gap: "8px", minWidth: 0 },
  counterName: { fontSize: "12px", color: "var(--text-secondary)", minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  counterBadge: { fontSize: "11px", fontWeight: 700, color: "#fff", backgroundColor: "var(--accent-color)", padding: "2px 8px", borderRadius: "10px" },
  toolList: { display: "flex", flexDirection: "column", gap: "8px", maxHeight: "220px", overflowY: "auto" },
  toolRow: { backgroundColor: "var(--bg-card)", border: "1px solid var(--border-color)", borderRadius: "8px", padding: "9px 10px", minWidth: 0 },
  toolTopRow: { display: "flex", alignItems: "center", justifyContent: "space-between", gap: "8px" },
  toolName: { fontSize: "12px", fontWeight: 700, color: "var(--text-primary)", minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  toolStatus: { fontSize: "10px", fontWeight: 700 },
  toolMeta: { marginTop: "4px", fontSize: "11px", color: "var(--text-muted)", overflowWrap: "anywhere" },
  logBox: { flex: 1, minHeight: 0, minWidth: 0, backgroundColor: "rgba(0, 0, 0, 0.25)", border: "1px solid var(--border-color)", borderRadius: "8px", padding: "10px", fontFamily: "var(--font-mono)", fontSize: "11px", color: "var(--text-secondary)", overflowY: "auto", overflowX: "hidden", maxHeight: "220px", display: "flex", flexDirection: "column", gap: "4px" },
  logLine: { lineHeight: 1.4, borderBottom: "1px solid rgba(255,255,255,0.02)", paddingBottom: "2px", whiteSpace: "pre-wrap", overflowWrap: "anywhere", wordBreak: "break-word", maxWidth: "100%" },
  tokenPanel: { backgroundColor: "var(--bg-card)", border: "1px solid var(--border-color)", borderRadius: "8px", padding: "12px", display: "flex", flexDirection: "column", gap: "10px" },
  tokenTopRow: { display: "flex", alignItems: "center", justifyContent: "space-between", gap: "8px" },
  tokenMode: { fontSize: "11px", fontWeight: 700, color: "var(--text-primary)" },
  compressionNote: { fontSize: "10px", color: "var(--text-muted)", lineHeight: 1.4 },
  tokenCalls: { fontSize: "10px", color: "var(--text-muted)" },
  tokenGrid: { display: "grid", gridTemplateColumns: "repeat(3, minmax(0, 1fr))", gap: "8px" },
  tokenMetric: { minWidth: 0, display: "flex", flexDirection: "column", gap: "2px" },
  tokenValue: { fontFamily: "var(--font-mono)", fontSize: "13px", fontWeight: 700, color: "var(--text-primary)", whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" },
  tokenLabel: { fontSize: "9px", color: "var(--text-muted)", textTransform: "uppercase", letterSpacing: "0.05em" },
  savingsBarTrack: { width: "100%", height: "6px", backgroundColor: "rgba(255,255,255,0.06)", borderRadius: "999px", overflow: "hidden" },
  savingsBarFill: { height: "100%", backgroundColor: "var(--status-done)", borderRadius: "999px", transition: "width var(--transition-normal)" },
  savingsCaption: { fontSize: "10px", color: "var(--text-muted)", lineHeight: 1.4 },
};
