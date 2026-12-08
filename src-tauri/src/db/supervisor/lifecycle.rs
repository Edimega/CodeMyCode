impl DbManager {
    pub fn begin_agent_run(
        &self,
        request: BeginAgentRunRequest,
    ) -> SupervisorResult<AgentRunRecord> {
        with_immediate_transaction(self, |tx| {
            if !(1..=MAX_ATTEMPT).contains(&request.attempt) {
                return Err(SupervisorError::Validation(
                    "attempt must be in 1..=1000".to_string(),
                ));
            }
            validate_agent_name(&request.agent_id)?;
            validate_required_text(&request.task_summary, MAX_TASK_BYTES, "task summary")?;
            request
                .route
                .validate()
                .map_err(|message| SupervisorError::Validation(message.to_string()))?;
            validate_budget_and_usage(&request.budgets, &UsageTotals::default())?;
            if request.priority < 0 || request.priority > MAX_COUNTER {
                return Err(SupervisorError::Validation(
                    "priority is out of range".to_string(),
                ));
            }
            if request.supersedes_agent_run_id.is_some() {
                return Err(SupervisorError::ReviewConflict);
            }
            let (context_json, context_hash) = request.context_manifest.canonical()?;
            let request_value = agent_request_value(&request, &context_json)?;
            let (_, request_hash) =
                hash_json(&request_value, MAX_INBOX_PAYLOAD_BYTES, "agent request")?;
            let existing_hash: Option<String> = storage(
                tx.query_row(
                    "SELECT request_hash FROM agent_runs WHERE agent_run_id = ?1",
                    params![request.agent_run_id.as_str()],
                    |row| row.get(0),
                )
                .optional(),
            )?;
            if let Some(existing_hash) = existing_hash {
                if existing_hash != request_hash {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                let existing = durable_agent_owner(
                    tx,
                    &request.agent_run_id,
                    &request.worker_session_id,
                )?;
                if existing.root_run_id != request.root_run_id
                    || existing.objective_revision != request.objective_revision
                {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                return Ok(existing);
            }

            let (root_objective_revision, _, _) = require_root_running_for_new_work(
                tx,
                &request.root_run_id,
                &request.worker_session_id,
            )?;
            if request.objective_revision != root_objective_revision {
                return Err(SupervisorError::StaleObjectiveRevision);
            }

            if let Some(parent_id) = &request.parent_agent_run_id {
                if request.agent_id == "ceo" {
                    return Err(SupervisorError::InvalidParent);
                }
                let parent = agent_owner_and_current(tx, parent_id, &request.worker_session_id)?;
                if parent.root_run_id != request.root_run_id
                    || parent.objective_revision != request.objective_revision
                    || !matches!(
                        parent.execution_status,
                        AgentExecutionStatus::Running | AgentExecutionStatus::Waiting
                    )
                    || parent.report_hash.is_some()
                    || parent.execution_status == AgentExecutionStatus::Superseded
                {
                    return Err(SupervisorError::InvalidParent);
                }
                if request.review_required_from_agent_run_id.as_ref() != Some(parent_id) {
                    return Err(SupervisorError::InvalidParent);
                }
            } else if request.agent_id != "ceo" {
                return Err(SupervisorError::InvalidParent);
            } else {
                let existing_ceo: i64 = storage(tx.query_row(
                    "SELECT COUNT(*) FROM agent_runs
                     WHERE root_run_id = ?1 AND parent_agent_run_id IS NULL",
                    params![request.root_run_id.as_str()],
                    |row| row.get(0),
                ))?;
                if existing_ceo != 0 {
                    return Err(SupervisorError::InvalidParent);
                }
            }
            let heartbeat = now_millis()?;
            storage(tx.execute(
                "INSERT INTO agent_runs
                 (agent_run_id, request_hash, root_run_id, assignment_id, parent_agent_run_id,
                  supersedes_agent_run_id, agent_id, attempt, objective_revision, state_revision,
                  task_summary, context_manifest_json, context_hash, execution_status, review_status,
                  review_required_from_agent_run_id, connection_id, provider, model, route_source,
                  max_input_tokens, max_output_tokens, max_total_tokens, max_steps, max_tool_calls,
                  max_files, max_duration_ms, priority, worker_session_id, owner_heartbeat_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12, 'queued', 'pending',
                         ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
                params![
                    request.agent_run_id.as_str(),
                    request_hash,
                    request.root_run_id.as_str(),
                    request.assignment_id.as_str(),
                    request.parent_agent_run_id.as_ref().map(AgentRunId::as_str),
                    request.supersedes_agent_run_id.as_ref().map(AgentRunId::as_str),
                    request.agent_id,
                    request.attempt,
                    request.objective_revision,
                    request.task_summary,
                    context_json,
                    context_hash,
                    request.parent_agent_run_id.as_ref().map(AgentRunId::as_str),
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
                    request.priority,
                    request.worker_session_id.as_str(),
                    heartbeat,
                ],
            ))?;
            let payload = json_object([
                (
                    "agent_run_id",
                    Value::String(request.agent_run_id.to_string()),
                ),
                (
                    "parent_agent_run_id",
                    request
                        .parent_agent_run_id
                        .as_ref()
                        .map_or(Value::Null, |id| Value::String(id.to_string())),
                ),
                (
                    "assignment_id",
                    Value::String(request.assignment_id.to_string()),
                ),
                ("attempt", Value::Number(request.attempt.into())),
                (
                    "status",
                    Value::String(AgentExecutionStatus::Queued.as_str().to_string()),
                ),
            ]);
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!("agent:{}:transition:0", request.agent_run_id),
                "agent_started",
                &payload,
            )?;
            load_agent_record(tx, &request.agent_run_id)
        })
    }

    pub fn transition_root(&self, request: RootTransitionRequest) -> SupervisorResult<RunSummary> {
        with_immediate_transaction(self, |tx| {
            let (current, objective_revision, _, state_revision) =
                require_root_owner(tx, &request.root_run_id, &request.worker_session_id)?;
            if state_revision != request.expected_state_revision {
                return Err(SupervisorError::StaleStateRevision);
            }
            if current == RootStatus::NeedsReview && request.to == RootStatus::Running {
                return Err(SupervisorError::InvalidTransition);
            }
            if !validate_transition(current, request.to) {
                return Err(SupervisorError::InvalidTransition);
            }
            if matches!(
                request.to,
                RootStatus::Completed
                    | RootStatus::Cancelled
                    | RootStatus::Failed
                    | RootStatus::Interrupted
            ) {
                validate_terminal_gate_tx(
                    tx,
                    &request.root_run_id,
                    objective_revision,
                    request.to == RootStatus::Completed,
                )?;
            }
            let next_state_revision = state_revision.checked_add(1).ok_or_else(|| {
                SupervisorError::Validation("root state revision overflow".to_string())
            })?;
            let changed = storage(tx.execute(
                "UPDATE orchestrator_runs SET status = ?1, state_revision = ?2,
                        updated_at = CURRENT_TIMESTAMP
                 WHERE root_run_id = ?3 AND status = ?4 AND state_revision = ?5
                   AND worker_session_id = ?6",
                params![
                    request.to.as_str(),
                    next_state_revision,
                    request.root_run_id.as_str(),
                    current.as_str(),
                    request.expected_state_revision,
                    request.worker_session_id.as_str(),
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::WorkerOwned);
            }
            let payload = json_object([
                ("status", Value::String(request.to.as_str().to_string())),
                ("state_revision", Value::Number(next_state_revision.into())),
            ]);
            insert_event_tx(
                tx,
                &request.root_run_id,
                None,
                None,
                &format!(
                    "root:{}:transition:{}",
                    request.root_run_id, next_state_revision
                ),
                "root_transition",
                &payload,
            )?;
            if request.to.is_terminal() && request.to != RootStatus::NeedsReview {
                insert_outbox_tx(
                    tx,
                    &request.root_run_id,
                    None,
                    OutboxSignalKind::TerminalCompletion,
                    request.to.as_str(),
                    &format!(
                        "terminal:root:{}:{}",
                        request.root_run_id, next_state_revision
                    ),
                    &json_object([
                        ("status", Value::String(request.to.as_str().to_string())),
                        ("state_revision", Value::Number(next_state_revision.into())),
                    ]),
                )?;
            }
            load_root_summary(tx, &request.root_run_id)
        })
    }

    pub fn finalize_chat_run(
        &self,
        request: FinalizeChatRunRequest,
    ) -> SupervisorResult<FinalizeChatRunResult> {
        with_immediate_transaction(self, |tx| {
            validate_text(&request.response, MAX_REPORT_BYTES, "final response")?;
            if let Some(checkpoint) = request.checkpoint_after_id.as_deref() {
                validate_required_text(checkpoint, 512, "checkpoint after id")?;
            }
            if !matches!(
                request.terminal_status,
                RootStatus::Completed
                    | RootStatus::Failed
                    | RootStatus::Cancelled
                    | RootStatus::Interrupted
            ) {
                return Err(SupervisorError::InvalidTransition);
            }
            let identity = json_object([
                ("root_run_id", Value::String(request.root_run_id.to_string())),
                (
                    "worker_session_id",
                    Value::String(request.worker_session_id.to_string()),
                ),
                (
                    "expected_state_revision",
                    Value::Number(request.expected_state_revision.into()),
                ),
                (
                    "expected_objective_revision",
                    Value::Number(request.expected_objective_revision.into()),
                ),
                (
                    "terminal_status",
                    Value::String(request.terminal_status.as_str().to_string()),
                ),
                ("response", Value::String(request.response.clone())),
                (
                    "checkpoint_after_id",
                    request
                        .checkpoint_after_id
                        .clone()
                        .map_or(Value::Null, Value::String),
                ),
            ]);
            let (_, request_hash) =
                hash_json(&identity, MAX_REPORT_BYTES, "run finalization request")?;
            let (_, objective_revision, _, _) = require_root_durable_owner(
                tx,
                &request.root_run_id,
                &request.worker_session_id,
            )?;
            let existing: Option<(String, i64, i64)> = storage(
                tx.query_row(
                    "SELECT request_hash, turn_id, message_id
                     FROM supervisor_run_finalizations WHERE root_run_id = ?1",
                    params![request.root_run_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional(),
            )?;
            if let Some((stored_hash, turn_id, message_id)) = existing {
                if stored_hash != request_hash {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                return Ok(FinalizeChatRunResult {
                    root: load_root_summary(tx, &request.root_run_id)?,
                    turn_id,
                    message_id,
                });
            }
            let root = load_root_summary(tx, &request.root_run_id)?;
            if objective_revision != request.expected_objective_revision {
                return Err(SupervisorError::StaleObjectiveRevision);
            }
            if root.state_revision != request.expected_state_revision {
                return Err(SupervisorError::StaleStateRevision);
            }
            if !validate_transition(root.status, request.terminal_status) {
                return Err(SupervisorError::InvalidTransition);
            }
            validate_terminal_gate_tx(
                tx,
                &request.root_run_id,
                objective_revision,
                request.terminal_status == RootStatus::Completed,
            )?;
            let turn_id = root
                .turn_id
                .ok_or_else(|| SupervisorError::CorruptData("run has no turn".to_string()))?;
            let (chat_id, branch_id, turn_status): (String, String, String) = storage(tx.query_row(
                "SELECT chat_id, branch_id, status FROM turns WHERE id = ?1",
                params![turn_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ))?;
            if root.chat_id.as_deref() != Some(chat_id.as_str()) || turn_status != "running" {
                return Err(SupervisorError::IdempotencyConflict);
            }
            let terminal_turn_status = match request.terminal_status {
                RootStatus::Completed => "done",
                RootStatus::Failed => "failed",
                RootStatus::Cancelled | RootStatus::Interrupted => "blocked",
                _ => unreachable!("terminal status was validated"),
            };
            let sender = if request.terminal_status == RootStatus::Completed {
                "ceo"
            } else {
                "system"
            };
            let changed = storage(tx.execute(
                "UPDATE turns SET assistant_response = ?1, status = ?2,
                        checkpoint_after_id = ?3, completed_at = CURRENT_TIMESTAMP
                 WHERE id = ?4 AND status = 'running'",
                params![
                    request.response,
                    terminal_turn_status,
                    request.checkpoint_after_id,
                    turn_id,
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::IdempotencyConflict);
            }
            storage(tx.execute(
                "INSERT INTO messages(chat_id, turn_id, sender, content)
                 VALUES (?1, ?2, ?3, ?4)",
                params![chat_id, turn_id, sender, request.response],
            ))?;
            let message_id = tx.last_insert_rowid();
            if storage(tx.execute(
                "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
                params![branch_id, turn_id, chat_id],
            ))? != 1
                || storage(tx.execute(
                    "UPDATE branches SET head_turn_id = ?1 WHERE id = ?2 AND chat_id = ?3",
                    params![turn_id, branch_id, chat_id],
                ))? != 1
            {
                return Err(SupervisorError::CorruptData(
                    "run turn is detached from chat branch".to_string(),
                ));
            }
            let next_state_revision = root.state_revision.checked_add(1).ok_or_else(|| {
                SupervisorError::Validation("root state revision overflow".to_string())
            })?;
            let changed = storage(tx.execute(
                "UPDATE orchestrator_runs SET status = ?1, state_revision = ?2,
                        updated_at = CURRENT_TIMESTAMP
                 WHERE root_run_id = ?3 AND status = ?4 AND state_revision = ?5
                   AND worker_session_id = ?6",
                params![
                    request.terminal_status.as_str(),
                    next_state_revision,
                    request.root_run_id.as_str(),
                    root.status.as_str(),
                    root.state_revision,
                    request.worker_session_id.as_str(),
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::WorkerOwned);
            }
            storage(tx.execute(
                "INSERT INTO supervisor_run_finalizations
                 (root_run_id, request_hash, turn_id, message_id, terminal_status)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    request.root_run_id.as_str(),
                    request_hash,
                    turn_id,
                    message_id,
                    request.terminal_status.as_str(),
                ],
            ))?;
            insert_event_tx(
                tx,
                &request.root_run_id,
                None,
                None,
                &format!("root:{}:finalized", request.root_run_id),
                "root_finalized",
                &json_object([
                    (
                        "status",
                        Value::String(request.terminal_status.as_str().to_string()),
                    ),
                    ("turn_id", Value::Number(turn_id.into())),
                    ("message_id", Value::Number(message_id.into())),
                ]),
            )?;
            insert_outbox_tx(
                tx,
                &request.root_run_id,
                None,
                OutboxSignalKind::TerminalCompletion,
                request.terminal_status.as_str(),
                &format!("terminal:root:{}:{next_state_revision}", request.root_run_id),
                &json_object([
                    (
                        "status",
                        Value::String(request.terminal_status.as_str().to_string()),
                    ),
                    ("state_revision", Value::Number(next_state_revision.into())),
                ]),
            )?;
            Ok(FinalizeChatRunResult {
                root: load_root_summary(tx, &request.root_run_id)?,
                turn_id,
                message_id,
            })
        })
    }

    pub fn transition_agent(
        &self,
        request: AgentTransitionRequest,
    ) -> SupervisorResult<AgentRunRecord> {
        with_immediate_transaction(self, |tx| {
            let record =
                agent_owner_and_current(tx, &request.agent_run_id, &request.worker_session_id)?;
            let (root_status, _, root_objective_revision, _, _) =
                root_owner_and_state(tx, &record.root_run_id)?;
            if matches!(request.to, AgentExecutionStatus::Running | AgentExecutionStatus::Waiting)
                && root_status != RootStatus::Running
            {
                return Err(SupervisorError::RootClosed);
            }
            let old_revision_reconciliation = record.objective_revision
                == request.expected_objective_revision
                && record.objective_revision < root_objective_revision
                && (request.to == AgentExecutionStatus::Cancelling || request.to.is_terminal());
            if record.objective_revision != request.expected_objective_revision
                || (root_objective_revision != request.expected_objective_revision
                    && !old_revision_reconciliation)
            {
                return Err(SupervisorError::StaleObjectiveRevision);
            }
            if record.state_revision != request.expected_state_revision {
                return Err(SupervisorError::StaleStateRevision);
            }
            if !validate_agent_transition(record.execution_status, request.to) {
                return Err(SupervisorError::InvalidTransition);
            }
            let next_state_revision = record.state_revision.checked_add(1).ok_or_else(|| {
                SupervisorError::Validation("agent state revision overflow".to_string())
            })?;
            let changed = storage(tx.execute(
                "UPDATE agent_runs SET execution_status = ?1, state_revision = ?2,
                        updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = ?3 AND execution_status = ?4 AND state_revision = ?5
                   AND objective_revision = ?6 AND worker_session_id = ?7",
                params![
                    request.to.as_str(),
                    next_state_revision,
                    request.agent_run_id.as_str(),
                    record.execution_status.as_str(),
                    request.expected_state_revision,
                    request.expected_objective_revision,
                    request.worker_session_id.as_str(),
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::WorkerOwned);
            }
            let payload = json_object([
                ("status", Value::String(request.to.as_str().to_string())),
                ("state_revision", Value::Number(next_state_revision.into())),
            ]);
            insert_event_tx(
                tx,
                &record.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!(
                    "agent:{}:transition:{}",
                    request.agent_run_id, next_state_revision
                ),
                "agent_transition",
                &payload,
            )?;
            if request.to.is_terminal() && request.to != AgentExecutionStatus::Superseded {
                insert_outbox_tx(
                    tx,
                    &record.root_run_id,
                    Some(&request.agent_run_id),
                    OutboxSignalKind::TerminalCompletion,
                    request.to.as_str(),
                    &format!(
                        "terminal:agent:{}:{}",
                        request.agent_run_id, next_state_revision
                    ),
                    &json_object([
                        (
                            "agent_run_id",
                            Value::String(request.agent_run_id.to_string()),
                        ),
                        ("status", Value::String(request.to.as_str().to_string())),
                    ]),
                )?;
            }
            load_agent_record(tx, &request.agent_run_id)
        })
    }

    pub fn record_agent_report(
        &self,
        request: RecordAgentReportRequest,
    ) -> SupervisorResult<AgentRunRecord> {
        with_immediate_transaction(self, |tx| {
            // Resolve a response-lost retry from the durable report before checking mutable
            // root ownership/status.  The execution status is part of the idempotency witness.
            let record = load_agent_record(tx, &request.agent_run_id)?;
            // A response can be lost after this transaction commits.  Resolve an exact retry
            // before checking the caller's stale state/objective revision; the durable report
            // hash is the idempotency witness and the owner/root binding is still enforced.
            if let Some(existing_hash) = &record.report_hash {
                let (_, report_hash) = hash_json(&request.report, MAX_REPORT_BYTES, "report")?;
                let (_, evidence_hash) =
                    hash_json(&request.evidence, MAX_EVIDENCE_BYTES, "evidence")?;
                if existing_hash == &report_hash
                    && record.evidence_hash.as_deref() == Some(evidence_hash.as_str())
                    && record.execution_status == request.execution_status
                {
                    let owner = durable_agent_owner(
                        tx,
                        &request.agent_run_id,
                        &request.worker_session_id,
                    )?;
                    if owner.root_run_id != record.root_run_id
                        || owner.objective_revision != request.expected_objective_revision
                    {
                        return Err(SupervisorError::IdempotencyConflict);
                    }
                    return Ok(owner);
                }
                return Err(SupervisorError::IdempotencyConflict);
            }
            let record =
                agent_owner_and_current(tx, &request.agent_run_id, &request.worker_session_id)?;
            let (_, _, root_objective_revision, _, _) =
                root_owner_and_state(tx, &record.root_run_id)?;
            let old_revision_reconciliation = record.objective_revision
                == request.expected_objective_revision
                && record.objective_revision < root_objective_revision
                && matches!(
                    request.execution_status,
                    AgentExecutionStatus::Completed | AgentExecutionStatus::Failed
                );
            if record.objective_revision != request.expected_objective_revision
                || (root_objective_revision != request.expected_objective_revision
                    && !old_revision_reconciliation)
            {
                return Err(SupervisorError::StaleObjectiveRevision);
            }
            if record.state_revision != request.expected_state_revision {
                return Err(SupervisorError::StaleStateRevision);
            }
            if !matches!(
                request.execution_status,
                AgentExecutionStatus::Completed | AgentExecutionStatus::Failed
            ) {
                return Err(SupervisorError::Validation(
                    "reports may only close an execution as completed or failed".to_string(),
                ));
            }
            if matches!(
                record.execution_status,
                AgentExecutionStatus::Cancelled
                    | AgentExecutionStatus::Interrupted
                    | AgentExecutionStatus::Superseded
            ) {
                return Err(SupervisorError::ReviewConflict);
            }
            let report_attaches_to_existing_terminal = record.execution_status
                == request.execution_status
                && record.execution_status.is_terminal();
            if !validate_agent_transition(record.execution_status, request.execution_status)
                && !report_attaches_to_existing_terminal
            {
                return Err(SupervisorError::InvalidTransition);
            }
            if has_unreviewed_assignment(
                tx,
                &record.agent_run_id,
                &record.root_run_id,
                record.objective_revision,
            )? {
                return Err(SupervisorError::ReviewConflict);
            }
            let (report_json, report_hash) =
                hash_json(&request.report, MAX_REPORT_BYTES, "report")?;
            let (evidence_json, evidence_hash) =
                hash_json(&request.evidence, MAX_EVIDENCE_BYTES, "evidence")?;
            let next_state_revision = record.state_revision.checked_add(1).ok_or_else(|| {
                SupervisorError::Validation("agent state revision overflow".to_string())
            })?;
            let review_status = if record.parent_agent_run_id.is_none() {
                AgentReviewStatus::NotRequired
            } else {
                AgentReviewStatus::Pending
            };
            let effective = if record.parent_agent_run_id.is_none() {
                Some((
                    report_json.as_str(),
                    report_hash.as_str(),
                    evidence_json.as_str(),
                    evidence_hash.as_str(),
                    "original",
                ))
            } else {
                None
            };
            let changed = storage(tx.execute(
                "UPDATE agent_runs SET execution_status = ?1, state_revision = ?2,
                        review_status = ?3, report_json = ?4, report_hash = ?5,
                        evidence_json = ?6, evidence_hash = ?7, effective_report_json = ?8,
                        effective_report_hash = ?9, effective_evidence_json = ?10,
                        effective_evidence_hash = ?11, effective_report_source = ?12,
                        updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = ?13 AND state_revision = ?14 AND objective_revision = ?15
                   AND worker_session_id = ?16 AND report_hash IS NULL",
                params![
                    request.execution_status.as_str(),
                    next_state_revision,
                    review_status.as_str(),
                    report_json,
                    report_hash,
                    evidence_json,
                    evidence_hash,
                    effective.map(|value| value.0),
                    effective.map(|value| value.1),
                    effective.map(|value| value.2),
                    effective.map(|value| value.3),
                    effective.map(|value| value.4),
                    request.agent_run_id.as_str(),
                    request.expected_state_revision,
                    request.expected_objective_revision,
                    request.worker_session_id.as_str(),
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::WorkerOwned);
            }
            let payload = json_object([
                (
                    "status",
                    Value::String(request.execution_status.as_str().to_string()),
                ),
                (
                    "review_status",
                    Value::String(review_status.as_str().to_string()),
                ),
                ("report_hash", Value::String(report_hash.clone())),
                ("evidence_hash", Value::String(evidence_hash.clone())),
                ("state_revision", Value::Number(next_state_revision.into())),
            ]);
            insert_event_tx(
                tx,
                &record.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!(
                    "agent:{}:transition:{}",
                    request.agent_run_id, next_state_revision
                ),
                "agent_reported",
                &payload,
            )?;
            insert_outbox_tx(
                tx,
                &record.root_run_id,
                Some(&request.agent_run_id),
                OutboxSignalKind::TerminalCompletion,
                request.execution_status.as_str(),
                &format!(
                    "terminal:report:{}:{}",
                    request.agent_run_id, next_state_revision
                ),
                &json_object([
                    (
                        "agent_run_id",
                        Value::String(request.agent_run_id.to_string()),
                    ),
                    (
                        "execution_status",
                        Value::String(request.execution_status.as_str().to_string()),
                    ),
                    ("report_hash", Value::String(report_hash.clone())),
                    ("evidence_hash", Value::String(evidence_hash.clone())),
                ]),
            )?;
            load_agent_record(tx, &request.agent_run_id)
        })
    }

    /// Durably records a strong cleanup capability. The capability is consumed by value, so a
    /// response-lost retry must use the same durable proof hash and cannot replay the nonce.
    pub fn record_agent_cleanup(
        &self,
        request: RecordAgentCleanupRequest<'_>,
    ) -> SupervisorResult<AgentRunRecord> {
        with_immediate_transaction(self, |tx| {
            validate_worker_id(&request.worker_session_id)?;
            if request.cleanup.root_run_id() != &request.root_run_id
                || request.cleanup.agent_run_id() != &request.agent_run_id
                || request.cleanup.worker_session_id() != &request.worker_session_id
                || request.cleanup.state_revision() != request.expected_state_revision
                || request.cleanup.control_revision() < 0
                || request.cleanup.status() != ProcessCleanupStatus::Confirmed
                || request.cleanup.lifetime() != ProcessCleanupLifetime::Strong
            {
                return Err(SupervisorError::CleanupNotConfirmed);
            }
            let proof_hash = hash_bytes(request.cleanup.proof_hash());
            let existing: Option<(String, Option<String>, Option<i64>, Option<i64>, Option<String>)> =
                storage(tx.query_row(
                    "SELECT cleanup_status, cleanup_lifetime, cleanup_state_revision,
                            cleanup_control_revision, cleanup_proof_hash
                     FROM agent_runs WHERE agent_run_id = ?1",
                    params![request.agent_run_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                ).optional())?;
            if let Some((status, lifetime, state_revision, control_revision, stored_proof)) = existing {
                if status == "confirmed"
                    && lifetime.as_deref() == Some("strong")
                    && state_revision == Some(request.expected_state_revision)
                    && control_revision == Some(request.cleanup.control_revision())
                    && stored_proof.as_deref() == Some(proof_hash.as_str())
                {
                    return load_agent_record(tx, &request.agent_run_id);
                }
                if status == "confirmed" {
                    return Err(SupervisorError::IdempotencyConflict);
                }
            }
            let record = durable_agent_owner(
                tx,
                &request.agent_run_id,
                &request.worker_session_id,
            )?;
            if record.root_run_id != request.root_run_id
                || record.objective_revision != request.expected_objective_revision
                || record.state_revision != request.expected_state_revision
            {
                return Err(SupervisorError::StaleStateRevision);
            }
            let changed = storage(tx.execute(
                "UPDATE agent_runs SET cleanup_status = 'confirmed', cleanup_lifetime = 'strong',
                        cleanup_state_revision = ?1, cleanup_control_revision = ?2,
                        cleanup_proof_hash = ?3, cleanup_detail = 'confirmed',
                        updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = ?4 AND root_run_id = ?5 AND objective_revision = ?6
                   AND state_revision = ?1 AND worker_session_id = ?7
                   AND (cleanup_proof_hash IS NULL OR cleanup_proof_hash = ?3)",
                params![
                    request.expected_state_revision,
                    request.cleanup.control_revision(),
                    proof_hash,
                    request.agent_run_id.as_str(),
                    request.root_run_id.as_str(),
                    request.expected_objective_revision,
                    request.worker_session_id.as_str(),
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::IdempotencyConflict);
            }
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!("cleanup:{}:{}", request.agent_run_id, request.expected_state_revision),
                "agent_cleanup_confirmed",
                &json_object([
                    ("agent_run_id", Value::String(request.agent_run_id.to_string())),
                    ("state_revision", Value::Number(request.expected_state_revision.into())),
                    ("control_revision", Value::Number(request.cleanup.control_revision().into())),
                    ("proof_hash", Value::String(proof_hash)),
                ]),
            )?;
            load_agent_record(tx, &request.agent_run_id)
        })
    }

    /// Persist a host cleanup observation that cannot establish the strong capability. This is
    /// intentionally separate from `record_agent_cleanup`: uncertain evidence never upgrades a
    /// run, always opens a visible incident, and cannot overwrite a previously verified proof.
    pub(crate) fn record_cleanup_observation(
        &self,
        request: RecordCleanupObservationRequest,
    ) -> SupervisorResult<AgentRunRecord> {
        with_immediate_transaction(self, |tx| {
            if request.status == ProcessCleanupStatus::Confirmed
                && request.lifetime == ProcessCleanupLifetime::Strong
            {
                return Err(SupervisorError::CleanupNotConfirmed);
            }
            let record = durable_agent_owner(
                tx,
                &request.agent_run_id,
                &request.worker_session_id,
            )?;
            if record.root_run_id != request.root_run_id
                || record.objective_revision != request.expected_objective_revision
                || record.state_revision != request.expected_state_revision
            {
                return Err(SupervisorError::StaleStateRevision);
            }
            let detail = match request.status {
                ProcessCleanupStatus::Confirmed => "confirmed",
                ProcessCleanupStatus::NotApplicable => "not_applicable",
                ProcessCleanupStatus::BestEffortNoObservedProcesses => {
                    "best_effort_no_observed_processes"
                }
                ProcessCleanupStatus::Unconfirmed => "unconfirmed",
                ProcessCleanupStatus::Failed => "failed",
            };
            let lifetime = match request.lifetime {
                ProcessCleanupLifetime::Strong => "strong",
                ProcessCleanupLifetime::Weak => "weak",
            };
            let existing: Option<(String, Option<String>, Option<String>, Option<String>)> = storage(
                tx.query_row(
                    "SELECT cleanup_status, cleanup_lifetime, cleanup_detail, cleanup_proof_hash
                     FROM agent_runs WHERE agent_run_id = ?1",
                    params![request.agent_run_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional(),
            )?;
            if let Some((status, stored_lifetime, stored_detail, proof)) = existing {
                if proof.is_some() || status == "confirmed" {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                if status == "unknown"
                    && stored_lifetime.as_deref() == Some(lifetime)
                    && stored_detail.as_deref() == Some(detail)
                {
                    return Ok(record);
                }
            }
            let changed = storage(tx.execute(
                "UPDATE agent_runs SET cleanup_status = 'unknown', cleanup_lifetime = ?1,
                        cleanup_detail = ?2, updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = ?3 AND root_run_id = ?4 AND worker_session_id = ?5
                   AND state_revision = ?6 AND cleanup_proof_hash IS NULL
                   AND cleanup_status <> 'confirmed'",
                params![
                    lifetime,
                    detail,
                    request.agent_run_id.as_str(),
                    request.root_run_id.as_str(),
                    request.worker_session_id.as_str(),
                    request.expected_state_revision,
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::IdempotencyConflict);
            }
            let incident_value = json_object([
                ("agent_run_id", Value::String(request.agent_run_id.to_string())),
                ("state_revision", Value::Number(request.expected_state_revision.into())),
                ("status", Value::String(detail.to_string())),
                ("lifetime", Value::String(lifetime.to_string())),
            ]);
            let (_, incident_hash) =
                hash_json(&incident_value, MAX_INBOX_PAYLOAD_BYTES, "cleanup incident")?;
            open_incident_tx(
                tx,
                &request.root_run_id,
                IncidentKind::Cleanup,
                request.agent_run_id.as_str(),
                &incident_hash,
            )?;
            park_root_needs_review_tx(tx, &request.root_run_id, "cleanup_unverified")?;
            insert_outbox_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                OutboxSignalKind::NeedsReview,
                "cleanup_unverified",
                &format!(
                    "cleanup:needs_review:{}:{}",
                    request.agent_run_id, request.expected_state_revision
                ),
                &incident_value,
            )?;
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!(
                    "cleanup:{}:unverified:{}",
                    request.agent_run_id, request.expected_state_revision
                ),
                "agent_cleanup_unverified",
                &incident_value,
            )?;
            load_agent_record(tx, &request.agent_run_id)
        })
    }
}

fn command_payload_from_json(
    raw: &str,
    expected_kind: InboxKind,
) -> SupervisorResult<SupervisorCommandPayload> {
    let payload: SupervisorCommandPayload = serde_json::from_str(raw).map_err(|_| {
        SupervisorError::CorruptData(
            "stored Supervisor command payload cannot be decoded".to_string(),
        )
    })?;
    if payload.kind() != expected_kind {
        return Err(SupervisorError::CorruptData(
            "stored Supervisor command kind does not match its payload".to_string(),
        ));
    }
    payload.validate()?;
    Ok(payload)
}

fn command_result_value(result: &Value) -> SupervisorResult<String> {
    let (canonical, _) = hash_json(result, MAX_INBOX_RESULT_BYTES, "command result")?;
    Ok(canonical)
}

fn set_root_cancelling_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    cause: CancellationCause,
) -> SupervisorResult<Vec<AgentRunId>> {
    let root = load_root_summary(tx, root_run_id)?;
    if matches!(
        root.status,
        RootStatus::Starting | RootStatus::Running | RootStatus::NeedsReview
    ) {
        let next_state_revision = root.state_revision.checked_add(1).ok_or_else(|| {
            SupervisorError::Validation("root state revision overflow".to_string())
        })?;
        let changed = storage(tx.execute(
            "UPDATE orchestrator_runs SET status = 'cancelling', state_revision = ?1,
                    cancel_cause = COALESCE(cancel_cause, ?2), updated_at = CURRENT_TIMESTAMP
             WHERE root_run_id = ?3 AND status = ?4 AND state_revision = ?5",
            params![
                next_state_revision,
                cancellation_cause_to_db(Some(cause)),
                root_run_id.as_str(),
                root.status.as_str(),
                root.state_revision,
            ],
        ))?;
        if changed != 1 {
            return Err(SupervisorError::StaleStateRevision);
        }
        let payload = json_object([
            (
                "status",
                Value::String(RootStatus::Cancelling.as_str().to_string()),
            ),
            (
                "cancel_cause",
                Value::String(
                    cancellation_cause_to_db(Some(cause))
                        .unwrap_or("unknown")
                        .to_string(),
                ),
            ),
            ("state_revision", Value::Number(next_state_revision.into())),
        ]);
        insert_event_tx(
            tx,
            root_run_id,
            None,
            None,
            &format!("root:{}:transition:{}", root_run_id, next_state_revision),
            "root_cancelling",
            &payload,
        )?;
    }
    let agent_ids: Vec<String> = storage({
        let mut statement = tx.prepare(
            "SELECT agent_run_id FROM agent_runs
             WHERE root_run_id = ?1 AND execution_status IN ('queued','running','waiting','cancelling')
             ORDER BY created_at ASC, agent_run_id ASC",
        )?;
        let values = statement
            .query_map(params![root_run_id.as_str()], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let mut ids = Vec::new();
    for raw in agent_ids {
        ids.push(AgentRunId::new(&raw).map_err(SupervisorError::from)?);
    }
    for agent_run_id in &ids {
        cancel_agent_tx(tx, agent_run_id, cause)?;
    }
    Ok(ids)
}

fn validate_terminal_gate_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    objective_revision: i64,
    require_completed_review: bool,
) -> SupervisorResult<()> {
    let live_agents: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM agent_runs WHERE root_run_id = ?1
         AND execution_status IN ('queued','running','waiting','cancelling')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    let uncertain_tools: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM tool_calls WHERE root_run_id = ?1 AND effect_phase IN ('running','unknown')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    let unresolved_model_attempts: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM model_attempts WHERE root_run_id = ?1 AND state IN ('started','unknown')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    let unconfirmed_cleanup: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM agent_runs WHERE root_run_id = ?1
         AND (cleanup_status <> 'confirmed' OR cleanup_lifetime <> 'strong')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    let open_commands: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM supervisor_inbox WHERE root_run_id = ?1
         AND state IN ('pending','processing','needs_review')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    let unresolved_reviews: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM agent_runs WHERE root_run_id = ?1 AND objective_revision = ?2
         AND (review_status IN ('pending','retry','escalated') OR (
             review_status = 'rejected' AND NOT EXISTS (
                 SELECT 1 FROM run_reviews r
                 JOIN supervisor_review_consumptions c ON c.review_id = r.review_id
                 WHERE r.subject_agent_run_id = agent_runs.agent_run_id)))",
        params![root_run_id.as_str(), objective_revision],
        |row| row.get(0),
    ))?;
    let pending_critical_outbox: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM supervisor_outbox WHERE root_run_id = ?1
         AND state IN ('pending','claimed')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    let open_incidents: i64 = storage(tx.query_row(
        "SELECT COUNT(*) FROM supervisor_incidents WHERE root_run_id = ?1 AND state IN ('open','retry')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    if live_agents != 0
        || uncertain_tools != 0
        || unresolved_model_attempts != 0
        || unconfirmed_cleanup != 0
        || open_commands != 0
        || (require_completed_review && unresolved_reviews != 0)
        || pending_critical_outbox != 0
        || open_incidents != 0
    {
        return Err(SupervisorError::GateOpen);
    }
    if require_completed_review {
        let ceo_raw: String = storage(tx.query_row(
            "SELECT agent_run_id FROM agent_runs WHERE root_run_id = ?1
             AND parent_agent_run_id IS NULL AND objective_revision = ?2",
            params![root_run_id.as_str(), objective_revision],
            |row| row.get::<_, String>(0),
        ))?;
        let ceo = load_agent_record(
            tx,
            &AgentRunId::new(&ceo_raw).map_err(SupervisorError::from)?,
        )?;
        if ceo.execution_status != AgentExecutionStatus::Completed
            || ceo.effective_report_hash.is_none()
            || has_unreviewed_assignment(tx, &ceo.agent_run_id, root_run_id, objective_revision)?
        {
            return Err(SupervisorError::GateOpen);
        }
    }
    Ok(())
}

fn descendant_agent_ids_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    target_agent_run_id: &AgentRunId,
) -> SupervisorResult<Vec<AgentRunId>> {
    let mut ids = vec![target_agent_run_id.clone()];
    let mut cursor = 0;
    while cursor < ids.len() {
        let parent = ids[cursor].clone();
        let children: Vec<String> = storage({
            let mut statement = tx.prepare(
                "SELECT agent_run_id FROM agent_runs
                 WHERE root_run_id = ?1 AND parent_agent_run_id = ?2
                   AND execution_status IN ('queued','running','waiting','cancelling')
                 ORDER BY created_at ASC, agent_run_id ASC",
            )?;
            let values = statement
                .query_map(params![root_run_id.as_str(), parent.as_str()], |row| {
                    row.get(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>();
            values
        })?;
        for child in children {
            let child = AgentRunId::new(&child).map_err(SupervisorError::from)?;
            if !ids.contains(&child) {
                ids.push(child);
            }
        }
        cursor += 1;
    }
    Ok(ids)
}

fn cancel_agent_tx(
    tx: &Transaction<'_>,
    agent_run_id: &AgentRunId,
    cause: CancellationCause,
) -> SupervisorResult<()> {
    let record = load_agent_record(tx, agent_run_id)?;
    if !record.execution_status.is_live()
        || record.execution_status == AgentExecutionStatus::Cancelling
    {
        return Ok(());
    }
    let next_state_revision = record
        .state_revision
        .checked_add(1)
        .ok_or_else(|| SupervisorError::Validation("agent state revision overflow".to_string()))?;
    let changed = storage(tx.execute(
        "UPDATE agent_runs SET execution_status = 'cancelling', state_revision = ?1,
                cancel_cause = COALESCE(cancel_cause, ?2), updated_at = CURRENT_TIMESTAMP
         WHERE agent_run_id = ?3 AND execution_status = ?4 AND state_revision = ?5",
        params![
            next_state_revision,
            cancellation_cause_to_db(Some(cause)),
            agent_run_id.as_str(),
            record.execution_status.as_str(),
            record.state_revision,
        ],
    ))?;
    if changed != 1 {
        return Err(SupervisorError::StaleStateRevision);
    }
    let payload = json_object([
        (
            "status",
            Value::String(AgentExecutionStatus::Cancelling.as_str().to_string()),
        ),
        (
            "cancel_cause",
            Value::String(
                cancellation_cause_to_db(Some(cause))
                    .unwrap_or("unknown")
                    .to_string(),
            ),
        ),
        ("state_revision", Value::Number(next_state_revision.into())),
    ]);
    insert_event_tx(
        tx,
        &record.root_run_id,
        Some(agent_run_id),
        None,
        &format!("agent:{}:transition:{}", agent_run_id, next_state_revision),
        "agent_cancelling",
        &payload,
    )?;
    Ok(())
}

fn increment_control_revision_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    expected_control_revision: i64,
) -> SupervisorResult<i64> {
    let next = expected_control_revision
        .checked_add(1)
        .ok_or_else(|| SupervisorError::Validation("control revision overflow".to_string()))?;
    let changed = storage(tx.execute(
        "UPDATE orchestrator_runs SET control_revision = ?, updated_at = CURRENT_TIMESTAMP
         WHERE root_run_id = ? AND control_revision = ? AND status IN ('starting','running','cancelling','needs_review')",
        params![next, root_run_id.as_str(), expected_control_revision],
    ))?;
    if changed != 1 {
        return Err(SupervisorError::StaleControlRevision);
    }
    Ok(next)
}

fn mark_command_terminal_tx(
    tx: &Transaction<'_>,
    command: &InboxCommand,
    state: InboxState,
    result_json: &str,
    event_kind: &str,
) -> SupervisorResult<()> {
    let result = parse_json_object(result_json, MAX_INBOX_RESULT_BYTES, "command result")?;
    let (_, result_hash) = hash_json(&result, MAX_INBOX_RESULT_BYTES, "command result")?;
    let changed = storage(tx.execute(
        "UPDATE supervisor_inbox SET state = ?1, result_json = ?2, result_hash = ?3,
                applied_at = CURRENT_TIMESTAMP
         WHERE command_id = ?4 AND state = 'processing'",
        params![
            state.as_str(),
            result_json,
            result_hash,
            command.command_id.as_str()
        ],
    ))?;
    if changed != 1 {
        return Err(SupervisorError::CommandNotClaimed);
    }
    let root = load_root_summary(tx, &command.root_run_id)?;
    let event_payload = json_object([
        ("state", Value::String(state.as_str().to_string())),
        (
            "objective_revision",
            Value::Number(root.objective_revision.into()),
        ),
        (
            "control_revision",
            Value::Number(root.control_revision.into()),
        ),
        ("result_hash", Value::String(result_hash)),
    ]);
    let event_suffix = event_kind.strip_prefix("command_").unwrap_or(event_kind);
    insert_event_tx(
        tx,
        &command.root_run_id,
        command.target_agent_run_id.as_ref(),
        Some(&command.command_id),
        &format!("command:{}:{}", command.command_id, event_suffix),
        event_kind,
        &event_payload,
    )?;
    Ok(())
}

fn incident_id_for(root_run_id: &RootRunId, kind: IncidentKind, source_key: &str) -> String {
    let digest = hash_bytes(
        format!("{}:{}:{source_key}", root_run_id, kind.as_str()).as_bytes(),
    );
    format!("incident_{digest}")
}

fn parse_incident_kind(value: &str) -> SupervisorResult<IncidentKind> {
    match value {
        "inbox" => Ok(IncidentKind::Inbox),
        "review" => Ok(IncidentKind::Review),
        "tool_unknown" => Ok(IncidentKind::ToolUnknown),
        "model_unknown" => Ok(IncidentKind::ModelUnknown),
        "budget" => Ok(IncidentKind::Budget),
        "cleanup" => Ok(IncidentKind::Cleanup),
        "handoff" => Ok(IncidentKind::Handoff),
        _ => Err(SupervisorError::CorruptData(
            "invalid incident kind".to_string(),
        )),
    }
}

fn load_incident(conn: &Connection, incident_id: &str) -> SupervisorResult<IncidentRecord> {
    let row: (
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        Option<String>,
    ) = storage(conn.query_row(
        "SELECT incident_id, root_run_id, kind, source_key, request_hash, state,
                resolution_hash, created_at, resolved_at
         FROM supervisor_incidents WHERE incident_id = ?1",
        params![incident_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        },
    ))?;
    validate_hash(&row.4, "incident request hash")?;
    if let Some(hash) = &row.6 {
        validate_hash(hash, "incident resolution hash")?;
    }
    Ok(IncidentRecord {
        incident_id: row.0,
        root_run_id: RootRunId::new(&row.1).map_err(SupervisorError::from)?,
        kind: parse_incident_kind(&row.2)?,
        source_key: row.3,
        request_hash: row.4,
        state: row.5,
        resolution_hash: row.6,
        created_at: row.7,
        resolved_at: row.8,
    })
}

fn open_incident_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    kind: IncidentKind,
    source_key: &str,
    request_hash: &str,
) -> SupervisorResult<IncidentRecord> {
    validate_required_text(source_key, 256, "incident source key")?;
    validate_hash(request_hash, "incident request hash")?;
    let incident_id = incident_id_for(root_run_id, kind, source_key);
    let existing: Option<(String, String)> = storage(
        tx.query_row(
            "SELECT incident_id, request_hash FROM supervisor_incidents
             WHERE root_run_id = ?1 AND kind = ?2 AND source_key = ?3",
            params![root_run_id.as_str(), kind.as_str(), source_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional(),
    )?;
    if let Some((stored_id, stored_hash)) = existing {
        if stored_hash != request_hash || stored_id != incident_id {
            return Err(SupervisorError::IdempotencyConflict);
        }
        return load_incident(tx, &stored_id);
    }
    storage(tx.execute(
        "INSERT INTO supervisor_incidents
         (incident_id, root_run_id, kind, source_key, request_hash, state)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open')",
        params![incident_id, root_run_id.as_str(), kind.as_str(), source_key, request_hash],
    ))?;
    load_incident(tx, &incident_id)
}

fn incident_is_reconciled_tx(
    tx: &Transaction<'_>,
    incident: &IncidentRecord,
) -> SupervisorResult<bool> {
    let reconciled = match incident.kind {
        IncidentKind::Inbox => storage(tx.query_row(
            "SELECT COUNT(*) FROM supervisor_inbox
             WHERE root_run_id = ?1 AND command_id = ?2
               AND state NOT IN ('needs_review','pending','processing')",
            params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            |row| row.get::<_, i64>(0),
        ))?
            == 1,
        IncidentKind::Review => storage(tx.query_row(
            "SELECT COUNT(*) FROM run_reviews r
             JOIN agent_runs a ON a.agent_run_id = r.subject_agent_run_id
             WHERE r.root_run_id = ?1 AND r.review_id = ?2
               AND (a.review_status IN ('accepted','corrected') OR EXISTS (
                   SELECT 1 FROM supervisor_review_consumptions c
                   WHERE c.review_id = r.review_id))",
            params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            |row| row.get::<_, i64>(0),
        ))?
            == 1,
        IncidentKind::ToolUnknown => storage(tx.query_row(
            "SELECT COUNT(*) FROM tool_calls
             WHERE root_run_id = ?1 AND operation_key = ?2
               AND effect_phase IN ('running','unknown')",
            params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            |row| row.get::<_, i64>(0),
        ))?
            == 0,
        IncidentKind::ModelUnknown => storage(tx.query_row(
            "SELECT COUNT(*) FROM model_attempts
             WHERE root_run_id = ?1 AND idempotency_key = ?2
               AND state IN ('started','unknown')",
            params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            |row| row.get::<_, i64>(0),
        ))?
            == 0,
        IncidentKind::Cleanup => storage(tx.query_row(
            "SELECT COUNT(*) FROM agent_runs
             WHERE root_run_id = ?1 AND agent_run_id = ?2
               AND cleanup_status = 'confirmed' AND cleanup_lifetime = 'strong'",
            params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            |row| row.get::<_, i64>(0),
        ))?
            == 1,
        IncidentKind::Budget => {
            let Some((agent_id, _)) = incident.source_key.split_once(':') else {
                return Err(SupervisorError::CorruptData(
                    "budget incident source key is malformed".to_string(),
                ));
            };
            storage(tx.query_row(
                "SELECT COUNT(*) FROM agent_runs a
                 WHERE a.root_run_id = ?1 AND a.agent_run_id = ?2
                   AND a.execution_status NOT IN ('queued','running','waiting','cancelling')
                   AND a.cleanup_status = 'confirmed' AND a.cleanup_lifetime = 'strong'
                   AND EXISTS (
                       SELECT 1 FROM supervisor_outbox o
                       WHERE o.root_run_id = a.root_run_id
                         AND o.target_agent_run_id = a.agent_run_id
                         AND o.kind = 'cancel_agent' AND o.state = 'applied')",
                params![incident.root_run_id.as_str(), agent_id],
                |row| row.get::<_, i64>(0),
            ))? == 1
        }
        IncidentKind::Handoff => storage(tx.query_row(
            "SELECT COUNT(*) FROM supervisor_handoffs
             WHERE root_run_id = ?1 AND CAST(objective_revision AS TEXT) = ?2
               AND state = 'published'",
            params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            |row| row.get::<_, i64>(0),
        ))? == 1,
    };
    Ok(reconciled)
}

fn validate_incident_resolution(
    kind: IncidentKind,
    resolution: IncidentResolution,
) -> SupervisorResult<()> {
    let supported = match resolution {
        IncidentResolution::Resolve => true,
        IncidentResolution::Reject | IncidentResolution::Dismiss => matches!(
            kind,
            IncidentKind::Inbox
                | IncidentKind::Review
                | IncidentKind::ToolUnknown
                | IncidentKind::ModelUnknown
        ),
        // Retry needs a kind-specific executable recovery contract. None of the current durable
        // sources can be retried without beginning work while the root is parked, so fail
        // atomically instead of relabelling the incident as `retry`.
        IncidentResolution::Retry => false,
    };
    if supported {
        Ok(())
    } else {
        Err(SupervisorError::Validation(
            "incident resolution is unsupported for this source kind".to_string(),
        ))
    }
}

fn reconcile_incident_source_tx(
    tx: &Transaction<'_>,
    incident: &IncidentRecord,
    resolution: IncidentResolution,
) -> SupervisorResult<()> {
    match incident.kind {
        IncidentKind::ToolUnknown => {
            storage(tx.execute(
                "UPDATE tool_calls SET effect_phase = 'completed', status = 'failed',
                        completed_at = COALESCE(completed_at, CURRENT_TIMESTAMP)
                 WHERE root_run_id = ?1 AND operation_key = ?2 AND effect_phase = 'unknown'",
                params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            ))?;
        }
        IncidentKind::ModelUnknown => {
            storage(tx.execute(
                "UPDATE model_attempts SET state = 'failed',
                        completed_at = COALESCE(completed_at, CURRENT_TIMESTAMP)
                 WHERE root_run_id = ?1 AND idempotency_key = ?2 AND state = 'unknown'",
                params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            ))?;
        }
        IncidentKind::Inbox => {
            storage(tx.execute(
                "UPDATE supervisor_inbox SET state = 'rejected', applied_at = COALESCE(applied_at, CURRENT_TIMESTAMP)
                 WHERE root_run_id = ?1 AND command_id = ?2 AND state = 'needs_review'",
                params![incident.root_run_id.as_str(), incident.source_key.as_str()],
            ))?;
        }
        IncidentKind::Review => {
            // A rejected/dismissed review is a durable supervisory decision.  It remains in the
            // append-only review table; only the subject's current gate is updated.
            storage(tx.execute(
                "UPDATE agent_runs SET review_status = 'rejected', updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = (SELECT subject_agent_run_id FROM run_reviews
                                       WHERE review_id = ?1)
                   AND review_status IN ('escalated','rejected')",
                params![incident.source_key.as_str()],
            ))?;
            let consumed_as = match resolution {
                IncidentResolution::Reject => "rejected",
                IncidentResolution::Dismiss => "dismissed",
                _ => "resolved",
            };
            storage(tx.execute(
                "INSERT INTO supervisor_review_consumptions
                 (review_id, root_run_id, resolution)
                 SELECT review_id, root_run_id, ?1 FROM run_reviews WHERE review_id = ?2
                 ON CONFLICT(review_id) DO NOTHING",
                params![consumed_as, incident.source_key.as_str()],
            ))?;
        }
        IncidentKind::Budget | IncidentKind::Cleanup | IncidentKind::Handoff => {}
    }
    Ok(())
}

fn try_resume_root_tx(tx: &Transaction<'_>, root_run_id: &RootRunId) -> SupervisorResult<()> {
    let root = load_root_summary(tx, root_run_id)?;
    if root.status != RootStatus::NeedsReview {
        return Ok(());
    }
    let blockers: i64 = storage(tx.query_row(
        "SELECT
            (SELECT COUNT(*) FROM supervisor_incidents WHERE root_run_id = ?1 AND state IN ('open','retry'))
          + (SELECT COUNT(*) FROM supervisor_inbox WHERE root_run_id = ?1
                AND state IN ('pending','processing','needs_review'))
          + (SELECT COUNT(*) FROM agent_runs WHERE root_run_id = ?1
                AND review_status IN ('pending','retry','escalated'))
          + (SELECT COUNT(*) FROM agent_runs WHERE root_run_id = ?1
                AND execution_status IN ('queued','running','waiting','cancelling'))
          + (SELECT COUNT(*) FROM agent_runs WHERE root_run_id = ?1
                AND cancel_cause IS NOT NULL
                AND (cleanup_status <> 'confirmed' OR cleanup_lifetime <> 'strong'))
          + (SELECT COUNT(*) FROM tool_calls WHERE root_run_id = ?1
                AND effect_phase IN ('running','unknown'))
          + (SELECT COUNT(*) FROM model_attempts WHERE root_run_id = ?1
                AND state IN ('started','unknown'))
          + (SELECT COUNT(*) FROM supervisor_outbox WHERE root_run_id = ?1
                AND state IN ('pending','claimed'))
          + (SELECT COUNT(*) FROM supervisor_handoffs WHERE root_run_id = ?1 AND state = 'pending')",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    if blockers != 0 {
        return Ok(());
    }
    let next = root
        .state_revision
        .checked_add(1)
        .ok_or_else(|| SupervisorError::Validation("root state revision overflow".to_string()))?;
    let changed = storage(tx.execute(
        "UPDATE orchestrator_runs SET status = 'running', state_revision = ?1,
                updated_at = CURRENT_TIMESTAMP
         WHERE root_run_id = ?2 AND status = 'needs_review' AND state_revision = ?3",
        params![next, root_run_id.as_str(), root.state_revision],
    ))?;
    if changed == 1 {
        insert_event_tx(
            tx,
            root_run_id,
            None,
            None,
            &format!("root:{}:resumed:{}", root_run_id, next),
            "root_resumed",
            &json_object([("state_revision", Value::Number(next.into()))]),
        )?;
    }
    Ok(())
}

fn park_root_needs_review_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    reason: &str,
) -> SupervisorResult<()> {
    let root = load_root_summary(tx, root_run_id)?;
    if !matches!(root.status, RootStatus::Starting | RootStatus::Running)
        || root.status == RootStatus::NeedsReview
    {
        return Ok(());
    }
    let next = root
        .state_revision
        .checked_add(1)
        .ok_or_else(|| SupervisorError::Validation("root state revision overflow".to_string()))?;
    let changed = storage(tx.execute(
        "UPDATE orchestrator_runs SET status = 'needs_review', state_revision = ?1,
                updated_at = CURRENT_TIMESTAMP
         WHERE root_run_id = ?2 AND status = ?3 AND state_revision = ?4",
        params![next, root_run_id.as_str(), root.status.as_str(), root.state_revision],
    ))?;
    if changed != 1 {
        return Err(SupervisorError::StaleStateRevision);
    }
    insert_event_tx(
        tx,
        root_run_id,
        None,
        None,
        &format!("root:{}:needs_review:{}", root_run_id, next),
        "root_needs_review",
        &json_object([
            ("reason", Value::String(reason.to_string())),
            ("state_revision", Value::Number(next.into())),
        ]),
    )?;
    Ok(())
}

impl DbManager {
    pub fn list_incidents(
        &self,
        root_run_id: RootRunId,
        after_incident_id: Option<String>,
        limit: i64,
    ) -> SupervisorResult<IncidentPage> {
        if !(1..=200).contains(&limit) {
            return Err(SupervisorError::Validation(
                "incident limit must be in 1..=200".to_string(),
            ));
        }
        if let Some(cursor) = after_incident_id.as_deref() {
            validate_required_text(cursor, 128, "incident cursor")?;
        }
        let connection = self
            .conn
            .lock()
            .map_err(|_| SupervisorError::Storage("database mutex is poisoned".to_string()))?;
        let exists: Option<i64> = storage(
            connection
                .query_row(
                    "SELECT 1 FROM orchestrator_runs WHERE root_run_id = ?1",
                    params![root_run_id.as_str()],
                    |row| row.get(0),
                )
                .optional(),
        )?;
        if exists.is_none() {
            return Err(SupervisorError::NotFound("root run".to_string()));
        }
        let ids: Vec<String> = storage({
            let mut statement = connection.prepare(
                "SELECT incident_id FROM supervisor_incidents
                 WHERE root_run_id = ?1 AND (?2 IS NULL OR incident_id > ?2)
                 ORDER BY incident_id ASC LIMIT ?3",
            )?;
            let values = statement
                .query_map(
                    params![root_run_id.as_str(), after_incident_id.as_deref(), limit + 1],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>();
            values
        })?;
        let has_more = ids.len() > limit as usize;
        let ids = ids.into_iter().take(limit as usize).collect::<Vec<_>>();
        let incidents = ids
            .iter()
            .map(|id| load_incident(&connection, id))
            .collect::<SupervisorResult<Vec<_>>>()?;
        Ok(IncidentPage {
            next_cursor: has_more.then(|| ids.last().cloned()).flatten(),
            incidents,
            has_more,
        })
    }

    pub fn resolve_incident(
        &self,
        request: ResolveIncidentRequest,
    ) -> SupervisorResult<IncidentRecord> {
        with_immediate_transaction(self, |tx| {
            validate_required_text(&request.incident_id, 128, "incident id")?;
            validate_text(&request.note, MAX_NOTES_BYTES, "incident resolution note")?;
            let resolution_value = json_object([
                ("incident_id", Value::String(request.incident_id.clone())),
                (
                    "root_run_id",
                    Value::String(request.root_run_id.to_string()),
                ),
                (
                    "worker_session_id",
                    Value::String(request.worker_session_id.to_string()),
                ),
                (
                    "expected_control_revision",
                    Value::Number(request.expected_control_revision.into()),
                ),
                (
                    "resolution",
                    Value::String(request.resolution.as_str().to_string()),
                ),
                ("note", Value::String(request.note.clone())),
            ]);
            let (_, resolution_hash) =
                hash_json(&resolution_value, MAX_INBOX_RESULT_BYTES, "incident resolution")?;
            let incident = load_incident(tx, &request.incident_id)?;
            if incident.root_run_id != request.root_run_id {
                return Err(SupervisorError::InvalidParent);
            }
            if incident.resolution_hash.as_deref() == Some(resolution_hash.as_str()) {
                return Ok(incident);
            }
            if !matches!(incident.state.as_str(), "open" | "retry") {
                return Err(SupervisorError::IdempotencyConflict);
            }
            validate_incident_resolution(incident.kind, request.resolution)?;
            let (_, _, control_revision, _) =
                require_root_owner(tx, &request.root_run_id, &request.worker_session_id)?;
            if control_revision != request.expected_control_revision {
                return Err(SupervisorError::StaleControlRevision);
            }
            reconcile_incident_source_tx(tx, &incident, request.resolution)?;
            if !incident_is_reconciled_tx(tx, &incident)? {
                return Err(SupervisorError::GateOpen);
            }
            let next_state = match request.resolution {
                IncidentResolution::Resolve => "resolved",
                IncidentResolution::Reject => "rejected",
                IncidentResolution::Dismiss => "dismissed",
                IncidentResolution::Retry => "retry",
            };
            storage(tx.execute(
                "UPDATE supervisor_incidents SET state = ?1, resolution_hash = ?2,
                        resolved_at = CURRENT_TIMESTAMP WHERE incident_id = ?3
                          AND state IN ('open','retry')",
                params![next_state, resolution_hash, request.incident_id],
            ))?;
            increment_control_revision_tx(
                tx,
                &request.root_run_id,
                request.expected_control_revision,
            )?;
            insert_event_tx(
                tx,
                &request.root_run_id,
                None,
                None,
                &format!("incident:{}:{}", request.incident_id, next_state),
                "incident_resolved",
                &json_object([
                    ("incident_id", Value::String(request.incident_id.clone())),
                    ("state", Value::String(next_state.to_string())),
                    ("resolution_hash", Value::String(resolution_hash)),
                ]),
            )?;
            try_resume_root_tx(tx, &request.root_run_id)?;
            load_incident(tx, &request.incident_id)
        })
    }
}
