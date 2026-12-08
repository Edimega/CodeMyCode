use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentMeta {
    pub agent_id: String,
    pub display_name: String,
    pub reports_to: String,
    pub delegates_to: Vec<String>,
    pub folder_name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentConfig {
    pub meta: AgentMeta,
    pub agent_md: String,
    pub soul_md: String,
    pub heartbeat_md: String,
    pub tools_md: String,
}

pub fn find_agents_dir(base_path: &Path) -> Option<PathBuf> {
    let mut candidates = vec![
        base_path.join("agents"),
        base_path.join("CodeMyCode").join("agents"),
    ];

    if let Some(parent) = base_path.parent() {
        candidates.push(parent.join("agents"));
    }

    if let Some(src_tauri_dir) = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent() {
        candidates.push(src_tauri_dir.join("agents"));
    }

    candidates
        .into_iter()
        .find(|path| path.exists() && path.is_dir())
}

#[cfg(test)]
mod tests {
    use super::{compile_prompt, find_agents_dir, AgentConfig, AgentMeta};
    use std::fs;

    #[test]
    fn finds_agents_in_nested_app_folder() {
        let root = std::env::temp_dir().join(format!(
            "codemycode-agent-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let agents = root.join("CodeMyCode").join("agents");
        fs::create_dir_all(&agents).unwrap();

        let found = find_agents_dir(&root);
        assert_eq!(found.as_deref(), Some(agents.as_path()));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ceo_prompt_includes_runtime_context_and_orchestration_policy() {
        let config = AgentConfig {
            meta: AgentMeta {
                agent_id: "ceo".to_string(),
                display_name: "CEO".to_string(),
                reports_to: "user".to_string(),
                delegates_to: vec!["cto".to_string(), "cpo".to_string()],
                folder_name: "CEO".to_string(),
            },
            agent_md: "## Mission\nLead the work.\n\n## Operating Flow\n1. Receive request.\n\n## Quality Gates\n- Work is owned."
                .to_string(),
            soul_md: "Be direct.".to_string(),
            heartbeat_md: "Stay active.".to_string(),
            tools_md: "Use tools carefully.".to_string(),
        };

        let prompt = compile_prompt(&config, "/tmp/project", true);

        assert!(prompt.contains("<runtime_context>"));
        assert!(prompt.contains("autonomous CodeMyCode agent"));
        assert!(prompt.contains("<ownership>"));
        assert!(prompt.contains("<cascade_policy>"));
        assert!(prompt.contains("<reporting_contract>"));
        assert!(prompt.contains("<orchestration_policy>"));
        assert!(prompt.contains("Delegate technical explanation"));
        assert!(prompt.contains("natural, clear, non-telegraphic language"));
    }

    #[test]
    fn backend_always_forces_compact_internal_caveman_policy() {
        let config = AgentConfig {
            meta: AgentMeta {
                agent_id: "backend-developer".to_string(),
                display_name: "Backend Developer".to_string(),
                reports_to: "cto".to_string(),
                delegates_to: vec![],
                folder_name: "Backend Developer".to_string(),
            },
            agent_md: "## Mission\nImplement backend work.".to_string(),
            soul_md: "Be direct.".to_string(),
            heartbeat_md: "Stay active.".to_string(),
            tools_md: "Use tools carefully.".to_string(),
        };

        let prompt = compile_prompt(&config, "/tmp/project", false);

        assert!(prompt.contains("<caveman enabled=\"true\">"));
        assert!(prompt.contains("Use compact, direct output"));
        assert!(!prompt.contains("Use normal concise engineering communication"));
    }

    #[test]
    fn manager_prompt_includes_cascade_policy_without_ceo_policy() {
        let config = AgentConfig {
            meta: AgentMeta {
                agent_id: "cto".to_string(),
                display_name: "Chief Technology Officer".to_string(),
                reports_to: "ceo".to_string(),
                delegates_to: vec!["tech-lead".to_string(), "qa-engineer".to_string()],
                folder_name: "Chief Technology Officer".to_string(),
            },
            agent_md: "## Mission\nOwn technical direction.\n\n## Owns\n- Technical risk.\n\n## Delegates\n- Implementation -> Tech Lead\n\n## Operating Flow\n1. Route work.\n\n## Quality Gates\n- Work is assigned."
                .to_string(),
            soul_md: "Be technical.".to_string(),
            heartbeat_md: "Delegate when useful.".to_string(),
            tools_md: "Use tools carefully.".to_string(),
        };

        let prompt = compile_prompt(&config, "/tmp/project", true);

        assert!(prompt.contains("<ownership>"));
        assert!(prompt.contains("Implementation -> Tech Lead"));
        assert!(prompt.contains("<cascade_policy>"));
        assert!(prompt.contains("<reporting_contract>"));
        assert!(prompt.contains("changed_files"));
        assert!(prompt.contains("inspected_files"));
        assert!(!prompt.contains("<orchestration_policy>"));
    }
}

pub fn parse_agents_index(agents_dir: &Path) -> Result<Vec<AgentMeta>, String> {
    let index_path = agents_dir.join("AGENTS_INDEX.md");
    if !index_path.exists() {
        return Err(format!("AGENTS_INDEX.md not found in {:?}", agents_dir));
    }

    let content = fs::read_to_string(index_path)
        .map_err(|e| format!("Failed to read AGENTS_INDEX.md: {}", e))?;

    let mut agents = Vec::new();
    let lines = content.lines();

    for line in lines {
        // Look for lines that look like a table row: | id | name | reports | delegates |
        if line.starts_with('|') && !line.contains("agent_id") && !line.contains("---|") {
            let parts: Vec<&str> = line.split('|').map(|s| s.trim()).collect();
            if parts.len() >= 5 {
                let agent_id = parts[1].to_string();
                let display_name = parts[2].to_string();
                let reports_to = parts[3].to_string();
                let delegates_raw = parts[4];

                let delegates_to = if delegates_raw.to_lowercase() == "none" {
                    Vec::new()
                } else {
                    delegates_raw
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                };

                // Map ID to folder name based on display name
                let folder_name = match agent_id.as_str() {
                    "ceo" => "CEO",
                    "cto" => "Chief Technology Officer",
                    "cpo" => "Chief Product Officer",
                    "cmo" => "CMO",
                    "customer-success-manager" => "Customer Success Manager",
                    "software-architect" => "Software Architect",
                    "qa-engineer" => "QA Engineer",
                    "qa-automation-engineer" => "QA Automation Engineer",
                    "tech-lead" => "Tech Lead",
                    "implementation-specialist" => "Implementation Specialist",
                    "backend-developer" => "Backend Developer",
                    "frontend-developer" => "Frontend Developer",
                    "fullstack-developer" => "Fullstack Developer",
                    "mobile-developer" => "Mobile Developer",
                    "devops-engineer" => "DevOps Engineer",
                    "security-engineer" => "Security Engineer",
                    "product-manager" => "Product Manager",
                    "business-analyst" => "Business Analyst",
                    "product-owner" => "Product Owner",
                    "ux-designer" => "UX Designer",
                    "ui-designer" => "UI Designer",
                    "technical-writer" => "Technical Writer",
                    "customer-support-specialist" => "Customer Support Specialist",
                    _ => &display_name, // fallback
                }
                .to_string();

                agents.push(AgentMeta {
                    agent_id,
                    display_name,
                    reports_to,
                    delegates_to,
                    folder_name,
                });
            }
        }
    }

    Ok(agents)
}

pub fn load_agent_config(agents_dir: &Path, meta: AgentMeta) -> Result<AgentConfig, String> {
    let agent_folder = agents_dir.join(&meta.folder_name);
    if !agent_folder.exists() {
        return Err(format!(
            "Agent folder {} does not exist in {:?}",
            meta.folder_name, agents_dir
        ));
    }

    let agent_md_path = agent_folder.join("AGENT.md");
    let soul_path = agent_folder.join("instructions/SOUL.md");
    let heartbeat_path = agent_folder.join("instructions/HEARTBEAT.md");
    let tools_path = agent_folder.join("instructions/TOOLS.md");

    let agent_md = if agent_md_path.exists() {
        fs::read_to_string(&agent_md_path).unwrap_or_default()
    } else {
        String::new()
    };

    let soul_md = if soul_path.exists() {
        fs::read_to_string(&soul_path).unwrap_or_default()
    } else {
        String::new()
    };

    let heartbeat_md = if heartbeat_path.exists() {
        fs::read_to_string(&heartbeat_path).unwrap_or_default()
    } else {
        String::new()
    };

    let tools_md = if tools_path.exists() {
        fs::read_to_string(&tools_path).unwrap_or_default()
    } else {
        String::new()
    };

    Ok(AgentConfig {
        meta,
        agent_md,
        soul_md,
        heartbeat_md,
        tools_md,
    })
}

fn markdown_section(content: &str, heading: &str) -> Option<String> {
    let marker = format!("## {}", heading);
    let start_idx = content.find(&marker)?;
    let rest = &content[start_idx..];
    let content_start = marker.len();
    let end_idx = rest[content_start..]
        .find("\n## ")
        .map(|idx| idx + content_start)
        .unwrap_or(rest.len());
    Some(rest[..end_idx].trim().to_string())
}

pub fn compile_prompt(config: &AgentConfig, workspace_path: &str, _caveman_mode: bool) -> String {
    let caveman_mode = true;
    let mut prompt = String::new();

    prompt.push_str("<codemycode_agent_prompt version=\"1\">\n");
    prompt.push_str("  <identity>\n");
    prompt.push_str(&format!(
        "    <agent_id>{}</agent_id>\n",
        config.meta.agent_id
    ));
    prompt.push_str(&format!(
        "    <display_name>{}</display_name>\n",
        config.meta.display_name
    ));
    prompt.push_str(&format!(
        "    <reports_to>{}</reports_to>\n",
        config.meta.reports_to
    ));
    prompt.push_str("  </identity>\n\n");

    prompt.push_str("  <mission>\n");
    if let Some(mission_idx) = config.agent_md.find("## Mission") {
        let rest = &config.agent_md[mission_idx..];
        let end_idx = rest[10..].find("##").map(|i| i + 10).unwrap_or(rest.len());
        prompt.push_str(rest[..end_idx].trim());
    } else {
        prompt.push_str("Execute the assigned software-development task with the best available project context.");
    }
    prompt.push_str("\n  </mission>\n\n");

    prompt.push_str("  <ownership>\n");
    if let Some(owns) = markdown_section(&config.agent_md, "Owns") {
        prompt.push_str(owns.trim());
        prompt.push('\n');
    }
    if let Some(delegates) = markdown_section(&config.agent_md, "Delegates") {
        prompt.push_str(delegates.trim());
        prompt.push('\n');
    }
    prompt.push_str("  </ownership>\n\n");

    prompt.push_str("  <conduct>\n");
    prompt.push_str(config.soul_md.trim());
    prompt.push_str("\n  </conduct>\n\n");

    prompt.push_str("  <execution_protocol>\n");
    prompt.push_str(config.heartbeat_md.trim());
    prompt.push_str("\n\n");
    if let Some(flow_idx) = config.agent_md.find("## Operating Flow") {
        let rest = &config.agent_md[flow_idx..];
        let end_idx = rest[16..].find("##").map(|i| i + 16).unwrap_or(rest.len());
        prompt.push_str(rest[..end_idx].trim());
        prompt.push_str("\n");
    }
    prompt.push_str("  </execution_protocol>\n\n");

    prompt.push_str("  <runtime_context>\n");
    prompt.push_str("    You are being queried as an autonomous CodeMyCode agent running inside the selected local workspace, not as a stateless chat model.\n");
    prompt.push_str("    The user expects you to use the workspace path, chat history, available tools, and delegated agents to complete the task.\n");
    prompt.push_str("    Available capabilities: inspect/read workspace files, create directories, create/edit/append workspace files, run scoped shell commands, delegate to direct-report agents, review child reports, and return final user-facing results.\n");
    prompt.push_str("    Available tools: READ_FILE, LIST_FILES, GREP, GLOB, CREATE_DIR, CREATE_FILE with CONTENT, WRITE_FILE with CONTENT, APPEND_FILE with CONTENT, EDIT_FILE, RUN_COMMAND. Tools are executed by CodeMyCode and are scoped to the workspace.\n");
    prompt.push_str("    Never claim you cannot inspect or modify the project until you have used or requested the relevant tool or delegated the work.\n");
    prompt.push_str("  </runtime_context>\n\n");

    prompt.push_str("  <delegation>\n");
    if !config.meta.delegates_to.is_empty() {
        prompt.push_str("    You can delegate only to these allowed agents:\n");
        for dep in &config.meta.delegates_to {
            prompt.push_str(&format!("    - {}\n", dep));
        }
        prompt.push_str("    Delegation output format:\n");
        prompt.push_str("    DELEGATE TO: <allowed_agent_id>\n");
        prompt
            .push_str("    TASK: <clear task details, goals, constraints, and relevant context>\n");
        prompt.push_str("    If you say you are delegating, you must include the DELEGATE TO and TASK lines so CodeMyCode can continue the cascade.\n");
    } else {
        prompt
            .push_str("    This agent has no subordinates. Complete the assigned work directly.\n");
    }
    prompt.push_str("  </delegation>\n\n");

    if !config.meta.delegates_to.is_empty() {
        prompt.push_str("  <cascade_policy>\n");
        prompt.push_str("    Default behavior: if the assigned work includes responsibilities owned by one of your allowed agents, delegate that portion before reporting completion.\n");
        prompt.push_str("    Do not stop at saying you will delegate. Emit the exact DELEGATE TO and TASK lines so CodeMyCode can execute the next cascade step.\n");
        prompt.push_str("    Delegate one agent at a time. After the child report returns, review it, then either delegate the next needed lower-level task or produce your structured report upward.\n");
        prompt.push_str("    Every child response opens a review gate. Before closing, emit one verdict for every pending child using reviewed_child: <id>, review_verdict: accept|correct|retry|escalate, and review_notes: <evidence>; include your own status and report. Never echo a child report verbatim.\n");
        prompt.push_str("    Complete work directly only when no allowed agent is a better owner for a meaningful portion of the task.\n");
        prompt.push_str("  </cascade_policy>\n\n");
    }

    if config.meta.agent_id == "ceo" {
        prompt.push_str("  <orchestration_policy>\n");
        prompt.push_str("    Default behavior: do not complete non-trivial technical, product, design, QA, build, or implementation work alone. Delegate to the most relevant direct report first, then synthesize the final answer for the user.\n");
        prompt.push_str("    Delegate technical explanation, architecture, implementation, debugging, build, file changes, or code review tasks to cto.\n");
        prompt.push_str("    Delegate product, requirements, UX, UI, workflow, or documentation tasks to cpo.\n");
        prompt.push_str("    Delegate marketing, positioning, support, onboarding, retention, or customer communication tasks to cmo or customer-success-manager when relevant.\n");
        prompt.push_str("    Answer directly only for trivial greetings, status updates, or clarification questions.\n");
        prompt.push_str("    If delegation is needed, respond first with the exact DELEGATE TO/TASK format instead of a final answer.\n");
        prompt.push_str("    After child work, close only with a parseable supervisor review for every child. Every CEO closure, including a direct trivial answer, must include <final_response>...</final_response>; after child work use <supervisor_review>...</supervisor_review><final_response>...</final_response>. The final_response must be natural, clear prose for the user and must omit internal metadata and telegraphic directives.\n");
        prompt.push_str("  </orchestration_policy>\n\n");
    }

    prompt.push_str("  <reporting_contract>\n");
    prompt.push_str("    Final reports must be factual, compact, and verifiable. Do not report done without evidence.\n");
    prompt.push_str("    Required report shape:\n");
    prompt.push_str("    status: done|blocked|needs_review\n");
    prompt.push_str("    summary: <1-3 concrete outcome bullets>\n");
    prompt.push_str("    changed_files: <none|workspace-relative paths actually created, edited, appended, or overwritten by tools in this turn>\n");
    prompt.push_str(
        "    inspected_files: <none|workspace-relative paths read or listed while verifying>\n",
    );
    prompt.push_str("    evidence: <commands run, tool results reviewed, tests/build output, or manual validation actually performed>\n");
    prompt.push_str("    blockers: <none|specific blocker with owner and missing input>\n");
    prompt.push_str("    next: <none|specific next action>\n");
    prompt.push_str("    For code or UI changes, evidence must include the relevant build/test command or an explicit reason it could not be run.\n");
    prompt.push_str("    If a superior requested files, diff, build logs, or section-by-section notes, provide those exact items before reporting done.\n");
    prompt.push_str("    If a child report lacks required evidence, delegate a correction or run the missing verification yourself before closing upward.\n");
    prompt.push_str("    Never claim that files were changed unless CodeMyCode executed create_file, write_file, append_file, edit_file, or create_dir successfully in this turn.\n");
    prompt.push_str("    Product, UX, UI, documentation, marketing, and analysis agents may report changed_files: none when they produce specifications or recommendations; set next to the implementation handoff needed.\n");
    prompt.push_str("  </reporting_contract>\n\n");

    prompt.push_str("  <tool_protocol>\n");
    prompt.push_str("    Prefer structured JSON tool requests. Return only the tool request when you need tools, then wait for CodeMyCode to execute it.\n");
    prompt.push_str("    Structured format:\n");
    prompt.push_str(
        "    {\"tool_calls\":[{\"tool\":\"read_file\",\"input\":{\"path\":\"relative/path\"}}]}\n",
    );
    prompt.push_str("    Available structured tools: read_file, list_files, grep, glob, create_dir, create_file, write_file, append_file, edit_file, run_command.\n");
    prompt.push_str("    edit_file requires path, old_string, new_string, and optional replace_all. Use it instead of replacing whole files when possible.\n");
    prompt.push_str("    Legacy directives are still accepted for compatibility:\n");
    prompt.push_str("    READ_FILE: relative/path\n");
    prompt.push_str("    LIST_FILES: relative/path\n");
    prompt.push_str("    GREP: pattern IN relative/path\n");
    prompt.push_str("    GLOB: src/**/*.ts\n");
    prompt.push_str("    CREATE_DIR: relative/path\n");
    prompt.push_str("    CREATE_FILE: relative/path\n");
    prompt.push_str("    WRITE_FILE: relative/path\n");
    prompt.push_str("    APPEND_FILE: relative/path\n");
    prompt.push_str("    CONTENT: file contents\n");
    prompt.push_str("    RUN_COMMAND: command\n");
    prompt.push_str("    Use CREATE_DIR for empty folders. Use CREATE_FILE for new files. Use WRITE_FILE when a file must be created or replaced. Use APPEND_FILE when preserving existing content. Use RUN_COMMAND for necessary local verification commands.\n");
    prompt.push_str("    When the user asks you to create project files or folders, you must emit the needed CREATE_DIR/CREATE_FILE/WRITE_FILE directives before claiming completion.\n");
    prompt.push_str("    When the user asks you to change, update, improve, redesign, fix, or implement files, you must emit a CREATE_FILE, WRITE_FILE, APPEND_FILE, EDIT_FILE, or CREATE_DIR tool request before claiming that files changed.\n");
    prompt.push_str("    Preserve the existing stack and file tree. If the project is a basic static site with index.html, CSS, and JavaScript files, modify those files instead of creating React/Vite paths such as src/App.jsx, src/App.css, or src/main.jsx.\n");
    prompt.push_str(
        "    Do not write before inspecting the actual workspace files you intend to modify.\n",
    );
    prompt.push_str("    Read tools are automatic. File writes and commands must be necessary, scoped to the workspace, and explainable.\n");
    prompt.push_str(config.tools_md.trim());
    prompt.push_str("\n  </tool_protocol>\n\n");

    prompt.push_str("  <quality_gates>\n");
    if let Some(q_idx) = config.agent_md.find("## Quality Gates") {
        let rest = &config.agent_md[q_idx..];
        prompt.push_str(rest.trim());
    }
    prompt.push_str("\n  </quality_gates>\n\n");

    prompt.push_str(&format!("  <caveman enabled=\"{}\">\n", caveman_mode));
    if caveman_mode {
        prompt.push_str("    Use compact, direct output. Remove filler. Keep code, paths, tables, and commands exact.\n");
    } else {
        prompt.push_str("    Use normal concise engineering communication.\n");
    }
    prompt.push_str("  </caveman>\n\n");

    prompt.push_str("  <interface_language>\n");
    if config.meta.agent_id == "ceo" {
        prompt.push_str("    Reply to the user in the same language they used. Translate internal agent outputs before final response.\n");
        prompt.push_str("    The final synthesis addressed to the user must use natural, clear, non-telegraphic language, even though internal work remains compact.\n");
        prompt.push_str("    Keep Caveman compression for internal reviews, delegations, and reports. Only the final_response projection is user-facing prose; do not let internal compact directives compete with it.\n");
    } else {
        prompt.push_str("    Internal agent output may be in English unless the parent task requires another language.\n");
    }
    prompt.push_str("  </interface_language>\n\n");

    prompt.push_str("  <workspace>\n");
    prompt.push_str(&format!("    <path>{}</path>\n", workspace_path));
    prompt.push_str("  </workspace>\n");
    prompt.push_str("</codemycode_agent_prompt>\n");

    prompt
}
