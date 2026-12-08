fn insert_ceo_agent_tx(
    tx: &Transaction<'_>,
    request: &StartChatRunRequest,
    root_run_id: &RootRunId,
    ceo_agent_run_id: &AgentRunId,
    objective_revision: i64,
) -> SupervisorResult<()> {
    let (context_manifest, context_hash) = request.context_manifest.canonical()?;
    let budgets = serde_json::to_value(&request.budgets)
        .map_err(|_| SupervisorError::Validation("CEO budgets cannot be serialized".to_string()))?;
    let value = json_object([
        ("agent_run_id", Value::String(ceo_agent_run_id.to_string())),
        ("root_run_id", Value::String(root_run_id.to_string())),
        (
            "assignment_id",
            Value::String("assign_ceo_root".to_string()),
        ),
        ("attempt", Value::Number(1_i64.into())),
        (
            "objective_revision",
            Value::Number(objective_revision.into()),
        ),
        ("agent_id", Value::String("ceo".to_string())),
        ("task_summary", Value::String(request.objective.clone())),
        ("context_manifest", Value::String(context_manifest.clone())),
        (
            "route",
            serde_json::to_value(&request.route).map_err(|_| {
                SupervisorError::Validation("CEO route cannot be serialized".to_string())
            })?,
        ),
        ("budgets", budgets),
        (
            "budgets_unlimited",
            Value::Bool(request.budgets_unlimited),
        ),
    ]);
    let (_, request_hash) = hash_json(&value, MAX_INBOX_PAYLOAD_BYTES, "agent request")?;
    storage(tx.execute(
        "INSERT INTO agent_runs
         (agent_run_id, request_hash, root_run_id, assignment_id, parent_agent_run_id,
          supersedes_agent_run_id, agent_id, attempt, objective_revision, state_revision,
          task_summary, context_manifest_json, context_hash, execution_status, review_status,
          review_required_from_agent_run_id, connection_id, provider, model, route_source,
          max_input_tokens, max_output_tokens, max_total_tokens, max_steps, max_tool_calls,
          max_files, max_duration_ms, priority, worker_session_id, owner_heartbeat_ms)
         VALUES (?1, ?2, ?3, 'assign_ceo_root', NULL, NULL, 'ceo', 1, ?4, 0, ?5, ?6, ?7,
                 'queued', 'not_required', NULL, ?8, ?9, ?10, ?11,
                 ?12, ?13, ?14, ?15, ?16, ?17, ?18, 0, ?19, ?20)",
        params![
            ceo_agent_run_id.as_str(),
            request_hash,
            root_run_id.as_str(),
            objective_revision,
            request.objective,
            context_manifest,
            context_hash,
            request.route.connection_id,
            request.route.provider,
            request.route.model,
            request.route.route_source.as_str(),
            request.budgets.max_input_tokens,
            request.budgets.max_output_tokens,
            request.budgets.max_total_tokens,
            request.budgets.max_steps,
            request.budgets.max_tool_calls,
            request.budgets.max_files,
            request.budgets.max_duration_ms,
            request.worker_session_id.as_str(),
            now_millis()?,
        ],
    ))?;
    let payload = json_object([
        ("agent_run_id", Value::String(ceo_agent_run_id.to_string())),
        ("agent_id", Value::String("ceo".to_string())),
        (
            "status",
            Value::String(AgentExecutionStatus::Queued.as_str().to_string()),
        ),
    ]);
    insert_event_tx(
        tx,
        root_run_id,
        Some(ceo_agent_run_id),
        None,
        &format!("agent:{}:transition:0", ceo_agent_run_id),
        "agent_started",
        &payload,
    )?;
    insert_outbox_tx(
        tx,
        root_run_id,
        Some(ceo_agent_run_id),
        OutboxSignalKind::WorkAvailable,
        "ceo_queued",
        &format!("work:agent:{}", ceo_agent_run_id),
        &json_object([
            ("agent_run_id", Value::String(ceo_agent_run_id.to_string())),
            (
                "objective_revision",
                Value::Number(objective_revision.into()),
            ),
        ]),
    )?;
    Ok(())
}

