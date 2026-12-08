use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{oneshot, Notify};
use tokio::time::{timeout, Duration};

use crate::agent::parser::{compile_prompt, load_agent_config, AgentMeta};
use crate::db::{
    ActivationTerminalStatus, CapabilityDecision, ChatMessage, ChatRuntimeSettings, DbManager,
};
use crate::llm::{
    call_llm, estimate_tokens, resolve_agent_routes_for_chat, LlmConfig, LlmUsage,
    ResolvedLlmConfig, ResolvedLlmRoute,
};
#[cfg(test)]
use crate::process_manager::NetworkPolicy;
use crate::process_manager::{
    CapabilityLevel, ProcessCancellation, ProcessCleanupStatus, ProcessError,
    ProcessExecutionEvidenceV1, ProcessManager, ProcessOutput, ProcessSpec, ProcessTermination,
};
use crate::runtime_config::{ExecutionMode, ResolvedAgentProfile};
use crate::AppState;
use serde_json::Value;

const MAX_READ_FILE_BYTES: usize = 64 * 1024;
const MAX_SKILL_BYTES: usize = 4 * 1024;
const MAX_SKILLS_TOTAL_BYTES: usize = 12 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentReviewVerdict {
    pub child_id: String,
    pub verdict: String,
    pub notes: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTaskOutcome {
    pub response: String,
    pub status: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentState {
    pub agent_id: String,
    pub display_name: String,
    pub status: String, // "idle", "thinking", "waiting_for_child", "done", "blocked"
    pub activation_count: u32,
    pub last_action: String,
    pub activated_by: Option<String>,
    pub depth: u32,
    pub activation_order: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_verdicts: Vec<AgentReviewVerdict>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EngineEvent {
    pub project_generation: u64,
    pub run_id: String,
    pub chat_id: String,
    pub active_agents: Vec<AgentState>,
    pub current_log: String,
    pub token_metrics: Option<TokenMetrics>,
    pub pending_tool_approval: Option<ToolApprovalRequest>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TokenMetrics {
    pub agent_id: String,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    pub caveman_mode: bool,
    pub estimated_saved_tokens: u32,
    pub savings_percent: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolApprovalRequest {
    pub approval_id: String,
    pub tool_call_id: i64,
    pub project_generation: u64,
    pub run_id: String,
    pub chat_id: String,
    pub turn_id: i64,
    pub policy_revision: i64,
    pub agent_id: String,
    pub tool_name: String,
    pub input: String,
    pub risk: String,
    pub preview: String,
}

#[derive(Clone, Debug)]
pub struct ToolApprovalDecision {
    pub approved: bool,
    pub remember: bool,
    pub scope: String,
}

pub struct ExecutionContext {
    pub app_handle: AppHandle,
    pub project_generation: u64,
    pub run_id: String,
    pub chat_id: String,
    pub turn_id: i64,
    pub workspace_path: String,
    pub agents_dir: PathBuf,
    pub llm_config: LlmConfig,
    pub db: Arc<DbManager>,
    pub chat_runtime_settings: ChatRuntimeSettings,
    pub caveman_mode: bool,
    pub history: Vec<ChatMessage>,
    pub cancellation: RunCancellation,
    // Thread-safe map for agent states
    pub agent_states: Arc<Mutex<HashMap<String, AgentState>>>,
    pub agents_meta: Vec<AgentMeta>,
}

#[derive(Clone)]
pub struct RunCancellation {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl RunCancellation {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // Register the waiter before the second state check. Without enable(), cancel()
        // could run between the first check and polling notified(), losing notify_waiters().
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

impl ProcessCancellation for RunCancellation {
    fn is_cancelled(&self) -> bool {
        RunCancellation::is_cancelled(self)
    }

    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(RunCancellation::cancelled(self))
    }
}

impl ExecutionContext {
    fn internal_caveman_mode(&self) -> bool {
        let _ = self.caveman_mode;
        true
    }

    pub fn ensure_not_cancelled(&self, agent_id: &str) -> Result<(), String> {
        if self.cancellation.is_cancelled() {
            self.update_agent_status(agent_id, "blocked", "Stopped by user", false);
            return Err("Execution stopped by user.".to_string());
        }
        Ok(())
    }

    pub fn update_agent_status(
        &self,
        agent_id: &str,
        status: &str,
        last_action: &str,
        increment_activation: bool,
    ) {
        self.update_agent_status_with_parent(
            agent_id,
            status,
            last_action,
            increment_activation,
            None,
        );
    }

    pub fn update_agent_status_with_parent(
        &self,
        agent_id: &str,
        status: &str,
        last_action: &str,
        increment_activation: bool,
        activated_by: Option<&str>,
    ) {
        let mut states = self.agent_states.lock().unwrap();
        let next_activation_order = if increment_activation {
            states
                .values()
                .map(|state| state.activation_order)
                .max()
                .unwrap_or(0)
                + 1
        } else {
            0
        };
        let parent_context = activated_by
            .filter(|parent| *parent != "user")
            .map(|parent| {
                let depth = states
                    .get(parent)
                    .map(|state| state.depth.saturating_add(1))
                    .unwrap_or(1);
                (parent.to_string(), depth)
            });
        let state = states.entry(agent_id.to_string()).or_insert_with(|| {
            // Find display name
            let display_name = self
                .agents_meta
                .iter()
                .find(|m| m.agent_id == agent_id)
                .map(|m| m.display_name.clone())
                .unwrap_or_else(|| agent_id.to_string());

            AgentState {
                agent_id: agent_id.to_string(),
                display_name,
                status: "idle".to_string(),
                activation_count: 0,
                last_action: String::new(),
                activated_by: None,
                depth: 0,
                activation_order: 0,
                connection_id: None,
                provider: None,
                model: None,
                max_input_tokens: None,
                max_output_tokens: None,
                max_total_tokens: None,
                used_tokens: None,
                review_verdicts: Vec::new(),
            }
        });

        state.status = status.to_string();
        state.last_action = last_action.to_string();
        if increment_activation {
            state.activation_count += 1;
            state.activation_order = next_activation_order;
            if let Some((parent_id, depth)) = parent_context {
                state.activated_by = Some(parent_id);
                state.depth = depth;
            } else {
                state.activated_by = None;
                state.depth = 0;
            }
            state.connection_id = None;
            state.provider = None;
            state.model = None;
            state.max_input_tokens = None;
            state.max_output_tokens = None;
            state.max_total_tokens = None;
            state.used_tokens = Some(0);
            state.review_verdicts.clear();
        }

        // Fire event to Tauri UI
        let active_agents: Vec<AgentState> = states.values().cloned().collect();
        let event = EngineEvent {
            project_generation: self.project_generation,
            run_id: self.run_id.clone(),
            chat_id: self.chat_id.clone(),
            active_agents,
            current_log: format!("Agent '{}': {} - {}", agent_id, status, last_action),
            token_metrics: None,
            pending_tool_approval: None,
        };
        let _ = self.app_handle.emit("agent-engine-event", event);
    }

    pub fn set_agent_runtime(
        &self,
        agent_id: &str,
        profile: &ResolvedAgentProfile,
        route: &ResolvedLlmRoute,
    ) {
        let mut states = match self.agent_states.lock() {
            Ok(states) => states,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(state) = states.get_mut(agent_id) {
            state.connection_id = Some(route.connection_id.clone());
            state.provider = Some(format!("{:?}", route.config.provider));
            state.model = Some(route.config.model.clone());
            state.max_input_tokens = Some(profile.max_input_tokens);
            state.max_output_tokens = Some(profile.max_output_tokens);
            state.max_total_tokens = Some(profile.max_total_tokens);
        }
        let active_agents: Vec<AgentState> = states.values().cloned().collect();
        let event = EngineEvent {
            project_generation: self.project_generation,
            run_id: self.run_id.clone(),
            chat_id: self.chat_id.clone(),
            active_agents,
            current_log: format!(
                "Agent '{}': route {} / {}",
                agent_id, route.connection_id, route.config.model
            ),
            token_metrics: None,
            pending_tool_approval: None,
        };
        let _ = self.app_handle.emit("agent-engine-event", event);
    }

    pub fn record_agent_usage(&self, agent_id: &str, usage: &LlmUsage) {
        let mut states = match self.agent_states.lock() {
            Ok(states) => states,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(state) = states.get_mut(agent_id) {
            state.used_tokens = Some(
                state
                    .used_tokens
                    .unwrap_or_default()
                    .saturating_add(usage.total_tokens),
            );
        }
    }

    fn record_agent_reviews(&self, agent_id: &str, verdicts: &[ChildReviewVerdict]) {
        let mut states = match self.agent_states.lock() {
            Ok(states) => states,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(state) = states.get_mut(agent_id) {
            state
                .review_verdicts
                .extend(verdicts.iter().map(|verdict| AgentReviewVerdict {
                    child_id: verdict.child_id.clone(),
                    verdict: verdict.verdict.clone(),
                    notes: verdict.notes.clone(),
                }));
        }
        let active_agents: Vec<AgentState> = states.values().cloned().collect();
        let event = EngineEvent {
            project_generation: self.project_generation,
            run_id: self.run_id.clone(),
            chat_id: self.chat_id.clone(),
            active_agents,
            current_log: format!(
                "Agent '{}': recorded {} child review verdict(s)",
                agent_id,
                verdicts.len()
            ),
            token_metrics: None,
            pending_tool_approval: None,
        };
        let _ = self.app_handle.emit("agent-engine-event", event);
    }

    pub fn emit_token_usage(&self, agent_id: &str, usage: &LlmUsage) {
        let caveman_mode = self.internal_caveman_mode();
        let (estimated_saved_tokens, savings_percent) =
            estimate_caveman_savings(usage.completion_tokens, caveman_mode);

        let active_agents: Vec<AgentState> = self
            .agent_states
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();

        let event = EngineEvent {
            project_generation: self.project_generation,
            run_id: self.run_id.clone(),
            chat_id: self.chat_id.clone(),
            active_agents,
            current_log: format!(
                "Agent '{}': token usage - {} prompt / {} output / {} total",
                agent_id, usage.prompt_tokens, usage.completion_tokens, usage.total_tokens,
            ),
            token_metrics: Some(TokenMetrics {
                agent_id: agent_id.to_string(),
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                total_tokens: usage.total_tokens,
                caveman_mode,
                estimated_saved_tokens,
                savings_percent,
            }),
            pending_tool_approval: None,
        };
        let _ = self.app_handle.emit("agent-engine-event", event);
    }
}

fn estimate_caveman_savings(completion_tokens: u32, caveman_mode: bool) -> (u32, f32) {
    if !caveman_mode || completion_tokens == 0 {
        return (0, 0.0);
    }

    let estimated_uncompressed = ((completion_tokens as f32) / 0.35).ceil() as u32;
    let saved = estimated_uncompressed.saturating_sub(completion_tokens);
    let percent = if estimated_uncompressed == 0 {
        0.0
    } else {
        (saved as f32 / estimated_uncompressed as f32) * 100.0
    };

    (saved, percent)
}

fn load_relevant_project_skills(workspace: &str, task_input: &str) -> Option<String> {
    let workspace_root = Path::new(workspace).canonicalize().ok()?;
    let codemycode_dir = workspace_root.join(".codemycode");
    let skills_candidate = codemycode_dir.join("skills");
    for component in [&codemycode_dir, &skills_candidate] {
        let metadata = std::fs::symlink_metadata(component).ok()?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return None;
        }
    }
    let skills_dir = skills_candidate.canonicalize().ok()?;
    if !skills_dir.starts_with(&workspace_root) {
        return None;
    }

    let query_tokens = task_input
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .map(str::trim)
        .filter(|token| token.len() >= 3)
        .map(|token| token.to_lowercase())
        .collect::<Vec<_>>();

    let mut loaded = Vec::new();
    let mut loaded_bytes = 0usize;
    let read_dir = std::fs::read_dir(&skills_dir).ok()?;
    for entry in read_dir.flatten() {
        if loaded.len() >= 5 {
            break;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let Ok(path) = path.canonicalize() else {
            continue;
        };
        if !path.starts_with(&skills_dir) || !path.starts_with(&workspace_root) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let searchable = format!(
            "{}\n{}",
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default(),
            content.lines().take(40).collect::<Vec<_>>().join("\n")
        )
        .to_lowercase();

        let matches_query = query_tokens
            .iter()
            .any(|token| searchable.contains(token.as_str()));
        let always_on = content
            .lines()
            .take(20)
            .any(|line| line.trim().eq_ignore_ascii_case("always_on: true"));
        if !matches_query && !always_on {
            continue;
        }

        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("skill");
        let remaining = MAX_SKILLS_TOTAL_BYTES.saturating_sub(loaded_bytes);
        if remaining == 0 {
            break;
        }
        let (bounded_content, truncated) =
            bound_utf8_bytes(content.trim(), MAX_SKILL_BYTES.min(remaining));
        loaded_bytes = loaded_bytes.saturating_add(bounded_content.len());
        let truncation_note = if truncated {
            "\n[skill_truncated: true]"
        } else {
            ""
        };
        loaded.push(format!(
            "<skill name=\"{}\">\n{}{}\n</skill>",
            xml_escape(name),
            bounded_content,
            truncation_note,
        ));
    }

    if loaded.is_empty() {
        None
    } else {
        Some(loaded.join("\n\n"))
    }
}

fn bound_utf8_bytes(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut end = max_bytes.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (input[..end].to_string(), true)
}

fn workspace_context_prompt(workspace: &str) -> Option<String> {
    let root = Path::new(workspace);
    if !root.exists() || !root.is_dir() {
        return None;
    }

    let entries = top_level_workspace_entries(root, 80);
    let stack = infer_workspace_stack(root);
    let static_site_warning = if workspace_is_basic_static_site(workspace) {
        "\n    This workspace looks like a basic static HTML/CSS/JavaScript site. Preserve that stack: edit existing index.html, CSS, and JavaScript files unless the user explicitly requests a framework migration. Do not invent React/Vite files such as src/App.jsx or src/App.css for this project."
    } else {
        ""
    };

    Some(format!(
        "<workspace_snapshot>\n    inferred_stack: {}\n    top_level_entries:\n{}\n{}    Preserve the existing project structure and framework. Before writing files, inspect the actual files you intend to modify.\n</workspace_snapshot>\n",
        stack,
        if entries.is_empty() {
            "    - <empty or unreadable>".to_string()
        } else {
            entries
                .iter()
                .map(|entry| format!("    - {}", entry))
                .collect::<Vec<_>>()
                .join("\n")
        },
        static_site_warning
    ))
}

fn top_level_workspace_entries(root: &Path, limit: usize) -> Vec<String> {
    let mut entries = std::fs::read_dir(root)
        .ok()
        .into_iter()
        .flat_map(|read_dir| read_dir.flatten())
        .filter_map(|entry| {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if matches!(
                file_name.as_str(),
                ".codemycode" | ".git" | "node_modules" | "target" | "dist"
            ) {
                return None;
            }
            let suffix = entry
                .file_type()
                .ok()
                .filter(|file_type| file_type.is_dir())
                .map(|_| "/")
                .unwrap_or("");
            Some(format!("{}{}", file_name, suffix))
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries.truncate(limit);
    entries
}

fn infer_workspace_stack(root: &Path) -> String {
    if root.join("package.json").is_file() {
        if root.join("src").is_dir() {
            return "node/react-or-vite".to_string();
        }
        return "node".to_string();
    }
    if root.join("index.html").is_file() {
        return "static-html-css-javascript".to_string();
    }

    // Buscar en subdirectorios por proyectos
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.join("package.json").is_file() {
                    return format!("node-project-in-{}", entry.file_name().to_string_lossy());
                }
                if path.join("index.html").is_file() {
                    return format!("html-project-in-{}", entry.file_name().to_string_lossy());
                }
            }
        }
    }

    "unknown".to_string()
}

fn normalize_agent_reference(input: &str) -> String {
    input
        .trim()
        .trim_matches(|ch: char| {
            ch == ':' || ch == '-' || ch == '>' || ch == '`' || ch == '"' || ch == '\''
        })
        .to_lowercase()
}

fn resolve_agent_reference(input: &str, agents: &[AgentMeta]) -> Option<String> {
    let normalized = normalize_agent_reference(input);
    let compact = normalized.split_whitespace().collect::<Vec<_>>().join("-");

    agents.iter().find_map(|agent| {
        let id = agent.agent_id.to_lowercase();
        let display = agent.display_name.to_lowercase();
        if normalized == id
            || compact == id
            || normalized == display
            || normalized.contains(&id)
            || normalized.contains(&display)
        {
            Some(agent.agent_id.clone())
        } else {
            None
        }
    })
}

fn delegation_target_from_line(line: &str, agents: &[AgentMeta]) -> Option<String> {
    let lower = line.to_lowercase();
    let markers = [
        "delegate to:",
        "delegate to",
        "delegating to:",
        "delegating to",
    ];
    for marker in markers {
        if let Some(idx) = lower.find(marker) {
            let after = line[idx + marker.len()..].trim();
            if let Some(target) = resolve_agent_reference(after, agents) {
                return Some(target);
            }
            let first_words = after
                .split_whitespace()
                .take(4)
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(target) = resolve_agent_reference(&first_words, agents) {
                return Some(target);
            }
        }
    }
    None
}

fn parse_delegation_request(
    text: &str,
    agents: &[AgentMeta],
    allowed_agent_ids: &[String],
    fallback_task: &str,
) -> Option<(String, String)> {
    if allowed_agent_ids.is_empty() {
        return None;
    }
    let allowed_agents = agents
        .iter()
        .filter(|agent| allowed_agent_ids.iter().any(|id| id == &agent.agent_id))
        .cloned()
        .collect::<Vec<_>>();
    if allowed_agents.is_empty() {
        return None;
    }

    let lines = text.lines().collect::<Vec<_>>();
    let target_agent_id = lines
        .iter()
        .find_map(|line| delegation_target_from_line(line, &allowed_agents))?;

    let mut task_lines = Vec::new();
    let mut task_started = false;
    for line in &lines {
        let trimmed = line.trim();
        let lower = trimmed.to_lowercase();
        if lower.starts_with("task:") {
            task_started = true;
            task_lines.push(trimmed[5..].trim().to_string());
            continue;
        }
        if task_started {
            task_lines.push(trimmed.to_string());
        }
    }

    let delegated_task = task_lines
        .join("\n")
        .trim()
        .trim_matches('`')
        .trim()
        .to_string();
    if !delegated_task.is_empty() {
        return Some((target_agent_id, delegated_task));
    }

    let fallback = text
        .lines()
        .filter(|line| delegation_target_from_line(line, &allowed_agents).is_none())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();

    Some((
        target_agent_id,
        if fallback.is_empty() {
            fallback_task.to_string()
        } else {
            fallback
        },
    ))
}

#[cfg(test)]
fn child_report_followup_prompt(
    target_agent_id: &str,
    delegated_task: &str,
    child_report: &str,
) -> String {
    child_report_followup_prompt_with_budget(target_agent_id, delegated_task, child_report, 4_096)
}

fn child_report_followup_prompt_with_budget(
    target_agent_id: &str,
    delegated_task: &str,
    child_report: &str,
    max_input_tokens: u32,
) -> String {
    let prefix = format!(
        "Subordinate {target_agent_id} completed the task.\n\
Task assigned: {delegated_task}\n\
Review envelope:\n"
    );
    let suffix = "\nEnd review envelope.\n\n\
Review the child report against the reporting contract before closing upward.\n\
Do not return the child report verbatim or mark it accepted without your own reviewed report.\n\
If the report lacks changed_files, inspected_files, evidence, build/test output, blockers, or requested section-by-section details, delegate a correction or run the missing verification yourself.\n\
If the report is sufficient, emit one parseable review verdict for every pending child before closing:\n\
reviewed_child: <child_id>\n\
review_verdict: accept|correct|retry|escalate\n\
review_notes: <specific evidence-based notes>\n\
Then either delegate the next required lower-level task or compile the final structured report with status, summary, changed_files, inspected_files, evidence, blockers, and next.";
    let envelope_budget = max_input_tokens
        .saturating_sub(estimate_tokens(&prefix))
        .saturating_sub(estimate_tokens(suffix))
        .saturating_mul(3)
        / 4;
    let (bounded_report, truncated) = bound_child_report(child_report, envelope_budget.max(64));
    format!(
        "{prefix}<child_report child_id=\"{target_agent_id}\" truncated=\"{truncated}\">\n{bounded_report}\n</child_report>{suffix}"
    )
}

fn bound_child_report(report: &str, max_tokens: u32) -> (String, bool) {
    if estimate_tokens(report) <= max_tokens {
        return (report.to_string(), false);
    }

    let required_fields = [
        "status:",
        "summary:",
        "changed_files:",
        "inspected_files:",
        "evidence:",
        "blockers:",
        "next:",
    ];
    let mut lines = Vec::new();
    for field in required_fields {
        if let Some(line) = report
            .lines()
            .find(|line| line.trim_start().to_lowercase().starts_with(field))
        {
            lines.push(line.trim().to_string());
        }
    }
    let truncation_marker = "[child_report_truncated: true]".to_string();
    lines.insert(0, truncation_marker.clone());

    let mut bounded = String::new();
    for line in lines {
        let candidate = if bounded.is_empty() {
            line
        } else {
            format!("{bounded}\n{line}")
        };
        if estimate_tokens(&candidate) > max_tokens {
            break;
        }
        bounded = candidate;
    }
    if bounded.is_empty() {
        bounded = truncation_marker;
    }
    (bounded, true)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingChildReview {
    child_id: String,
    report: String,
    child_status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChildReviewVerdict {
    child_id: String,
    verdict: String,
    notes: String,
}

fn parse_child_review_verdict(
    response: &str,
    pending_reviews: &[PendingChildReview],
) -> Result<Vec<ChildReviewVerdict>, String> {
    if pending_reviews.is_empty() {
        return Ok(Vec::new());
    }
    if pending_reviews
        .iter()
        .any(|pending| response.trim() == pending.report.trim())
    {
        return Err("child report echo cannot satisfy the supervisor review gate".to_string());
    }
    let has_report_field = |field: &str| {
        response
            .lines()
            .any(|line| line.trim_start().to_lowercase().starts_with(field))
    };
    if !has_report_field("status:") || !has_report_field("summary:") {
        return Err("supervisor review must include status and summary".to_string());
    }

    let mut reviewed = Vec::new();
    let mut verdicts = Vec::new();
    let mut current_verdict: Option<String> = None;
    let mut current_notes: Option<String> = None;
    for line in response.lines() {
        let trimmed = line.trim();
        let lower_line = trimmed.to_lowercase();
        if lower_line.strip_prefix("reviewed_child:").is_some() {
            if current_verdict.is_some() || current_notes.is_some() {
                return Err(
                    "supervisor review contains incomplete or duplicate verdict fields".to_string(),
                );
            }
            let child_id = trimmed["reviewed_child:".len()..].trim();
            if child_id.is_empty() {
                return Err("reviewed_child cannot be empty".to_string());
            }
            if reviewed.iter().any(|id: &String| id == child_id) {
                return Err(format!("supervisor review duplicates child '{}'", child_id));
            }
            reviewed.push(child_id.to_string());
        } else if let Some(value) = lower_line.strip_prefix("review_verdict:") {
            if reviewed.is_empty() || current_verdict.is_some() {
                return Err("review_verdict must follow reviewed_child exactly once".to_string());
            }
            let verdict = value.trim();
            if !matches!(verdict, "accept" | "correct" | "retry" | "escalate") {
                return Err(format!("unsupported review_verdict '{}'", verdict));
            }
            current_verdict = Some(verdict.to_string());
        } else if lower_line.starts_with("review_notes:") {
            if reviewed.is_empty() || current_notes.is_some() {
                return Err("review_notes must follow one review_verdict exactly once".to_string());
            }
            let notes = trimmed["review_notes:".len()..].trim();
            if notes.is_empty() || notes.eq_ignore_ascii_case("none") {
                return Err("review_notes must contain evidence-based notes".to_string());
            }
            current_notes = Some(notes.to_string());
        }

        if current_verdict.is_some() && current_notes.is_some() {
            let child_id = reviewed
                .last()
                .cloned()
                .ok_or_else(|| "reviewed_child is missing".to_string())?;
            let verdict = current_verdict
                .take()
                .ok_or_else(|| "review_verdict is missing".to_string())?;
            let notes = current_notes
                .take()
                .ok_or_else(|| "review_notes is missing".to_string())?;
            verdicts.push(ChildReviewVerdict {
                child_id,
                verdict,
                notes,
            });
        }
    }

    if current_verdict.is_some() || current_notes.is_some() {
        return Err("supervisor review contains an incomplete verdict".to_string());
    }
    if verdicts.len() != pending_reviews.len()
        || pending_reviews.iter().any(|pending| {
            !verdicts
                .iter()
                .any(|verdict| verdict.child_id == pending.child_id)
        })
    {
        return Err(
            "supervisor review must include exactly one verdict for every pending child"
                .to_string(),
        );
    }
    for verdict in &verdicts {
        let pending = pending_reviews
            .iter()
            .find(|pending| pending.child_id == verdict.child_id)
            .ok_or_else(|| format!("review references unknown child '{}'", verdict.child_id))?;
        if matches!(pending.child_status.as_str(), "blocked" | "needs_review")
            && verdict.verdict == "accept"
        {
            return Err(format!(
                "review cannot accept child '{}' while its status is {}",
                pending.child_id, pending.child_status
            ));
        }
        if matches!(verdict.verdict.as_str(), "retry" | "escalate")
            && status_from_report(response) == "done"
        {
            return Err(format!(
                "review verdict '{}' for child '{}' cannot close with status done",
                verdict.verdict, pending.child_id
            ));
        }
    }
    Ok(verdicts)
}

fn review_history_entry(verdicts: &[ChildReviewVerdict]) -> String {
    verdicts
        .iter()
        .map(|verdict| {
            format!(
                "reviewed_child: {}\nreview_verdict: {}\nreview_notes: {}",
                verdict.child_id, verdict.verdict, verdict.notes
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
fn review_verdicts_require_attention(verdicts: &[ChildReviewVerdict]) -> bool {
    verdicts
        .iter()
        .any(|verdict| matches!(verdict.verdict.as_str(), "retry" | "escalate"))
}

fn apply_review_outcomes(
    unresolved_children: &mut HashSet<String>,
    verdicts: &[ChildReviewVerdict],
) {
    for verdict in verdicts {
        if matches!(verdict.verdict.as_str(), "retry" | "escalate") {
            unresolved_children.insert(verdict.child_id.clone());
        } else {
            unresolved_children.remove(&verdict.child_id);
        }
    }
}

fn project_ceo_final_response(response: &str) -> Result<(String, Option<String>), String> {
    let review_start = response.find("<supervisor_review>");
    let Some(review_start) = review_start else {
        let Some(final_start) = response.find("<final_response>") else {
            return Err(
                "CEO response must include a final_response envelope so internal compact metadata cannot reach the user."
                    .to_string(),
            );
        };
        let final_end = response[final_start..]
            .find("</final_response>")
            .map(|offset| final_start + offset)
            .ok_or_else(|| {
                "CEO response has an unterminated final_response envelope".to_string()
            })?;
        let final_content = response[final_start + "<final_response>".len()..final_end].trim();
        if final_content.is_empty() {
            return Err("CEO final_response envelope is empty".to_string());
        }
        return Ok((final_content.to_string(), None));
    };
    let review_end = response[review_start..]
        .find("</supervisor_review>")
        .map(|offset| review_start + offset)
        .ok_or_else(|| "CEO response has an unterminated supervisor_review envelope".to_string())?;
    let final_start = response[review_end + "</supervisor_review>".len()..]
        .find("<final_response>")
        .map(|offset| review_end + "</supervisor_review>".len() + offset)
        .ok_or_else(|| "CEO response is missing the final_response envelope".to_string())?;
    let final_end = response[final_start..]
        .find("</final_response>")
        .map(|offset| final_start + offset)
        .ok_or_else(|| "CEO response has an unterminated final_response envelope".to_string())?;
    let final_content = response[final_start + "<final_response>".len()..final_end].trim();
    if final_content.is_empty() {
        return Err("CEO final_response envelope is empty".to_string());
    }
    let review = response[review_start + "<supervisor_review>".len()..review_end]
        .trim()
        .to_string();
    Ok((final_content.to_string(), Some(review)))
}

fn task_requests_workspace_changes(task: &str) -> bool {
    let lower = task.to_lowercase();
    [
        "cambia",
        "change",
        "edita",
        "edit",
        "crea",
        "create",
        "actualiza",
        "update",
        "implementa",
        "implement",
        "mejora",
        "improve",
        "ajusta",
        "adjust",
        "rediseña",
        "redesign",
        "modifica",
        "modify",
        "corrige",
        "fix",
        "arregla",
        "reescribe",
        "rewrite",
        "guarda",
        "guardó",
        "guardo",
        "save",
        "escribe",
        "write",
        "realiza",
        "ejecuta",
        "hazlo",
        "haslo",
        "intenta",
        "intentalo",
        "inténtalo",
        "de nuevo",
        "otra vez",
        "try again",
        "again",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn report_claims_file_changes(response: &str) -> bool {
    let lower = response.to_lowercase();
    for line in lower.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("changed_files:") {
            let value = value.trim();
            return !value.is_empty()
                && value != "none"
                && value != "ninguno"
                && value != "n/a"
                && value != "-";
        }
    }

    [
        "archivos cambiados",
        "archivos modificados",
        "files changed",
        "changed files",
        "modifiqué",
        "modifique",
        "actualicé",
        "actualice",
        "rediseñé",
        "rediseñe",
        "reescribí",
        "reescribi",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn implementation_agent_requires_write(agent_id: &str) -> bool {
    matches!(
        agent_id,
        "frontend-developer"
            | "backend-developer"
            | "fullstack-developer"
            | "mobile-developer"
            | "devops-engineer"
            | "security-engineer"
    )
}

fn task_is_frontend_related(task: &str) -> bool {
    let lower = task.to_lowercase();
    [
        "front",
        "frontend",
        "ui",
        "ux",
        "diseño",
        "design",
        "html",
        "css",
        "javascript",
        "react",
        "vue",
        "svelte",
        "landing",
        "portfolio",
        "portafolio",
        "página",
        "pagina",
        "responsive",
        "styles",
        "component",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn automatic_delegation_target(
    agent_id: &str,
    allowed_agent_ids: &[String],
    task: &str,
) -> Option<String> {
    if !task_requests_workspace_changes(task) {
        return None;
    }

    let preferred = match agent_id {
        "ceo" => Some("cto"),
        "cto" => Some("tech-lead"),
        "tech-lead" if task_is_frontend_related(task) => Some("frontend-developer"),
        "tech-lead" => Some("fullstack-developer"),
        _ => None,
    }?;

    allowed_agent_ids
        .iter()
        .any(|id| id == preferred)
        .then(|| preferred.to_string())
}

fn automatic_delegation_task(agent_id: &str, target_agent_id: &str, task: &str) -> String {
    match (agent_id, target_agent_id) {
        ("ceo", "cto") => format!(
            "Implement the user's requested workspace file changes through the technical chain.\n\
Original task:\n{task}\n\n\
Requirements:\n\
- Do not stop at analysis.\n\
- Delegate implementation to the appropriate technical direct report.\n\
- Ensure a leaf implementation agent uses write tools before any done report.\n\
- Final report must include changed_files, inspected_files, evidence, blockers, and next."
        ),
        ("cto", "tech-lead") => format!(
            "Coordinate and execute this implementation task through the correct developer.\n\
Original task:\n{task}\n\n\
Requirements:\n\
- Delegate frontend/UI work to frontend-developer.\n\
- Do not report done until a developer has successfully used edit_file, write_file, append_file, create_file, or create_dir.\n\
- Return changed_files, inspected_files, evidence, blockers, and next."
        ),
        ("tech-lead", "frontend-developer") => format!(
            "Execute the frontend file changes now.\n\
Original task:\n{task}\n\n\
Required behavior:\n\
- Inspect the relevant files once.\n\
- Then use edit_file, write_file, append_file, create_file, or create_dir to change files.\n\
- Preserve the existing project stack. For a basic static site, edit index.html, CSS, and JavaScript files instead of creating React/Vite files.\n\
- Do not report blocked because tool output is missing if read/list tools returned content.\n\
- Report changed_files, inspected_files, evidence, blockers, and next."
        ),
        _ => task.to_string(),
    }
}

fn report_blocks_on_missing_tool_output(response: &str) -> bool {
    let lower = response.to_lowercase();
    [
        "no devolvió salida",
        "no devolvio salida",
        "no hay salida",
        "sin salida",
        "no output",
        "no usable output",
        "no pude inspeccionar",
        "no pudo inspeccionar",
        "no pude leer",
        "no pudo leer",
        "no retornando salida",
        "no está retornando salida",
        "no esta retornando salida",
        "runtime de herramientas",
        "canal de herramientas",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn final_report_correction_prompt(
    response: &str,
    agent_id: &str,
    task_requires_changes: bool,
    write_tools_used: bool,
    context_tools_used: bool,
) -> Option<String> {
    let lower = response.to_lowercase();
    let asks_user_for_workspace_evidence = (lower.contains("git status")
        || lower.contains("git diff")
        || lower.contains("npm run build")
        || lower.contains("cargo test")
        || lower.contains("npm run tauri"))
        && (lower.contains("compartir")
            || lower.contains("share")
            || lower.contains("reenviar")
            || lower.contains("send")
            || lower.contains("no puedo")
            || lower.contains("i cannot")
            || lower.contains("falta")
            || lower.contains("missing"));

    let required_fields = [
        "status:",
        "summary:",
        "changed_files:",
        "inspected_files:",
        "evidence:",
        "blockers:",
        "next:",
    ];
    let uses_structured_report = lower.contains("status:")
        || lower.contains("summary:")
        || lower.contains("evidence:")
        || lower.contains("blockers:");
    let missing_fields = required_fields
        .iter()
        .filter(|field| !lower.contains(**field))
        .copied()
        .collect::<Vec<_>>();

    let claims_unexecuted_changes = report_claims_file_changes(response) && !write_tools_used;
    let report_status = status_from_report(response);
    let closes_implementation_without_write = implementation_agent_requires_write(agent_id)
        && task_requires_changes
        && report_status == "done"
        && !write_tools_used;
    let closes_implementation_without_inspection = implementation_agent_requires_write(agent_id)
        && task_requires_changes
        && write_tools_used
        && !context_tools_used
        && report_status != "blocked";
    let blocks_after_context_tools = implementation_agent_requires_write(agent_id)
        && task_requires_changes
        && context_tools_used
        && !write_tools_used
        && report_blocks_on_missing_tool_output(response);
    // Reuse the actual user-facing projection parser so malformed, empty, unterminated, or
    // incorrectly ordered envelopes are corrected inside the agent loop rather than failing
    // only after the loop has already closed.
    let ceo_invalid_final_envelope =
        agent_id == "ceo" && project_ceo_final_response(response).is_err();

    if asks_user_for_workspace_evidence
        || (uses_structured_report && !missing_fields.is_empty())
        || claims_unexecuted_changes
        || closes_implementation_without_write
        || closes_implementation_without_inspection
        || blocks_after_context_tools
        || ceo_invalid_final_envelope
    {
        return Some(format!(
            "Your previous response cannot be accepted as a final report.\n\
Previous response:\n{response}\n\n\
Correction required:\n\
- Do not ask the user to provide workspace evidence you can obtain with tools.\n\
- If you need git status, changed files, diffs, tests, or build output, request the appropriate READ_FILE, LIST_FILES, GREP, or RUN_COMMAND tool call now.\n\
- If you are responsible for implementation and the task requires file changes, request CREATE_FILE, WRITE_FILE, APPEND_FILE, EDIT_FILE, or CREATE_DIR tool calls before reporting done. No successful write tool call has been recorded for this turn yet.\n\
- If you are responsible for implementation, inspect the actual workspace structure with LIST_FILES and READ_FILE before writing files. Do not invent framework paths such as src/App.jsx or src/App.css for a static HTML/CSS/JavaScript project.\n\
- You already have successful workspace inspection output available in this turn. Do not report blocked because tool output is missing; use the inspected paths and request write tools next.\n\
- If your role is product, UX, UI, documentation, marketing, or analysis and you are not implementing files, report changed_files: none and set next to the implementation handoff needed.\n\
- Return a complete final report only after verification.\n\
- If you are the CEO, place the natural user-facing answer inside a complete <final_response>...</final_response> envelope. Internal compact report fields must remain outside that projection.\n\
- Required final fields: status, summary, changed_files, inspected_files, evidence, blockers, next."
        ));
    }

    None
}

fn status_from_report(report: &str) -> &'static str {
    let lower = report.to_lowercase();
    for line in lower.lines() {
        let trimmed = line.trim();
        if let Some(status) = trimmed.strip_prefix("status:") {
            let status = status.trim();
            let token = match status.split_whitespace().next() {
                Some(token) => token,
                None => "",
            };
            if token == "blocked" {
                return "blocked";
            }
            if token == "needs_review" || status.starts_with("needs review") {
                return "needs_review";
            }
            if token == "done" {
                return "done";
            }
        }
    }
    "needs_review"
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn select_history_for_budget(
    system_prompt: &str,
    user_prompt: &str,
    history: &[ChatMessage],
    max_input_tokens: u32,
) -> Result<Vec<ChatMessage>, String> {
    let fixed_tokens = estimate_tokens(system_prompt).saturating_add(estimate_tokens(user_prompt));
    if fixed_tokens > max_input_tokens {
        return Err(format!(
            "Input budget exceeded before history: system and task require {} tokens, max_input_tokens is {}.",
            fixed_tokens, max_input_tokens
        ));
    }

    let mut remaining = max_input_tokens - fixed_tokens;
    let mut selected = Vec::new();
    for message in history.iter().rev() {
        let message_tokens = estimate_tokens(&message.content);
        if message_tokens <= remaining {
            remaining = remaining.saturating_sub(message_tokens);
            selected.push(message.clone());
        } else {
            // History is a contiguous recent suffix. Once the first recent message does not
            // fit, older messages cannot be inserted around that gap.
            break;
        }
    }
    selected.reverse();
    Ok(selected)
}

fn history_for_activation(activated_by: &str, history: &[ChatMessage]) -> Vec<ChatMessage> {
    if activated_by == "user" {
        history.to_vec()
    } else {
        Vec::new()
    }
}

fn output_budget_for_call(
    used_tokens: u32,
    max_total_tokens: u32,
    max_output_tokens: u32,
    estimated_input_tokens: u32,
) -> Result<u32, String> {
    if used_tokens >= max_total_tokens {
        return Err(format!(
            "Total token budget exhausted: used {} of {} tokens.",
            used_tokens, max_total_tokens
        ));
    }
    let remaining_total = max_total_tokens - used_tokens;
    let remaining_output = remaining_total.saturating_sub(estimated_input_tokens);
    if remaining_output == 0 {
        return Err(format!(
            "No output-token budget remains after the estimated input (used {}, input {}, max_total {}).",
            used_tokens, estimated_input_tokens, max_total_tokens
        ));
    }
    Ok(max_output_tokens.min(remaining_output))
}

fn validate_post_call_usage(
    usage: &LlmUsage,
    used_tokens: u32,
    max_input_tokens: u32,
    max_output_tokens: u32,
    max_total_tokens: u32,
) -> Result<(), String> {
    let next_total = used_tokens.saturating_add(usage.total_tokens);
    if usage.prompt_tokens > max_input_tokens {
        return Err(format!(
            "Provider-reported input usage {} exceeds max_input_tokens {}; response effects were blocked.",
            usage.prompt_tokens, max_input_tokens
        ));
    }
    if usage.completion_tokens > max_output_tokens {
        return Err(format!(
            "Provider-reported output usage {} exceeds this call's max_output_tokens {}; response effects were blocked.",
            usage.completion_tokens, max_output_tokens
        ));
    }
    if next_total > max_total_tokens {
        return Err(format!(
            "Provider-reported total usage would reach {} tokens, exceeding max_total_tokens {}; response effects were blocked.",
            next_total, max_total_tokens
        ));
    }
    Ok(())
}

pub async fn run_agent_task(
    context: Arc<ExecutionContext>,
    agent_id: String,
    task_input: String,
    activated_by: String,
) -> Result<AgentTaskOutcome, String> {
    context.ensure_not_cancelled(&agent_id)?;
    context.update_agent_status_with_parent(
        &agent_id,
        "thinking",
        &format!("Received task from {}", activated_by),
        true,
        Some(&activated_by),
    );

    let activation_id = match context.db.add_activation_for_turn(
        &context.chat_id,
        Some(context.turn_id),
        &agent_id,
        &activated_by,
        &task_input,
        "running",
    ) {
        Ok(id) if id > 0 => id,
        Ok(_) | Err(_) => {
            let detail =
                "Durable activation evidence could not be created; execution stopped for review.";
            context.update_agent_status(&agent_id, "needs_review", detail, false);
            return Err(detail.to_string());
        }
    };

    let outcome = run_agent_task_inner(
        Arc::clone(&context),
        agent_id.clone(),
        task_input,
        activated_by,
    )
    .await;
    let (terminal_status, response) = match &outcome {
        Ok(outcome) => (
            activation_terminal_status(&outcome.status),
            outcome.response.as_str(),
        ),
        Err(error) if error == "Execution stopped by user." => {
            (ActivationTerminalStatus::Cancelled, error.as_str())
        }
        Err(error) => (ActivationTerminalStatus::NeedsReview, error.as_str()),
    };

    if let Err(error) = finalize_activation(&context, activation_id, response, terminal_status) {
        let detail = format!(
            "Activation terminal journal failed; effect/result status is unknown. Review required: {}",
            error
        );
        context.update_agent_status(&agent_id, "needs_review", &detail, false);
        return Err(detail);
    }

    match &outcome {
        Ok(outcome) => {
            context.update_agent_status(
                &agent_id,
                &outcome.status,
                if outcome.status == "done" {
                    "Finished execution"
                } else {
                    "Finished with unresolved report status"
                },
                false,
            );
            if agent_id == "ceo" && outcome.status == "done" {
                extract_and_save_durable_memories(&outcome.response, Arc::clone(&context.db));
            }
            Ok(outcome.clone())
        }
        Err(error) => {
            let status = if error == "Execution stopped by user." {
                "cancelled"
            } else {
                "needs_review"
            };
            context.update_agent_status(&agent_id, status, error, false);
            Err(error.clone())
        }
    }
}

fn activation_terminal_status(status: &str) -> ActivationTerminalStatus {
    match status {
        "done" => ActivationTerminalStatus::Done,
        "blocked" => ActivationTerminalStatus::Blocked,
        "cancelled" => ActivationTerminalStatus::Cancelled,
        "needs_review" => ActivationTerminalStatus::NeedsReview,
        _ => ActivationTerminalStatus::Failed,
    }
}

fn finalize_activation(
    context: &ExecutionContext,
    activation_id: i64,
    response: &str,
    status: ActivationTerminalStatus,
) -> Result<(), String> {
    context
        .db
        .finish_activation(activation_id, response, status)
        .map_err(|error| error.to_string())
}

async fn run_agent_task_inner(
    context: Arc<ExecutionContext>,
    agent_id: String,
    task_input: String,
    activated_by: String,
) -> Result<AgentTaskOutcome, String> {
    // Load agent configuration files. The outer wrapper owns the only durable
    // activation finalization path, including every early return from here.
    context.ensure_not_cancelled(&agent_id)?;
    let meta = context
        .agents_meta
        .iter()
        .find(|m| m.agent_id == agent_id)
        .ok_or_else(|| format!("Agent metadata not found for ID: {}", agent_id))?;

    let config = load_agent_config(&context.agents_dir, meta.clone())
        .map_err(|e| format!("Failed to load config for agent {}: {}", agent_id, e))?;

    let (runtime_profile, resolved_routes) = match resolve_agent_routes_for_chat(
        &context.llm_config,
        &agent_id,
        &context.chat_runtime_settings.route,
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            context.update_agent_status(
                &agent_id,
                "blocked",
                &format!("Invalid runtime route: {}", error),
                false,
            );
            return Err(error.to_string());
        }
    };
    let primary_route = resolved_routes
        .first()
        .ok_or_else(|| format!("Agent {} has no resolved model routes.", agent_id))?;
    context.set_agent_runtime(&agent_id, &runtime_profile, primary_route);

    let automatic_child_report = if let Some(target_agent_id) =
        automatic_delegation_target(&agent_id, &config.meta.delegates_to, &task_input)
    {
        context.ensure_not_cancelled(&agent_id)?;
        let delegated_task = automatic_delegation_task(&agent_id, &target_agent_id, &task_input);
        context.update_agent_status(
            &agent_id,
            "waiting_for_child",
            &format!("Auto-routed implementation to {}", target_agent_id),
            false,
        );
        let child_outcome = match Box::pin(run_agent_task(
            Arc::clone(&context),
            target_agent_id.clone(),
            delegated_task.clone(),
            agent_id.clone(),
        ))
        .await
        {
            Ok(report) => report,
            Err(error) => {
                let detail = format!(
                    "Child {} failed before parent review: {}",
                    target_agent_id, error
                );
                context.update_agent_status(&agent_id, "needs_review", &detail, false);
                return Err(detail);
            }
        };
        context.ensure_not_cancelled(&agent_id)?;
        context.update_agent_status(
            &agent_id,
            "thinking",
            &format!("Reviewing report from {}", target_agent_id),
            false,
        );
        Some((target_agent_id, delegated_task, child_outcome))
    } else {
        None
    };

    let mut pending_reviews: Vec<PendingChildReview> = Vec::new();
    let mut review_history: Vec<String> = Vec::new();
    let mut unresolved_review_children = HashSet::new();
    if let Some((target_agent_id, _delegated_task, child_outcome)) = automatic_child_report.as_ref()
    {
        pending_reviews.push(PendingChildReview {
            child_id: target_agent_id.clone(),
            report: child_outcome.response.clone(),
            child_status: child_outcome.status.clone(),
        });
    }

    // 3. Compile prompt
    let mut system_prompt = compile_prompt(&config, &context.workspace_path, true);
    append_chat_language_instruction(
        &mut system_prompt,
        &agent_id,
        &context.chat_runtime_settings.language,
    );
    if let Some(workspace_prompt) = workspace_context_prompt(&context.workspace_path) {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(&workspace_prompt);
    }
    if let Some(skills_prompt) = load_relevant_project_skills(&context.workspace_path, &task_input)
    {
        system_prompt.push_str("\n\n<project_skills>\n");
        system_prompt.push_str(&skills_prompt);
        system_prompt.push_str("\n</project_skills>\n");
    }

    // 4. Retrieve durable memory from SQLite to insert into user prompt
    let memory_obs = context
        .db
        .search_durable_memory(&task_input)
        .unwrap_or_default();
    let mut memory_str = String::new();
    if !memory_obs.is_empty() {
        memory_str.push_str("\n### RELEVANT PROJECT MEMORIES:\n");
        for obs in memory_obs {
            memory_str.push_str(&format!(
                "- [{} Memory]: {}\n",
                obs.agent_id, obs.observation
            ));
        }
    }

    let mut user_prompt = if let Some((target_agent_id, delegated_task, child_outcome)) =
        automatic_child_report.as_ref()
    {
        child_report_followup_prompt_with_budget(
            target_agent_id,
            delegated_task,
            &child_outcome.response,
            runtime_profile.max_input_tokens,
        )
    } else {
        format!("{}{}", memory_str, task_input)
    };

    // 5. Call LLM
    let mut turn = 0;
    let max_turns = runtime_profile.max_steps;
    let mut used_tokens = 0;
    let activation_history = history_for_activation(&activated_by, &context.history);
    let mut final_response = String::new();

    while turn < max_turns {
        turn += 1;
        context.ensure_not_cancelled(&agent_id)?;

        let selected_history = match select_history_for_budget(
            &system_prompt,
            &user_prompt,
            &activation_history,
            runtime_profile.max_input_tokens,
        ) {
            Ok(history) => history,
            Err(error) => {
                context.update_agent_status(&agent_id, "blocked", &error, false);
                return Err(error);
            }
        };
        let estimated_input_tokens = estimate_tokens(&system_prompt)
            .saturating_add(estimate_tokens(&user_prompt))
            .saturating_add(
                selected_history
                    .iter()
                    .map(|message| estimate_tokens(&message.content))
                    .sum::<u32>(),
            );
        let max_output_tokens = match output_budget_for_call(
            used_tokens,
            runtime_profile.max_total_tokens,
            runtime_profile.max_output_tokens,
            estimated_input_tokens,
        ) {
            Ok(tokens) => tokens,
            Err(error) => {
                context.update_agent_status(&agent_id, "needs_review", &error, false);
                return Err(error);
            }
        };

        let mut attempts = Vec::new();
        let mut successful_response = None;
        for (route_index, route) in resolved_routes.iter().enumerate() {
            let mut resolved_config: ResolvedLlmConfig = route.config.clone();
            resolved_config.max_output_tokens = max_output_tokens;
            // Emit the route before every attempt, including a return to the primary after a
            // transient fallback failure. The shared usage counter is never reset here.
            context.set_agent_runtime(&agent_id, &runtime_profile, route);
            let result = tokio::select! {
                result = call_llm(
                    &system_prompt,
                    &user_prompt,
                    selected_history.clone(),
                    &resolved_config,
                ) => result,
                _ = context.cancellation.cancelled() => {
                    context.update_agent_status(&agent_id, "blocked", "Stopped by user", false);
                    return Err("Execution stopped by user.".to_string());
                }
            };

            match result {
                Ok(response) => {
                    successful_response = Some(response);
                    break;
                }
                Err(error) => {
                    attempts.push(format!(
                        "{} / {}: {}",
                        route.connection_id, route.config.model, error
                    ));
                    if error.retryable && route_index + 1 < resolved_routes.len() {
                        let next = &resolved_routes[route_index + 1];
                        context.update_agent_status(
                            &agent_id,
                            "thinking",
                            &format!(
                                "Fallback {} / {} -> {} / {}",
                                route.connection_id,
                                route.config.model,
                                next.connection_id,
                                next.config.model
                            ),
                            false,
                        );
                        continue;
                    }

                    let detail = format!(
                        "LLM route failed for agent {}. Attempts: {}",
                        agent_id,
                        attempts.join("; ")
                    );
                    context.update_agent_status(&agent_id, "needs_review", &detail, false);
                    return Err(detail);
                }
            }
        }

        let llm_response = successful_response.ok_or_else(|| {
            format!(
                "LLM route failed for agent {}. Attempts: {}",
                agent_id,
                attempts.join("; ")
            )
        })?;
        // Provider usage is a cost/observability fact even when the response exceeds a hard
        // budget and its content/effects are rejected below.
        context.record_agent_usage(&agent_id, &llm_response.usage);
        context.emit_token_usage(&agent_id, &llm_response.usage);
        if let Err(error) = validate_post_call_usage(
            &llm_response.usage,
            used_tokens,
            runtime_profile.max_input_tokens,
            max_output_tokens,
            runtime_profile.max_total_tokens,
        ) {
            context.update_agent_status(&agent_id, "needs_review", &error, false);
            return Err(error);
        }
        used_tokens = used_tokens.saturating_add(llm_response.usage.total_tokens);
        let llm_res = llm_response.content;
        context.ensure_not_cancelled(&agent_id)?;

        if !pending_reviews.is_empty() {
            match parse_child_review_verdict(&llm_res, &pending_reviews) {
                Ok(verdicts) => {
                    apply_review_outcomes(&mut unresolved_review_children, &verdicts);
                    context.record_agent_reviews(&agent_id, &verdicts);
                    review_history.push(review_history_entry(&verdicts));
                    pending_reviews.clear();
                }
                Err(review_error) => {
                    user_prompt = format!(
                        "The supervisor review gate is still open: {}.\n\
Do not close, delegate another child, or return a final answer yet. Emit one complete verdict for every pending child using exactly:\n\
reviewed_child: <child_id>\n\
review_verdict: accept|correct|retry|escalate\n\
review_notes: <specific evidence-based notes>\n\
Include status, summary, changed_files, inspected_files, evidence, blockers, and next. Do not echo the child report verbatim.",
                        review_error
                    );
                    continue;
                }
            }
        }

        if let Some((target_agent_id, delegated_task)) = parse_delegation_request(
            &llm_res,
            &context.agents_meta,
            &config.meta.delegates_to,
            &task_input,
        ) {
            context.ensure_not_cancelled(&agent_id)?;
            context.update_agent_status(
                &agent_id,
                "waiting_for_child",
                &format!("Delegated to {}", target_agent_id),
                false,
            );

            let child_outcome = match Box::pin(run_agent_task(
                Arc::clone(&context),
                target_agent_id.clone(),
                delegated_task.clone(),
                agent_id.clone(),
            ))
            .await
            {
                Ok(report) => report,
                Err(error) => {
                    let detail = format!(
                        "Child {} failed before parent review: {}",
                        target_agent_id, error
                    );
                    context.update_agent_status(&agent_id, "needs_review", &detail, false);
                    return Err(detail);
                }
            };
            context.ensure_not_cancelled(&agent_id)?;

            context.update_agent_status(
                &agent_id,
                "thinking",
                &format!("Resumed. Received response from {}", target_agent_id),
                false,
            );

            pending_reviews.push(PendingChildReview {
                child_id: target_agent_id.clone(),
                report: child_outcome.response.clone(),
                child_status: child_outcome.status.clone(),
            });
            user_prompt = child_report_followup_prompt_with_budget(
                &target_agent_id,
                &delegated_task,
                &child_outcome.response,
                runtime_profile.max_input_tokens,
            );
            continue;
        }

        // Check for tool execution directives.
        let requested_tools = parse_tool_requests(&llm_res);
        if !requested_tools.is_empty() {
            let write_tools_used = context
                .db
                .turn_has_write_tool_call(context.turn_id)
                .map_err(|_| {
                    let detail =
                        "Durable tool evidence is unavailable; execution stopped for review.";
                    context.update_agent_status(&agent_id, "needs_review", detail, false);
                    detail.to_string()
                })?;
            let context_tools_used = context
                .db
                .turn_agent_has_context_tool_call(context.turn_id, &agent_id)
                .map_err(|_| {
                    let detail =
                        "Durable tool evidence is unavailable; execution stopped for review.";
                    context.update_agent_status(&agent_id, "needs_review", detail, false);
                    detail.to_string()
                })?;
            let write_tools_requested = requested_tools.iter().any(ToolRequest::is_write_tool);
            let context_tools_requested = requested_tools.iter().any(ToolRequest::is_context_tool);
            if implementation_agent_requires_write(&agent_id)
                && task_requests_workspace_changes(&task_input)
                && !context_tools_used
                && write_tools_requested
            {
                user_prompt = if context_tools_requested {
                    "Do not combine first inspection and file writes in the same response. Use the inspection results before choosing write paths. Next response must be only a structured JSON tool request using list_files and read_file for the files you intend to modify."
                } else {
                    "Before writing files, inspect the actual workspace structure first. Next response must be only a structured JSON tool request using list_files and read_file for the files you intend to modify. Do not create or write framework paths such as src/App.jsx or src/App.css unless the inspected project already uses that structure."
                }
                .to_string();
                continue;
            }
            if implementation_agent_requires_write(&agent_id)
                && task_requests_workspace_changes(&task_input)
                && context_tools_used
                && !write_tools_used
                && !requested_tools.iter().any(ToolRequest::is_write_tool)
            {
                user_prompt = "You already inspected the workspace successfully in this turn. The task requires file changes, and no successful write tool call has been recorded yet.\nNext response must be only a structured JSON tool request using edit_file, write_file, append_file, create_file, or create_dir. Do not call READ_FILE, LIST_FILES, GREP, GLOB, or RUN_COMMAND again until after a write tool succeeds.".to_string();
                continue;
            }

            let Some(tool_batch) =
                execute_tools_if_requested(&llm_res, Arc::clone(&context), &agent_id).await
            else {
                continue;
            };
            if tool_batch.stop_instance {
                if context.cancellation.is_cancelled() {
                    return Err("Execution stopped by user.".to_string());
                }
                context.update_agent_status(&agent_id, "needs_review", &tool_batch.text, false);
                return Err(tool_batch.text);
            }
            context.ensure_not_cancelled(&agent_id)?;
            let write_tools_used = context
                .db
                .turn_has_write_tool_call(context.turn_id)
                .map_err(|_| {
                    let detail =
                        "Durable tool evidence is unavailable; execution stopped for review.";
                    context.update_agent_status(&agent_id, "needs_review", detail, false);
                    detail.to_string()
                })?;
            let context_tools_used = context
                .db
                .turn_agent_has_context_tool_call(context.turn_id, &agent_id)
                .map_err(|_| {
                    let detail =
                        "Durable tool evidence is unavailable; execution stopped for review.";
                    context.update_agent_status(&agent_id, "needs_review", detail, false);
                    detail.to_string()
                })?;
            if implementation_agent_requires_write(&agent_id)
                && task_requests_workspace_changes(&task_input)
                && context_tools_used
                && !write_tools_used
            {
                user_prompt = format!(
                    "Tool execution completed.\nResult:\n{}\n\nThe workspace inspection above is usable. The assigned task requires file changes and no successful write tool call has been recorded yet.\nNext response must be a structured JSON tool request using edit_file, write_file, append_file, create_file, or create_dir. Do not report blocked because tool output is missing. If you truly cannot write, report a specific external blocker that is not solved by more READ_FILE or LIST_FILES calls.",
                    tool_batch.text
                );
            } else {
                user_prompt = format!(
                    "Tool execution completed.\nResult:\n{}\n\nReview this result and continue.",
                    tool_batch.text
                );
            }
            continue;
        }

        // If no delegation or tool call, it's a final answer/report
        let write_tools_used = context
            .db
            .turn_has_write_tool_call(context.turn_id)
            .map_err(|_| {
                let detail = "Durable tool evidence is unavailable; execution stopped for review.";
                context.update_agent_status(&agent_id, "needs_review", detail, false);
                detail.to_string()
            })?;
        let context_tools_used = context
            .db
            .turn_agent_has_context_tool_call(context.turn_id, &agent_id)
            .map_err(|_| {
                let detail = "Durable tool evidence is unavailable; execution stopped for review.";
                context.update_agent_status(&agent_id, "needs_review", detail, false);
                detail.to_string()
            })?;
        if let Some(correction_prompt) = final_report_correction_prompt(
            &llm_res,
            &agent_id,
            task_requests_workspace_changes(&task_input),
            write_tools_used,
            context_tools_used,
        ) {
            user_prompt = correction_prompt;
            continue;
        }
        final_response = llm_res;
        break;
    }

    if final_response.trim().is_empty() {
        let error = format!(
            "Agent {} reached the turn limit without producing an acceptable final report.",
            agent_id
        );
        context.update_agent_status(&agent_id, "needs_review", &error, false);
        return Err(error);
    }

    if !pending_reviews.is_empty() {
        let error = "Agent reached closure with pending child reviews.".to_string();
        context.update_agent_status(&agent_id, "needs_review", &error, false);
        return Err(error);
    }

    let projection = if agent_id == "ceo" {
        project_ceo_final_response(&final_response)
    } else {
        Ok((final_response.clone(), None))
    };
    let (projected_response, envelope_review) = match projection {
        Ok(projection) => projection,
        Err(error) => {
            context.update_agent_status(&agent_id, "needs_review", &error, false);
            return Err(error);
        }
    };
    if let Some(review) = envelope_review.filter(|_| review_history.is_empty()) {
        review_history.push(review);
    }
    let final_status = if !unresolved_review_children.is_empty() {
        "needs_review"
    } else if agent_id == "ceo"
        && final_response.contains("<final_response>")
        && final_response.contains("<supervisor_review>")
    {
        let review_status = match final_response
            .find("<supervisor_review>")
            .and_then(|start| {
                final_response[start..]
                    .find("</supervisor_review>")
                    .map(|end| &final_response[start..start + end])
            })
            .map(status_from_report)
        {
            Some(status) => status,
            None => "needs_review",
        };
        review_status
    } else if agent_id == "ceo" && final_response.contains("<final_response>") {
        // This explicit envelope is the CEO's natural-language path for a direct/trivial
        // response. It is not the fallback used for malformed internal reports.
        "done"
    } else {
        status_from_report(&final_response)
    };
    Ok(AgentTaskOutcome {
        response: projected_response,
        status: final_status.to_string(),
    })
}

fn append_chat_language_instruction(prompt: &mut String, agent_id: &str, language: &str) {
    if agent_id != "ceo" {
        return;
    }
    let instruction = match language {
        "en" => "For this chat, write the CEO's <final_response> in English. Keep code and technical output unchanged.",
        _ => "Para este chat, escribe el <final_response> del CEO en Español. Conserva sin cambios el código y la salida técnica.",
    };
    prompt.push_str("\n\n<chat_language>\n");
    prompt.push_str(instruction);
    prompt.push_str("\n</chat_language>\n");
}

#[derive(Debug, PartialEq)]
enum ToolRequest {
    ReadFile(String),
    ListFiles {
        path: String,
        max_depth: usize,
    },
    Grep {
        pattern: String,
        path: String,
    },
    Glob {
        pattern: String,
    },
    CreateDir(String),
    CreateFile {
        path: String,
        content: String,
    },
    WriteFile {
        path: String,
        content: String,
    },
    AppendFile {
        path: String,
        content: String,
    },
    EditFile {
        path: String,
        old_string: String,
        new_string: String,
        replace_all: bool,
    },
    RunCommand(String),
}

impl ToolRequest {
    fn tool_name(&self) -> &'static str {
        match self {
            ToolRequest::ReadFile(_) => "read_file",
            ToolRequest::ListFiles { .. } => "list_files",
            ToolRequest::Grep { .. } => "grep",
            ToolRequest::Glob { .. } => "glob",
            ToolRequest::CreateDir(_) => "create_dir",
            ToolRequest::CreateFile { .. } => "create_file",
            ToolRequest::WriteFile { .. } => "write_file",
            ToolRequest::AppendFile { .. } => "append_file",
            ToolRequest::EditFile { .. } => "edit_file",
            ToolRequest::RunCommand(_) => "run_command",
        }
    }

    fn input_json(&self) -> String {
        let value = match self {
            ToolRequest::ReadFile(path) => serde_json::json!({ "path": path }),
            ToolRequest::ListFiles { path, max_depth } => {
                serde_json::json!({ "path": path, "max_depth": max_depth })
            }
            ToolRequest::Grep { pattern, path } => {
                serde_json::json!({ "pattern": pattern, "path": path })
            }
            ToolRequest::Glob { pattern } => serde_json::json!({ "pattern": pattern }),
            ToolRequest::CreateDir(path) => serde_json::json!({ "path": path }),
            ToolRequest::CreateFile { path, content } => {
                serde_json::json!({ "path": path, "content": content })
            }
            ToolRequest::WriteFile { path, content } => {
                serde_json::json!({ "path": path, "content": content })
            }
            ToolRequest::AppendFile { path, content } => {
                serde_json::json!({ "path": path, "content": content })
            }
            ToolRequest::EditFile {
                path,
                old_string,
                new_string,
                replace_all,
            } => serde_json::json!({
                "path": path,
                "old_string": old_string,
                "new_string": new_string,
                "replace_all": replace_all,
            }),
            ToolRequest::RunCommand(command) => serde_json::json!({ "command": command }),
        };

        serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
    }

    fn audit_input_json(&self, workspace: &str) -> String {
        if let ToolRequest::RunCommand(command) = self {
            let redacted = redact_shell_secrets(command);
            if redacted != *command {
                return serde_json::json!({
                    "command": redacted,
                    "command_bytes": command.len(),
                    "sensitive": true,
                })
                .to_string();
            }
        }
        if !request_targets_sensitive_path(self, workspace) {
            return self.input_json();
        }

        let value = match self {
            ToolRequest::CreateDir(path) => {
                serde_json::json!({ "path": path, "sensitive": true })
            }
            ToolRequest::CreateFile { path, content }
            | ToolRequest::WriteFile { path, content }
            | ToolRequest::AppendFile { path, content } => serde_json::json!({
                "path": path,
                "sensitive": true,
                "content": "<redacted>",
                "content_bytes": content.len(),
            }),
            ToolRequest::EditFile {
                path,
                old_string,
                new_string,
                replace_all,
            } => serde_json::json!({
                "path": path,
                "sensitive": true,
                "old_string": "<redacted>",
                "old_string_bytes": old_string.len(),
                "new_string": "<redacted>",
                "new_string_bytes": new_string.len(),
                "replace_all": replace_all,
            }),
            ToolRequest::RunCommand(command) => serde_json::json!({
                "command": "<redacted>",
                "command_bytes": command.len(),
                "sensitive": true,
            }),
            _ => return self.input_json(),
        };

        serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
    }

    fn requires_approval(&self) -> bool {
        matches!(
            self,
            ToolRequest::CreateDir(_)
                | ToolRequest::CreateFile { .. }
                | ToolRequest::WriteFile { .. }
                | ToolRequest::AppendFile { .. }
                | ToolRequest::EditFile { .. }
                | ToolRequest::RunCommand(_)
        )
    }

    fn is_write_tool(&self) -> bool {
        matches!(
            self,
            ToolRequest::CreateDir(_)
                | ToolRequest::CreateFile { .. }
                | ToolRequest::WriteFile { .. }
                | ToolRequest::AppendFile { .. }
                | ToolRequest::EditFile { .. }
        )
    }

    fn is_context_tool(&self) -> bool {
        matches!(
            self,
            ToolRequest::ReadFile(_)
                | ToolRequest::ListFiles { .. }
                | ToolRequest::Grep { .. }
                | ToolRequest::Glob { .. }
        )
    }

    fn target_path(&self) -> Option<&str> {
        match self {
            ToolRequest::ReadFile(path)
            | ToolRequest::ListFiles { path, .. }
            | ToolRequest::Grep { path, .. }
            | ToolRequest::CreateDir(path)
            | ToolRequest::CreateFile { path, .. }
            | ToolRequest::WriteFile { path, .. }
            | ToolRequest::AppendFile { path, .. }
            | ToolRequest::EditFile { path, .. } => Some(path),
            _ => None,
        }
    }

    fn workspace_path_operand(&self) -> Option<&str> {
        match self {
            ToolRequest::ReadFile(path)
            | ToolRequest::ListFiles { path, .. }
            | ToolRequest::Grep { path, .. }
            | ToolRequest::CreateDir(path)
            | ToolRequest::CreateFile { path, .. }
            | ToolRequest::WriteFile { path, .. }
            | ToolRequest::AppendFile { path, .. }
            | ToolRequest::EditFile { path, .. } => Some(path),
            ToolRequest::Glob { .. } | ToolRequest::RunCommand(_) => None,
        }
    }

    fn invalid_path_reason(&self) -> Option<String> {
        if let ToolRequest::RunCommand(command) = self {
            if command_mentions_sensitive_material(command)
                || command_contains_secret_like_material(command)
            {
                return Some(
                    "Blocked shell command that may read or expose credentials; use an approved, non-sensitive diagnostic or the dedicated file tools."
                        .to_string(),
                );
            }
        }
        if request_targets_reserved_internal_path(self, "") {
            return Some(
                "Blocked write to CodeMyCode's reserved .codemycode runtime store. Use the dedicated settings, skills, or checkpoint APIs instead."
                    .to_string(),
            );
        }
        let path = self.workspace_path_operand()?;
        if path_has_parent_component(path) {
            Some(format!(
                "Blocked path containing a parent-directory component: {}",
                path
            ))
        } else {
            None
        }
    }

    fn approval_preview(&self, workspace: &str) -> String {
        if request_targets_sensitive_path(self, workspace) {
            return match self {
                ToolRequest::CreateDir(path) => {
                    format!("Create sensitive directory (contents not inspected):\n{}", path)
                }
                ToolRequest::CreateFile { path, content }
                | ToolRequest::WriteFile { path, content }
                | ToolRequest::AppendFile { path, content } => format!(
                    "Modify sensitive file: {}\nExisting/proposed content redacted. Proposed byte count: {}",
                    path,
                    content.len()
                ),
                ToolRequest::EditFile {
                    path,
                    old_string,
                    new_string,
                    replace_all,
                } => format!(
                    "Edit sensitive file: {}\nExisting/replacement content redacted. Match bytes: {}; replacement bytes: {}; replace_all: {}",
                    path,
                    old_string.len(),
                    new_string.len(),
                    replace_all
                ),
                _ => "Sensitive operation requires explicit approval.".to_string(),
            };
        }
        match self {
            ToolRequest::CreateDir(path) => format!("Create directory:\n{}", path),
            ToolRequest::CreateFile { path, content } => {
                format!(
                    "Create file: {}\n\n{}",
                    path,
                    unified_preview(path, "", content)
                )
            }
            ToolRequest::WriteFile { path, content } => {
                let existing = safe_workspace_path(workspace, path, false)
                    .ok()
                    .and_then(|path| std::fs::read_to_string(path).ok());
                match existing {
                    Some(existing) => format!(
                        "Replace file: {}\n\n{}",
                        path,
                        unified_preview(path, &existing, content)
                    ),
                    None => format!(
                        "Write new file: {}\n\n{}",
                        path,
                        unified_preview(path, "", content)
                    ),
                }
            }
            ToolRequest::AppendFile { path, content } => {
                let existing = safe_workspace_path(workspace, path, false)
                    .ok()
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .unwrap_or_default();
                let proposed = format!("{}{}", existing, content);
                format!(
                    "Append to file: {}\n\n{}",
                    path,
                    unified_preview(path, &existing, &proposed)
                )
            }
            ToolRequest::EditFile {
                path,
                old_string,
                new_string,
                replace_all,
            } => {
                let existing = safe_workspace_path(workspace, path, false)
                    .ok()
                    .and_then(|path| std::fs::read_to_string(path).ok());
                match existing {
                    Some(existing) => {
                        let proposed = if *replace_all {
                            existing.replace(old_string, new_string)
                        } else {
                            existing.replacen(old_string, new_string, 1)
                        };
                        format!(
                            "Edit file: {}\nreplace_all: {}\n\n{}",
                            path,
                            replace_all,
                            unified_preview(path, &existing, &proposed)
                        )
                    }
                    None => format!(
                        "Edit file: {}\nreplace_all: {}\n\n--- old_string\n{}\n\n+++ new_string\n{}",
                        path,
                        replace_all,
                        limit_preview(old_string),
                        limit_preview(new_string)
                    ),
                }
            }
            ToolRequest::RunCommand(command) => {
                format!(
                    "Run shell command in workspace (NetworkPolicy::Deny; lifetime cleanup is best-effort, not tree_strong):\n{}",
                    command
                )
            }
            _ => String::new(),
        }
    }
}

fn normalize_tool_path(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn path_has_parent_component(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn parent_path_pattern(path: &str) -> String {
    let normalized = normalize_tool_path(path);
    normalized
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default()
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    if path_has_parent_component(path) || path_has_parent_component(prefix) {
        return false;
    }
    let path = normalize_tool_path(path);
    let prefix = normalize_tool_path(prefix);
    if prefix.is_empty() {
        !path.starts_with("../") && !path.is_empty()
    } else {
        path == prefix || path.starts_with(&format!("{}/", prefix))
    }
}

fn permission_rule_for_request(
    request: &ToolRequest,
    requested_scope: &str,
    workspace: &str,
) -> (String, String, String) {
    let input = request.audit_input_json(workspace);
    if requested_scope == "path_prefix" {
        if let Some(path) = request.target_path() {
            if let Ok(effective_path) = canonical_scope_path(workspace, path) {
                let pattern = parent_path_pattern(&effective_path);
                return (
                    "path_prefix".to_string(),
                    pattern.clone(),
                    format!("scope:path_prefix:{}", pattern),
                );
            }
        }
    }
    ("exact".to_string(), String::new(), input)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PermissionEvidenceError {
    Database,
    PathResolution,
}

fn remembered_permission_decision(
    context: &ExecutionContext,
    request: &ToolRequest,
    tool_name: &str,
    input: &str,
) -> Result<Option<String>, PermissionEvidenceError> {
    if let Some(decision) = context
        .db
        .exact_chat_tool_permission_decision(&context.chat_id, tool_name, input)
        .map_err(|_| PermissionEvidenceError::Database)?
    {
        return Ok(Some(decision));
    }

    let Some(path) = request.target_path() else {
        return Ok(None);
    };
    let effective_path = canonical_scope_path(&context.workspace_path, path)
        .map_err(|_| PermissionEvidenceError::PathResolution)?;
    let rules = context
        .db
        .scoped_chat_tool_permission_rules(&context.chat_id, tool_name)
        .map_err(|_| PermissionEvidenceError::Database)?;
    Ok(rules.into_iter().find_map(|rule| {
        if rule.scope == "path_prefix" && path_matches_prefix(&effective_path, &rule.pattern) {
            Some(rule.decision)
        } else {
            None
        }
    }))
}

fn remembered_permission_blocks(decision: Option<&str>) -> bool {
    decision == Some("deny")
}

fn remembered_permission_allows(decision: Option<&str>) -> bool {
    decision == Some("allow")
}

fn chat_policy_decision(
    policy: &crate::db::ChatSafetyPolicy,
    request: &ToolRequest,
) -> CapabilityDecision {
    if matches!(policy.mode, ExecutionMode::Restrictive) {
        // Restrictive is a ceiling, not a default that inherited Allow fields
        // can override: only the read/context allowlist remains available.
        return if request.is_context_tool() {
            CapabilityDecision::Allow
        } else {
            CapabilityDecision::Deny
        };
    }
    if matches!(request, ToolRequest::RunCommand(_)) {
        // Shell and filesystem are separate capabilities. Network is
        // intentionally not folded into this decision: an offline command
        // remains valid under NetworkPolicy::Deny, while a command that
        // declares network intent is rejected by the NetworkBroker gate below
        // because no broker exists in this phase.
        let capabilities = [&policy.shell, &policy.filesystem];
        if capabilities
            .iter()
            .any(|decision| matches!(decision, CapabilityDecision::Deny))
        {
            CapabilityDecision::Deny
        } else if capabilities
            .iter()
            .any(|decision| matches!(decision, CapabilityDecision::Ask))
        {
            CapabilityDecision::Ask
        } else {
            CapabilityDecision::Allow
        }
    } else {
        policy.filesystem.clone()
    }
}

fn chat_policy_auto_approves(
    policy: &crate::db::ChatSafetyPolicy,
    request: &ToolRequest,
    workspace: &str,
) -> bool {
    if request_targets_sensitive_path(request, workspace)
        || request_targets_policy_path(request, workspace)
        || request_targets_reserved_internal_path(request, workspace)
    {
        return false;
    }
    if let Some(path) = request.target_path() {
        // The policy may auto-approve only a path that resolves inside the selected workspace.
        // The executor repeats this validation immediately before the actual filesystem call.
        if safe_workspace_path(workspace, path, true).is_err() {
            return false;
        }
    }
    matches!(
        chat_policy_decision(policy, request),
        CapabilityDecision::Allow
    ) && matches!(
        request,
        ToolRequest::CreateDir(_) | ToolRequest::CreateFile { .. }
    )
}

fn request_targets_sensitive_path(request: &ToolRequest, workspace: &str) -> bool {
    if let ToolRequest::RunCommand(command) = request {
        return command_mentions_sensitive_material(command)
            || command_contains_secret_like_material(command);
    }
    let Some(path) = request.target_path() else {
        return false;
    };
    is_sensitive_workspace_path(path)
        || canonical_scope_path(workspace, path)
            .map(|path| is_sensitive_workspace_path(&path))
            .unwrap_or(true)
}

fn request_targets_reserved_internal_path(request: &ToolRequest, workspace: &str) -> bool {
    let Some(path) = request.target_path() else {
        return false;
    };
    path_has_component(path, ".codemycode")
        || (!workspace.is_empty()
            && canonical_scope_path(workspace, path)
                .map(|path| path_has_component(&path, ".codemycode"))
                .unwrap_or(true))
}

fn request_targets_policy_path(request: &ToolRequest, workspace: &str) -> bool {
    let Some(path) = request.target_path() else {
        return false;
    };
    is_policy_control_path(path)
        || canonical_scope_path(workspace, path)
            .map(|path| is_policy_control_path(&path))
            .unwrap_or(true)
}

fn request_requires_fresh_approval(request: &ToolRequest, workspace: &str) -> bool {
    matches!(request, ToolRequest::RunCommand(_))
        || request_is_destructive_tool(request)
        || request_targets_sensitive_path(request, workspace)
        || request_targets_policy_path(request, workspace)
}

fn request_is_destructive_tool(request: &ToolRequest) -> bool {
    matches!(
        request,
        ToolRequest::WriteFile { .. }
            | ToolRequest::AppendFile { .. }
            | ToolRequest::EditFile { .. }
    )
}

fn path_has_component(path: &str, expected: &str) -> bool {
    Path::new(path).components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .map(|value| value.eq_ignore_ascii_case(expected))
            .unwrap_or(false)
    })
}

fn is_policy_control_path(path: &str) -> bool {
    let normalized = normalize_tool_path(path).to_ascii_lowercase();
    let components = normalized.split('/').collect::<Vec<_>>();
    components.iter().any(|component| {
        matches!(
            *component,
            ".git" | "agents" | ".agents" | ".claude" | ".codex" | "policy" | "policies"
        )
    }) || matches!(
        components.last().copied().unwrap_or_default(),
        "agents.md" | "claude.md"
    )
}

async fn request_tool_approval(
    context: &Arc<ExecutionContext>,
    agent_id: &str,
    tool_name: &str,
    input: &str,
    preview: String,
    tool_call_id: i64,
) -> Result<ToolApprovalDecision, String> {
    if tool_call_id <= 0 {
        return Err("Could not persist tool call before approval.".to_string());
    }

    let approval_id = crate::new_approval_id()?;
    let workspace_path = std::fs::canonicalize(&context.workspace_path)
        .map_err(|_| "Could not canonicalize workspace before approval.".to_string())?
        .to_str()
        .ok_or("Workspace path is not valid UTF-8.")?
        .to_string();
    let (sender, receiver) = oneshot::channel::<ToolApprovalDecision>();
    {
        let app_state = context.app_handle.state::<AppState>();
        app_state.pending_tool_approvals.lock().unwrap().insert(
            approval_id.clone(),
            crate::PendingToolApproval {
                sender,
                workspace_path,
                project_generation: context.project_generation,
                run_id: context.run_id.clone(),
                chat_id: context.chat_id.clone(),
                turn_id: context.turn_id,
                policy_revision: context.chat_runtime_settings.revision,
                tool_call_id,
            },
        );
    }

    let active_agents: Vec<AgentState> = context
        .agent_states
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();

    let request = ToolApprovalRequest {
        approval_id: approval_id.clone(),
        tool_call_id,
        project_generation: context.project_generation,
        run_id: context.run_id.clone(),
        chat_id: context.chat_id.clone(),
        turn_id: context.turn_id,
        policy_revision: context.chat_runtime_settings.revision,
        agent_id: agent_id.to_string(),
        tool_name: tool_name.to_string(),
        input: input.to_string(),
        risk: tool_risk_label(tool_name),
        preview,
    };
    let event = EngineEvent {
        project_generation: context.project_generation,
        run_id: context.run_id.clone(),
        chat_id: context.chat_id.clone(),
        active_agents,
        current_log: format!(
            "Agent '{}': waiting for approval to use {}",
            agent_id, tool_name
        ),
        token_metrics: None,
        pending_tool_approval: Some(request),
    };
    let _ = context.app_handle.emit("agent-engine-event", event);

    let decision = tokio::select! {
        result = timeout(Duration::from_secs(600), receiver) => {
            match result {
                Ok(Ok(decision)) => Ok(decision),
                Ok(Err(_)) => Ok(ToolApprovalDecision {
                    approved: false,
                    remember: false,
                    scope: "exact".to_string(),
                }),
                Err(_) => Err("Timed out waiting for user approval.".to_string()),
            }
        }
        _ = context.cancellation.cancelled() => {
            Err("Execution stopped while waiting for tool approval.".to_string())
        }
    };

    let app_state = context.app_handle.state::<AppState>();
    app_state
        .pending_tool_approvals
        .lock()
        .unwrap()
        .remove(&approval_id);

    decision
}

fn limit_preview(input: &str) -> String {
    const MAX_CHARS: usize = 12_000;
    if input.chars().count() <= MAX_CHARS {
        input.to_string()
    } else {
        let mut preview = input.chars().take(MAX_CHARS).collect::<String>();
        preview.push_str("\n... preview truncated");
        preview
    }
}

fn unified_preview(path: &str, current: &str, proposed: &str) -> String {
    let mut diff = format!("--- current/{}\n+++ proposed/{}\n", path, path);
    diff.push_str(&simple_line_diff(current, proposed));
    limit_preview(&diff)
}

fn simple_line_diff(current: &str, proposed: &str) -> String {
    if current == proposed {
        return "No file content changes detected.".to_string();
    }

    let current_lines: Vec<&str> = current.lines().collect();
    let proposed_lines: Vec<&str> = proposed.lines().collect();
    let max_len = current_lines.len().max(proposed_lines.len());
    let mut output = String::new();

    for index in 0..max_len {
        let old = current_lines.get(index);
        let new = proposed_lines.get(index);
        if old == new {
            if let Some(line) = old {
                output.push_str("  ");
                output.push_str(line);
                output.push('\n');
            }
            continue;
        }
        if let Some(line) = old {
            output.push_str("- ");
            output.push_str(line);
            output.push('\n');
        }
        if let Some(line) = new {
            output.push_str("+ ");
            output.push_str(line);
            output.push('\n');
        }
        if output.chars().count() > 12_000 {
            output.push_str("... diff truncated\n");
            break;
        }
    }

    if current.ends_with('\n') != proposed.ends_with('\n') {
        output.push_str(if proposed.ends_with('\n') {
            "+ newline at end of file\n"
        } else {
            "- newline at end of file\n"
        });
    }
    output
}

fn tool_risk_label(tool_name: &str) -> String {
    match tool_name {
        "run_command" => "Runs a shell command inside the selected workspace.".to_string(),
        "write_file" | "create_file" | "append_file" | "edit_file" => {
            "Changes files in the selected workspace.".to_string()
        }
        "create_dir" => "Creates a directory in the selected workspace.".to_string(),
        _ => "Uses a workspace tool.".to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RunCommandBaseStatus {
    Succeeded,
    FailedExit(i32),
    FailedSignal(i32),
    FailedUnknown,
    TimedOut,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RunCommandStatus {
    Succeeded,
    FailedExit(i32),
    FailedSignal(i32),
    FailedUnknown,
    TimedOut,
    Cancelled,
    CleanupUnconfirmed(RunCommandBaseStatus),
    CleanupFailed(RunCommandBaseStatus),
    SpawnFailed,
    SandboxFailed,
    CapabilityUnavailable,
    Blocked,
    InvalidEvidence,
}

impl RunCommandStatus {
    fn persisted(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::FailedExit(_) => "failed_exit",
            Self::FailedSignal(_) => "failed_signal",
            Self::FailedUnknown => "failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::CleanupUnconfirmed(base) => match base {
                RunCommandBaseStatus::Succeeded => "succeeded_cleanup_unconfirmed",
                RunCommandBaseStatus::FailedExit(_) => "failed_exit_cleanup_unconfirmed",
                RunCommandBaseStatus::FailedSignal(_) => "failed_signal_cleanup_unconfirmed",
                RunCommandBaseStatus::FailedUnknown => "failed_cleanup_unconfirmed",
                RunCommandBaseStatus::TimedOut => "timed_out_cleanup_unconfirmed",
                RunCommandBaseStatus::Cancelled => "cancelled_cleanup_unconfirmed",
            },
            Self::CleanupFailed(base) => match base {
                RunCommandBaseStatus::Succeeded => "succeeded_cleanup_failed",
                RunCommandBaseStatus::FailedExit(_) => "failed_exit_cleanup_failed",
                RunCommandBaseStatus::FailedSignal(_) => "failed_signal_cleanup_failed",
                RunCommandBaseStatus::FailedUnknown => "failed_cleanup_failed",
                RunCommandBaseStatus::TimedOut => "timed_out_cleanup_failed",
                RunCommandBaseStatus::Cancelled => "cancelled_cleanup_failed",
            },
            Self::SpawnFailed => "spawn_failed",
            Self::SandboxFailed => "sandbox_failed",
            Self::CapabilityUnavailable => "capability_unavailable",
            Self::Blocked => "blocked",
            Self::InvalidEvidence => "invalid_evidence",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NonProcessOutcome {
    Succeeded,
    Failed,
    Blocked,
    Denied,
    Rejected,
    NeedsReview,
    CapabilityUnavailable,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FilesystemEffect {
    Read,
    Listed,
    Searched,
    Created,
    Written,
    Appended,
    Edited,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum ToolEvidenceKind {
    Process {
        execution: ProcessExecutionEvidenceV1,
    },
    Filesystem {
        capability: CapabilityLevel,
        effect: FilesystemEffect,
    },
    NonProcess {
        capability: CapabilityLevel,
        outcome: NonProcessOutcome,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ToolExecutionEvidenceV1 {
    version: u8,
    #[serde(flatten)]
    kind: ToolEvidenceKind,
}

impl ToolExecutionEvidenceV1 {
    fn non_process(outcome: ToolOutcome) -> Self {
        let (capability, outcome) = match outcome {
            ToolOutcome::Succeeded => (CapabilityLevel::BestEffort, NonProcessOutcome::Succeeded),
            ToolOutcome::Failed => (CapabilityLevel::BestEffort, NonProcessOutcome::Failed),
            ToolOutcome::Blocked => (CapabilityLevel::Unavailable, NonProcessOutcome::Blocked),
            ToolOutcome::Denied => (CapabilityLevel::Unavailable, NonProcessOutcome::Denied),
            ToolOutcome::Rejected => (CapabilityLevel::Unavailable, NonProcessOutcome::Rejected),
            ToolOutcome::NeedsReview => {
                (CapabilityLevel::BestEffort, NonProcessOutcome::NeedsReview)
            }
            ToolOutcome::CapabilityUnavailable => (
                CapabilityLevel::Unavailable,
                NonProcessOutcome::CapabilityUnavailable,
            ),
            ToolOutcome::Cancelled => (CapabilityLevel::BestEffort, NonProcessOutcome::Cancelled),
            ToolOutcome::RunCommand(status) => match status {
                RunCommandStatus::Blocked => {
                    (CapabilityLevel::Unavailable, NonProcessOutcome::Blocked)
                }
                RunCommandStatus::CapabilityUnavailable => (
                    CapabilityLevel::Unavailable,
                    NonProcessOutcome::CapabilityUnavailable,
                ),
                RunCommandStatus::Cancelled => {
                    (CapabilityLevel::BestEffort, NonProcessOutcome::Cancelled)
                }
                _ => (CapabilityLevel::Unavailable, NonProcessOutcome::Failed),
            },
        };
        Self {
            version: 1,
            kind: ToolEvidenceKind::NonProcess {
                capability,
                outcome,
            },
        }
    }

    fn process(execution: ProcessExecutionEvidenceV1) -> Self {
        Self {
            version: 1,
            kind: ToolEvidenceKind::Process { execution },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ToolOutcome {
    RunCommand(RunCommandStatus),
    Succeeded,
    Failed,
    Blocked,
    Denied,
    Rejected,
    NeedsReview,
    CapabilityUnavailable,
    Cancelled,
}

impl ToolOutcome {
    fn persisted(self) -> &'static str {
        match self {
            Self::RunCommand(status) => status.persisted(),
            Self::Succeeded => "done",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Denied => "denied",
            Self::Rejected => "rejected",
            Self::NeedsReview => "needs_review",
            Self::CapabilityUnavailable => "capability_unavailable",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ToolExecutionResult {
    text: String,
    outcome: ToolOutcome,
    run_command_status: Option<RunCommandStatus>,
    evidence: ToolExecutionEvidenceV1,
}

struct ToolBatchResult {
    text: String,
    stop_instance: bool,
}

impl ToolExecutionResult {
    fn new(text: impl Into<String>, outcome: ToolOutcome) -> Self {
        Self {
            text: text.into(),
            outcome,
            run_command_status: None,
            evidence: ToolExecutionEvidenceV1::non_process(outcome),
        }
    }

    fn succeeded(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::Succeeded)
    }

    fn failed(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::Failed)
    }

    fn blocked(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::Blocked)
    }

    fn denied(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::Denied)
    }

    fn rejected(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::Rejected)
    }

    fn needs_review(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::NeedsReview)
    }

    fn capability_unavailable(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::CapabilityUnavailable)
    }

    fn cancelled(text: impl Into<String>) -> Self {
        Self::new(text, ToolOutcome::Cancelled)
    }

    fn run_command(text: impl Into<String>, status: RunCommandStatus) -> Self {
        Self {
            text: text.into(),
            outcome: ToolOutcome::RunCommand(status),
            run_command_status: Some(status),
            evidence: ToolExecutionEvidenceV1::non_process(ToolOutcome::RunCommand(status)),
        }
    }

    fn run_command_with_evidence(
        text: impl Into<String>,
        status: RunCommandStatus,
        evidence: ProcessExecutionEvidenceV1,
    ) -> Self {
        let text = text.into();
        let derived_status = run_command_status_from_evidence(&evidence);
        let (status, text) = if derived_status == status {
            (status, text)
        } else {
            (
                RunCommandStatus::InvalidEvidence,
                "Invalid process execution evidence; review required.".to_string(),
            )
        };
        Self {
            text,
            outcome: ToolOutcome::RunCommand(status),
            run_command_status: Some(status),
            evidence: ToolExecutionEvidenceV1::process(evidence),
        }
    }

    fn evidence_json(&self) -> Result<String, ProcessError> {
        serde_json::to_string(&self.evidence).map_err(|_| ProcessError::InvalidEvidence)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunCommandBackend {
    HostBestEffort,
}

fn negotiate_run_command_backend(
    policy: &crate::db::ChatSafetyPolicy,
) -> Result<RunCommandBackend, ProcessError> {
    if matches!(policy.mode, ExecutionMode::Autonomous) {
        // A host PGID/tracker backend is not tree_strong. Autonomous arbitrary
        // shell therefore cannot silently degrade to it.
        return Err(ProcessError::CapabilityUnavailable);
    }
    if matches!(policy.mode, ExecutionMode::Restrictive)
        || matches!(policy.shell, CapabilityDecision::Deny)
        || matches!(policy.filesystem, CapabilityDecision::Deny)
    {
        return Err(ProcessError::CapabilityUnavailable);
    }
    Ok(RunCommandBackend::HostBestEffort)
}

async fn execute_tools_if_requested(
    text: &str,
    context: Arc<ExecutionContext>,
    agent_id: &str,
) -> Option<ToolBatchResult> {
    let requests = parse_tool_requests(text);
    if requests.is_empty() {
        return None;
    }

    let mut results = Vec::new();
    let mut stop_instance = false;
    for request in requests {
        let tool_name = request.tool_name();
        if context.cancellation.is_cancelled() {
            results.push(format!(
                "{}: Tool cancelled before durable intent or effect.",
                tool_name
            ));
            stop_instance = true;
            break;
        }
        // Keep the executable payload only in memory. Persistent audit rows, permission
        // lookups, and WebView events receive a redacted descriptor for sensitive files.
        let input = request.audit_input_json(&context.workspace_path);
        let tool_call_id = match context.db.add_tool_call(
            &context.chat_id,
            Some(context.turn_id),
            agent_id,
            tool_name,
            &input,
            "running",
        ) {
            Ok(id) if id > 0 => id,
            Err(_) => {
                let result = ToolExecutionResult::needs_review(
                    "Tool audit intent could not be persisted; execution was stopped for review.",
                );
                context.update_agent_status(agent_id, "needs_review", &result.text, false);
                results.push(format!("{}: {}", tool_name, result.text));
                stop_instance = true;
                break;
            }
            Ok(_) => {
                let result = ToolExecutionResult::needs_review(
                    "Tool audit intent returned an invalid identifier; execution was stopped for review.",
                );
                context.update_agent_status(agent_id, "needs_review", &result.text, false);
                results.push(format!("{}: {}", tool_name, result.text));
                stop_instance = true;
                break;
            }
        };
        context.update_agent_status(agent_id, "thinking", &format!("Using {}", tool_name), false);

        let result = 'tool: {
            if let Some(reason) = request.invalid_path_reason() {
                break 'tool ToolExecutionResult::blocked(reason);
            }
            if request.is_context_tool()
                && request_targets_sensitive_path(&request, &context.workspace_path)
            {
                break 'tool ToolExecutionResult::blocked(
                    "Blocked sensitive file or path access before policy evaluation.",
                );
            }
            if request_targets_reserved_internal_path(&request, &context.workspace_path) {
                break 'tool ToolExecutionResult::blocked(
                    "Blocked write to CodeMyCode's reserved .codemycode runtime store. Use the dedicated settings, skills, or checkpoint APIs instead.",
                );
            }
            if matches!(&request, ToolRequest::RunCommand(command) if command_requires_network(command))
            {
                break 'tool ToolExecutionResult::blocked(
                    "Blocked command: network access requires a destination-scoped NetworkBroker; raw shell runs with NetworkPolicy::Deny in this phase.",
                );
            }

            let policy_decision =
                chat_policy_decision(&context.chat_runtime_settings.policy, &request);
            if matches!(policy_decision, CapabilityDecision::Deny) {
                break 'tool ToolExecutionResult::denied(format!(
                    "Denied by chat safety policy before executing {}.",
                    tool_name
                ));
            }

            if matches!(&request, ToolRequest::RunCommand(_)) {
                match negotiate_run_command_backend(&context.chat_runtime_settings.policy) {
                    Ok(RunCommandBackend::HostBestEffort) => {}
                    Err(ProcessError::CapabilityUnavailable) => {
                        break 'tool ToolExecutionResult::capability_unavailable(
                            "Capability unavailable: autonomous raw shell requires a tree_strong worker backend; the current macOS host backend is lifetime best-effort.",
                        );
                    }
                    Err(_) => {
                        break 'tool ToolExecutionResult::denied(format!(
                            "Denied by chat safety policy before executing {}.",
                            tool_name
                        ));
                    }
                }
            }

            // A permission-read error is evidence failure, not absence of a rule.
            let remembered =
                match remembered_permission_decision(&context, &request, tool_name, &input) {
                    Ok(decision) => decision,
                    Err(_) => {
                        break 'tool ToolExecutionResult::needs_review(
                        "Permission evidence was unavailable; execution was stopped for review.",
                    );
                    }
                };
            if remembered_permission_blocks(remembered.as_deref()) {
                break 'tool ToolExecutionResult::denied(format!(
                    "Denied by saved permission rule before executing {}.",
                    tool_name
                ));
            }

            let fresh_approval_required =
                request_requires_fresh_approval(&request, &context.workspace_path);
            let policy_requires_approval = matches!(policy_decision, CapabilityDecision::Ask);
            if request.requires_approval() || policy_requires_approval || fresh_approval_required {
                let auto_approve = chat_policy_auto_approves(
                    &context.chat_runtime_settings.policy,
                    &request,
                    &context.workspace_path,
                ) && !fresh_approval_required;

                if remembered_permission_allows(remembered.as_deref()) && !fresh_approval_required {
                    context.update_agent_status(
                        agent_id,
                        "thinking",
                        &format!("Using remembered approval for {}", tool_name),
                        false,
                    );
                } else if auto_approve {
                    context.update_agent_status(
                        agent_id,
                        "thinking",
                        &format!("Using chat policy for {}", tool_name),
                        false,
                    );
                } else {
                    let preview = request.approval_preview(&context.workspace_path);
                    match request_tool_approval(
                        &context,
                        agent_id,
                        tool_name,
                        &input,
                        preview,
                        tool_call_id,
                    )
                    .await
                    {
                        Ok(decision) if decision.approved => {
                            if context.cancellation.is_cancelled() {
                                break 'tool ToolExecutionResult::cancelled(
                                    "Tool cancelled after approval and before execution.",
                                );
                            }
                            if decision.remember && !fresh_approval_required {
                                let (scope, pattern, rule_input) = permission_rule_for_request(
                                    &request,
                                    &decision.scope,
                                    &context.workspace_path,
                                );
                                if context
                                    .db
                                    .add_chat_tool_permission_rule(
                                        &context.chat_id,
                                        tool_name,
                                        &rule_input,
                                        &scope,
                                        &pattern,
                                        "allow",
                                    )
                                    .is_err()
                                {
                                    break 'tool ToolExecutionResult::needs_review(
                                        "Permission evidence could not be persisted; execution was stopped for review.",
                                    );
                                }
                            }
                        }
                        Ok(decision) => {
                            if context.cancellation.is_cancelled() {
                                break 'tool ToolExecutionResult::cancelled(
                                    "Tool cancelled after approval and before execution.",
                                );
                            }
                            if decision.remember && !fresh_approval_required {
                                let (scope, pattern, rule_input) = permission_rule_for_request(
                                    &request,
                                    &decision.scope,
                                    &context.workspace_path,
                                );
                                if context
                                    .db
                                    .add_chat_tool_permission_rule(
                                        &context.chat_id,
                                        tool_name,
                                        &rule_input,
                                        &scope,
                                        &pattern,
                                        "deny",
                                    )
                                    .is_err()
                                {
                                    break 'tool ToolExecutionResult::needs_review(
                                        "Permission evidence could not be persisted; execution was stopped for review.",
                                    );
                                }
                            }
                            break 'tool ToolExecutionResult::rejected(format!(
                                "Rejected by user before executing {}.",
                                tool_name
                            ));
                        }
                        Err(err) => {
                            if context.cancellation.is_cancelled() {
                                break 'tool ToolExecutionResult::cancelled(
                                    "Tool cancelled while waiting for approval.",
                                );
                            }
                            break 'tool ToolExecutionResult::blocked(format!(
                                "Approval failed for {}: {}",
                                tool_name, err
                            ));
                        }
                    }
                }
            }

            execute_tool_request_with_status(
                request,
                &context.workspace_path,
                Some(&context.cancellation),
            )
            .await
            .unwrap_or_else(|| ToolExecutionResult::failed("Tool returned no result."))
        };

        let evidence_json = result.evidence_json();
        if evidence_json.is_err()
            || context
                .db
                .finish_tool_call(
                    tool_call_id,
                    &result.text,
                    result.outcome.persisted(),
                    evidence_json.as_deref().ok(),
                )
                .is_err()
        {
            let audit = ToolExecutionResult::needs_review(
                "Tool audit finalization failed; effect status is unknown. Review required.",
            );
            context.update_agent_status(agent_id, "needs_review", &audit.text, false);
            results.push(format!("{}: {}", tool_name, audit.text));
            stop_instance = true;
            break;
        }
        if matches!(
            result.outcome,
            ToolOutcome::NeedsReview | ToolOutcome::Cancelled
        ) {
            stop_instance = true;
        }
        results.push(format!("{}: {}", tool_name, result.text));
    }

    if results.is_empty() {
        None
    } else {
        Some(ToolBatchResult {
            text: results.join("\n\n"),
            stop_instance,
        })
    }
}

#[cfg(test)]
async fn execute_tools_for_workspace_without_recording(
    text: &str,
    workspace: &str,
) -> Option<String> {
    let requests = parse_tool_requests(text);
    if requests.is_empty() {
        return None;
    }

    let mut results = Vec::new();
    for request in requests {
        if let Some(result) =
            execute_tool_request(request, workspace, None, NetworkPolicy::Deny).await
        {
            results.push(result);
        }
    }

    if results.is_empty() {
        None
    } else {
        Some(results.join("\n\n"))
    }
}

#[cfg(test)]
async fn execute_tool_request(
    request: ToolRequest,
    workspace: &str,
    cancellation: Option<&RunCancellation>,
    _network: NetworkPolicy,
) -> Option<String> {
    execute_tool_request_with_status(request, workspace, cancellation)
        .await
        .map(|result| result.text)
}

async fn execute_tool_request_with_status(
    request: ToolRequest,
    workspace: &str,
    cancellation: Option<&RunCancellation>,
) -> Option<ToolExecutionResult> {
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return Some(ToolExecutionResult::cancelled(
            "Tool cancelled before execution.",
        ));
    }
    match request {
        ToolRequest::RunCommand(command) => {
            Some(run_command_result(&command, workspace, cancellation).await)
        }
        request => execute_tool_request_text(request, workspace, cancellation).await,
    }
}

async fn execute_tool_request_text(
    request: ToolRequest,
    workspace: &str,
    cancellation: Option<&RunCancellation>,
) -> Option<ToolExecutionResult> {
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return Some(ToolExecutionResult::cancelled(
            "Tool cancelled before execution.",
        ));
    }
    if let Some(reason) = request.invalid_path_reason() {
        return Some(ToolExecutionResult::blocked(reason));
    }
    if request_targets_reserved_internal_path(&request, workspace) {
        return Some(ToolExecutionResult::blocked(
            "Blocked write to CodeMyCode's reserved .codemycode runtime store.".to_string(),
        ));
    }
    if request.is_write_tool() || request.is_context_tool() {
        if let Err(error) = preflight_workspace_hardlinks_async(workspace, cancellation).await {
            return Some(match error {
                WorkspaceMutationError::Cancelled => {
                    ToolExecutionResult::cancelled(error.to_string())
                }
                error => ToolExecutionResult::blocked(error.to_string()),
            });
        }
        if cancellation.is_some_and(RunCancellation::is_cancelled) {
            return Some(ToolExecutionResult::cancelled(
                "Tool cancelled after workspace preflight.",
            ));
        }
    }
    match request {
        ToolRequest::ReadFile(path_str) => {
            if path_str.trim().is_empty() {
                return Some(ToolExecutionResult::blocked("READ_FILE is missing a path."));
            }
            if is_sensitive_workspace_path(&path_str) {
                return Some(ToolExecutionResult::blocked(format!(
                    "Blocked sensitive file read without an explicit secret-read capability: {}",
                    path_str
                )));
            }
            let path = match safe_workspace_path(workspace, &path_str, false) {
                Ok(path) => path,
                Err(e) => return Some(ToolExecutionResult::blocked(e)),
            };
            let workspace_root = match Path::new(workspace).canonicalize() {
                Ok(path) => path,
                Err(e) => {
                    return Some(ToolExecutionResult::failed(format!(
                        "Failed to resolve workspace path: {}",
                        e
                    )))
                }
            };
            let effective_path = match relative_workspace_path(&workspace_root, &path) {
                Ok(path) => path,
                Err(e) => return Some(ToolExecutionResult::failed(e)),
            };
            if is_sensitive_workspace_path(&effective_path) {
                return Some(ToolExecutionResult::blocked(format!(
                    "Blocked sensitive file read after canonical path resolution: {}",
                    path_str
                )));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled(
                    "READ_FILE cancelled before read.",
                ));
            }

            let mut file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(e) => {
                    return Some(ToolExecutionResult::failed(format!(
                        "Failed to read file {}: {}",
                        path_str, e
                    )))
                }
            };
            let mut bytes = Vec::new();
            use std::io::Read;
            if let Err(e) = file
                .by_ref()
                .take((MAX_READ_FILE_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
            {
                return Some(ToolExecutionResult::failed(format!(
                    "Failed to read file {}: {}",
                    path_str, e
                )));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled(
                    "READ_FILE cancelled after read.",
                ));
            }
            let truncated = bytes.len() > MAX_READ_FILE_BYTES;
            bytes.truncate(MAX_READ_FILE_BYTES);
            let content = String::from_utf8_lossy(&bytes);
            let note = if truncated {
                format!(
                    "\n[read_truncated: true; first {} bytes shown]",
                    MAX_READ_FILE_BYTES
                )
            } else {
                String::new()
            };
            Some(ToolExecutionResult::succeeded(format!(
                "Successfully read file {}:\n{}{}",
                path_str, content, note
            )))
        }
        ToolRequest::ListFiles { path, max_depth } => {
            let rel_path = if path.trim().is_empty() {
                "."
            } else {
                path.trim()
            };
            if is_sensitive_workspace_path(rel_path) {
                return Some(ToolExecutionResult::blocked(format!(
                    "Blocked sensitive path listing without an explicit secret-read capability: {}",
                    rel_path
                )));
            }
            let root = match safe_workspace_path(workspace, rel_path, false) {
                Ok(path) => path,
                Err(e) => return Some(ToolExecutionResult::blocked(e)),
            };
            if !root.is_dir() {
                return Some(ToolExecutionResult::failed(format!(
                    "LIST_FILES target is not a directory: {}",
                    rel_path
                )));
            }

            let workspace_root = match Path::new(workspace).canonicalize() {
                Ok(path) => path,
                Err(e) => {
                    return Some(ToolExecutionResult::failed(format!(
                        "Failed to resolve workspace path: {}",
                        e
                    )))
                }
            };
            let effective_path = match relative_workspace_path(&workspace_root, &root) {
                Ok(path) => path,
                Err(e) => return Some(ToolExecutionResult::failed(e)),
            };
            if is_sensitive_workspace_path(&effective_path) {
                return Some(ToolExecutionResult::blocked(format!(
                    "Blocked sensitive path listing after canonical resolution: {}",
                    rel_path
                )));
            }
            let mut entries = Vec::new();
            if let Err(e) =
                collect_file_entries(&workspace_root, &root, 0, max_depth.min(8), &mut entries)
            {
                return Some(ToolExecutionResult::failed(e));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled(
                    "LIST_FILES cancelled after scan.",
                ));
            }
            Some(ToolExecutionResult::succeeded(format!(
                "Listed {} entries under {}:\n{}",
                entries.len(),
                rel_path,
                entries.join("\n")
            )))
        }
        ToolRequest::Grep { pattern, path } => {
            if pattern.trim().is_empty() {
                return Some(ToolExecutionResult::blocked("GREP is missing a pattern."));
            }
            let rel_path = if path.trim().is_empty() {
                "."
            } else {
                path.trim()
            };
            if is_sensitive_workspace_path(rel_path) {
                return Some(ToolExecutionResult::blocked(format!(
                    "Blocked sensitive path search without an explicit secret-read capability: {}",
                    rel_path
                )));
            }
            let root = match safe_workspace_path(workspace, rel_path, false) {
                Ok(path) => path,
                Err(e) => return Some(ToolExecutionResult::blocked(e)),
            };
            let workspace_root = match Path::new(workspace).canonicalize() {
                Ok(path) => path,
                Err(e) => {
                    return Some(ToolExecutionResult::failed(format!(
                        "Failed to resolve workspace path: {}",
                        e
                    )))
                }
            };
            let effective_path = match relative_workspace_path(&workspace_root, &root) {
                Ok(path) => path,
                Err(e) => return Some(ToolExecutionResult::failed(e)),
            };
            if is_sensitive_workspace_path(&effective_path) {
                return Some(ToolExecutionResult::blocked(format!(
                    "Blocked sensitive path search after canonical resolution: {}",
                    rel_path
                )));
            }
            let mut matches = Vec::new();
            if let Err(e) = grep_workspace(&workspace_root, &root, &pattern, &mut matches) {
                return Some(ToolExecutionResult::failed(e));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled("GREP cancelled after scan."));
            }
            if matches.is_empty() {
                Some(ToolExecutionResult::succeeded(format!(
                    "No matches for '{}' under {}",
                    pattern, rel_path
                )))
            } else {
                let truncated = truncate_lines(matches, 200);
                Some(ToolExecutionResult::succeeded(format!(
                    "Found matches for '{}' under {}:\n{}",
                    pattern,
                    rel_path,
                    truncated.join("\n")
                )))
            }
        }
        ToolRequest::Glob { pattern } => {
            if pattern.trim().is_empty() {
                return Some(ToolExecutionResult::blocked("GLOB is missing a pattern."));
            }
            let workspace_root = match Path::new(workspace).canonicalize() {
                Ok(path) => path,
                Err(e) => {
                    return Some(ToolExecutionResult::failed(format!(
                        "Failed to resolve workspace path: {}",
                        e
                    )))
                }
            };
            let mut matches = Vec::new();
            if let Err(e) = glob_workspace(&workspace_root, &pattern, &mut matches) {
                return Some(ToolExecutionResult::failed(e));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled("GLOB cancelled after scan."));
            }
            if matches.is_empty() {
                Some(ToolExecutionResult::succeeded(format!(
                    "No files matched pattern '{}'",
                    pattern
                )))
            } else {
                let truncated = truncate_lines(matches, 250);
                Some(ToolExecutionResult::succeeded(format!(
                    "Files matched pattern '{}':\n{}",
                    pattern,
                    truncated.join("\n")
                )))
            }
        }
        ToolRequest::CreateDir(path_str) => {
            if path_str.trim().is_empty() {
                return Some(ToolExecutionResult::blocked(
                    "CREATE_DIR is missing a path.",
                ));
            }
            if let Some(reason) = stack_mismatch_write_reason(workspace, &path_str) {
                return Some(ToolExecutionResult::blocked(reason));
            }
            let path = match safe_workspace_path(workspace, &path_str, true) {
                Ok(path) => path,
                Err(e) => return Some(ToolExecutionResult::blocked(e)),
            };
            if let Err(error) = mutable_workspace_preflight(workspace, &path) {
                return Some(ToolExecutionResult::blocked(error.to_string()));
            }
            if path.exists() && !path.is_dir() {
                return Some(ToolExecutionResult::failed(format!(
                    "Cannot create directory {}; a file exists there.",
                    path_str
                )));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled(
                    "CREATE_DIR cancelled before filesystem effect.",
                ));
            }

            match std::fs::create_dir_all(&path) {
                Ok(_) => Some(ToolExecutionResult::succeeded(format!(
                    "Successfully created directory {}",
                    path_str
                ))),
                Err(e) => Some(ToolExecutionResult::failed(format!(
                    "Failed to create directory {}: {}",
                    path_str, e
                ))),
            }
        }
        ToolRequest::CreateFile { path, content } => {
            write_file_tool(workspace, &path, &content, false, cancellation)
        }
        ToolRequest::WriteFile { path, content } => {
            write_file_tool(workspace, &path, &content, true, cancellation)
        }
        ToolRequest::AppendFile { path, content } => {
            if path.trim().is_empty() {
                return Some(ToolExecutionResult::blocked(
                    "APPEND_FILE is missing a path.",
                ));
            }
            if let Some(reason) = stack_mismatch_write_reason(workspace, &path) {
                return Some(ToolExecutionResult::blocked(reason));
            }
            let file_path = match safe_workspace_path(workspace, &path, true) {
                Ok(file_path) => file_path,
                Err(e) => return Some(ToolExecutionResult::blocked(e)),
            };
            if let Err(error) = mutable_workspace_preflight(workspace, &file_path) {
                return Some(ToolExecutionResult::blocked(error.to_string()));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled(
                    "APPEND_FILE cancelled before filesystem effect.",
                ));
            }
            if let Some(parent) = file_path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return Some(ToolExecutionResult::failed(format!(
                        "Failed to create parent directory for {}: {}",
                        path, e
                    )));
                }
            }
            if let Err(error) = mutable_workspace_preflight(workspace, &file_path) {
                return Some(ToolExecutionResult::blocked(error.to_string()));
            }
            if cancellation.is_some_and(RunCancellation::is_cancelled) {
                return Some(ToolExecutionResult::cancelled(
                    "APPEND_FILE cancelled before filesystem effect.",
                ));
            }

            use std::io::Write;
            let mut file = match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file_path)
            {
                Ok(file) => file,
                Err(e) => {
                    return Some(ToolExecutionResult::failed(format!(
                        "Failed to open file {} for append: {}",
                        path, e
                    )))
                }
            };
            match file.write_all(content.as_bytes()) {
                Ok(_) => Some(ToolExecutionResult::succeeded(format!(
                    "Successfully appended content to file {}",
                    path
                ))),
                Err(e) => Some(ToolExecutionResult::failed(format!(
                    "Failed to append to file {}: {}",
                    path, e
                ))),
            }
        }
        ToolRequest::EditFile {
            path,
            old_string,
            new_string,
            replace_all,
        } => edit_file_tool(
            workspace,
            &path,
            &old_string,
            &new_string,
            replace_all,
            cancellation,
        ),
        ToolRequest::RunCommand(cmd) => {
            if cmd.trim().is_empty() {
                return Some(ToolExecutionResult::blocked(
                    "RUN_COMMAND is missing a command.",
                ));
            }
            Some(run_command_result(&cmd, workspace, cancellation).await)
        }
    }
}

