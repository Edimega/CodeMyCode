use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{oneshot, Notify};
use tokio::time::{timeout, Duration};

use crate::agent::parser::{compile_prompt, load_agent_config, AgentMeta};
use crate::db::ChatMessage;
use crate::db::DbManager;
use crate::llm::{call_llm, LlmConfig, LlmUsage};
use crate::AppState;
use serde_json::Value;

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
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EngineEvent {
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
    pub tool_call_id: i64,
    pub chat_id: String,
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
    pub chat_id: String,
    pub turn_id: i64,
    pub workspace_path: String,
    pub agents_dir: PathBuf,
    pub llm_config: LlmConfig,
    pub db: Arc<DbManager>,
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
        self.notify.notified().await;
    }
}

impl ExecutionContext {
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
        }

        // Fire event to Tauri UI
        let active_agents: Vec<AgentState> = states.values().cloned().collect();
        let event = EngineEvent {
            chat_id: self.chat_id.clone(),
            active_agents,
            current_log: format!("Agent '{}': {} - {}", agent_id, status, last_action),
            token_metrics: None,
            pending_tool_approval: None,
        };
        let _ = self.app_handle.emit("agent-engine-event", event);
    }

    pub fn emit_token_usage(&self, agent_id: &str, usage: &LlmUsage) {
        let (estimated_saved_tokens, savings_percent) =
            estimate_caveman_savings(usage.completion_tokens, self.caveman_mode);

        let active_agents: Vec<AgentState> = self
            .agent_states
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();

        let event = EngineEvent {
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
                caveman_mode: self.caveman_mode,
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
    let skills_dir = Path::new(workspace).join(".codemycode").join("skills");
    if !skills_dir.exists() || !skills_dir.is_dir() {
        return None;
    }

    let query_tokens = task_input
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .map(str::trim)
        .filter(|token| token.len() >= 3)
        .map(|token| token.to_lowercase())
        .collect::<Vec<_>>();

    let mut loaded = Vec::new();
    let read_dir = std::fs::read_dir(skills_dir).ok()?;
    for entry in read_dir.flatten() {
        if loaded.len() >= 5 {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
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
        loaded.push(format!(
            "<skill name=\"{}\">\n{}\n</skill>",
            xml_escape(name),
            content.trim()
        ));
    }

    if loaded.is_empty() {
        None
    } else {
        Some(loaded.join("\n\n"))
    }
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

fn child_report_followup_prompt(
    target_agent_id: &str,
    delegated_task: &str,
    child_report: &str,
) -> String {
    format!(
        "Subordinate {target_agent_id} completed the task.\n\
Task assigned: {delegated_task}\n\
Report output:\n{child_report}\n\n\
Review the child report against the reporting contract before closing upward.\n\
If the report lacks changed_files, inspected_files, evidence, build/test output, blockers, or requested section-by-section details, delegate a correction or run the missing verification yourself.\n\
If the report is sufficient, either delegate the next required lower-level task or compile the final structured report with status, summary, changed_files, inspected_files, evidence, blockers, and next."
    )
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
- Do not report blocked because tool output is missing if read/list tools returned content.\n\
- Report changed_files, inspected_files, evidence, blockers, and next."
        ),
        _ => task.to_string(),
    }
}

fn report_status_is_done(response: &str) -> bool {
    status_from_report(response) == "done"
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
    let closes_implementation_without_write = implementation_agent_requires_write(agent_id)
        && task_requires_changes
        && report_status_is_done(response)
        && !write_tools_used;
    let blocks_after_context_tools = implementation_agent_requires_write(agent_id)
        && task_requires_changes
        && context_tools_used
        && !write_tools_used
        && report_blocks_on_missing_tool_output(response);

    if asks_user_for_workspace_evidence
        || (uses_structured_report && !missing_fields.is_empty())
        || claims_unexecuted_changes
        || closes_implementation_without_write
        || blocks_after_context_tools
    {
        return Some(format!(
            "Your previous response cannot be accepted as a final report.\n\
Previous response:\n{response}\n\n\
Correction required:\n\
- Do not ask the user to provide workspace evidence you can obtain with tools.\n\
- If you need git status, changed files, diffs, tests, or build output, request the appropriate READ_FILE, LIST_FILES, GREP, or RUN_COMMAND tool call now.\n\
- If you are responsible for implementation and the task requires file changes, request CREATE_FILE, WRITE_FILE, APPEND_FILE, EDIT_FILE, or CREATE_DIR tool calls before reporting done. No successful write tool call has been recorded for this turn yet.\n\
- You already have successful workspace inspection output available in this turn. Do not report blocked because tool output is missing; use the inspected paths and request write tools next.\n\
- If your role is product, UX, UI, documentation, marketing, or analysis and you are not implementing files, report changed_files: none and set next to the implementation handoff needed.\n\
- Return a complete final report only after verification.\n\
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
            if status.starts_with("blocked") {
                return "blocked";
            }
            if status.starts_with("needs_review") || status.starts_with("needs review") {
                return "needs_review";
            }
            if status.starts_with("done") {
                return "done";
            }
        }
    }
    "done"
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub async fn run_agent_task(
    context: Arc<ExecutionContext>,
    agent_id: String,
    task_input: String,
    activated_by: String,
) -> Result<String, String> {
    context.ensure_not_cancelled(&agent_id)?;

    // 1. Increment activation counter and set state to thinking
    context.update_agent_status_with_parent(
        &agent_id,
        "thinking",
        &format!("Received task from {}", activated_by),
        true,
        Some(&activated_by),
    );

    // Save activation start in SQLite
    let activation_id = context
        .db
        .add_activation_for_turn(
            &context.chat_id,
            Some(context.turn_id),
            &agent_id,
            &activated_by,
            &task_input,
            "running",
        )
        .unwrap_or(0);

    // 2. Load agent configuration files
    let meta = context
        .agents_meta
        .iter()
        .find(|m| m.agent_id == agent_id)
        .ok_or_else(|| format!("Agent metadata not found for ID: {}", agent_id))?;

    let config = load_agent_config(&context.agents_dir, meta.clone())
        .map_err(|e| format!("Failed to load config for agent {}: {}", agent_id, e))?;

    if let Some(target_agent_id) =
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

        let child_res = Box::pin(run_agent_task(
            Arc::clone(&context),
            target_agent_id.clone(),
            delegated_task,
            agent_id.clone(),
        ))
        .await?;

        let final_status = status_from_report(&child_res);
        if activation_id > 0 {
            let _ = context
                .db
                .update_activation_response(activation_id, &child_res, final_status);
        }
        context.update_agent_status(
            &agent_id,
            final_status,
            if final_status == "done" {
                "Finished delegated implementation"
            } else {
                "Delegated implementation returned unresolved status"
            },
            false,
        );
        return Ok(child_res);
    }

    // 3. Compile prompt
    let mut system_prompt = compile_prompt(&config, &context.workspace_path, context.caveman_mode);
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

    let mut user_prompt = format!("{}{}", memory_str, task_input);

    // 5. Call LLM
    let mut turn = 0;
    let max_turns = 10; // Prevent infinite loops while allowing verification/correction passes.
    let mut final_response = String::new();

    while turn < max_turns {
        turn += 1;
        context.ensure_not_cancelled(&agent_id)?;

        let llm_config = context.llm_config.clone();
        let llm_response = tokio::select! {
            result = call_llm(
            &system_prompt,
            &user_prompt,
            context.history.clone(),
            &llm_config,
            ) => result?,
            _ = context.cancellation.cancelled() => {
                context.update_agent_status(&agent_id, "blocked", "Stopped by user", false);
                return Err("Execution stopped by user.".to_string());
            }
        };
        context.emit_token_usage(&agent_id, &llm_response.usage);
        let llm_res = llm_response.content;
        context.ensure_not_cancelled(&agent_id)?;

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

            let child_res = Box::pin(run_agent_task(
                Arc::clone(&context),
                target_agent_id.clone(),
                delegated_task.clone(),
                agent_id.clone(),
            ))
            .await?;
            context.ensure_not_cancelled(&agent_id)?;

            context.update_agent_status(
                &agent_id,
                "thinking",
                &format!("Resumed. Received response from {}", target_agent_id),
                false,
            );

            user_prompt =
                child_report_followup_prompt(&target_agent_id, &delegated_task, &child_res);
            continue;
        }

        // Check for tool execution directives.
        let requested_tools = parse_tool_requests(&llm_res);
        if !requested_tools.is_empty() {
            let write_tools_used = context
                .db
                .turn_has_write_tool_call(context.turn_id)
                .unwrap_or(false);
            let context_tools_used = context
                .db
                .turn_agent_has_context_tool_call(context.turn_id, &agent_id)
                .unwrap_or(false);
            if implementation_agent_requires_write(&agent_id)
                && task_requests_workspace_changes(&task_input)
                && context_tools_used
                && !write_tools_used
                && !requested_tools.iter().any(ToolRequest::is_write_tool)
            {
                user_prompt = "You already inspected the workspace successfully in this turn. The task requires file changes, and no successful write tool call has been recorded yet.\nNext response must be only a structured JSON tool request using edit_file, write_file, append_file, create_file, or create_dir. Do not call READ_FILE, LIST_FILES, GREP, GLOB, or RUN_COMMAND again until after a write tool succeeds.".to_string();
                continue;
            }

            let Some(tool_res) =
                execute_tools_if_requested(&llm_res, Arc::clone(&context), &agent_id).await
            else {
                continue;
            };
            context.ensure_not_cancelled(&agent_id)?;
            let write_tools_used = context
                .db
                .turn_has_write_tool_call(context.turn_id)
                .unwrap_or(false);
            let context_tools_used = context
                .db
                .turn_agent_has_context_tool_call(context.turn_id, &agent_id)
                .unwrap_or(false);
            if implementation_agent_requires_write(&agent_id)
                && task_requests_workspace_changes(&task_input)
                && context_tools_used
                && !write_tools_used
            {
                user_prompt = format!(
                    "Tool execution completed.\nResult:\n{}\n\nThe workspace inspection above is usable. The assigned task requires file changes and no successful write tool call has been recorded yet.\nNext response must be a structured JSON tool request using edit_file, write_file, append_file, create_file, or create_dir. Do not report blocked because tool output is missing. If you truly cannot write, report a specific external blocker that is not solved by more READ_FILE or LIST_FILES calls.",
                    tool_res
                );
            } else {
                user_prompt = format!(
                    "Tool execution completed.\nResult:\n{}\n\nReview this result and continue.",
                    tool_res
                );
            }
            continue;
        }

        // If no delegation or tool call, it's a final answer/report
        let write_tools_used = context
            .db
            .turn_has_write_tool_call(context.turn_id)
            .unwrap_or(false);
        let context_tools_used = context
            .db
            .turn_agent_has_context_tool_call(context.turn_id, &agent_id)
            .unwrap_or(false);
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
        return Err(format!(
            "Agent {} reached the turn limit without producing an acceptable final report.",
            agent_id
        ));
    }

    let final_status = status_from_report(&final_response);

    // Save final status in DB
    if activation_id > 0 {
        let _ = context
            .db
            .update_activation_response(activation_id, &final_response, final_status);
    }

    // Mark agent status as completed
    context.update_agent_status(
        &agent_id,
        final_status,
        if final_status == "done" {
            "Finished execution"
        } else {
            "Finished with unresolved report status"
        },
        false,
    );

    // Save durable memories if CEO reports done
    if agent_id == "ceo" && final_response.contains("status: done") {
        extract_and_save_durable_memories(&final_response, Arc::clone(&context.db));
    }

    Ok(final_response)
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

    fn target_path(&self) -> Option<&str> {
        match self {
            ToolRequest::CreateDir(path)
            | ToolRequest::CreateFile { path, .. }
            | ToolRequest::WriteFile { path, .. }
            | ToolRequest::AppendFile { path, .. }
            | ToolRequest::EditFile { path, .. } => Some(path),
            _ => None,
        }
    }

    fn approval_preview(&self, workspace: &str) -> String {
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
                format!("Run shell command in workspace:\n{}", command)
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

fn parent_path_pattern(path: &str) -> String {
    let normalized = normalize_tool_path(path);
    normalized
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default()
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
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
) -> (String, String, String) {
    let input = request.input_json();
    if requested_scope == "path_prefix" {
        if let Some(path) = request.target_path() {
            let pattern = parent_path_pattern(path);
            return (
                "path_prefix".to_string(),
                pattern.clone(),
                format!("scope:path_prefix:{}", pattern),
            );
        }
    }
    ("exact".to_string(), String::new(), input)
}

fn remembered_permission_decision(
    context: &ExecutionContext,
    request: &ToolRequest,
    tool_name: &str,
    input: &str,
) -> Option<String> {
    if let Ok(Some(decision)) = context.db.exact_tool_permission_decision(tool_name, input) {
        return Some(decision);
    }

    let path = request.target_path()?;
    let rules = context.db.scoped_tool_permission_rules(tool_name).ok()?;
    rules.into_iter().find_map(|rule| {
        if rule.scope == "path_prefix" && path_matches_prefix(path, &rule.pattern) {
            Some(rule.decision)
        } else {
            None
        }
    })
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

    let (sender, receiver) = oneshot::channel::<ToolApprovalDecision>();
    {
        let app_state = context.app_handle.state::<AppState>();
        app_state
            .pending_tool_approvals
            .lock()
            .unwrap()
            .insert(tool_call_id, sender);
    }

    let active_agents: Vec<AgentState> = context
        .agent_states
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();

    let request = ToolApprovalRequest {
        tool_call_id,
        chat_id: context.chat_id.clone(),
        agent_id: agent_id.to_string(),
        tool_name: tool_name.to_string(),
        input: input.to_string(),
        risk: tool_risk_label(tool_name),
        preview,
    };
    let event = EngineEvent {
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

    if decision.is_err() {
        let app_state = context.app_handle.state::<AppState>();
        app_state
            .pending_tool_approvals
            .lock()
            .unwrap()
            .remove(&tool_call_id);
    }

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

async fn execute_tools_if_requested(
    text: &str,
    context: Arc<ExecutionContext>,
    agent_id: &str,
) -> Option<String> {
    let requests = parse_tool_requests(text);
    if requests.is_empty() {
        return None;
    }

    let mut results = Vec::new();
    for request in requests {
        let tool_name = request.tool_name();
        let input = request.input_json();
        let tool_call_id = context
            .db
            .add_tool_call(
                &context.chat_id,
                Some(context.turn_id),
                agent_id,
                tool_name,
                &input,
                "running",
            )
            .unwrap_or(0);
        context.update_agent_status(agent_id, "thinking", &format!("Using {}", tool_name), false);

        if request.requires_approval() {
            match remembered_permission_decision(&context, &request, tool_name, &input) {
                Some(decision) if decision == "allow" => {
                    context.update_agent_status(
                        agent_id,
                        "thinking",
                        &format!("Using remembered approval for {}", tool_name),
                        false,
                    );
                }
                Some(decision) if decision == "deny" => {
                    let result = format!(
                        "Denied by saved permission rule before executing {}.",
                        tool_name
                    );
                    if tool_call_id > 0 {
                        let _ = context
                            .db
                            .update_tool_call_output(tool_call_id, &result, "denied");
                    }
                    results.push(format!("{}: {}", tool_name, result));
                    continue;
                }
                _ => {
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
                            if decision.remember {
                                let (scope, pattern, rule_input) =
                                    permission_rule_for_request(&request, &decision.scope);
                                let _ = context.db.add_tool_permission_rule(
                                    tool_name,
                                    &rule_input,
                                    &scope,
                                    &pattern,
                                    "allow",
                                );
                            }
                        }
                        Ok(decision) => {
                            if decision.remember {
                                let (scope, pattern, rule_input) =
                                    permission_rule_for_request(&request, &decision.scope);
                                let _ = context.db.add_tool_permission_rule(
                                    tool_name,
                                    &rule_input,
                                    &scope,
                                    &pattern,
                                    "deny",
                                );
                            }
                            let result =
                                format!("Rejected by user before executing {}.", tool_name);
                            if tool_call_id > 0 {
                                let _ = context.db.update_tool_call_output(
                                    tool_call_id,
                                    &result,
                                    "rejected",
                                );
                            }
                            results.push(format!("{}: {}", tool_name, result));
                            continue;
                        }
                        Err(err) => {
                            let result = format!("Approval failed for {}: {}", tool_name, err);
                            if tool_call_id > 0 {
                                let _ = context.db.update_tool_call_output(
                                    tool_call_id,
                                    &result,
                                    "blocked",
                                );
                            }
                            results.push(format!("{}: {}", tool_name, result));
                            continue;
                        }
                    }
                }
            }
        }

        let result = execute_tool_request(request, &context.workspace_path).await;
        if let Some(result) = result {
            let status = if result.starts_with("Failed")
                || result.starts_with("Blocked")
                || result.starts_with("Cannot")
                || result.contains("outside workspace")
                || result.contains("missing")
            {
                "blocked"
            } else {
                "done"
            };

            if tool_call_id > 0 {
                let _ = context
                    .db
                    .update_tool_call_output(tool_call_id, &result, status);
            }
            results.push(format!("{}: {}", tool_name, result));
        }
    }

    if results.is_empty() {
        None
    } else {
        Some(results.join("\n\n"))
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
        if let Some(result) = execute_tool_request(request, workspace).await {
            results.push(result);
        }
    }

    if results.is_empty() {
        None
    } else {
        Some(results.join("\n\n"))
    }
}

async fn execute_tool_request(request: ToolRequest, workspace: &str) -> Option<String> {
    match request {
        ToolRequest::ReadFile(path_str) => {
            if path_str.trim().is_empty() {
                return Some("READ_FILE is missing a path.".to_string());
            }
            let path = match safe_workspace_path(workspace, &path_str, false) {
                Ok(path) => path,
                Err(e) => return Some(e),
            };

            match std::fs::read_to_string(&path) {
                Ok(content) => Some(format!("Successfully read file {}:\n{}", path_str, content)),
                Err(e) => Some(format!("Failed to read file {}: {}", path_str, e)),
            }
        }
        ToolRequest::ListFiles { path, max_depth } => {
            let rel_path = if path.trim().is_empty() {
                "."
            } else {
                path.trim()
            };
            let root = match safe_workspace_path(workspace, rel_path, false) {
                Ok(path) => path,
                Err(e) => return Some(e),
            };
            if !root.is_dir() {
                return Some(format!(
                    "LIST_FILES target is not a directory: {}",
                    rel_path
                ));
            }

            let workspace_root = match Path::new(workspace).canonicalize() {
                Ok(path) => path,
                Err(e) => return Some(format!("Failed to resolve workspace path: {}", e)),
            };
            let mut entries = Vec::new();
            if let Err(e) =
                collect_file_entries(&workspace_root, &root, 0, max_depth.min(8), &mut entries)
            {
                return Some(e);
            }
            Some(format!(
                "Listed {} entries under {}:\n{}",
                entries.len(),
                rel_path,
                entries.join("\n")
            ))
        }
        ToolRequest::Grep { pattern, path } => {
            if pattern.trim().is_empty() {
                return Some("GREP is missing a pattern.".to_string());
            }
            let rel_path = if path.trim().is_empty() {
                "."
            } else {
                path.trim()
            };
            let root = match safe_workspace_path(workspace, rel_path, false) {
                Ok(path) => path,
                Err(e) => return Some(e),
            };
            let workspace_root = match Path::new(workspace).canonicalize() {
                Ok(path) => path,
                Err(e) => return Some(format!("Failed to resolve workspace path: {}", e)),
            };
            let mut matches = Vec::new();
            if let Err(e) = grep_workspace(&workspace_root, &root, &pattern, &mut matches) {
                return Some(e);
            }
            if matches.is_empty() {
                Some(format!("No matches for '{}' under {}", pattern, rel_path))
            } else {
                let truncated = truncate_lines(matches, 200);
                Some(format!(
                    "Found matches for '{}' under {}:\n{}",
                    pattern,
                    rel_path,
                    truncated.join("\n")
                ))
            }
        }
        ToolRequest::Glob { pattern } => {
            if pattern.trim().is_empty() {
                return Some("GLOB is missing a pattern.".to_string());
            }
            let workspace_root = match Path::new(workspace).canonicalize() {
                Ok(path) => path,
                Err(e) => return Some(format!("Failed to resolve workspace path: {}", e)),
            };
            let mut matches = Vec::new();
            if let Err(e) = glob_workspace(&workspace_root, &pattern, &mut matches) {
                return Some(e);
            }
            if matches.is_empty() {
                Some(format!("No files matched pattern '{}'", pattern))
            } else {
                let truncated = truncate_lines(matches, 250);
                Some(format!(
                    "Files matched pattern '{}':\n{}",
                    pattern,
                    truncated.join("\n")
                ))
            }
        }
        ToolRequest::CreateDir(path_str) => {
            if path_str.trim().is_empty() {
                return Some("CREATE_DIR is missing a path.".to_string());
            }
            let path = match safe_workspace_path(workspace, &path_str, true) {
                Ok(path) => path,
                Err(e) => return Some(e),
            };
            if path.exists() && !path.is_dir() {
                return Some(format!(
                    "Cannot create directory {}; a file exists there.",
                    path_str
                ));
            }

            match std::fs::create_dir_all(&path) {
                Ok(_) => Some(format!("Successfully created directory {}", path_str)),
                Err(e) => Some(format!("Failed to create directory {}: {}", path_str, e)),
            }
        }
        ToolRequest::CreateFile { path, content } => {
            write_file_tool(workspace, &path, &content, false)
        }
        ToolRequest::WriteFile { path, content } => {
            write_file_tool(workspace, &path, &content, true)
        }
        ToolRequest::AppendFile { path, content } => {
            if path.trim().is_empty() {
                return Some("APPEND_FILE is missing a path.".to_string());
            }
            let file_path = match safe_workspace_path(workspace, &path, true) {
                Ok(file_path) => file_path,
                Err(e) => return Some(e),
            };
            if let Some(parent) = file_path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return Some(format!(
                        "Failed to create parent directory for {}: {}",
                        path, e
                    ));
                }
            }

            use std::io::Write;
            let mut file = match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file_path)
            {
                Ok(file) => file,
                Err(e) => return Some(format!("Failed to open file {} for append: {}", path, e)),
            };
            match file.write_all(content.as_bytes()) {
                Ok(_) => Some(format!("Successfully appended content to file {}", path)),
                Err(e) => Some(format!("Failed to append to file {}: {}", path, e)),
            }
        }
        ToolRequest::EditFile {
            path,
            old_string,
            new_string,
            replace_all,
        } => edit_file_tool(workspace, &path, &old_string, &new_string, replace_all),
        ToolRequest::RunCommand(cmd) => {
            if cmd.trim().is_empty() {
                return Some("RUN_COMMAND is missing a command.".to_string());
            }
            if let Some(reason) = blocked_command_reason(&cmd) {
                return Some(format!("Blocked command '{}': {}", cmd, reason));
            }
            let output = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .current_dir(workspace)
                .output()
                .await;

            match output {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                    Some(format!(
                        "Command output (status {}):\nStdout:\n{}\nStderr:\n{}",
                        out.status, stdout, stderr
                    ))
                }
                Err(e) => Some(format!("Failed to run command {}: {}", cmd, e)),
            }
        }
    }
}

