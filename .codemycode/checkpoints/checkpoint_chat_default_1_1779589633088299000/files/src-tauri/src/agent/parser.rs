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
    use super::find_agents_dir;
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

pub fn compile_prompt(config: &AgentConfig, workspace_path: &str, caveman_mode: bool) -> String {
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

    prompt.push_str("  <delegation>\n");
    if !config.meta.delegates_to.is_empty() {
        prompt.push_str("    You can delegate only to these subordinate agents:\n");
        for dep in &config.meta.delegates_to {
            prompt.push_str(&format!("    - {}\n", dep));
        }
        prompt.push_str("    Delegation output format:\n");
        prompt.push_str("    DELEGATE TO: <subordinate_id>\n");
        prompt
            .push_str("    TASK: <clear task details, goals, constraints, and relevant context>\n");
    } else {
        prompt
            .push_str("    This agent has no subordinates. Complete the assigned work directly.\n");
    }
    prompt.push_str("  </delegation>\n\n");

    prompt.push_str("  <tool_protocol>\n");
    prompt.push_str("    Prefer structured tool requests. Legacy directives are still accepted for compatibility:\n");
    prompt.push_str("    READ_FILE: relative/path\n");
    prompt.push_str("    WRITE_FILE: relative/path\n");
    prompt.push_str("    CONTENT: file contents\n");
    prompt.push_str("    RUN_COMMAND: command\n");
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