async fn raw_shell(
    command: &str,
    workspace: &str,
    cancellation: Option<&RunCancellation>,
) -> Result<ProcessOutput, ProcessError> {
    let spec = ProcessSpec::raw_shell(PathBuf::from(workspace), command.to_string())?;
    let cancellation = cancellation.map(|token| token as &dyn ProcessCancellation);
    ProcessManager::new().run(spec, cancellation).await
}

async fn run_command_result(
    command: &str,
    workspace: &str,
    cancellation: Option<&RunCancellation>,
) -> ToolExecutionResult {
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return ToolExecutionResult::cancelled("RUN_COMMAND cancelled before validation.");
    }
    if command.trim().is_empty() {
        return ToolExecutionResult::run_command(
            "RUN_COMMAND is missing a command.",
            RunCommandStatus::Blocked,
        );
    }
    if command_mentions_sensitive_material(command)
        || command_contains_secret_like_material(command)
    {
        return ToolExecutionResult::run_command(
            "Blocked command: command may read or expose credentials",
            RunCommandStatus::Blocked,
        );
    }
    if command_requires_network(command) {
        return ToolExecutionResult::run_command(
            "Blocked command: network access requires a destination-scoped NetworkBroker; raw shell runs with NetworkPolicy::Deny in this phase.",
            RunCommandStatus::Blocked,
        );
    }
    if let Some(reason) = blocked_command_reason(command) {
        return ToolExecutionResult::run_command(
            format!("Blocked command: {}", reason),
            RunCommandStatus::Blocked,
        );
    }
    if let Err(error) = preflight_workspace_hardlinks_async(workspace, cancellation).await {
        return match error {
            WorkspaceMutationError::Cancelled => ToolExecutionResult::cancelled(error.to_string()),
            error => ToolExecutionResult::run_command(error.to_string(), RunCommandStatus::Blocked),
        };
    }
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return ToolExecutionResult::cancelled("RUN_COMMAND cancelled before spawn.");
    }

    let output = raw_shell(command, workspace, cancellation).await;
    let evidence = output
        .as_ref()
        .ok()
        .and_then(|output| output.execution_evidence().ok());
    let status = run_command_status(&output);
    let text = format_shell_result(output);
    match evidence {
        Some(evidence) => ToolExecutionResult::run_command_with_evidence(text, status, evidence),
        None => ToolExecutionResult::run_command(text, status),
    }
}

