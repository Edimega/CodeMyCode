use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};

use crate::agent::parser::{compile_prompt, load_agent_config, AgentMeta};
use crate::db::ChatMessage;
use crate::db::DbManager;
use crate::llm::{call_llm, LlmConfig, LlmUsage};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentState {
    pub agent_id: String,
    pub display_name: String,
    pub status: String, // "idle", "thinking", "waiting_for_child", "done", "blocked"
    pub activation_count: u32,
    pub last_action: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EngineEvent {
    pub chat_id: String,
    pub active_agents: Vec<AgentState>,
    pub current_log: String,
    pub token_metrics: Option<TokenMetrics>,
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
    // Thread-safe map for agent states
    pub agent_states: Arc<Mutex<HashMap<String, AgentState>>>,
    pub agents_meta: Vec<AgentMeta>,
}

impl ExecutionContext {
    pub fn update_agent_status(
        &self,
        agent_id: &str,
        status: &str,
        last_action: &str,
        increment_activation: bool,
    ) {
        let mut states = self.agent_states.lock().unwrap();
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
            }
        });

        state.status = status.to_string();
        state.last_action = last_action.to_string();
        if increment_activation {
            state.activation_count += 1;
        }

        // Fire event to Tauri UI
        let active_agents: Vec<AgentState> = states.values().cloned().collect();
        let event = EngineEvent {
            chat_id: self.chat_id.clone(),
            active_agents,
            current_log: format!("Agent '{}': {} - {}", agent_id, status, last_action),
            token_metrics: None,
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

pub async fn run_agent_task(
    context: Arc<ExecutionContext>,
    agent_id: String,
    task_input: String,
    activated_by: String,
) -> Result<String, String> {
    // 1. Increment activation counter and set state to thinking
    context.update_agent_status(
        &agent_id,
        "thinking",
        &format!("Received task from {}", activated_by),
        true,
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

    // 3. Compile prompt
    let system_prompt = compile_prompt(&config, &context.workspace_path, context.caveman_mode);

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
    let max_turns = 5; // Prevent infinite loops
    let mut final_response = String::new();

    while turn < max_turns {
        turn += 1;

        let llm_response = call_llm(
            &system_prompt,
            &user_prompt,
            context.history.clone(),
            &context.llm_config,
        )
        .await?;
        context.emit_token_usage(&agent_id, &llm_response.usage);
        let llm_res = llm_response.content;

        // Check for delegation directive: "DELEGATE TO: <id>"
        if let Some(delegate_idx) = llm_res.find("DELEGATE TO:") {
            let rest = &llm_res[delegate_idx..];
            let lines: Vec<&str> = rest.lines().collect();
            if !lines.is_empty() {
                let target_agent_id = lines[0].replace("DELEGATE TO:", "").trim().to_lowercase();

                // Find task line
                let mut delegated_task = String::new();
                for line in lines.iter().skip(1) {
                    if line.starts_with("TASK:") {
                        delegated_task = line.replace("TASK:", "").trim().to_string();
                        break;
                    }
                }

                if !delegated_task.is_empty()
                    && context
                        .agents_meta
                        .iter()
                        .any(|m| m.agent_id == target_agent_id)
                {
                    // Update current agent status to waiting for child
                    context.update_agent_status(
                        &agent_id,
                        "waiting_for_child",
                        &format!("Delegated to {}", target_agent_id),
                        false,
                    );

                    // Block and await recursively (Síncrona/Bloqueante Cascade)
                    let child_res = Box::pin(run_agent_task(
                        Arc::clone(&context),
                        target_agent_id.clone(),
                        delegated_task.clone(),
                        agent_id.clone(),
                    ))
                    .await?;

                    // Reset current agent to thinking and feed back child response
                    context.update_agent_status(
                        &agent_id,
                        "thinking",
                        &format!("Resumed. Received response from {}", target_agent_id),
                        false,
                    );

                    user_prompt = format!(
                        "Subordinate {} completed the task.\nTask assigned: {}\nReport output:\n{}\n\nProceed with next step or compile final report.",
                        target_agent_id, delegated_task, child_res
                    );
                    continue;
                }
            }
        }

        // Check for tool execution directives (READ_FILE, WRITE_FILE, RUN_COMMAND)
        if let Some(tool_res) = execute_tools_if_requested(&llm_res, &context.workspace_path).await
        {
            user_prompt = format!(
                "Tool execution completed.\nResult:\n{}\n\nReview this result and continue.",
                tool_res
            );
            continue;
        }

        // If no delegation or tool call, it's a final answer/report
        final_response = llm_res;
        break;
    }

    // Save final status in DB
    if activation_id > 0 {
        let _ = context
            .db
            .update_activation_response(activation_id, &final_response, "done");
    }

    // Mark agent status as completed
    context.update_agent_status(&agent_id, "done", "Finished execution", false);

    // Save durable memories if CEO reports done
    if agent_id == "ceo" && final_response.contains("status: done") {
        extract_and_save_durable_memories(&final_response, Arc::clone(&context.db));
    }

    Ok(final_response)
}

async fn execute_tools_if_requested(text: &str, workspace: &str) -> Option<String> {
    // Basic file reading
    if let Some(read_idx) = text.find("READ_FILE:") {
        let line = text[read_idx..].lines().next().unwrap_or("");
        let path_str = line.replace("READ_FILE:", "").trim().to_string();
        let path = match safe_workspace_path(workspace, &path_str, false) {
            Ok(path) => path,
            Err(e) => return Some(e),
        };

        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(content) => {
                    return Some(format!("Successfully read file {}:\n{}", path_str, content))
                }
                Err(e) => return Some(format!("Failed to read file {}: {}", path_str, e)),
            }
        } else {
            return Some(format!("File does not exist: {}", path_str));
        }
    }

    // Basic file writing
    if let Some(write_idx) = text.find("WRITE_FILE:") {
        let line = text[write_idx..].lines().next().unwrap_or("");
        let path_str = line.replace("WRITE_FILE:", "").trim().to_string();

        // Content starts after content header
        let mut content = String::new();
        if let Some(content_idx) = text.find("CONTENT:") {
            content = text[content_idx + 8..].trim().to_string();
        }

        let path = match safe_workspace_path(workspace, &path_str, true) {
            Ok(path) => path,
            Err(e) => return Some(e),
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        match std::fs::write(&path, &content) {
            Ok(_) => return Some(format!("Successfully wrote content to file {}", path_str)),
            Err(e) => return Some(format!("Failed to write to file {}: {}", path_str, e)),
        }
    }

    // Basic shell command running in the selected workspace.
    if let Some(cmd_idx) = text.find("RUN_COMMAND:") {
        let line = text[cmd_idx..].lines().next().unwrap_or("");
        let cmd = line.replace("RUN_COMMAND:", "").trim().to_string();

        // Running actual command in workspace directory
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
                return Some(format!(
                    "Command output (status {}):\nStdout:\n{}\nStderr:\n{}",
                    out.status, stdout, stderr
                ));
            }
            Err(e) => return Some(format!("Failed to run command {}: {}", cmd, e)),
        }
    }

    None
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