fn insert_revision_ceo_tx(
    tx: &Transaction<'_>,
    root: &RunSummary,
    worker_session_id: &WorkerSessionId,
    manifest: &ContextManifest,
    budgets: &BudgetLimits,
    budgets_unlimited: bool,
) -> SupervisorResult<AgentRunId> {
    let ceo_agent_run_id = AgentRunId::generate().map_err(SupervisorError::from)?;
    let assignment_id = format!("assign_ceo_root_v{}", root.objective_revision);
    let (context_manifest, context_hash) = manifest.canonical()?;
    let route = serde_json::to_value(&root.route)
        .map_err(|_| SupervisorError::Validation("CEO route cannot be serialized".to_string()))?;
    let request_value = json_object([
        ("agent_run_id", Value::String(ceo_agent_run_id.to_string())),
        ("root_run_id", Value::String(root.root_run_id.to_string())),
        ("assignment_id", Value::String(assignment_id.clone())),
        ("attempt", Value::Number(1_i64.into())),
        (
            "objective_revision",
            Value::Number(root.objective_revision.into()),
        ),
        ("agent_id", Value::String("ceo".to_string())),
        (
            "task_summary",
            Value::String(root.objective_summary.clone()),
        ),
        ("context_manifest", Value::String(context_manifest.clone())),
        ("route", route),
        (
            "budgets",
            serde_json::to_value(budgets).map_err(|_| {
                SupervisorError::Validation("CEO budgets cannot be serialized".to_string())
            })?,
        ),
        ("budgets_unlimited", Value::Bool(budgets_unlimited)),
    ]);
    let (_, request_hash) = hash_json(&request_value, MAX_INBOX_PAYLOAD_BYTES, "agent request")?;
    let heartbeat = now_millis()?;
    storage(tx.execute(
        "INSERT INTO agent_runs
         (agent_run_id, request_hash, root_run_id, assignment_id, parent_agent_run_id,
          supersedes_agent_run_id, agent_id, attempt, objective_revision, state_revision,
          task_summary, context_manifest_json, context_hash, execution_status, review_status,
          review_required_from_agent_run_id, connection_id, provider, model, route_source,
          max_input_tokens, max_output_tokens, max_total_tokens, max_steps, max_tool_calls,
          max_files, max_duration_ms, priority, worker_session_id, owner_heartbeat_ms)
         VALUES (?1, ?2, ?3, ?4, NULL, NULL, 'ceo', 1, ?5, 0, ?6, ?7, ?8,
                 'queued', 'not_required', NULL, ?9, ?10, ?11, ?12,
                 ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
        params![
            ceo_agent_run_id.as_str(),
            request_hash,
            root.root_run_id.as_str(),
            assignment_id,
            root.objective_revision,
            root.objective_summary,
            context_manifest,
            context_hash,
            root.route.connection_id,
            root.route.provider,
            root.route.model,
            root.route.route_source.as_str(),
            budgets.max_input_tokens,
            budgets.max_output_tokens,
            budgets.max_total_tokens,
            budgets.max_steps,
            budgets.max_tool_calls,
            budgets.max_files,
            budgets.max_duration_ms,
            root.priority,
            worker_session_id.as_str(),
            heartbeat,
        ],
    ))?;
    let payload = json_object([
        ("agent_run_id", Value::String(ceo_agent_run_id.to_string())),
        (
            "objective_revision",
            Value::Number(root.objective_revision.into()),
        ),
        (
            "status",
            Value::String(AgentExecutionStatus::Queued.as_str().to_string()),
        ),
    ]);
    insert_event_tx(
        tx,
        &root.root_run_id,
        Some(&ceo_agent_run_id),
        None,
        &format!("agent:{}:transition:0", ceo_agent_run_id),
        "objective_ceo_queued",
        &payload,
    )?;
    insert_outbox_tx(
        tx,
        &root.root_run_id,
        Some(&ceo_agent_run_id),
        OutboxSignalKind::WorkAvailable,
        "objective_replaced",
        &format!("work:objective:{}", root.objective_revision),
        &payload,
    )?;
    Ok(ceo_agent_run_id)
}