fn run_command_status(result: &Result<ProcessOutput, ProcessError>) -> RunCommandStatus {
    match result {
        Ok(output) => {
            let evidence = match output.execution_evidence() {
                Ok(evidence) => evidence,
                Err(_) => return RunCommandStatus::InvalidEvidence,
            };
            run_command_status_from_evidence(&evidence)
        }
        Err(error) if process_error_is_sandbox_failure(error) => RunCommandStatus::SandboxFailed,
        Err(ProcessError::SpawnFailure) => RunCommandStatus::SpawnFailed,
        Err(ProcessError::CapabilityUnavailable | ProcessError::ToolchainUnavailable) => {
            RunCommandStatus::CapabilityUnavailable
        }
        Err(ProcessError::InvalidEvidence) => RunCommandStatus::InvalidEvidence,
        Err(_) => RunCommandStatus::FailedUnknown,
    }
}

fn run_command_status_from_evidence(evidence: &ProcessExecutionEvidenceV1) -> RunCommandStatus {
    let base = match evidence.termination {
        ProcessTermination::Exited { code, signal } => match (signal, code) {
            (Some(signal), _) => RunCommandBaseStatus::FailedSignal(signal),
            (None, Some(0)) => RunCommandBaseStatus::Succeeded,
            (None, Some(code)) => RunCommandBaseStatus::FailedExit(code),
            (None, None) => RunCommandBaseStatus::FailedUnknown,
        },
        ProcessTermination::TimedOut => RunCommandBaseStatus::TimedOut,
        ProcessTermination::Cancelled => RunCommandBaseStatus::Cancelled,
    };
    match evidence.cleanup {
        ProcessCleanupStatus::NotApplicable => run_command_base_status(base),
        ProcessCleanupStatus::Confirmed
            if evidence.capabilities.lifetime == CapabilityLevel::Strong =>
        {
            run_command_base_status(base)
        }
        // A host capability set cannot truthfully pair Confirmed with a
        // best-effort lifetime. Keep the typed result qualified if an invalid
        // producer ever hands us that combination.
        ProcessCleanupStatus::Confirmed => RunCommandStatus::CleanupUnconfirmed(base),
        ProcessCleanupStatus::BestEffortNoObservedProcesses | ProcessCleanupStatus::Unconfirmed => {
            RunCommandStatus::CleanupUnconfirmed(base)
        }
        ProcessCleanupStatus::Failed => RunCommandStatus::CleanupFailed(base),
    }
}