fn write_file_tool(
    workspace: &str,
    path_str: &str,
    content: &str,
    overwrite: bool,
) -> Option<String> {
    if path_str.trim().is_empty() {
        let directive = if overwrite {
            "WRITE_FILE"
        } else {
            "CREATE_FILE"
        };
        return Some(format!("{} is missing a path.", directive));
    }
    let path = match safe_workspace_path(workspace, path_str, true) {
        Ok(path) => path,
        Err(e) => return Some(e),
    };
    if !overwrite && path.exists() {
        return Some(format!("File already exists: {}", path_str));
    }
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Some(format!(
                "Failed to create parent directory for {}: {}",
                path_str, e
            ));
        }
    }

    match std::fs::write(&path, content) {
        Ok(_) if overwrite => Some(format!("Successfully wrote content to file {}", path_str)),
        Ok(_) => Some(format!("Successfully created file {}", path_str)),
        Err(e) => Some(format!("Failed to write to file {}: {}", path_str, e)),
    }
}

fn edit_file_tool(
    workspace: &str,
    path_str: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Option<String> {
    if path_str.trim().is_empty() {
        return Some("EDIT_FILE is missing a path.".to_string());
    }
    if old_string.is_empty() {
        return Some("EDIT_FILE old_string cannot be empty.".to_string());
    }

    let path = match safe_workspace_path(workspace, path_str, false) {
        Ok(path) => path,
        Err(e) => return Some(e),
    };
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) => return Some(format!("Failed to read file {} for edit: {}", path_str, e)),
    };

    let occurrences = content.matches(old_string).count();
    if occurrences == 0 {
        return Some(format!(
            "EDIT_FILE old_string was not found in {}",
            path_str
        ));
    }
    if occurrences > 1 && !replace_all {
        return Some(format!(
            "EDIT_FILE old_string appears {} times in {}. Set replace_all true or provide a more specific old_string.",
            occurrences, path_str
        ));
    }

    let updated = if replace_all {
        content.replace(old_string, new_string)
    } else {
        content.replacen(old_string, new_string, 1)
    };

    match std::fs::write(&path, updated) {
        Ok(_) => Some(format!(
            "Successfully edited {} ({} replacement{}).",
            path_str,
            if replace_all { occurrences } else { 1 },
            if replace_all && occurrences != 1 {
                "s"
            } else {
                ""
            }
        )),
        Err(e) => Some(format!("Failed to edit file {}: {}", path_str, e)),
    }
}

fn should_skip_name(name: &str) -> bool {
    matches!(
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
        if should_skip_name(&name) {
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
        if should_skip_name(&name) {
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
    let metadata = std::fs::metadata(path)
        .map_err(|e| format!("Failed to read file metadata {}: {}", path.display(), e))?;
    if metadata.len() > 1_000_000 {
        return Ok(());
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let rel = relative_workspace_path(workspace_root, path)?;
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
        automatic_delegation_target, child_report_followup_prompt,
        execute_tools_for_workspace_without_recording, final_report_correction_prompt,
        implementation_agent_requires_write, parse_delegation_request, parse_tool_requests,
        status_from_report, AgentMeta, ToolRequest,
    };
    use std::fs;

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
    fn status_from_report_preserves_blocked_and_needs_review() {
        assert_eq!(status_from_report("status: blocked\nsummary: x"), "blocked");
        assert_eq!(
            status_from_report("status: needs_review\nsummary: x"),
            "needs_review"
        );
        assert_eq!(status_from_report("status: done\nsummary: x"), "done");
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

        assert!(result.contains("outside workspace"));
        fs::remove_dir_all(root).unwrap();
    }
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