fn run_command_base_status(base: RunCommandBaseStatus) -> RunCommandStatus {
    match base {
        RunCommandBaseStatus::Succeeded => RunCommandStatus::Succeeded,
        RunCommandBaseStatus::FailedExit(code) => RunCommandStatus::FailedExit(code),
        RunCommandBaseStatus::FailedSignal(signal) => RunCommandStatus::FailedSignal(signal),
        RunCommandBaseStatus::FailedUnknown => RunCommandStatus::FailedUnknown,
        RunCommandBaseStatus::TimedOut => RunCommandStatus::TimedOut,
        RunCommandBaseStatus::Cancelled => RunCommandStatus::Cancelled,
    }
}

fn process_error_is_sandbox_failure(error: &ProcessError) -> bool {
    match error {
        ProcessError::SandboxUnavailable
        | ProcessError::SandboxFailure
        | ProcessError::PrivateTempFailure => true,
        #[cfg(not(target_os = "macos"))]
        ProcessError::SandboxUnsupported => true,
        _ => false,
    }
}

fn format_shell_result(result: Result<ProcessOutput, ProcessError>) -> String {
    match result {
        Ok(output) => {
            if output.execution_evidence().is_err() {
                return "Invalid process execution evidence; review required.".to_string();
            }
            let status = match output.termination {
                ProcessTermination::Exited { code, signal } => match (signal, code) {
                    (Some(signal), _) => format!("signal {}", signal),
                    (None, Some(code)) => format!("exit code {}", code),
                    (None, None) => "unknown exit status".to_string(),
                },
                ProcessTermination::TimedOut => "timed out".to_string(),
                ProcessTermination::Cancelled => "cancelled".to_string(),
            };
            let stdout = bounded_shell_stream(&output.stdout, output.stdout_truncated);
            let stderr = bounded_shell_stream(&output.stderr, output.stderr_truncated);
            format!(
                "Command output (status {}; cleanup {}; capabilities fs={}, network={}, lifetime={}, cpu={}, memory={}, pids={}, api={}):\nStdout:\n{}\nStderr:\n{}",
                status,
                cleanup_status_label(output.cleanup),
                capability_level_label(output.capabilities.filesystem),
                capability_level_label(output.capabilities.network),
                capability_level_label(output.capabilities.lifetime),
                capability_level_label(output.capabilities.cpu),
                capability_level_label(output.capabilities.memory),
                capability_level_label(output.capabilities.pids),
                capability_level_label(output.capabilities.api_support),
                stdout,
                stderr
            )
        }
        Err(error) => format!("Failed to run command: {}", error),
    }
}

fn capability_level_label(level: CapabilityLevel) -> &'static str {
    match level {
        CapabilityLevel::Unavailable => "unavailable",
        CapabilityLevel::BestEffort => "best_effort",
        CapabilityLevel::Strong => "strong",
    }
}

fn cleanup_status_label(status: ProcessCleanupStatus) -> &'static str {
    match status {
        ProcessCleanupStatus::NotApplicable => "not_applicable",
        ProcessCleanupStatus::Confirmed => "confirmed",
        ProcessCleanupStatus::BestEffortNoObservedProcesses => "best_effort_no_observed_processes",
        ProcessCleanupStatus::Unconfirmed => "unconfirmed",
        ProcessCleanupStatus::Failed => "failed",
    }
}

fn bounded_shell_stream(bytes: &[u8], truncated: bool) -> String {
    const MAX_MODEL_STREAM_VIEW_BYTES: usize = 16 * 1024;
    const HEAD_BYTES: usize = MAX_MODEL_STREAM_VIEW_BYTES / 2;
    const TAIL_BYTES: usize = MAX_MODEL_STREAM_VIEW_BYTES - HEAD_BYTES;

    let reduced = bytes.len() > MAX_MODEL_STREAM_VIEW_BYTES;
    let view = if reduced {
        let mut view = Vec::with_capacity(MAX_MODEL_STREAM_VIEW_BYTES + 64);
        view.extend_from_slice(&bytes[..HEAD_BYTES]);
        view.extend_from_slice(b"\n[... output view reduced ...]\n");
        view.extend_from_slice(&bytes[bytes.len() - TAIL_BYTES..]);
        view
    } else {
        bytes.to_vec()
    };
    let mut text = redact_shell_secrets(&sanitize_shell_text(&view));
    if truncated || reduced {
        text.push_str("\n[output capture/view truncated]");
    }
    text
}

fn sanitize_shell_text(bytes: &[u8]) -> String {
    let input = String::from_utf8_lossy(bytes);
    let mut output = String::with_capacity(input.len());
    let mut ansi_state = 0u8;
    for character in input.chars() {
        if ansi_state != 0 {
            match ansi_state {
                1 => {
                    ansi_state = match character {
                        '[' => 2,
                        ']' => 3,
                        _ => 0,
                    };
                }
                2 => {
                    // CSI sequences terminate at a final byte.
                    if ('@'..='~').contains(&character) {
                        ansi_state = 0;
                    }
                }
                3 => {
                    // OSC sequences terminate at BEL or ST (ESC backslash).
                    if character == '\u{7}' {
                        ansi_state = 0;
                    } else if character == '\u{1b}' {
                        ansi_state = 4;
                    }
                }
                4 => {
                    ansi_state = if character == '\\' { 0 } else { 3 };
                }
                _ => ansi_state = 0,
            }
            continue;
        }
        if character == '\u{1b}' {
            ansi_state = 1;
            continue;
        }
        match character {
            '\n' => output.push('\n'),
            '\t' => output.push(' '),
            character if character.is_control() => output.push(' '),
            character => output.push(character),
        }
    }
    output
}

fn redact_shell_secrets(input: &str) -> String {
    let mut output = input.to_string();
    for marker in [
        "api_key=",
        "api-key=",
        "api-key:",
        "apikey=",
        "access_token=",
        "access_token:",
        "refresh_token=",
        "token=",
        "token:",
        "secret=",
        "secret:",
        "password=",
        "password:",
        "client_secret=",
        "authorization=",
        "bearer ",
        "sk-",
        "ghp_",
        "github_pat_",
        "xoxb-",
        "akia",
    ] {
        redact_after_marker(&mut output, marker);
    }
    output
}

fn redact_after_marker(input: &mut String, marker: &str) {
    let marker_lower = marker.to_ascii_lowercase();
    let mut search_from = 0;
    loop {
        let lower = input[search_from..].to_ascii_lowercase();
        let Some(relative) = lower.find(&marker_lower) else {
            break;
        };
        let start = search_from + relative;
        let value_start = start + marker.len();
        let value_end = input[value_start..]
            .char_indices()
            .find_map(|(index, character)| {
                if character.is_whitespace() || matches!(character, '"' | '\'' | ';' | ',') {
                    Some(value_start + index)
                } else {
                    None
                }
            })
            .unwrap_or(input.len());
        if value_end > value_start {
            input.replace_range(value_start..value_end, "<redacted>");
            search_from = value_start + "<redacted>".len();
        } else {
            search_from = value_start;
        }
        if search_from >= input.len() {
            break;
        }
    }
}

fn write_file_tool(
    workspace: &str,
    path_str: &str,
    content: &str,
    overwrite: bool,
    cancellation: Option<&RunCancellation>,
) -> Option<ToolExecutionResult> {
    if path_str.trim().is_empty() {
        let directive = if overwrite {
            "WRITE_FILE"
        } else {
            "CREATE_FILE"
        };
        return Some(ToolExecutionResult::blocked(format!(
            "{} is missing a path.",
            directive
        )));
    }

    if let Some(reason) = stack_mismatch_write_reason(workspace, path_str) {
        return Some(ToolExecutionResult::blocked(reason));
    }

    let path = match safe_workspace_path(workspace, path_str, true) {
        Ok(path) => path,
        Err(e) => return Some(ToolExecutionResult::blocked(e)),
    };
    if let Err(error) = mutable_workspace_preflight(workspace, &path) {
        return Some(ToolExecutionResult::blocked(error.to_string()));
    }
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return Some(ToolExecutionResult::cancelled(
            "FILE write cancelled before filesystem effect.",
        ));
    }
    if !overwrite && path.exists() {
        return Some(ToolExecutionResult::failed(format!(
            "File already exists: {}",
            path_str
        )));
    }
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Some(ToolExecutionResult::failed(format!(
                "Failed to create parent directory for {}: {}",
                path_str, e
            )));
        }
    }
    if let Err(error) = mutable_workspace_preflight(workspace, &path) {
        return Some(ToolExecutionResult::blocked(error.to_string()));
    }
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return Some(ToolExecutionResult::cancelled(
            "FILE write cancelled before filesystem effect.",
        ));
    }

    match std::fs::write(&path, content) {
        Ok(_) if overwrite => Some(ToolExecutionResult::succeeded(format!(
            "Successfully wrote content to file {}",
            path_str
        ))),
        Ok(_) => Some(ToolExecutionResult::succeeded(format!(
            "Successfully created file {}",
            path_str
        ))),
        Err(e) => Some(ToolExecutionResult::failed(format!(
            "Failed to write to file {}: {}",
            path_str, e
        ))),
    }
}

fn stack_mismatch_write_reason(workspace: &str, path_str: &str) -> Option<String> {
    let relative_path = normalize_tool_path(path_str);
    if relative_path.is_empty() {
        return None;
    }

    let candidate = Path::new(workspace).join(&relative_path);
    if candidate.exists() {
        return None;
    }

    if workspace_is_basic_static_site(workspace)
        && path_looks_like_framework_scaffold(&relative_path)
    {
        return Some(format!(
            "Blocked write to {} because this workspace looks like a basic static HTML/CSS/JavaScript site. Inspect and edit the existing index.html, CSS, and JavaScript files instead of creating React/Vite scaffold files such as src/App.jsx or src/App.css.",
            relative_path
        ));
    }

    None
}

fn workspace_is_basic_static_site(workspace: &str) -> bool {
    let root = Path::new(workspace);
    // Solo detectar como sitio estático básico si:
    // 1. Hay index.html en la raíz
    // 2. NO hay package.json (que indicaría un proyecto Node.js)
    // 3. NO hay src/ en la raíz (que indicaría un proyecto con estructura de framework)
    // 4. NO hay subdirectorios que parezcan proyectos independientes (con su propio index.html)
    if !root.join("index.html").is_file() || root.join("package.json").exists() {
        return false;
    }
    if root.join("src").exists() {
        return false;
    }

    // Verificar si hay subdirectorios que parezcan proyectos independientes
    // Si hay múltiples proyectos, no es un sitio estático básico
    let has_multiple_projects = std::fs::read_dir(root)
        .ok()
        .into_iter()
        .flat_map(|entries| entries.flatten())
        .filter(|entry| entry.path().is_dir())
        .any(|entry| {
            let path = entry.path();
            // Si un subdirectorio tiene su propio index.html o package.json, es un proyecto independiente
            path.join("index.html").is_file() || path.join("package.json").is_file()
        });

    if has_multiple_projects {
        return false;
    }

    std::fs::read_dir(root)
        .ok()
        .into_iter()
        .flat_map(|entries| entries.flatten())
        .any(|entry| {
            entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "css" | "js"))
                .unwrap_or(false)
        })
}

fn path_looks_like_framework_scaffold(relative_path: &str) -> bool {
    let path = relative_path
        .trim()
        .trim_start_matches("./")
        .replace('\\', "/")
        .to_ascii_lowercase();

    // Solo bloquear paths de framework si están directamente en la raíz
    // o si NO están dentro de un subdirectorio conocido de proyecto
    let parts: Vec<&str> = path.split('/').collect();

    // Si el path tiene múltiples niveles (ej: mvp/src/App.jsx),
    // es un proyecto en subdirectorio, permitir la escritura
    if parts.len() >= 3 {
        return false;
    }

    matches!(
        path.as_str(),
        "src/app.jsx"
            | "src/app.tsx"
            | "src/app.js"
            | "src/main.jsx"
            | "src/main.tsx"
            | "src/index.jsx"
            | "src/index.tsx"
            | "src/app.css"
    ) || path.starts_with("src/components/")
}

fn edit_file_tool(
    workspace: &str,
    path_str: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    cancellation: Option<&RunCancellation>,
) -> Option<ToolExecutionResult> {
    if path_str.trim().is_empty() {
        return Some(ToolExecutionResult::blocked("EDIT_FILE is missing a path."));
    }
    if old_string.is_empty() {
        return Some(ToolExecutionResult::blocked(
            "EDIT_FILE old_string cannot be empty.",
        ));
    }

    let path = match safe_workspace_path(workspace, path_str, false) {
        Ok(path) => path,
        Err(e) => return Some(ToolExecutionResult::blocked(e)),
    };
    if let Err(error) = mutable_workspace_preflight(workspace, &path) {
        return Some(ToolExecutionResult::blocked(error.to_string()));
    }
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return Some(ToolExecutionResult::cancelled(
            "EDIT_FILE cancelled before filesystem effect.",
        ));
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) => {
            return Some(ToolExecutionResult::failed(format!(
                "Failed to read file {} for edit: {}",
                path_str, e
            )))
        }
    };

    let occurrences = content.matches(old_string).count();
    if occurrences == 0 {
        return Some(ToolExecutionResult::failed(format!(
            "EDIT_FILE old_string was not found in {}",
            path_str
        )));
    }
    if occurrences > 1 && !replace_all {
        return Some(ToolExecutionResult::failed(format!(
            "EDIT_FILE old_string appears {} times in {}. Set replace_all true or provide a more specific old_string.",
            occurrences, path_str
        )));
    }

    let updated = if replace_all {
        content.replace(old_string, new_string)
    } else {
        content.replacen(old_string, new_string, 1)
    };

    if let Err(error) = mutable_workspace_preflight(workspace, &path) {
        return Some(ToolExecutionResult::blocked(error.to_string()));
    }
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return Some(ToolExecutionResult::cancelled(
            "EDIT_FILE cancelled before filesystem effect.",
        ));
    }

    match std::fs::write(&path, updated) {
        Ok(_) => Some(ToolExecutionResult::succeeded(format!(
            "Successfully edited {} ({} replacement{}).",
            path_str,
            if replace_all { occurrences } else { 1 },
            if replace_all && occurrences != 1 {
                "s"
            } else {
                ""
            }
        ))),
        Err(e) => Some(ToolExecutionResult::failed(format!(
            "Failed to edit file {}: {}",
            path_str, e
        ))),
    }
}

fn should_skip_name(name: &str) -> bool {
    is_sensitive_name(name)
        || matches!(
            name,
            ".git"
                | ".codemycode"
                | "node_modules"
                | "target"
                | "dist"
                | "build"
                | ".next"
                | ".cache"
                | ".DS_Store"
        )
}

fn is_sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".env.example" | ".env.sample" | ".env.template"
    ) {
        return false;
    }
    lower == ".env"
        || lower == ".envrc"
        || lower.starts_with(".env.")
        || matches!(
            lower.as_str(),
            ".git"
                | ".codemycode"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | "credentials"
                | "credentials.json"
                | "secrets.json"
                | "secrets.yml"
                | "secrets.yaml"
                | "id_rsa"
                | "id_ed25519"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".kube"
        )
        || [".pem", ".key", ".p12", ".pfx", ".keystore"]
            .iter()
            .any(|extension| lower.ends_with(extension))
}

fn is_sensitive_workspace_path(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|component| match component {
            Component::Normal(name) => is_sensitive_name(&name.to_string_lossy()),
            _ => false,
        })
}

fn collect_file_entries(
    workspace_root: &Path,
    current: &Path,
    depth: usize,
    max_depth: usize,
    entries: &mut Vec<String>,
) -> Result<(), String> {
    if depth > max_depth || entries.len() >= 500 {
        return Ok(());
    }

    let read_dir = std::fs::read_dir(current)
        .map_err(|e| format!("Failed to read directory {}: {}", current.display(), e))?;
    let mut children = Vec::new();
    for item in read_dir {
        let entry = item.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_name(&name)
            || entry
                .file_type()
                .map(|file_type| file_type.is_symlink())
                .unwrap_or(true)
        {
            continue;
        }
        children.push(path);
    }
    children.sort();

    for path in children {
        if entries.len() >= 500 {
            break;
        }
        let rel = relative_workspace_path(workspace_root, &path)?;
        let suffix = if path.is_dir() { "/" } else { "" };
        entries.push(format!("{}{}", rel, suffix));
        if path.is_dir() {
            collect_file_entries(workspace_root, &path, depth + 1, max_depth, entries)?;
        }
    }

    Ok(())
}

fn grep_workspace(
    workspace_root: &Path,
    current: &Path,
    pattern: &str,
    matches: &mut Vec<String>,
) -> Result<(), String> {
    if matches.len() >= 500 {
        return Ok(());
    }

    if current.is_file() {
        grep_file(workspace_root, current, pattern, matches)?;
        return Ok(());
    }

    let read_dir = std::fs::read_dir(current)
        .map_err(|e| format!("Failed to read directory {}: {}", current.display(), e))?;
    for item in read_dir {
        let entry = item.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_name(&name)
            || entry
                .file_type()
                .map(|file_type| file_type.is_symlink())
                .unwrap_or(true)
        {
            continue;
        }
        if path.is_dir() {
            grep_workspace(workspace_root, &path, pattern, matches)?;
        } else if path.is_file() {
            grep_file(workspace_root, &path, pattern, matches)?;
        }
        if matches.len() >= 500 {
            break;
        }
    }
    Ok(())
}

fn grep_file(
    workspace_root: &Path,
    path: &Path,
    pattern: &str,
    matches: &mut Vec<String>,
) -> Result<(), String> {
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("Failed to resolve grep path {}: {}", path.display(), error))?;
    if !canonical.starts_with(workspace_root) {
        return Ok(());
    }
    let rel = relative_workspace_path(workspace_root, &canonical)?;
    if is_sensitive_workspace_path(&rel) {
        return Ok(());
    }
    let metadata = std::fs::metadata(&canonical).map_err(|e| {
        format!(
            "Failed to read file metadata {}: {}",
            canonical.display(),
            e
        )
    })?;
    if metadata.len() > 1_000_000 {
        return Ok(());
    }
    let Ok(content) = std::fs::read_to_string(&canonical) else {
        return Ok(());
    };
    for (index, line) in content.lines().enumerate() {
        if line.contains(pattern) {
            matches.push(format!("{}:{}: {}", rel, index + 1, line.trim()));
            if matches.len() >= 500 {
                break;
            }
        }
    }
    Ok(())
}

fn glob_workspace(
    workspace_root: &Path,
    pattern: &str,
    matches: &mut Vec<String>,
) -> Result<(), String> {
    let mut entries = Vec::new();
    collect_file_entries(workspace_root, workspace_root, 0, usize::MAX, &mut entries)?;
    for entry in entries {
        let normalized = entry.trim_end_matches('/');
        if wildcard_match(pattern, normalized) {
            matches.push(normalized.to_string());
        }
    }
    Ok(())
}

fn relative_workspace_path(workspace_root: &Path, path: &Path) -> Result<String, String> {
    path.strip_prefix(workspace_root)
        .map_err(|_| "Path is outside workspace.".to_string())
        .map(|path| {
            let rel = path.to_string_lossy().replace('\\', "/");
            if rel.is_empty() {
                ".".to_string()
            } else {
                rel
            }
        })
}

fn truncate_lines(lines: Vec<String>, limit: usize) -> Vec<String> {
    if lines.len() <= limit {
        return lines;
    }
    let omitted = lines.len() - limit;
    let mut truncated = lines.into_iter().take(limit).collect::<Vec<_>>();
    truncated.push(format!("... {} more result(s) omitted", omitted));
    truncated
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star = None;
    let mut match_after_star = 0usize;

    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            match_after_star = t;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            match_after_star += 1;
            t = match_after_star;
        } else {
            return false;
        }
    }

    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn blocked_command_reason(command: &str) -> Option<&'static str> {
    if command_mentions_sensitive_material(command)
        || command_contains_secret_like_material(command)
    {
        return Some("command may read or expose credentials");
    }
    let lowered = command.to_lowercase();
    let dangerous_fragments = [
        "rm -rf /", "rm -rf ~", "sudo ", "chmod -r", "chown -r", "mkfs", "dd if=", ":(){", "curl ",
        "wget ", " > /", ">> /",
    ];
    if dangerous_fragments
        .iter()
        .any(|fragment| lowered.contains(fragment))
    {
        return Some("command matches a destructive or unsafe shell pattern");
    }
    if lowered.contains("| sh") || lowered.contains("| bash") || lowered.contains("| zsh") {
        return Some("piping downloaded or generated content into a shell is blocked");
    }
    None
}

fn command_requires_network(command: &str) -> bool {
    let lowered = command.to_ascii_lowercase();
    if lowered.contains("http://")
        || lowered.contains("https://")
        || lowered.contains("127.0.0.1")
        || lowered.contains("localhost")
        || lowered.contains("::1")
    {
        return true;
    }

    let tokens = lowered
        .split(|character: char| {
            !character.is_ascii_alphanumeric() && character != '_' && character != '-'
        })
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    if tokens.iter().any(|token| {
        matches!(
            *token,
            "curl"
                | "wget"
                | "nc"
                | "netcat"
                | "ssh"
                | "scp"
                | "sftp"
                | "ftp"
                | "telnet"
                | "ping"
                | "dig"
                | "host"
                | "nslookup"
        )
    }) {
        return true;
    }

    tokens.windows(2).any(|window| {
        matches!(
            window,
            ["git", "clone"]
                | ["git", "fetch"]
                | ["git", "pull"]
                | ["git", "push"]
                | ["git", "remote"]
                | ["npm", "install"]
                | ["yarn", "install"]
                | ["pnpm", "install"]
                | ["cargo", "fetch"]
                | ["pip", "install"]
        )
    })
}

fn command_contains_secret_like_material(command: &str) -> bool {
    redact_shell_secrets(command) != command
}

fn command_mentions_sensitive_material(command: &str) -> bool {
    let lowered = command.to_ascii_lowercase();
    let sensitive_fragments = [
        ".env",
        ".netrc",
        ".npmrc",
        ".pypirc",
        "credentials.json",
        "credentials/",
        "secrets.json",
        "secrets.yml",
        "secrets.yaml",
        "id_rsa",
        "id_ed25519",
        ".pem",
        ".p12",
        ".pfx",
        "security find-generic-password",
        "printenv",
    ];
    if sensitive_fragments
        .iter()
        .any(|fragment| lowered.contains(fragment))
    {
        return true;
    }

    lowered
        .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .any(|token| matches!(token, "env" | "openai_api_key" | "anthropic_api_key"))
}

fn parse_tool_requests(text: &str) -> Vec<ToolRequest> {
    let structured = parse_structured_tool_requests(text);
    if !structured.is_empty() {
        return structured;
    }

    let lines: Vec<&str> = text.lines().collect();
    let mut requests = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        let Some((marker, argument)) = parse_tool_line(lines[index]) else {
            index += 1;
            continue;
        };

        match marker {
            "READ_FILE:" => {
                requests.push(ToolRequest::ReadFile(argument));
                index += 1;
            }
            "LIST_FILES:" => {
                requests.push(ToolRequest::ListFiles {
                    path: argument,
                    max_depth: 3,
                });
                index += 1;
            }
            "GREP:" => {
                if let Some((pattern, path)) = argument.split_once(" IN ") {
                    requests.push(ToolRequest::Grep {
                        pattern: pattern.trim().to_string(),
                        path: path.trim().to_string(),
                    });
                } else {
                    requests.push(ToolRequest::Grep {
                        pattern: argument,
                        path: ".".to_string(),
                    });
                }
                index += 1;
            }
            "GLOB:" => {
                requests.push(ToolRequest::Glob { pattern: argument });
                index += 1;
            }
            "CREATE_DIR:" => {
                requests.push(ToolRequest::CreateDir(argument));
                index += 1;
            }
            "CREATE_FILE:" | "WRITE_FILE:" | "APPEND_FILE:" => {
                let mut content = String::new();
                index += 1;
                if index < lines.len() && lines[index].trim_start().starts_with("CONTENT:") {
                    let content_line = lines[index].trim_start();
                    let inline_content = content_line
                        .strip_prefix("CONTENT:")
                        .unwrap_or("")
                        .trim_start();
                    if !inline_content.is_empty() {
                        content.push_str(inline_content);
                        content.push('\n');
                    }
                    index += 1;
                    while index < lines.len() && parse_tool_line(lines[index]).is_none() {
                        content.push_str(lines[index]);
                        content.push('\n');
                        index += 1;
                    }
                    if content.ends_with('\n') {
                        content.pop();
                    }
                }

                let request = match marker {
                    "CREATE_FILE:" => ToolRequest::CreateFile {
                        path: argument,
                        content,
                    },
                    "WRITE_FILE:" => ToolRequest::WriteFile {
                        path: argument,
                        content,
                    },
                    _ => ToolRequest::AppendFile {
                        path: argument,
                        content,
                    },
                };
                requests.push(request);
            }
            "RUN_COMMAND:" => {
                requests.push(ToolRequest::RunCommand(argument));
                index += 1;
            }
            _ => index += 1,
        }
    }

    requests
}

fn parse_tool_line(line: &str) -> Option<(&'static str, String)> {
    const MARKERS: [&str; 9] = [
        "READ_FILE:",
        "LIST_FILES:",
        "GREP:",
        "GLOB:",
        "CREATE_DIR:",
        "CREATE_FILE:",
        "WRITE_FILE:",
        "APPEND_FILE:",
        "RUN_COMMAND:",
    ];

    let trimmed = line.trim_start();
    for marker in MARKERS {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return Some((marker, rest.trim().to_string()));
        }
    }
    None
}

fn parse_structured_tool_requests(text: &str) -> Vec<ToolRequest> {
    let mut requests = Vec::new();
    for candidate in json_candidates(text) {
        let Ok(value) = serde_json::from_str::<Value>(&candidate) else {
            continue;
        };

        if let Some(calls) = value.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                if let Some(request) = tool_request_from_value(call) {
                    requests.push(request);
                }
            }
        } else if let Some(request) = tool_request_from_value(&value) {
            requests.push(request);
        }

        if !requests.is_empty() {
            break;
        }
    }

    requests
}

fn json_candidates(text: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let trimmed = text.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        candidates.push(trimmed.to_string());
    }

    let mut rest = text;
    while let Some(start) = rest.find("```json") {
        let after_start = &rest[start + 7..];
        if let Some(end) = after_start.find("```") {
            candidates.push(after_start[..end].trim().to_string());
            rest = &after_start[end + 3..];
        } else {
            break;
        }
    }

    candidates
}

fn tool_request_from_value(value: &Value) -> Option<ToolRequest> {
    let tool = value
        .get("tool")
        .or_else(|| value.get("name"))
        .or_else(|| value.get("tool_name"))
        .and_then(Value::as_str)?
        .trim()
        .to_lowercase();
    let input = value
        .get("input")
        .or_else(|| value.get("arguments"))
        .unwrap_or(value);

    match tool.as_str() {
        "read_file" | "read" => Some(ToolRequest::ReadFile(string_field(input, "path"))),
        "list_files" | "ls" => Some(ToolRequest::ListFiles {
            path: string_field(input, "path"),
            max_depth: usize_field(input, "max_depth").unwrap_or(3),
        }),
        "grep" | "search_text" => Some(ToolRequest::Grep {
            pattern: string_field(input, "pattern"),
            path: string_field(input, "path"),
        }),
        "glob" | "find_files" => Some(ToolRequest::Glob {
            pattern: string_field(input, "pattern"),
        }),
        "create_dir" | "mkdir" => Some(ToolRequest::CreateDir(string_field(input, "path"))),
        "create_file" => Some(ToolRequest::CreateFile {
            path: string_field(input, "path"),
            content: string_field(input, "content"),
        }),
        "write_file" | "write" => Some(ToolRequest::WriteFile {
            path: string_field(input, "path"),
            content: string_field(input, "content"),
        }),
        "append_file" | "append" => Some(ToolRequest::AppendFile {
            path: string_field(input, "path"),
            content: string_field(input, "content"),
        }),
        "edit_file" | "edit" => Some(ToolRequest::EditFile {
            path: string_field(input, "path"),
            old_string: string_field(input, "old_string"),
            new_string: string_field(input, "new_string"),
            replace_all: bool_field(input, "replace_all").unwrap_or(false),
        }),
        "run_command" | "bash" | "shell" => Some(ToolRequest::RunCommand(
            string_field(input, "command").if_empty_then(|| string_field(input, "cmd")),
        )),
        _ => None,
    }
}

trait EmptyStringFallback {
    fn if_empty_then<F: FnOnce() -> String>(self, fallback: F) -> String;
}

impl EmptyStringFallback for String {
    fn if_empty_then<F: FnOnce() -> String>(self, fallback: F) -> String {
        if self.trim().is_empty() {
            fallback()
        } else {
            self
        }
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn bool_field(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

fn usize_field(value: &Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
}

#[cfg(test)]
mod tests {
    use super::{
        append_chat_language_instruction, apply_review_outcomes, automatic_delegation_target,
        bound_child_report, canonical_scope_path, chat_policy_auto_approves, chat_policy_decision,
        child_report_followup_prompt, execute_tool_request,
        execute_tools_for_workspace_without_recording, final_report_correction_prompt,
        history_for_activation, implementation_agent_requires_write, is_sensitive_workspace_path,
        load_relevant_project_skills, output_budget_for_call, parse_child_review_verdict,
        parse_delegation_request, parse_tool_requests, path_matches_prefix,
        project_ceo_final_response, remembered_permission_allows, remembered_permission_blocks,
        request_targets_sensitive_path, review_verdicts_require_attention,
        select_history_for_budget, stack_mismatch_write_reason, status_from_report,
        validate_post_call_usage, workspace_context_prompt, AgentMeta, ChildReviewVerdict,
        PendingChildReview, ProcessCleanupStatus, ProcessError, ProcessOutput, ProcessSpec,
        ProcessTermination, RunCancellation, ToolRequest, MAX_READ_FILE_BYTES,
    };
    use crate::db::{CapabilityDecision, ChatMessage, ChatSafetyPolicy, DbManager};
    use crate::llm::{estimate_tokens, LlmUsage};
    use crate::process_manager::{NetworkPolicy, ProcessCapabilities, ProcessExecutionBackend};
    use crate::runtime_config::ExecutionMode;
    use serde_json::Value;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    fn message(sender: &str, content: &str) -> ChatMessage {
        ChatMessage {
            id: None,
            chat_id: "chat-a".to_string(),
            turn_id: Some(1),
            sender: sender.to_string(),
            content: content.to_string(),
            timestamp: "now".to_string(),
        }
    }

    fn synthetic_strong_worker_capabilities() -> ProcessCapabilities {
        // A future isolated worker may truthfully provide this combination;
        // the host PGID backend must never be used as this fixture.
        ProcessCapabilities {
            filesystem: super::CapabilityLevel::Strong,
            network: super::CapabilityLevel::Strong,
            lifetime: super::CapabilityLevel::Strong,
            cpu: super::CapabilityLevel::Strong,
            memory: super::CapabilityLevel::Strong,
            pids: super::CapabilityLevel::Strong,
            api_support: super::CapabilityLevel::Strong,
        }
    }

    #[tokio::test]
    async fn cancellation_is_observed_before_or_after_waiter_registration() {
        let cancelled_first = RunCancellation::new();
        cancelled_first.cancel();
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            cancelled_first.cancelled(),
        )
        .await
        .expect("pre-existing cancellation must not wait");

        let cancellation = RunCancellation::new();
        let waiter = cancellation.clone();
        let task = tokio::spawn(async move { waiter.cancelled().await });
        tokio::task::yield_now().await;
        cancellation.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(50), task)
            .await
            .expect("registered waiter must wake")
            .expect("waiter task must not panic");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn run_command_cancellation_reaches_process_manager() {
        let workspace = std::env::temp_dir().join(format!(
            "codemycode-engine-process-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&workspace).unwrap();
        let workspace_string = workspace.to_str().unwrap().to_string();
        let probe_spec =
            crate::process_manager::ProcessSpec::raw_shell(&workspace, "printf ready").unwrap();
        match crate::process_manager::ProcessManager::preflight() {
            Ok(()) => {}
            Err(crate::process_manager::ProcessError::SandboxUnavailable) => {
                println!("SKIP: engine cancellation test; SandboxUnavailable preflight");
                let _ = fs::remove_dir_all(&workspace);
                return;
            }
            Err(error) => panic!("sandbox preflight failed: {}", error),
        }
        match crate::process_manager::ProcessManager::new()
            .run(probe_spec, None)
            .await
        {
            Ok(output) => assert_eq!(output.stdout, b"ready"),
            Err(error) => panic!("unexpected sandbox probe error: {}", error),
        }
        let cancellation = RunCancellation::new();
        let worker_cancellation = cancellation.clone();
        let task = tokio::spawn(async move {
            execute_tool_request(
                ToolRequest::RunCommand("sleep 30".to_string()),
                &workspace_string,
                Some(&worker_cancellation),
                crate::process_manager::NetworkPolicy::Deny,
            )
            .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cancellation.cancel();
        let result = task.await.unwrap().unwrap();
        assert!(
            result.contains("status cancelled"),
            "unexpected result: {result}"
        );
        let _ = fs::remove_dir_all(workspace);
    }

    #[test]
    fn run_command_status_is_structured_for_db_persistence() {
        let cases = [
            (
                ProcessTermination::Exited {
                    code: Some(0),
                    signal: None,
                },
                "succeeded",
            ),
            (
                ProcessTermination::Exited {
                    code: Some(7),
                    signal: None,
                },
                "failed_exit",
            ),
            (
                ProcessTermination::Exited {
                    code: None,
                    signal: Some(9),
                },
                "failed_signal",
            ),
            (ProcessTermination::TimedOut, "timed_out"),
            (ProcessTermination::Cancelled, "cancelled"),
        ];
        for (termination, expected) in cases {
            let output = ProcessOutput {
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                termination,
                cleanup: ProcessCleanupStatus::Confirmed,
                capabilities: synthetic_strong_worker_capabilities(),
                backend: ProcessExecutionBackend::WorkerStrong,
            };
            assert_eq!(super::run_command_status(&Ok(output)).persisted(), expected);
        }
        assert_eq!(
            super::run_command_status(&Err(ProcessError::SandboxFailure)).persisted(),
            "sandbox_failed"
        );
        assert_eq!(
            super::run_command_status(&Err(ProcessError::SpawnFailure)).persisted(),
            "spawn_failed"
        );
    }

    #[test]
    fn run_command_status_round_trips_through_tool_calls_without_text_heuristics() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-status-db-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("status-db-chat", "status test").unwrap();
        let cases = [
            (
                "exit-0",
                Ok(ProcessOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    termination: ProcessTermination::Exited {
                        code: Some(0),
                        signal: None,
                    },
                    cleanup: ProcessCleanupStatus::Confirmed,
                    capabilities: synthetic_strong_worker_capabilities(),
                    backend: ProcessExecutionBackend::WorkerStrong,
                }),
                "succeeded",
            ),
            (
                "exit-7",
                Ok(ProcessOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    termination: ProcessTermination::Exited {
                        code: Some(7),
                        signal: None,
                    },
                    cleanup: ProcessCleanupStatus::Confirmed,
                    capabilities: synthetic_strong_worker_capabilities(),
                    backend: ProcessExecutionBackend::WorkerStrong,
                }),
                "failed_exit",
            ),
            (
                "signal",
                Ok(ProcessOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    termination: ProcessTermination::Exited {
                        code: None,
                        signal: Some(9),
                    },
                    cleanup: ProcessCleanupStatus::Confirmed,
                    capabilities: synthetic_strong_worker_capabilities(),
                    backend: ProcessExecutionBackend::WorkerStrong,
                }),
                "failed_signal",
            ),
            (
                "timeout",
                Ok(ProcessOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    termination: ProcessTermination::TimedOut,
                    cleanup: ProcessCleanupStatus::Confirmed,
                    capabilities: synthetic_strong_worker_capabilities(),
                    backend: ProcessExecutionBackend::WorkerStrong,
                }),
                "timed_out",
            ),
            (
                "cancel",
                Ok(ProcessOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    termination: ProcessTermination::Cancelled,
                    cleanup: ProcessCleanupStatus::Confirmed,
                    capabilities: synthetic_strong_worker_capabilities(),
                    backend: ProcessExecutionBackend::WorkerStrong,
                }),
                "cancelled",
            ),
        ];
        for (name, result, expected) in cases {
            let persisted = super::run_command_status(&result).persisted();
            let output_text = super::format_shell_result(result);
            let id = db
                .add_tool_call(
                    "status-db-chat",
                    None,
                    "test-agent",
                    "run_command",
                    name,
                    "running",
                )
                .unwrap();
            db.update_tool_call_output(id, &output_text, persisted)
                .unwrap();
            assert_eq!(persisted, expected);
        }
        let calls = db.get_tool_calls("status-db-chat").unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|call| call.status.as_str())
                .collect::<Vec<_>>(),
            vec![
                "succeeded",
                "failed_exit",
                "failed_signal",
                "timed_out",
                "cancelled"
            ]
        );
        let secret_id = db
            .add_tool_call(
                "status-db-chat",
                None,
                "test-agent",
                "run_command",
                "redacted audit",
                "running",
            )
            .unwrap();
        let secret_text = super::format_shell_result(Ok(ProcessOutput {
            stdout: b"token=persisted-secret".to_vec(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            termination: ProcessTermination::Exited {
                code: Some(0),
                signal: None,
            },
            cleanup: ProcessCleanupStatus::Confirmed,
            capabilities: synthetic_strong_worker_capabilities(),
            backend: ProcessExecutionBackend::WorkerStrong,
        }));
        db.update_tool_call_output(secret_id, &secret_text, "succeeded")
            .unwrap();
        let persisted_secret_call = db
            .get_tool_calls("status-db-chat")
            .unwrap()
            .into_iter()
            .find(|call| call.id == Some(secret_id))
            .unwrap();
        assert!(!persisted_secret_call.output.contains("persisted-secret"));
        assert!(persisted_secret_call.output.contains("<redacted>"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_evidence_rejects_impossible_host_claims_and_serializes_typed_tool_evidence() {
        let capabilities = ProcessCapabilities::host_shell(NetworkPolicy::Deny);
        assert_eq!(
            ProcessOutput::new(
                Vec::new(),
                Vec::new(),
                false,
                false,
                ProcessTermination::Exited {
                    code: Some(0),
                    signal: None,
                },
                ProcessCleanupStatus::Confirmed,
                capabilities,
                ProcessExecutionBackend::HostSeatbelt,
            )
            .unwrap_err(),
            ProcessError::InvalidEvidence
        );
        let output = ProcessOutput::new(
            Vec::new(),
            Vec::new(),
            false,
            false,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None,
            },
            ProcessCleanupStatus::BestEffortNoObservedProcesses,
            capabilities,
            ProcessExecutionBackend::HostSeatbelt,
        )
        .unwrap();
        let result = super::ToolExecutionResult::run_command_with_evidence(
            "safe output",
            super::RunCommandStatus::CleanupUnconfirmed(super::RunCommandBaseStatus::Succeeded),
            output.execution_evidence().unwrap(),
        );
        let value: Value = serde_json::from_str(&result.evidence_json().unwrap()).unwrap();
        assert_eq!(value.get("version").and_then(Value::as_u64), Some(1));
        assert_eq!(value.get("kind").and_then(Value::as_str), Some("process"));
    }

    #[test]
    fn run_command_status_keeps_leader_result_when_cleanup_is_not_confirmed() {
        let output = ProcessOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            termination: ProcessTermination::Exited {
                code: Some(0),
                signal: None,
            },
            cleanup: ProcessCleanupStatus::BestEffortNoObservedProcesses,
            capabilities: ProcessCapabilities::host_shell(NetworkPolicy::Deny),
            backend: ProcessExecutionBackend::HostSeatbelt,
        };
        assert_eq!(
            super::run_command_status(&Ok(output)).persisted(),
            "succeeded_cleanup_unconfirmed"
        );

        let output = ProcessOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            termination: ProcessTermination::TimedOut,
            cleanup: ProcessCleanupStatus::Failed,
            capabilities: ProcessCapabilities::host_shell(NetworkPolicy::Deny),
            backend: ProcessExecutionBackend::HostSeatbelt,
        };
        assert_eq!(
            super::run_command_status(&Ok(output)).persisted(),
            "timed_out_cleanup_failed"
        );
        assert_eq!(
            super::run_command_status(&Err(ProcessError::CapabilityUnavailable)).persisted(),
            "capability_unavailable"
        );
    }

    #[test]
    fn host_backend_never_claims_confirmed_cleanup_or_strong_lifetime() {
        let terms = [
            ProcessTermination::Exited {
                code: Some(0),
                signal: None,
            },
            ProcessTermination::Exited {
                code: None,
                signal: Some(9),
            },
            ProcessTermination::TimedOut,
            ProcessTermination::Cancelled,
        ];
        let cleanups = [
            ProcessCleanupStatus::BestEffortNoObservedProcesses,
            ProcessCleanupStatus::Unconfirmed,
            ProcessCleanupStatus::Failed,
        ];
        for termination in terms {
            for cleanup in cleanups {
                let output = ProcessOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    termination,
                    cleanup,
                    capabilities: ProcessCapabilities::host_shell(NetworkPolicy::Deny),
                    backend: ProcessExecutionBackend::HostSeatbelt,
                };
                assert_ne!(output.cleanup, ProcessCleanupStatus::Confirmed);
                assert_eq!(
                    output.capabilities.lifetime,
                    super::CapabilityLevel::BestEffort
                );
                assert!(matches!(
                    super::run_command_status(&Ok(output)),
                    super::RunCommandStatus::CleanupUnconfirmed(_)
                        | super::RunCommandStatus::CleanupFailed(_)
                ));
            }
        }
    }

    #[test]
    fn cleanup_qualification_is_persisted_in_tool_call_status() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-cleanup-status-db-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("cleanup-status-chat", "cleanup status")
            .unwrap();
        let output = ProcessOutput {
            stdout: b"leader output".to_vec(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            termination: ProcessTermination::Exited {
                code: Some(0),
                signal: None,
            },
            cleanup: ProcessCleanupStatus::Unconfirmed,
            capabilities: ProcessCapabilities::host_shell(NetworkPolicy::Deny),
            backend: ProcessExecutionBackend::HostSeatbelt,
        };
        let status = super::run_command_status(&Ok(output)).persisted();
        let id = db
            .add_tool_call(
                "cleanup-status-chat",
                None,
                "test-agent",
                "run_command",
                "typed",
                "running",
            )
            .unwrap();
        db.update_tool_call_output(
            id,
            "Command output (leader exited; cleanup unconfirmed)",
            status,
        )
        .unwrap();
        let call = db
            .get_tool_calls("cleanup-status-chat")
            .unwrap()
            .into_iter()
            .find(|call| call.id == Some(id))
            .unwrap();
        assert_eq!(call.status, "succeeded_cleanup_unconfirmed");
        assert!(call.output.contains("cleanup unconfirmed"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shell_output_is_small_sanitized_and_redacted() {
        let raw = format!(
            "\u{1b}[31mhead token=super-secret\u{1b}[0m\n{}\nTAIL ghp_very-secret-token",
            "x".repeat(1_048_576)
        );
        let output = super::bounded_shell_stream(raw.as_bytes(), true);
        assert!(output.len() < 40_000, "output view was not reduced");
        assert!(!output.contains('\u{1b}'));
        assert!(!output.contains("super-secret"));
        assert!(!output.contains("very-secret-token"));
        assert!(output.contains("<redacted>"));
        assert!(output.contains("TAIL"));
        assert!(output.contains("output capture/view truncated"));

        let request = super::ToolRequest::RunCommand("echo token=command-secret".to_string());
        let audit = request.audit_input_json("/tmp");
        assert!(!audit.contains("command-secret"));
        assert!(audit.contains("<redacted>"));

        let mut large = "H".repeat(700_000);
        large.push_str("\nFINAL_ERROR token=tail-secret\u{1b}[31m\u{1b}[0m\u{1f}");
        let bounded = super::bounded_shell_stream(large.as_bytes(), true);
        assert!(bounded.len() < 40_000);
        assert!(bounded.contains("FINAL_ERROR"));
        assert!(!bounded.contains("tail-secret"));
        assert!(!bounded.contains('\u{1b}'));
    }

    #[tokio::test]
    async fn network_declaring_shell_is_rejected_without_spawning() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-network-gate-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        assert!(super::command_requires_network("curl http://127.0.0.1:9"));
        let result =
            super::run_command_result("curl http://127.0.0.1:9", root.to_str().unwrap(), None)
                .await;
        assert_eq!(
            result.run_command_status,
            Some(super::RunCommandStatus::Blocked)
        );
        assert!(result.text.contains("NetworkBroker"));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ordinary_tools_return_typed_outcomes_without_text_classification() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-tool-outcome-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("ok.txt"), "ok").unwrap();

        let success = super::execute_tool_request_with_status(
            ToolRequest::ReadFile("ok.txt".into()),
            root.to_str().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(success.outcome, super::ToolOutcome::Succeeded);
        assert_eq!(success.outcome.persisted(), "done");

        let failure = super::execute_tool_request_with_status(
            ToolRequest::CreateFile {
                path: "ok.txt".into(),
                content: "collision".into(),
            },
            root.to_str().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(failure.outcome, super::ToolOutcome::Failed);
        assert_eq!(failure.outcome.persisted(), "failed");

        let blocked = super::execute_tool_request_with_status(
            ToolRequest::ReadFile("../outside".into()),
            root.to_str().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(blocked.outcome, super::ToolOutcome::Blocked);
        assert_eq!(blocked.outcome.persisted(), "blocked");
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cancellation_before_hardlink_scan_or_filesystem_effect_is_terminal() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-tool-cancel-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let cancellation = super::RunCancellation::new();
        cancellation.cancel();

        let result = super::execute_tool_request_with_status(
            ToolRequest::CreateFile {
                path: "created-after-cancel.txt".into(),
                content: "must not exist".into(),
            },
            root.to_str().unwrap(),
            Some(&cancellation),
        )
        .await
        .unwrap();
        assert_eq!(result.outcome, super::ToolOutcome::Cancelled);
        assert_eq!(result.outcome.persisted(), "cancelled");
        assert!(!root.join("created-after-cancel.txt").exists());

        let scan =
            super::preflight_workspace_hardlinks_async(root.to_str().unwrap(), Some(&cancellation))
                .await;
        assert!(matches!(
            scan,
            Err(super::WorkspaceMutationError::Cancelled)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_tree_escape_tokens_are_not_a_security_boundary() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-process-tree-gate-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        assert!(super::blocked_command_reason("setsid sh -c 'sleep 30'").is_none());
        assert!(ProcessSpec::raw_shell(&root, "setsid sh -c 'sleep 30'").is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mutable_workspace_preflight_rejects_external_hardlinks() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-hardlink-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let external = root.with_extension("external");
        fs::write(&external, "keep outside").unwrap();
        fs::hard_link(&external, root.join("alias.txt")).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let direct = super::mutable_workspace_preflight(
            root.to_str().unwrap(),
            &canonical_root.join("alias.txt"),
        );
        assert!(
            direct.is_ok(),
            "path preflight is separate from the full scan"
        );
        assert_eq!(
            super::preflight_workspace_hardlinks(root.to_str().unwrap()).unwrap_err(),
            super::WorkspaceMutationError::HardlinkDetected
        );
        let result = super::execute_tools_for_workspace_without_recording(
            "WRITE_FILE: alias.txt\nCONTENT: must-not-write",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(result.contains("hardlink"));
        assert_eq!(fs::read_to_string(&external).unwrap(), "keep outside");

        let shell_result =
            super::run_command_result("printf changed > alias.txt", root.to_str().unwrap(), None)
                .await;
        assert_eq!(
            shell_result.run_command_status,
            Some(super::RunCommandStatus::Blocked)
        );
        assert!(shell_result.text.contains("hardlink"));
        assert_eq!(fs::read_to_string(&external).unwrap(), "keep outside");

        fs::remove_file(root.join("alias.txt")).unwrap();
        fs::remove_file(external).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn internal_hardlink_aliases_are_allowed_and_scanned_off_runtime() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-internal-hardlink-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("original.txt"), "before").unwrap();
        fs::hard_link(root.join("original.txt"), root.join("alias.txt")).unwrap();

        let report = super::preflight_workspace_hardlinks_async(root.to_str().unwrap(), None)
            .await
            .expect("all aliases are internal");
        assert!(!report.aliases.is_empty());
        let result = super::execute_tools_for_workspace_without_recording(
            "WRITE_FILE: alias.txt\nCONTENT: after",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(result.contains("Successfully wrote"));
        assert_eq!(
            fs::read_to_string(root.join("original.txt")).unwrap(),
            "after"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_hardlink_scan_is_offloaded_from_the_async_runtime() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-hardlink-large-scan-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        for index in 0..20_000 {
            fs::write(root.join(format!("file-{index:05}.txt")), b"x").unwrap();
        }
        let ticks = Arc::new(AtomicU64::new(0));
        let ticker_ticks = Arc::clone(&ticks);
        let ticker = tokio::spawn(async move {
            for _ in 0..200 {
                ticker_ticks.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });
        super::preflight_workspace_hardlinks_async(root.to_str().unwrap(), None)
            .await
            .expect("large internal scan should complete");
        ticker.await.unwrap();
        assert!(
            ticks.load(Ordering::Relaxed) > 0,
            "hardlink scan blocked the async runtime"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sensitive_and_policy_hardlink_aliases_are_blocked_before_spawn() {
        for (protected_name, payload) in [
            (".env", "SECRET=must-not-leak"),
            ("AGENTS.md", "POLICY_PRIVATE_VALUE"),
        ] {
            let root = std::env::temp_dir().join(format!(
                "codemycode-sensitive-hardlink-{}-{}",
                protected_name.trim_start_matches('.').replace('.', "-"),
                std::process::id()
            ));
            fs::create_dir_all(&root).unwrap();
            let protected = root.join(protected_name);
            let alias = root.join("ordinary-alias.txt");
            fs::write(&protected, payload).unwrap();
            fs::hard_link(&protected, &alias).unwrap();

            assert_eq!(
                super::preflight_workspace_hardlinks(root.to_str().unwrap()).unwrap_err(),
                super::WorkspaceMutationError::SensitiveHardlinkDetected
            );
            let read_result = super::execute_tools_for_workspace_without_recording(
                "READ_FILE: ordinary-alias.txt",
                root.to_str().unwrap(),
            )
            .await
            .unwrap();
            assert!(read_result.contains("hardlink"));
            assert!(!read_result.contains(payload));

            let write_result = super::execute_tools_for_workspace_without_recording(
                "WRITE_FILE: ordinary-alias.txt\nCONTENT: changed",
                root.to_str().unwrap(),
            )
            .await
            .unwrap();
            assert!(write_result.contains("hardlink"));
            assert_eq!(fs::read_to_string(&protected).unwrap(), payload);

            let command_result = super::run_command_result(
                "printf changed > ordinary-alias.txt",
                root.to_str().unwrap(),
                None,
            )
            .await;
            assert_eq!(
                command_result.run_command_status,
                Some(super::RunCommandStatus::Blocked)
            );
            assert!(command_result.text.contains("hardlink"));
            assert_eq!(fs::read_to_string(&protected).unwrap(), payload);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn current_checkout_hardlink_preflight_accepts_internal_aliases() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("src-tauri has a repository parent");
        let workspace = workspace.to_str().expect("repository path is UTF-8");
        super::preflight_workspace_hardlinks_async(workspace, None)
            .await
            .unwrap_or_else(|error| panic!("current checkout hardlink preflight failed: {error}"));
    }

    #[test]
    fn parses_multiple_workspace_file_tools_in_order() {
        let requests = parse_tool_requests(
            "Plan:\nCREATE_DIR: src/features\nCREATE_FILE: src/features/notes.md\nCONTENT:\nhello\nWRITE_FILE: src/features/mod.ts\nCONTENT: export {};\nRUN_COMMAND: ls src",
        );

        assert_eq!(
            requests,
            vec![
                ToolRequest::CreateDir("src/features".to_string()),
                ToolRequest::CreateFile {
                    path: "src/features/notes.md".to_string(),
                    content: "hello".to_string(),
                },
                ToolRequest::WriteFile {
                    path: "src/features/mod.ts".to_string(),
                    content: "export {};".to_string(),
                },
                ToolRequest::RunCommand("ls src".to_string()),
            ]
        );
    }

    #[test]
    fn parses_structured_json_tool_calls() {
        let requests = parse_tool_requests(
            r#"```json
{"tool_calls":[
  {"tool":"read_file","input":{"path":"src/main.rs"}},
  {"tool":"edit_file","input":{"path":"src/main.rs","old_string":"one","new_string":"two","replace_all":true}}
]}
```"#,
        );

        assert_eq!(
            requests,
            vec![
                ToolRequest::ReadFile("src/main.rs".to_string()),
                ToolRequest::EditFile {
                    path: "src/main.rs".to_string(),
                    old_string: "one".to_string(),
                    new_string: "two".to_string(),
                    replace_all: true,
                },
            ]
        );
    }

    #[test]
    fn tool_request_classifies_workspace_write_tools() {
        assert!(!ToolRequest::ReadFile("src/main.rs".to_string()).is_write_tool());
        assert!(ToolRequest::ReadFile("src/main.rs".to_string()).is_context_tool());
        assert!(!ToolRequest::ListFiles {
            path: ".".to_string(),
            max_depth: 2,
        }
        .is_write_tool());
        assert!(ToolRequest::CreateDir("src/generated".to_string()).is_write_tool());
        assert!(ToolRequest::CreateFile {
            path: "src/generated/notes.md".to_string(),
            content: "notes".to_string(),
        }
        .is_write_tool());
        assert!(ToolRequest::EditFile {
            path: "src/main.rs".to_string(),
            old_string: "old".to_string(),
            new_string: "new".to_string(),
            replace_all: false,
        }
        .is_write_tool());
    }

    #[test]
    fn chat_policy_is_conservative_and_never_auto_approves_reserved_paths() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-chat-policy-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let workspace = root.to_str().unwrap();
        let ordinary_write = ToolRequest::CreateFile {
            path: "src/notes.txt".to_string(),
            content: "safe".to_string(),
        };
        let policy = ChatSafetyPolicy {
            filesystem: CapabilityDecision::Allow,
            ..ChatSafetyPolicy::default()
        };
        assert_eq!(
            chat_policy_decision(&policy, &ordinary_write),
            CapabilityDecision::Allow
        );
        assert!(chat_policy_auto_approves(
            &policy,
            &ordinary_write,
            workspace
        ));
        let overwrite = ToolRequest::WriteFile {
            path: "src/notes.txt".to_string(),
            content: "replacement".to_string(),
        };
        assert!(!chat_policy_auto_approves(&policy, &overwrite, workspace));
        assert_eq!(
            chat_policy_decision(&policy, &ToolRequest::ReadFile("README.md".into())),
            CapabilityDecision::Allow
        );

        let denied = ChatSafetyPolicy {
            filesystem: CapabilityDecision::Deny,
            ..ChatSafetyPolicy::default()
        };
        assert_eq!(
            chat_policy_decision(&denied, &ToolRequest::ReadFile("README.md".into())),
            CapabilityDecision::Deny
        );

        for path in [
            ".git/config",
            "AGENTS.md",
            ".codemycode/state.json",
            "../outside",
        ] {
            let request = ToolRequest::WriteFile {
                path: path.to_string(),
                content: "blocked".to_string(),
            };
            assert!(!chat_policy_auto_approves(&policy, &request, workspace));
        }
        assert!(!chat_policy_auto_approves(
            &policy,
            &ToolRequest::RunCommand("echo safe".into()),
            workspace
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn run_command_keeps_shell_filesystem_and_network_capabilities_separate() {
        let workspace = std::env::temp_dir().to_string_lossy().to_string();
        let command = ToolRequest::RunCommand("echo safe".to_string());
        let allow_all = ChatSafetyPolicy {
            filesystem: CapabilityDecision::Allow,
            shell: CapabilityDecision::Allow,
            network: CapabilityDecision::Allow,
            ..ChatSafetyPolicy::default()
        };
        assert_eq!(
            chat_policy_decision(&allow_all, &command),
            CapabilityDecision::Allow
        );
        assert_eq!(
            chat_policy_decision(
                &ChatSafetyPolicy {
                    network: CapabilityDecision::Ask,
                    ..allow_all.clone()
                },
                &command
            ),
            CapabilityDecision::Allow
        );
        assert_eq!(
            chat_policy_decision(
                &ChatSafetyPolicy {
                    network: CapabilityDecision::Deny,
                    ..allow_all.clone()
                },
                &command
            ),
            CapabilityDecision::Allow
        );
        assert_eq!(
            chat_policy_decision(
                &ChatSafetyPolicy {
                    shell: CapabilityDecision::Deny,
                    ..allow_all.clone()
                },
                &command
            ),
            CapabilityDecision::Deny
        );
        assert!(!chat_policy_auto_approves(&allow_all, &command, &workspace));
        assert!(remembered_permission_blocks(Some("deny")));
        assert!(!remembered_permission_blocks(Some("allow")));
        assert!(remembered_permission_allows(Some("allow")));
    }

    #[test]
    fn run_command_profile_negotiation_is_fail_closed_for_autonomous_shell() {
        let controlled = ChatSafetyPolicy {
            mode: ExecutionMode::Controlled,
            filesystem: CapabilityDecision::Allow,
            shell: CapabilityDecision::Allow,
            network: CapabilityDecision::Ask,
        };
        assert_eq!(
            super::negotiate_run_command_backend(&controlled),
            Ok(super::RunCommandBackend::HostBestEffort)
        );

        let autonomous = ChatSafetyPolicy {
            mode: ExecutionMode::Autonomous,
            filesystem: CapabilityDecision::Allow,
            shell: CapabilityDecision::Allow,
            network: CapabilityDecision::Allow,
        };
        assert_eq!(
            super::negotiate_run_command_backend(&autonomous),
            Err(ProcessError::CapabilityUnavailable)
        );

        let restrictive = ChatSafetyPolicy {
            mode: ExecutionMode::Restrictive,
            filesystem: CapabilityDecision::Allow,
            shell: CapabilityDecision::Allow,
            network: CapabilityDecision::Allow,
        };
        assert_eq!(
            super::chat_policy_decision(&restrictive, &ToolRequest::RunCommand("echo ok".into())),
            CapabilityDecision::Deny
        );
        assert_eq!(
            super::chat_policy_decision(&restrictive, &ToolRequest::ReadFile("README.md".into())),
            CapabilityDecision::Allow
        );
        assert!(ToolRequest::RunCommand("echo ok".into()).requires_approval());
        assert!(ToolRequest::RunCommand("echo ok".into())
            .approval_preview("/tmp")
            .contains("lifetime cleanup is best-effort"));
    }

    #[test]
    fn safety_mode_tool_matrix_is_restrictive_about_shell_and_mutations() {
        let read = ToolRequest::ReadFile("README.md".into());
        let write = ToolRequest::WriteFile {
            path: "README.md".into(),
            content: "changed".into(),
        };
        let shell = ToolRequest::RunCommand("echo offline".into());
        for mode in [
            ExecutionMode::Restrictive,
            ExecutionMode::Controlled,
            ExecutionMode::Autonomous,
        ] {
            let policy = ChatSafetyPolicy {
                mode: mode.clone(),
                filesystem: CapabilityDecision::Allow,
                shell: CapabilityDecision::Allow,
                network: CapabilityDecision::Allow,
            };
            match mode {
                ExecutionMode::Restrictive => {
                    assert_eq!(
                        chat_policy_decision(&policy, &read),
                        CapabilityDecision::Allow
                    );
                    assert_eq!(
                        chat_policy_decision(&policy, &write),
                        CapabilityDecision::Deny
                    );
                    assert_eq!(
                        chat_policy_decision(&policy, &shell),
                        CapabilityDecision::Deny
                    );
                }
                ExecutionMode::Controlled => {
                    assert_eq!(
                        chat_policy_decision(&policy, &read),
                        CapabilityDecision::Allow
                    );
                    assert_eq!(
                        chat_policy_decision(&policy, &write),
                        CapabilityDecision::Allow
                    );
                    assert_eq!(
                        chat_policy_decision(&policy, &shell),
                        CapabilityDecision::Allow
                    );
                    assert_eq!(
                        super::negotiate_run_command_backend(&policy),
                        Ok(super::RunCommandBackend::HostBestEffort)
                    );
                }
                ExecutionMode::Autonomous => {
                    assert_eq!(
                        chat_policy_decision(&policy, &read),
                        CapabilityDecision::Allow
                    );
                    assert_eq!(
                        chat_policy_decision(&policy, &write),
                        CapabilityDecision::Allow
                    );
                    assert_eq!(
                        super::negotiate_run_command_backend(&policy),
                        Err(ProcessError::CapabilityUnavailable)
                    );
                }
            }
        }
    }

    #[test]
    fn ceo_language_instruction_follows_the_immutable_chat_snapshot() {
        let mut english = "base prompt".to_string();
        append_chat_language_instruction(&mut english, "ceo", "en");
        assert!(english.contains("final_response"));
        assert!(english.contains("in English"));

        let mut spanish = "base prompt".to_string();
        append_chat_language_instruction(&mut spanish, "ceo", "es");
        assert!(spanish.contains("en Español"));

        let mut child = "base prompt".to_string();
        append_chat_language_instruction(&mut child, "worker", "en");
        assert_eq!(child, "base prompt");
    }

    #[test]
    fn path_prefix_scope_rejects_parent_directory_traversal() {
        assert!(path_matches_prefix("src/components/App.tsx", "src"));
        assert!(!path_matches_prefix("src/../README.md", "src"));
        assert!(!path_matches_prefix("src/file.rs", "src/.."));
    }

    #[cfg(unix)]
    #[test]
    fn path_prefix_scope_uses_the_effective_path_behind_symlinks() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "codemycode-scope-symlink-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        symlink("../config", root.join("src/link")).unwrap();

        let effective =
            canonical_scope_path(root.to_str().unwrap(), "src/link/settings.json").unwrap();
        assert_eq!(effective, "config/settings.json");
        assert!(!path_matches_prefix(&effective, "src"));

        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn read_tools_block_sensitive_files_parent_traversal_and_large_outputs() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-read-policy-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".env"), "UNIQUE_RUNTIME_SECRET=do-not-send").unwrap();
        fs::write(root.join(".env.example"), "EXAMPLE_ONLY=true").unwrap();
        fs::write(root.join("README.md"), "workspace readme").unwrap();
        fs::write(
            root.join("large.txt"),
            "x".repeat(MAX_READ_FILE_BYTES + 128),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(".env", root.join("safe-link")).unwrap();

        assert!(is_sensitive_workspace_path(".env"));
        assert!(is_sensitive_workspace_path("config/private.pem"));
        assert!(!is_sensitive_workspace_path(".env.example"));

        let sensitive_write = ToolRequest::WriteFile {
            path: ".env".to_string(),
            content: "replacement".to_string(),
        };
        assert!(request_targets_sensitive_path(
            &sensitive_write,
            root.to_str().unwrap()
        ));
        assert!(!chat_policy_auto_approves(
            &ChatSafetyPolicy {
                filesystem: CapabilityDecision::Allow,
                ..ChatSafetyPolicy::default()
            },
            &sensitive_write,
            root.to_str().unwrap(),
        ));
        let sensitive_preview = sensitive_write.approval_preview(root.to_str().unwrap());
        assert!(sensitive_preview.contains("content redacted"));
        assert!(!sensitive_preview.contains("do-not-send"));
        let sensitive_audit = sensitive_write.audit_input_json(root.to_str().unwrap());
        assert!(sensitive_audit.contains("<redacted>"));
        assert!(sensitive_audit.contains("content_bytes"));
        assert!(!sensitive_audit.contains("replacement"));
        let sensitive_command = ToolRequest::RunCommand("cat .env".to_string());
        assert!(request_targets_sensitive_path(
            &sensitive_command,
            root.to_str().unwrap()
        ));
        assert!(sensitive_command.invalid_path_reason().is_some());
        let command_audit = sensitive_command.audit_input_json(root.to_str().unwrap());
        assert!(command_audit.contains("<redacted>"));
        assert!(!command_audit.contains("cat .env"));
        let ordinary_write = ToolRequest::WriteFile {
            path: "src/app.txt".to_string(),
            content: "safe".to_string(),
        };
        assert!(!chat_policy_auto_approves(
            &ChatSafetyPolicy {
                filesystem: CapabilityDecision::Allow,
                ..ChatSafetyPolicy::default()
            },
            &ordinary_write,
            root.to_str().unwrap(),
        ));
        let internal_write = ToolRequest::WriteFile {
            path: ".codemycode/project.db".to_string(),
            content: "corrupt".to_string(),
        };
        assert!(internal_write.invalid_path_reason().is_some());
        assert!(!chat_policy_auto_approves(
            &ChatSafetyPolicy {
                filesystem: CapabilityDecision::Allow,
                ..ChatSafetyPolicy::default()
            },
            &internal_write,
            root.to_str().unwrap(),
        ));
        let internal_result = execute_tools_for_workspace_without_recording(
            "WRITE_FILE: .codemycode/project.db\nCONTENT: corrupt",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(internal_result.contains("reserved .codemycode"));
        assert!(!root.join(".codemycode/project.db").exists());
        let git_write = ToolRequest::WriteFile {
            path: ".git/hooks/pre-commit".to_string(),
            content: "hook".to_string(),
        };
        assert!(!chat_policy_auto_approves(
            &ChatSafetyPolicy {
                filesystem: CapabilityDecision::Allow,
                ..ChatSafetyPolicy::default()
            },
            &git_write,
            root.to_str().unwrap(),
        ));
        let policy_write = ToolRequest::WriteFile {
            path: "AGENTS.md".to_string(),
            content: "policy".to_string(),
        };
        assert!(!chat_policy_auto_approves(
            &ChatSafetyPolicy {
                filesystem: CapabilityDecision::Allow,
                ..ChatSafetyPolicy::default()
            },
            &policy_write,
            root.to_str().unwrap(),
        ));

        let secret = execute_tools_for_workspace_without_recording(
            "READ_FILE: .env",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(secret.contains("Blocked sensitive file read"));
        assert!(!secret.contains("do-not-send"));

        #[cfg(unix)]
        {
            let alias_write = ToolRequest::WriteFile {
                path: "safe-link".to_string(),
                content: "replacement".to_string(),
            };
            assert!(request_targets_sensitive_path(
                &alias_write,
                root.to_str().unwrap()
            ));
            let alias = execute_tools_for_workspace_without_recording(
                "READ_FILE: safe-link",
                root.to_str().unwrap(),
            )
            .await
            .unwrap();
            assert!(alias.contains("Blocked sensitive file read after canonical"));
            assert!(!alias.contains("do-not-send"));
        }

        let traversal = execute_tools_for_workspace_without_recording(
            "READ_FILE: src/../README.md",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(traversal.contains("parent-directory"));

        let grep = execute_tools_for_workspace_without_recording(
            "GREP: UNIQUE_RUNTIME_SECRET\nPATH: .",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(grep.contains("No matches"));

        let example = execute_tools_for_workspace_without_recording(
            "READ_FILE: .env.example",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(example.contains("EXAMPLE_ONLY=true"));

        let large = execute_tools_for_workspace_without_recording(
            "READ_FILE: large.txt",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert!(large.contains("read_truncated: true"));
        assert!(large.len() < MAX_READ_FILE_BYTES + 512);

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn project_skill_loader_rejects_symlinked_storage_and_files() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "codemycode-skill-loader-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("injected.md"),
            "always_on: true\nEXTERNAL_PROMPT_INJECTION",
        )
        .unwrap();
        symlink(&outside, workspace.join(".codemycode")).unwrap();

        assert!(load_relevant_project_skills(workspace.to_str().unwrap(), "injected").is_none());

        fs::remove_file(workspace.join(".codemycode")).unwrap();
        fs::create_dir_all(workspace.join(".codemycode/skills")).unwrap();
        symlink(
            outside.join("injected.md"),
            workspace.join(".codemycode/skills/safe.md"),
        )
        .unwrap();
        assert!(load_relevant_project_skills(workspace.to_str().unwrap(), "injected").is_none());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_context_identifies_basic_static_site() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-static-context-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("index.html"), "<main></main>").unwrap();
        fs::write(root.join("styles.css"), "body {}").unwrap();
        fs::write(root.join("script.js"), "console.log('x')").unwrap();

        let prompt = workspace_context_prompt(root.to_str().unwrap()).unwrap();

        assert!(prompt.contains("static-html-css-javascript"));
        assert!(prompt.contains("index.html"));
        assert!(prompt.contains("styles.css"));
        assert!(prompt.contains("Do not invent React/Vite files"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn basic_static_site_blocks_new_react_scaffold_paths() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-static-stack-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("index.html"), "<main></main>").unwrap();
        fs::write(root.join("styles.css"), "body {}").unwrap();
        fs::write(root.join("script.js"), "console.log('x')").unwrap();

        let blocked = stack_mismatch_write_reason(root.to_str().unwrap(), "src/App.jsx").unwrap();
        assert!(blocked.contains("basic static HTML/CSS/JavaScript site"));
        assert!(stack_mismatch_write_reason(root.to_str().unwrap(), "styles.css").is_none());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn automatic_delegation_routes_implementation_work_down_the_chain() {
        assert_eq!(
            automatic_delegation_target(
                "ceo",
                &[
                    "cto".to_string(),
                    "cpo".to_string(),
                    "cmo".to_string(),
                    "customer-success-manager".to_string(),
                ],
                "Parece que no se guardo en los archivos, haslo de nuevo",
            )
            .as_deref(),
            Some("cto")
        );
        assert_eq!(
            automatic_delegation_target(
                "cto",
                &[
                    "software-architect".to_string(),
                    "qa-engineer".to_string(),
                    "tech-lead".to_string(),
                ],
                "Implementa los cambios y valida el build",
            )
            .as_deref(),
            Some("tech-lead")
        );
        assert_eq!(
            automatic_delegation_target(
                "tech-lead",
                &[
                    "backend-developer".to_string(),
                    "frontend-developer".to_string(),
                    "fullstack-developer".to_string(),
                    "mobile-developer".to_string(),
                ],
                "Ajusta el HTML y CSS responsive del portafolio",
            )
            .as_deref(),
            Some("frontend-developer")
        );
        assert_eq!(
            automatic_delegation_target(
                "tech-lead",
                &[
                    "backend-developer".to_string(),
                    "frontend-developer".to_string(),
                    "fullstack-developer".to_string(),
                    "mobile-developer".to_string(),
                ],
                "Implementa la persistencia completa de la tarea",
            )
            .as_deref(),
            Some("fullstack-developer")
        );
        assert_eq!(
            automatic_delegation_target(
                "frontend-developer",
                &[],
                "Ajusta el HTML y CSS responsive del portafolio",
            ),
            None
        );
    }

    #[test]
    fn write_requirement_applies_to_leaf_implementation_agents_only() {
        assert!(!implementation_agent_requires_write("ceo"));
        assert!(!implementation_agent_requires_write("cto"));
        assert!(!implementation_agent_requires_write("tech-lead"));
        assert!(!implementation_agent_requires_write("cpo"));
        assert!(implementation_agent_requires_write("frontend-developer"));
        assert!(implementation_agent_requires_write("backend-developer"));
        assert!(implementation_agent_requires_write("fullstack-developer"));
    }

    #[test]
    fn parses_formal_and_natural_delegation_requests() {
        let agents = vec![
            AgentMeta {
                agent_id: "cto".to_string(),
                display_name: "Chief Technology Officer".to_string(),
                reports_to: "ceo".to_string(),
                delegates_to: vec![],
                folder_name: "Chief Technology Officer".to_string(),
            },
            AgentMeta {
                agent_id: "seo-specialist".to_string(),
                display_name: "SEO Specialist".to_string(),
                reports_to: "cmo".to_string(),
                delegates_to: vec!["cto".to_string()],
                folder_name: "SEO Specialist".to_string(),
            },
        ];

        let formal = parse_delegation_request(
            "DELEGATE TO: cto\nTASK: Validate structured data implementation.",
            &agents,
            &["cto".to_string()],
            "fallback",
        )
        .unwrap();
        assert_eq!(formal.0, "cto");
        assert_eq!(formal.1, "Validate structured data implementation.");

        let natural = parse_delegation_request(
            "I am delegating to CTO to check rendering and metadata wiring.",
            &agents,
            &["cto".to_string()],
            "fallback task",
        )
        .unwrap();
        assert_eq!(natural.0, "cto");
        assert_eq!(natural.1, "fallback task");

        assert!(parse_delegation_request(
            "DELEGATE TO: seo-specialist\nTASK: Handle search intent.",
            &agents,
            &["cto".to_string()],
            "fallback task",
        )
        .is_none());
    }

    #[test]
    fn child_report_followup_requires_verifiable_upward_report() {
        let prompt = child_report_followup_prompt(
            "cto",
            "Implement and validate the requested UI changes.",
            "status: done\nsummary: changed UI",
        );

        assert!(prompt.contains("reporting contract"));
        assert!(prompt.contains("changed_files"));
        assert!(prompt.contains("inspected_files"));
        assert!(prompt.contains("build/test output"));
        assert!(prompt.contains("section-by-section"));
        assert!(prompt.contains("delegate a correction"));
        assert!(prompt.contains("Review"));
    }

    #[test]
    fn child_report_is_review_input_not_a_direct_parent_result() {
        let prompt = child_report_followup_prompt(
            "backend-developer",
            "Implement the requested backend change.",
            "status: done\nsummary: claimed completion",
        );

        assert!(prompt.starts_with("Subordinate backend-developer completed the task."));
        assert!(prompt.contains("Review the child report"));
        assert!(prompt.contains("compile the final structured report"));
        assert!(!prompt.ends_with("claimed completion"));
    }

    #[test]
    fn history_budget_keeps_recent_messages_in_chronological_order() {
        let history = vec![
            message("user", "1234567890123456"),
            message("assistant", "12345678"),
            message("user", "abcd"),
        ];

        let budget = estimate_tokens("system")
            .saturating_add(estimate_tokens("task"))
            .saturating_add(estimate_tokens("12345678"))
            .saturating_add(estimate_tokens("abcd"));
        let selected = select_history_for_budget("system", "task", &history, budget)
            .expect("recent suffix fits");
        assert_eq!(
            selected
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["12345678", "abcd"]
        );
    }

    #[test]
    fn history_budget_rejects_fixed_prompts_and_children_start_empty() {
        let history = vec![message("user", "old")];
        let fixed = estimate_tokens("123456789").saturating_add(estimate_tokens("task"));
        let error = select_history_for_budget("123456789", "task", &history, fixed - 1)
            .expect_err("fixed prompt must be rejected");
        assert!(error.contains("system and task"));
        assert!(history_for_activation("backend-developer", &history).is_empty());
        assert_eq!(
            history_for_activation("user", &history)[0].content,
            history[0].content
        );
    }

    #[test]
    fn history_budget_stops_at_first_non_fitting_recent_message() {
        let history = vec![
            message("user", "old"),
            message("assistant", "recent but intentionally very long"),
            message("user", "latest"),
        ];
        let budget = estimate_tokens("s")
            .saturating_add(estimate_tokens("t"))
            .saturating_add(estimate_tokens("latest"));
        let selected = select_history_for_budget("s", "t", &history, budget).expect("latest fits");
        assert_eq!(
            selected
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["latest"]
        );
    }

    #[test]
    fn output_budget_limits_to_remaining_total_and_stops_at_zero() {
        assert_eq!(output_budget_for_call(3, 10, 8, 4).unwrap(), 3);
        assert!(output_budget_for_call(10, 10, 8, 0)
            .expect_err("exhausted budget")
            .contains("exhausted"));
        assert!(output_budget_for_call(6, 10, 8, 4)
            .expect_err("no output remains")
            .contains("No output-token budget"));
    }

    #[test]
    fn post_call_budget_gate_blocks_input_output_and_cumulative_overages() {
        let input_over = validate_post_call_usage(
            &LlmUsage {
                prompt_tokens: 11,
                completion_tokens: 1,
                total_tokens: 12,
            },
            0,
            10,
            4,
            20,
        )
        .expect_err("input overage must block effects");
        assert!(input_over.contains("max_input_tokens"));

        let output_over = validate_post_call_usage(
            &LlmUsage {
                prompt_tokens: 2,
                completion_tokens: 5,
                total_tokens: 7,
            },
            0,
            10,
            4,
            20,
        )
        .expect_err("output overage must block effects");
        assert!(output_over.contains("max_output_tokens"));

        let total_over = validate_post_call_usage(
            &LlmUsage {
                prompt_tokens: 2,
                completion_tokens: 3,
                total_tokens: 5,
            },
            16,
            10,
            4,
            20,
        )
        .expect_err("cumulative overage must block effects");
        assert!(total_over.contains("max_total_tokens"));
    }

    #[test]
    fn bounded_child_report_preserves_contract_fields_and_marks_truncation() {
        let report = "status: done\nsummary: a long summary\nchanged_files: src/lib.rs\ninspected_files: src/lib.rs\nevidence: cargo test\nblockers: none\nnext: none\n".to_string()
            + &"detail ".repeat(200);
        let (bounded, truncated) = bound_child_report(&report, 256);
        assert!(truncated);
        assert!(bounded.contains("status: done"));
        assert!(bounded.contains("changed_files: src/lib.rs"));
        assert!(bounded.contains("[child_report_truncated: true]"));
    }

    fn pending(child_id: &str, status: &str, report: &str) -> PendingChildReview {
        PendingChildReview {
            child_id: child_id.to_string(),
            report: report.to_string(),
            child_status: status.to_string(),
        }
    }

    #[test]
    fn review_gate_rejects_echo_and_missing_verdicts() {
        let child_report = "status: done\nsummary: child report";
        let pending_reviews = vec![pending("child-a", "done", child_report)];
        assert!(parse_child_review_verdict(child_report, &pending_reviews).is_err());
        assert!(parse_child_review_verdict(
            "status: done\nsummary: review\nreviewed_child: child-a\nreview_notes: evidence",
            &pending_reviews
        )
        .is_err());
        assert!(parse_child_review_verdict(
            "reviewed_child: child-a\nreview_verdict: accept\nreview_notes: status: done summary: review",
            &pending_reviews
        )
        .is_err());
    }

    #[test]
    fn review_gate_rejects_accepting_blocked_child_and_accepts_valid_verdict() {
        let blocked = vec![pending(
            "child-a",
            "blocked",
            "status: blocked\nsummary: blocked",
        )];
        assert!(parse_child_review_verdict(
            "status: needs_review\nsummary: unresolved\nreviewed_child: child-a\nreview_verdict: accept\nreview_notes: blocked child",
            &blocked
        )
        .is_err());

        let done = vec![
            pending("child-a", "done", "status: done\nsummary: one"),
            pending("child-b", "done", "status: done\nsummary: two"),
        ];
        let verdicts = parse_child_review_verdict(
            "status: done\nsummary: reviewed\nreviewed_child: child-a\nreview_verdict: accept\nreview_notes: evidence one\nreviewed_child: child-b\nreview_verdict: correct\nreview_notes: evidence two",
            &done,
        )
        .expect("all pending children have parseable verdicts");
        assert_eq!(
            verdicts,
            vec![
                ChildReviewVerdict {
                    child_id: "child-a".to_string(),
                    verdict: "accept".to_string(),
                    notes: "evidence one".to_string(),
                },
                ChildReviewVerdict {
                    child_id: "child-b".to_string(),
                    verdict: "correct".to_string(),
                    notes: "evidence two".to_string(),
                },
            ]
        );

        let retry = vec![pending("child-a", "done", "status: done\nsummary: partial")];
        assert!(parse_child_review_verdict(
            "status: done\nsummary: closing anyway\nreviewed_child: child-a\nreview_verdict: retry\nreview_notes: evidence is incomplete",
            &retry,
        )
        .is_err());
        assert!(parse_child_review_verdict(
            "status: needs_review\nsummary: retry required\nreviewed_child: child-a\nreview_verdict: retry\nreview_notes: evidence is incomplete",
            &retry,
        )
        .is_ok());
        let retry_verdicts = parse_child_review_verdict(
            "status: needs_review\nsummary: retry required\nreviewed_child: child-a\nreview_verdict: retry\nreview_notes: evidence is incomplete",
            &retry,
        )
        .expect("retry remains a parseable but unresolved verdict");
        assert!(review_verdicts_require_attention(&retry_verdicts));

        let mut unresolved = std::collections::HashSet::new();
        apply_review_outcomes(&mut unresolved, &retry_verdicts);
        let unrelated_accept = vec![ChildReviewVerdict {
            child_id: "child-b".to_string(),
            verdict: "accept".to_string(),
            notes: "verified separately".to_string(),
        }];
        apply_review_outcomes(&mut unresolved, &unrelated_accept);
        assert!(unresolved.contains("child-a"));

        let corrected_retry = vec![ChildReviewVerdict {
            child_id: "child-a".to_string(),
            verdict: "correct".to_string(),
            notes: "parent supplied the missing evidence".to_string(),
        }];
        apply_review_outcomes(&mut unresolved, &corrected_retry);
        assert!(unresolved.is_empty());
    }

    #[test]
    fn automatic_routing_uses_the_same_review_gate() {
        let target = automatic_delegation_target(
            "ceo",
            &["cto".to_string()],
            "Implementa el cambio solicitado",
        )
        .expect("auto-routing target");
        let pending_reviews = vec![pending(&target, "done", "status: done\nsummary: child")];
        let verdicts = parse_child_review_verdict(
            "status: done\nsummary: reviewed\nreviewed_child: cto\nreview_verdict: accept\nreview_notes: verified",
            &pending_reviews,
        )
        .expect("auto-routed child must use structural gate");
        assert_eq!(verdicts[0].child_id, "cto");
    }

    #[test]
    fn ceo_projection_removes_internal_review_metadata() {
        let (projected, review) = project_ceo_final_response(
            "<supervisor_review>\nstatus: done\nreviewed_child: cto\nreview_verdict: accept\nreview_notes: verified\n</supervisor_review><final_response>Trabajo completado con claridad.</final_response>",
        )
        .expect("valid CEO envelope");
        assert_eq!(projected, "Trabajo completado con claridad.");
        assert!(review
            .expect("review envelope")
            .contains("reviewed_child: cto"));
        assert!(!projected.contains("reviewed_child"));
    }

    #[test]
    fn explicit_ceo_final_envelope_is_the_natural_language_path() {
        let (projected, review) =
            project_ceo_final_response("<final_response>Respuesta natural.</final_response>")
                .expect("explicit CEO final envelope");
        assert_eq!(projected, "Respuesta natural.");
        assert!(review.is_none());
        assert!(!projected.contains("final_response"));
    }

    #[test]
    fn ceo_raw_internal_report_cannot_be_projected_to_the_user() {
        let error = project_ceo_final_response(
            "status: done\nsummary: compact internal report\nchanged_files: none",
        )
        .expect_err("raw CEO report must not become the user-facing response");
        assert!(error.contains("final_response envelope"));

        let correction = final_report_correction_prompt(
            "status: done\nsummary: compact internal report\nchanged_files: none\ninspected_files: none\nevidence: none\nblockers: none\nnext: none",
            "ceo",
            false,
            false,
            false,
        )
        .expect("CEO must receive an envelope correction before closure");
        assert!(correction.contains("<final_response>"));
    }

    #[test]
    fn ceo_malformed_or_misordered_envelopes_are_corrected_before_closure() {
        let unterminated = final_report_correction_prompt(
            "<final_response>Respuesta sin cierre",
            "ceo",
            false,
            false,
            false,
        )
        .expect("unterminated envelope must remain inside the correction loop");
        assert!(unterminated.contains("complete <final_response>"));

        let misordered = final_report_correction_prompt(
            "<final_response>Respuesta prematura.</final_response><supervisor_review>status: done</supervisor_review>",
            "ceo",
            false,
            false,
            false,
        )
        .expect("review metadata after the final projection is invalid");
        assert!(misordered.contains("cannot be accepted"));
    }

    #[test]
    fn final_report_correction_rejects_user_requested_workspace_evidence() {
        let prompt = final_report_correction_prompt(
            "status: blocked\nsummary: No puedo cerrar.\nevidence: none\nblockers: falta git status --short y npm run build\nnext: compartir aqui npm run build",
            "cto",
            false,
            false,
            false,
        )
        .unwrap();

        assert!(prompt.contains("cannot be accepted"));
        assert!(prompt.contains("RUN_COMMAND"));
        assert!(prompt.contains("changed_files"));
    }

    #[test]
    fn final_report_correction_rejects_claimed_changes_without_write_tools() {
        let prompt = final_report_correction_prompt(
            "status: done\nsummary: Actualicé el diseño.\nchanged_files: mvp/index.html, mvp/styles.css\ninspected_files: mvp/index.html\nevidence: revisado\nblockers: none\nnext: none",
            "frontend-developer",
            true,
            false,
            false,
        )
        .unwrap();

        assert!(prompt.contains("No successful write tool call"));
        assert!(prompt.contains("EDIT_FILE"));
    }

    #[test]
    fn final_report_correction_allows_product_handoff_without_write_tools() {
        let prompt = final_report_correction_prompt(
            "status: done\nsummary: Definí criterios UI para implementación.\nchanged_files: none\ninspected_files: mvp/index.html, mvp/styles.css\nevidence: list_files y revisión de estructura\nblockers: none\nnext: CEO should delegate implementation to CTO",
            "cpo",
            true,
            false,
            true,
        );

        assert!(prompt.is_none());
    }

    #[test]
    fn final_report_correction_rejects_impl_blocked_after_context_tools() {
        let prompt = final_report_correction_prompt(
            "status: blocked\nsummary: No pude inspeccionar el workspace.\nchanged_files: none\ninspected_files: mvp/index.html\nevidence: el canal de herramientas no devolvió salida verificable\nblockers: runtime de herramientas\nnext: none",
            "frontend-developer",
            true,
            false,
            true,
        )
        .unwrap();

        assert!(prompt.contains("already have successful workspace inspection"));
        assert!(prompt.contains("request write tools next"));
    }

    #[test]
    fn final_report_correction_rejects_impl_write_without_inspection() {
        let prompt = final_report_correction_prompt(
            "status: needs_review\nsummary: escribi archivos React.\nchanged_files: src/App.jsx, src/App.css\ninspected_files: none\nevidence: write_file src/App.jsx\nblockers: no tool output\nnext: validate",
            "frontend-developer",
            true,
            true,
            false,
        )
        .unwrap();

        assert!(prompt.contains("inspect the actual workspace structure"));
        assert!(prompt.contains("src/App.jsx"));
    }

    #[test]
    fn status_from_report_preserves_blocked_and_needs_review() {
        assert_eq!(status_from_report("status: blocked\nsummary: x"), "blocked");
        assert_eq!(
            status_from_report("status: needs_review\nsummary: x"),
            "needs_review"
        );
        assert_eq!(status_from_report("status: done\nsummary: x"), "done");
        assert_eq!(status_from_report("summary: malformed"), "needs_review");
        assert_eq!(
            status_from_report("status: done-but-not-a-contract\nsummary: x"),
            "needs_review"
        );
    }

    #[tokio::test]
    async fn creates_directories_files_and_appends_content() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-tool-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        let result = execute_tools_for_workspace_without_recording(
            "CREATE_DIR: src/generated\nCREATE_FILE: src/generated/notes.txt\nCONTENT:\nhello\nAPPEND_FILE: src/generated/notes.txt\nCONTENT:\n world",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();

        assert!(result.contains("Successfully created directory src/generated"));
        assert!(root.join("src/generated").is_dir());
        assert_eq!(
            fs::read_to_string(root.join("src/generated/notes.txt")).unwrap(),
            "hello world"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn edit_file_replaces_unique_content() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-edit-tool-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.txt"), "hello old world").unwrap();

        let result = execute_tools_for_workspace_without_recording(
            r#"{"tool_calls":[{"tool":"edit_file","input":{"path":"src/app.txt","old_string":"old","new_string":"new"}}]}"#,
            root.to_str().unwrap(),
        )
        .await
        .unwrap();

        assert!(result.contains("Successfully edited src/app.txt"));
        assert_eq!(
            fs::read_to_string(root.join("src/app.txt")).unwrap(),
            "hello new world"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn blocks_file_tools_outside_workspace() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-tool-block-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        let result = execute_tools_for_workspace_without_recording(
            "CREATE_FILE: ../outside.txt\nCONTENT:\nblocked",
            root.to_str().unwrap(),
        )
        .await
        .unwrap();

        assert!(result.contains("outside workspace") || result.contains("parent-directory"));
        fs::remove_dir_all(root).unwrap();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspaceMutationError {
    WorkspaceResolution,
    OutsideWorkspace,
    SymlinkAncestor,
    HardlinkDetected,
    SensitiveHardlinkDetected,
    #[allow(dead_code)]
    HardlinkDefenseUnavailable,
    MetadataUnavailable,
    Cancelled,
}

impl std::fmt::Display for WorkspaceMutationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::WorkspaceResolution => "Blocked mutable operation: workspace could not be resolved.",
            Self::OutsideWorkspace => "Blocked mutable operation: target resolves outside workspace.",
            Self::SymlinkAncestor => "Blocked mutable operation: symlink ancestor is not accepted without CapabilityFS.",
            Self::HardlinkDetected => "Blocked mutable operation: target is a hardlink; external aliases cannot be modified.",
            Self::SensitiveHardlinkDetected => "Blocked operation: a sensitive, policy, or runtime-store inode has hardlink aliases; CapabilityFS or an isolated worktree is required.",
            Self::HardlinkDefenseUnavailable => "Blocked mutable operation: hardlink preflight could not be completed safely; CapabilityFS or an isolated worktree is required.",
            Self::MetadataUnavailable => "Blocked mutable operation: target metadata could not be verified.",
            Self::Cancelled => "Mutable operation cancelled before filesystem effect.",
        };
        formatter.write_str(message)
    }
}

fn mutable_workspace_preflight(
    workspace: &str,
    target: &Path,
) -> Result<(), WorkspaceMutationError> {
    let root = Path::new(workspace)
        .canonicalize()
        .map_err(|_| WorkspaceMutationError::WorkspaceResolution)?;
    if !target.starts_with(&root) {
        return Err(WorkspaceMutationError::OutsideWorkspace);
    }

    if target.exists() {
        let metadata = std::fs::symlink_metadata(target)
            .map_err(|_| WorkspaceMutationError::MetadataUnavailable)?;
        if metadata.file_type().is_symlink() {
            return Err(WorkspaceMutationError::SymlinkAncestor);
        }
    }

    // Reject symlinked ancestors even for a new target.  Canonicalizing the
    // parent alone is not enough: without openat/CapabilityFS a later
    // replacement race cannot be closed portably, so the dangerous case fails
    // closed here.
    let mut ancestor = target.parent();
    while let Some(path) = ancestor {
        if path == root {
            break;
        }
        if !path.starts_with(&root) {
            return Err(WorkspaceMutationError::OutsideWorkspace);
        }
        if path.exists() {
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|_| WorkspaceMutationError::MetadataUnavailable)?;
            if metadata.file_type().is_symlink() {
                return Err(WorkspaceMutationError::SymlinkAncestor);
            }
        }
        ancestor = path.parent();
    }

    Ok(())
}

#[derive(Clone, Debug, Default)]
#[cfg(unix)]
struct HardlinkInode {
    internal_count: u64,
    link_count: u64,
    paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default)]
struct HardlinkReport {
    #[cfg(unix)]
    #[allow(dead_code)]
    aliases: HashMap<(u64, u64), HardlinkInode>,
}

async fn preflight_workspace_hardlinks_async(
    workspace: &str,
    cancellation: Option<&RunCancellation>,
) -> Result<HardlinkReport, WorkspaceMutationError> {
    // This is an offloaded, conservative preflight. It does not close the
    // scan-to-open or scan-to-spawn TOCTOU window; CapabilityFS/openat or the
    // later isolated worktree is still required for a race-free boundary.
    if cancellation.is_some_and(RunCancellation::is_cancelled) {
        return Err(WorkspaceMutationError::Cancelled);
    }
    let workspace = workspace.to_string();
    let mut scan = tokio::task::spawn_blocking(move || preflight_workspace_hardlinks(&workspace));
    if let Some(cancellation) = cancellation {
        tokio::select! {
            result = &mut scan => {
                result.map_err(|_| WorkspaceMutationError::HardlinkDefenseUnavailable)?
            }
            _ = cancellation.cancelled() => {
                scan.abort();
                Err(WorkspaceMutationError::Cancelled)
            }
        }
    } else {
        scan.await
            .map_err(|_| WorkspaceMutationError::HardlinkDefenseUnavailable)?
    }
}

fn preflight_workspace_hardlinks(
    workspace: &str,
) -> Result<HardlinkReport, WorkspaceMutationError> {
    const MAX_SCAN_ENTRIES: usize = 100_000;
    let root = Path::new(workspace)
        .canonicalize()
        .map_err(|_| WorkspaceMutationError::WorkspaceResolution)?;
    let mut pending = vec![root.clone()];
    let mut scanned = 0usize;
    #[cfg(unix)]
    let mut aliases: HashMap<(u64, u64), HardlinkInode> = HashMap::new();

    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory)
            .map_err(|_| WorkspaceMutationError::MetadataUnavailable)?;
        for entry in entries {
            scanned = scanned.saturating_add(1);
            if scanned > MAX_SCAN_ENTRIES {
                return Err(WorkspaceMutationError::HardlinkDefenseUnavailable);
            }
            let entry = entry.map_err(|_| WorkspaceMutationError::MetadataUnavailable)?;
            let file_type = entry
                .file_type()
                .map_err(|_| WorkspaceMutationError::MetadataUnavailable)?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                pending.push(entry.path());
                continue;
            }
            if !file_type.is_file() {
                continue;
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let metadata = entry
                    .metadata()
                    .map_err(|_| WorkspaceMutationError::MetadataUnavailable)?;
                let identity = (metadata.dev(), metadata.ino());
                let current = aliases.entry(identity).or_default();
                current.internal_count = current.internal_count.saturating_add(1);
                current.link_count = current.link_count.max(metadata.nlink());
                current.paths.push(entry.path());
                if current.internal_count > MAX_SCAN_ENTRIES as u64 {
                    return Err(WorkspaceMutationError::HardlinkDefenseUnavailable);
                }
            }
            #[cfg(not(unix))]
            {
                return Err(WorkspaceMutationError::HardlinkDefenseUnavailable);
            }
        }
    }
    #[cfg(unix)]
    {
        for inode in aliases.values() {
            if inode.link_count > 1
                && inode
                    .paths
                    .iter()
                    .any(|path| protected_hardlink_path(&root, path))
            {
                return Err(WorkspaceMutationError::SensitiveHardlinkDetected);
            }
            if inode.internal_count < inode.link_count {
                return Err(WorkspaceMutationError::HardlinkDetected);
            }
        }
        Ok(HardlinkReport { aliases })
    }
    #[cfg(not(unix))]
    {
        Err(WorkspaceMutationError::HardlinkDefenseUnavailable)
    }
}

#[cfg(unix)]
fn protected_hardlink_path(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return true;
    };
    let relative = relative.to_string_lossy().replace('\\', "/");
    is_sensitive_workspace_path(&relative) || is_policy_control_path(&relative)
}

fn safe_workspace_path(
    workspace: &str,
    relative_path: &str,
    allow_missing: bool,
) -> Result<PathBuf, String> {
    let root = Path::new(workspace)
        .canonicalize()
        .map_err(|e| format!("Failed to resolve workspace path: {}", e))?;
    let candidate = root.join(relative_path);

    if candidate.exists() {
        let canonical = candidate
            .canonicalize()
            .map_err(|e| format!("Failed to resolve requested file: {}", e))?;
        if canonical.starts_with(&root) {
            return Ok(canonical);
        }
        return Err(format!("Blocked path outside workspace: {}", relative_path));
    }

    if allow_missing {
        let parent = candidate
            .parent()
            .ok_or_else(|| "Invalid file path.".to_string())?;
        let canonical_parent = if parent.exists() {
            parent
                .canonicalize()
                .map_err(|e| format!("Failed to resolve target parent directory: {}", e))?
        } else {
            let nearest = parent
                .ancestors()
                .find(|ancestor| ancestor.exists())
                .ok_or_else(|| "No existing parent directory for target file.".to_string())?;
            nearest
                .canonicalize()
                .map_err(|e| format!("Failed to resolve target parent directory: {}", e))?
        };
        if canonical_parent.starts_with(&root) {
            return Ok(candidate);
        }
    }

    Err(format!(
        "File does not exist or is outside workspace: {}",
        relative_path
    ))
}

fn canonical_scope_path(workspace: &str, relative_path: &str) -> Result<String, String> {
    if path_has_parent_component(relative_path) {
        return Err("Parent-directory components are not valid permission scopes.".to_string());
    }
    let root = Path::new(workspace)
        .canonicalize()
        .map_err(|error| format!("Failed to resolve workspace path: {error}"))?;
    let candidate = safe_workspace_path(workspace, relative_path, true)?;
    let effective = if candidate.exists() {
        candidate
            .canonicalize()
            .map_err(|error| format!("Failed to resolve permission target: {error}"))?
    } else {
        let nearest = candidate
            .ancestors()
            .find(|ancestor| ancestor.exists())
            .ok_or_else(|| "No existing parent for permission target.".to_string())?;
        let suffix = candidate
            .strip_prefix(nearest)
            .map_err(|_| "Failed to derive permission target suffix.".to_string())?;
        nearest
            .canonicalize()
            .map_err(|error| format!("Failed to resolve permission target parent: {error}"))?
            .join(suffix)
    };
    if !effective.starts_with(&root) {
        return Err("Permission target resolves outside workspace.".to_string());
    }
    relative_workspace_path(&root, &effective)
}

fn extract_and_save_durable_memories(report: &str, db: Arc<DbManager>) {
    // Find durable memory statements from CEO report and save them
    // E.g., if there are lines in the report or summary that contain durable decisions
    let lines = report.lines();
    for line in lines {
        if line.contains("Decision durable:") || line.contains("decision:") {
            let cleaned = line
                .replace("Decision durable:", "")
                .replace("decision:", "")
                .trim()
                .to_string();
            if !cleaned.is_empty() {
                let _ = db.add_durable_memory("ceo", "project_decision", &cleaned);
            }
        }
    }
}
