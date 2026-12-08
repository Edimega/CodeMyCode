impl DbManager {
    pub fn begin_run_tool(&self, request: BeginRunToolRequest) -> SupervisorResult<RunToolRecord> {
        with_immediate_transaction(self, |tx| {
            validate_operation_key(&request.operation_key, "operation key")?;
            validate_required_text(&request.tool_name, 256, "tool name")?;
            let (_input_json, input_hash) =
                hash_json(&request.input, MAX_EVENT_PAYLOAD_BYTES, "tool input")?;
            let existing: Option<(i64, String, Option<String>, i64, String, String)> = storage(
                tx.query_row(
                    "SELECT id, COALESCE(input_hash, ''), agent_run_id, objective_revision, tool_name, status
                 FROM tool_calls WHERE root_run_id = ?1 AND operation_key = ?2",
                    params![request.root_run_id.as_str(), request.operation_key],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional(),
            )?;
            if let Some((id, stored_input, stored_agent, stored_objective, stored_tool, _status)) =
                existing
            {
                if stored_agent.as_deref() != Some(request.agent_run_id.as_str())
                    || stored_input != input_hash
                    || stored_objective != request.objective_revision
                    || stored_tool != request.tool_name
                {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                let owner = durable_agent_owner(
                    tx,
                    &request.agent_run_id,
                    &request.worker_session_id,
                )?;
                if owner.root_run_id != request.root_run_id
                    || owner.objective_revision != request.objective_revision
                {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                return load_run_tool(tx, id);
            }
            let agent = agent_owner_running_for_new_work(
                tx,
                &request.agent_run_id,
                &request.worker_session_id,
            )?;
            if agent.root_run_id != request.root_run_id
                || agent.objective_revision != request.objective_revision
                || agent.execution_status == AgentExecutionStatus::Superseded
                || !matches!(
                    agent.execution_status,
                    AgentExecutionStatus::Running | AgentExecutionStatus::Waiting
                )
            {
                return Err(SupervisorError::ReviewConflict);
            }
            if agent.budgets.max_tool_calls != 0
                && agent.usage.tool_calls >= agent.budgets.max_tool_calls
            {
                return Err(SupervisorError::Validation(
                    "tool call budget is exhausted".to_string(),
                ));
            }
            let reserved_tool_calls = agent
                .usage
                .tool_calls
                .checked_add(1)
                .filter(|value| *value <= MAX_COUNTER)
                .ok_or_else(|| {
                    SupervisorError::Validation("tool call usage overflow".to_string())
                })?;
            let changed = storage(tx.execute(
                "UPDATE agent_runs SET used_tool_calls = ?1, updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = ?2 AND root_run_id = ?3
                   AND state_revision = ?4 AND execution_status IN ('running','waiting')",
                params![
                    reserved_tool_calls,
                    request.agent_run_id.as_str(),
                    request.root_run_id.as_str(),
                    agent.state_revision,
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::StaleStateRevision);
            }
            let (chat_id, turn_id): (Option<String>, Option<i64>) = storage(tx.query_row(
                "SELECT chat_id, turn_id FROM orchestrator_runs WHERE root_run_id = ?1",
                params![request.root_run_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ))?;
            storage(tx.execute(
                "INSERT INTO tool_calls
                 (chat_id, turn_id, agent_id, tool_name, input, output, status, evidence_json,
                  root_run_id, agent_run_id, objective_revision, operation_key, effect_phase,
                  input_hash, output_hash, started_at)
                 VALUES (?1, ?2, ?3, ?4, '{}', '{}', 'running', NULL, ?5, ?6, ?7, ?8, 'running', ?9, ?10, CURRENT_TIMESTAMP)",
                params![
                    chat_id,
                    turn_id,
                    agent.agent_id,
                    request.tool_name,
                    request.root_run_id.as_str(),
                    request.agent_run_id.as_str(),
                    request.objective_revision,
                    request.operation_key,
                    input_hash.clone(),
                    hash_bytes(b"{}"),
                ],
            ))?;
            let tool_id = tx.last_insert_rowid();
            let payload = json_object([
                (
                    "operation_key",
                    Value::String(request.operation_key.clone()),
                ),
                ("tool_name", Value::String(request.tool_name.clone())),
                (
                    "agent_run_id",
                    Value::String(request.agent_run_id.to_string()),
                ),
                (
                    "objective_revision",
                    Value::Number(request.objective_revision.into()),
                ),
                ("input_hash", Value::String(input_hash)),
                (
                    "effect_phase",
                    Value::String(EffectPhase::Running.as_str().to_string()),
                ),
            ]);
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!("tool:{}:running", request.operation_key),
                "tool_started",
                &payload,
            )?;
            load_run_tool(tx, tool_id)
        })
    }

    pub fn finish_run_tool(
        &self,
        request: FinishRunToolRequest,
    ) -> SupervisorResult<RunToolRecord> {
        with_immediate_transaction(self, |tx| {
            validate_operation_key(&request.operation_key, "operation key")?;
            if request.phase == EffectPhase::Running {
                return Err(SupervisorError::Validation(
                    "tool finish must be terminal".to_string(),
                ));
            }
            let (_outcome_json, outcome_hash) =
                hash_json(&request.outcome, MAX_EVENT_PAYLOAD_BYTES, "tool outcome")?;
            let (_evidence_json, evidence_hash) =
                hash_json(&request.evidence, MAX_EVIDENCE_BYTES, "tool evidence")?;
            let row: Option<(
                i64,
                Option<String>,
                Option<String>,
                Option<String>,
                i64,
                String,
                Option<String>,
                String,
                Option<String>,
            )> = storage(
                tx.query_row(
                    "SELECT id, output_hash, evidence_hash, evidence_json, objective_revision, effect_phase,
                        agent_run_id, status, completed_at
                 FROM tool_calls WHERE root_run_id = ?1 AND operation_key = ?2",
                    params![request.root_run_id.as_str(), request.operation_key],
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
                )
                .optional(),
            )?;
            let Some((
                tool_id,
                stored_output_hash,
                stored_evidence_hash,
                _stored_evidence,
                stored_objective,
                stored_phase,
                stored_agent,
                _stored_status,
                _completed_at,
            )) = row
            else {
                return Err(SupervisorError::NotFound(
                    "Supervisor tool call".to_string(),
                ));
            };
            if stored_agent.as_deref() != Some(request.agent_run_id.as_str())
                || stored_objective != request.objective_revision
            {
                return Err(SupervisorError::ReviewConflict);
            }
            let owner = durable_agent_owner(
                tx,
                &request.agent_run_id,
                &request.worker_session_id,
            )?;
            if owner.root_run_id != request.root_run_id
                || owner.objective_revision != request.objective_revision
            {
                return Err(SupervisorError::ReviewConflict);
            }
            let terminal_status = request.phase.as_str();
            if stored_phase.as_str() != EffectPhase::Running.as_str() {
                if stored_phase.as_str() == terminal_status
                    && stored_output_hash.as_deref() == Some(outcome_hash.as_str())
                    && stored_evidence_hash.as_deref() == Some(evidence_hash.as_str())
                {
                    return load_run_tool(tx, tool_id);
                }
                return Err(SupervisorError::IdempotencyConflict);
            }
            let agent = owner;
            if agent.root_run_id != request.root_run_id
                || agent.objective_revision != request.objective_revision
                || agent.execution_status == AgentExecutionStatus::Superseded
            {
                return Err(SupervisorError::ReviewConflict);
            }
            let changed = storage(tx.execute(
                "UPDATE tool_calls SET output = '{}', status = ?1, evidence_json = NULL,
                        output_hash = ?2, evidence_hash = ?3, effect_phase = ?4,
                        completed_at = CURRENT_TIMESTAMP
                 WHERE id = ?5 AND root_run_id = ?6 AND agent_run_id = ?7
                   AND objective_revision = ?8 AND effect_phase = 'running'",
                params![
                    terminal_status,
                    outcome_hash.clone(),
                    evidence_hash.clone(),
                    terminal_status,
                    tool_id,
                    request.root_run_id.as_str(),
                    request.agent_run_id.as_str(),
                    request.objective_revision,
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::IdempotencyConflict);
            }
            let payload = json_object([
                (
                    "operation_key",
                    Value::String(request.operation_key.clone()),
                ),
                ("effect_phase", Value::String(terminal_status.to_string())),
                ("outcome_hash", Value::String(outcome_hash.clone())),
                ("evidence_hash", Value::String(evidence_hash.clone())),
            ]);
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!("tool:{}:{}", request.operation_key, terminal_status),
                "tool_finished",
                &payload,
            )?;
            if request.phase == EffectPhase::Unknown {
                let incident_value = json_object([
                    ("root_run_id", Value::String(request.root_run_id.to_string())),
                    (
                        "agent_run_id",
                        Value::String(request.agent_run_id.to_string()),
                    ),
                    ("operation_key", Value::String(request.operation_key.clone())),
                    ("outcome_hash", Value::String(outcome_hash.clone())),
                    ("evidence_hash", Value::String(evidence_hash.clone())),
                ]);
                let (_, incident_hash) =
                    hash_json(&incident_value, MAX_INBOX_PAYLOAD_BYTES, "tool incident")?;
                open_incident_tx(
                    tx,
                    &request.root_run_id,
                    IncidentKind::ToolUnknown,
                    &request.operation_key,
                    &incident_hash,
                )?;
                park_root_needs_review_tx(tx, &request.root_run_id, "tool_unknown")?;
            }
            load_run_tool(tx, tool_id)
        })
    }

    pub fn record_model_attempt(
        &self,
        request: RecordModelAttemptRequest,
    ) -> SupervisorResult<ModelAttemptRecord> {
        with_immediate_transaction(self, |tx| {
            validate_operation_key(&request.idempotency_key, "model attempt idempotency key")?;
            if let Some(reason) = &request.fallback_reason {
                validate_text(reason, MAX_NOTES_BYTES, "fallback reason")?;
            }
            let route = route_value(&request.route)?;
            let (_result_json, result_hash) = hash_json(
                &request.result,
                MAX_INBOX_RESULT_BYTES,
                "model attempt result",
            )?;
            let request_value = json_object([
                (
                    "root_run_id",
                    Value::String(request.root_run_id.to_string()),
                ),
                (
                    "agent_run_id",
                    Value::String(request.agent_run_id.to_string()),
                ),
                (
                    "objective_revision",
                    Value::Number(request.objective_revision.into()),
                ),
                (
                    "idempotency_key",
                    Value::String(request.idempotency_key.clone()),
                ),
                ("route", route),
                (
                    "fallback_reason",
                    request
                        .fallback_reason
                        .clone()
                        .map_or(Value::Null, Value::String),
                ),
            ]);
            let (_, request_hash) = hash_json(
                &request_value,
                MAX_INBOX_PAYLOAD_BYTES,
                "model attempt request",
            )?;
            let existing: Option<(i64, String, String, String, String)> = storage(
                tx.query_row(
                    "SELECT model_attempt_id, request_hash, state, result_hash, agent_run_id FROM model_attempts
                 WHERE root_run_id = ?1 AND idempotency_key = ?2",
                    params![request.root_run_id.as_str(), request.idempotency_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .optional(),
            )?;
            if let Some((id, stored_hash, stored_state, stored_result_hash, stored_agent)) = existing {
                if stored_agent != request.agent_run_id.as_str() || stored_hash != request_hash {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                let owner = durable_agent_owner(
                    tx,
                    &request.agent_run_id,
                    &request.worker_session_id,
                )?;
                if owner.root_run_id != request.root_run_id
                    || owner.objective_revision != request.objective_revision
                {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                let current_state = parse_model_attempt_state(&stored_state)?;
                if current_state == ModelAttemptState::Started
                    && request.state != ModelAttemptState::Started
                {
                    let stored_result_json = canonical_json(
                        &json_object([("sha256", Value::String(result_hash.clone()))]),
                        MAX_INBOX_RESULT_BYTES,
                        "redacted model attempt result",
                    )?;
                    storage(tx.execute(
                        "UPDATE model_attempts SET state = ?1, result_json = ?2, result_hash = ?3,
                                completed_at = CURRENT_TIMESTAMP
                         WHERE model_attempt_id = ?4 AND state = 'started'",
                        params![request.state.as_str(), stored_result_json, result_hash, id],
                    ))?;
                    let event_payload = json_object([
                        (
                            "idempotency_key",
                            Value::String(request.idempotency_key.clone()),
                        ),
                        ("state", Value::String(request.state.as_str().to_string())),
                        ("result_hash", Value::String(result_hash.clone())),
                    ]);
                    insert_event_tx(
                        tx,
                        &request.root_run_id,
                        Some(&request.agent_run_id),
                        None,
                        &format!("model:{}:terminal", request.idempotency_key),
                        "model_attempt_terminal",
                        &event_payload,
                    )?;
                    if request.state == ModelAttemptState::Unknown {
                        open_incident_tx(
                            tx,
                            &request.root_run_id,
                            IncidentKind::ModelUnknown,
                            &request.idempotency_key,
                            &request_hash,
                        )?;
                        park_root_needs_review_tx(
                            tx,
                            &request.root_run_id,
                            "model_attempt_unknown",
                        )?;
                        insert_outbox_tx(
                            tx,
                            &request.root_run_id,
                            Some(&request.agent_run_id),
                            OutboxSignalKind::NeedsReview,
                            "model_attempt_unknown",
                            &format!("model:needs_review:{}", request.idempotency_key),
                            &json_object([(
                                "idempotency_key",
                                Value::String(request.idempotency_key.clone()),
                            )]),
                        )?;
                    }
                    return load_model_attempt(tx, id);
                }
                if current_state == request.state && stored_result_hash == result_hash {
                    return load_model_attempt(tx, id);
                }
                return Err(SupervisorError::IdempotencyConflict);
            }
            let agent = agent_owner_running_for_new_work(
                tx,
                &request.agent_run_id,
                &request.worker_session_id,
            )?;
            if agent.root_run_id != request.root_run_id
                || agent.objective_revision != request.objective_revision
                || !matches!(
                    agent.execution_status,
                    AgentExecutionStatus::Running | AgentExecutionStatus::Waiting
                )
            {
                return Err(SupervisorError::ReviewConflict);
            }
            if request.state != ModelAttemptState::Started {
                return Err(SupervisorError::ReviewConflict);
            }
            let stored_result_json = canonical_json(
                &json_object([("sha256", Value::String(result_hash.clone()))]),
                MAX_INBOX_RESULT_BYTES,
                "redacted model attempt result",
            )?;
            let durable_fallback_reason = request
                .fallback_reason
                .as_deref()
                .map(|reason| format!("sha256:{}", hash_bytes(reason.as_bytes())));
            let completed = request.state != ModelAttemptState::Started;
            let insert_sql = if completed {
                "INSERT INTO model_attempts
                 (request_hash, root_run_id, agent_run_id, objective_revision,
                  idempotency_key, connection_id, provider, model, route_source,
                  fallback_reason, state, result_json, result_hash, completed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, CURRENT_TIMESTAMP)"
            } else {
                "INSERT INTO model_attempts
                 (request_hash, root_run_id, agent_run_id, objective_revision,
                  idempotency_key, connection_id, provider, model, route_source,
                  fallback_reason, state, result_json, result_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
            };
            storage(tx.execute(
                insert_sql,
                params![
                    request_hash,
                    request.root_run_id.as_str(),
                    request.agent_run_id.as_str(),
                    request.objective_revision,
                    request.idempotency_key,
                    request.route.connection_id,
                    request.route.provider,
                    request.route.model,
                    request.route.route_source.as_str(),
                    durable_fallback_reason,
                    request.state.as_str(),
                    stored_result_json,
                    result_hash,
                ],
            ))?;
            let id = tx.last_insert_rowid();
            let payload = json_object([
                (
                    "idempotency_key",
                    Value::String(request.idempotency_key.clone()),
                ),
                ("state", Value::String(request.state.as_str().to_string())),
                ("result_hash", Value::String(result_hash)),
                (
                    "route_source",
                    Value::String(request.route.route_source.as_str().to_string()),
                ),
            ]);
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!(
                    "model:{}:{}",
                    request.idempotency_key,
                    request.state.as_str()
                ),
                "model_attempt_recorded",
                &payload,
            )?;
            if request.state == ModelAttemptState::Unknown {
                open_incident_tx(
                    tx,
                    &request.root_run_id,
                    IncidentKind::ModelUnknown,
                    &request.idempotency_key,
                    &request_hash,
                )?;
                park_root_needs_review_tx(
                    tx,
                    &request.root_run_id,
                    "model_attempt_unknown",
                )?;
                insert_outbox_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.agent_run_id),
                    OutboxSignalKind::NeedsReview,
                    "model_attempt_unknown",
                    &format!("model:needs_review:{}", request.idempotency_key),
                    &json_object([(
                        "idempotency_key",
                        Value::String(request.idempotency_key.clone()),
                    )]),
                )?;
            }
            load_model_attempt(tx, id)
        })
    }

    pub fn record_usage_delta(
        &self,
        request: RecordUsageDeltaRequest,
    ) -> SupervisorResult<AgentRunRecord> {
        with_immediate_transaction(self, |tx| {
            validate_operation_key(&request.idempotency_key, "usage idempotency key")?;
            request.delta.validate()?;
            if request.delta.tool_calls != 0 {
                return Err(SupervisorError::Validation(
                    "tool_calls usage is reserved by begin_run_tool and must be zero in deltas"
                        .to_string(),
                ));
            }
            let delta_value = serde_json::to_value(&request.delta).map_err(|_| {
                SupervisorError::Validation("usage delta cannot be serialized".to_string())
            })?;
            let request_value = json_object([
                (
                    "root_run_id",
                    Value::String(request.root_run_id.to_string()),
                ),
                (
                    "agent_run_id",
                    Value::String(request.agent_run_id.to_string()),
                ),
                (
                    "objective_revision",
                    Value::Number(request.objective_revision.into()),
                ),
                (
                    "idempotency_key",
                    Value::String(request.idempotency_key.clone()),
                ),
                ("delta", delta_value),
            ]);
            let (_, request_hash) =
                hash_json(&request_value, MAX_INBOX_PAYLOAD_BYTES, "usage request")?;
            let existing: Option<(String, String)> = storage(tx.query_row(
                "SELECT request_hash, agent_run_id FROM usage_deltas
                 WHERE root_run_id = ?1 AND idempotency_key = ?2",
                params![request.root_run_id.as_str(), request.idempotency_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional())?;
            if let Some((stored_hash, stored_agent)) = existing {
                if stored_agent != request.agent_run_id.as_str() || stored_hash != request_hash {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                let owner = durable_agent_owner(
                    tx,
                    &request.agent_run_id,
                    &request.worker_session_id,
                )?;
                if owner.root_run_id != request.root_run_id
                    || owner.objective_revision != request.objective_revision
                {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                return Ok(owner);
            }
            let agent =
                agent_owner_and_current(tx, &request.agent_run_id, &request.worker_session_id)?;
            if agent.root_run_id != request.root_run_id
                || agent.objective_revision != request.objective_revision
                || agent.execution_status.is_terminal()
                || agent.execution_status == AgentExecutionStatus::Superseded
            {
                return Err(SupervisorError::ReviewConflict);
            }
            let next = UsageTotals {
                input_tokens: usage_next(
                    agent.usage.input_tokens,
                    request.delta.input_tokens,
                    "input token usage",
                )?,
                output_tokens: usage_next(
                    agent.usage.output_tokens,
                    request.delta.output_tokens,
                    "output token usage",
                )?,
                total_tokens: usage_next(
                    agent.usage.total_tokens,
                    request.delta.total_tokens,
                    "total token usage",
                )?,
                steps: usage_next(agent.usage.steps, request.delta.steps, "step usage")?,
                tool_calls: usage_next(
                    agent.usage.tool_calls,
                    request.delta.tool_calls,
                    "tool usage",
                )?,
                files: usage_next(agent.usage.files, request.delta.files, "file usage")?,
                elapsed_ms: usage_next(
                    agent.usage.elapsed_ms,
                    request.delta.elapsed_ms,
                    "elapsed usage",
                )?,
            };
            let budget_exceeded = [
                (agent.budgets.max_input_tokens, next.input_tokens),
                (agent.budgets.max_output_tokens, next.output_tokens),
                (agent.budgets.max_total_tokens, next.total_tokens),
                (agent.budgets.max_steps, next.steps),
                (agent.budgets.max_tool_calls, next.tool_calls),
                (agent.budgets.max_files, next.files),
                (agent.budgets.max_duration_ms, next.elapsed_ms),
            ]
            .into_iter()
            .any(|(budget, used)| budget != 0 && used > budget);
            storage(tx.execute(
                "INSERT INTO usage_deltas
                 (request_hash, root_run_id, agent_run_id, objective_revision, idempotency_key,
                  input_tokens, output_tokens, total_tokens, steps, tool_calls, files, elapsed_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    request_hash,
                    request.root_run_id.as_str(),
                    request.agent_run_id.as_str(),
                    request.objective_revision,
                    request.idempotency_key,
                    request.delta.input_tokens,
                    request.delta.output_tokens,
                    request.delta.total_tokens,
                    request.delta.steps,
                    request.delta.tool_calls,
                    request.delta.files,
                    request.delta.elapsed_ms,
                ],
            ))?;
            let changed = storage(tx.execute(
                "UPDATE agent_runs SET used_input_tokens = ?1, used_output_tokens = ?2,
                        used_total_tokens = ?3, used_steps = ?4, used_tool_calls = ?5,
                        used_files = ?6, elapsed_ms = ?7, updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = ?8 AND root_run_id = ?9 AND objective_revision = ?10
                   AND worker_session_id = ?11 AND execution_status IN ('queued','running','waiting','cancelling')",
                params![
                    next.input_tokens,
                    next.output_tokens,
                    next.total_tokens,
                    next.steps,
                    next.tool_calls,
                    next.files,
                    next.elapsed_ms,
                    request.agent_run_id.as_str(),
                    request.root_run_id.as_str(),
                    request.objective_revision,
                    request.worker_session_id.as_str(),
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::WorkerOwned);
            }
            let payload = json_object([
                (
                    "idempotency_key",
                    Value::String(request.idempotency_key.clone()),
                ),
                ("input_tokens", Value::Number(next.input_tokens.into())),
                ("output_tokens", Value::Number(next.output_tokens.into())),
                ("total_tokens", Value::Number(next.total_tokens.into())),
                ("steps", Value::Number(next.steps.into())),
                ("tool_calls", Value::Number(next.tool_calls.into())),
                ("files", Value::Number(next.files.into())),
                ("elapsed_ms", Value::Number(next.elapsed_ms.into())),
            ]);
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.agent_run_id),
                None,
                &format!("usage:{}", request.idempotency_key),
                "usage_recorded",
                &payload,
            )?;
            if budget_exceeded {
                open_incident_tx(
                    tx,
                    &request.root_run_id,
                    IncidentKind::Budget,
                    &format!("{}:{}", request.agent_run_id, request.idempotency_key),
                    &request_hash,
                )?;
                let next_agent_revision = agent.state_revision.checked_add(1).ok_or_else(|| {
                    SupervisorError::Validation("agent state revision overflow".to_string())
                })?;
                storage(tx.execute(
                    "UPDATE agent_runs SET execution_status = 'cancelling', state_revision = ?1,
                            cancel_cause = COALESCE(cancel_cause, 'timeout'), updated_at = CURRENT_TIMESTAMP
                     WHERE agent_run_id = ?2 AND execution_status IN ('queued','running','waiting','cancelling')",
                    params![next_agent_revision, request.agent_run_id.as_str()],
                ))?;
                insert_event_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.agent_run_id),
                    None,
                    &format!(
                        "agent:{}:budget:{}",
                        request.agent_run_id, next_agent_revision
                    ),
                    "agent_budget_exceeded",
                    &json_object([
                        (
                            "agent_run_id",
                            Value::String(request.agent_run_id.to_string()),
                        ),
                        ("state_revision", Value::Number(next_agent_revision.into())),
                    ]),
                )?;
                let root = load_root_summary(tx, &request.root_run_id)?;
                if root.status != RootStatus::NeedsReview {
                    let next_root_revision =
                        root.state_revision.checked_add(1).ok_or_else(|| {
                            SupervisorError::Validation("root state revision overflow".to_string())
                        })?;
                    storage(tx.execute(
                        "UPDATE orchestrator_runs SET status = 'needs_review', state_revision = ?1,
                                updated_at = CURRENT_TIMESTAMP
                         WHERE root_run_id = ?2 AND state_revision = ?3",
                        params![
                            next_root_revision,
                            request.root_run_id.as_str(),
                            root.state_revision
                        ],
                    ))?;
                }
                // Keep a durable reason even when another incident already parked the root in
                // NeedsReview; the idempotency key makes this retry-safe.
                insert_outbox_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.agent_run_id),
                    OutboxSignalKind::CancelAgent,
                    cancellation_cause_to_db(Some(CancellationCause::Timeout)).ok_or_else(|| {
                        SupervisorError::CorruptData(
                            "invalid persisted budget cancellation cause".to_string(),
                        )
                    })?,
                    &format!("budget:cancel:{}", request.idempotency_key),
                    &json_object([(
                        "agent_run_id",
                        Value::String(request.agent_run_id.to_string()),
                    )]),
                )?;
                insert_outbox_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.agent_run_id),
                    OutboxSignalKind::NeedsReview,
                    "budget_exceeded",
                    &format!("budget:needs_review:{}", request.idempotency_key),
                    &json_object([(
                        "agent_run_id",
                        Value::String(request.agent_run_id.to_string()),
                    )]),
                )?;
            }
            load_agent_record(tx, &request.agent_run_id)
        })
    }
}

impl DbManager {
    /// Replays a reassignment result after the initial response was lost. The durable successor
    /// is the idempotency witness; no cleanup capability is accepted or reconstructed here.
    pub fn retry_reassignment(
        &self,
        request: ReassignmentRetryRequest,
    ) -> SupervisorResult<(AgentRunRecord, PostCommitSignals)> {
        with_immediate_transaction(self, |tx| {
            validate_worker_id(&request.worker_session_id)?;
            let (root_status, owner, _, _, _) =
                root_owner_and_state(tx, &request.root_run_id)?;
            if owner.as_ref() != Some(&request.worker_session_id) {
                return Err(SupervisorError::WorkerOwned);
            }
            let existing: Option<(String, String, Option<String>)> = storage(
                tx.query_row(
                    "SELECT agent_run_id, root_run_id, reassignment_request_hash
                     FROM agent_runs WHERE supersedes_agent_run_id = ?1 LIMIT 1",
                    params![request.agent_run_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional(),
            )?;
            let Some((existing_raw, existing_root, request_hash)) = existing else {
                return Err(SupervisorError::NotFound("reassignment successor".to_string()));
            };
            if existing_root != request.root_run_id.as_str()
                || existing_raw != request.successor_agent_run_id.as_str()
            {
                return Err(SupervisorError::IdempotencyConflict);
            }
            let request_hash = request_hash.ok_or_else(|| {
                SupervisorError::CorruptData(
                    "reassignment successor is missing its request hash".to_string(),
                )
            })?;
            validate_hash(&request_hash, "reassignment request hash")?;
            let successor = load_agent_record(
                tx,
                &AgentRunId::new(&existing_raw).map_err(SupervisorError::from)?,
            )?;
            if successor.supersedes_agent_run_id.as_ref() != Some(&request.agent_run_id)
                || successor.root_run_id != request.root_run_id
            {
                return Err(SupervisorError::CorruptData(
                    "reassignment successor identity does not match its durable link".to_string(),
                ));
            }
            // `root_status` is intentionally not a liveness gate: this path exists precisely for
            // a response lost after the original transaction, including after root closure.
            let _ = root_status;
            Ok((
                successor,
                PostCommitSignals {
                    terminal_completion_agent_run_ids: vec![request.agent_run_id],
                    ..PostCommitSignals::default()
                },
            ))
        })
    }

    pub fn supersede_and_begin_reassignment(
        &self,
        request: ReassignmentRequest,
    ) -> SupervisorResult<(AgentRunRecord, PostCommitSignals)> {
        let result = with_immediate_transaction(
            self,
            |tx| -> SupervisorResult<SupervisorResult<(AgentRunRecord, PostCommitSignals)>> {
                request
                    .new_route
                    .validate()
                    .map_err(|message| SupervisorError::Validation(message.to_string()))?;
                if request.new_route.route_source != RouteSource::Reassignment {
                    return Err(SupervisorError::Validation(
                        "a reassignment successor must use route_source=reassignment".to_string(),
                    ));
                }
                let reassignment_value = json_object([
                    ("root_run_id", Value::String(request.root_run_id.to_string())),
                    ("agent_run_id", Value::String(request.agent_run_id.to_string())),
                    (
                        "successor_agent_run_id",
                        Value::String(request.successor_agent_run_id.to_string()),
                    ),
                    (
                        "worker_session_id",
                        Value::String(request.worker_session_id.to_string()),
                    ),
                    (
                        "expected_state_revision",
                        Value::Number(request.expected_state_revision.into()),
                    ),
                    (
                        "expected_control_revision",
                        Value::Number(request.expected_control_revision.into()),
                    ),
                    (
                        "new_route",
                        serde_json::to_value(&request.new_route).map_err(|_| {
                            SupervisorError::Validation("reassignment route cannot be serialized".to_string())
                        })?,
                    ),
                    (
                        "cleanup",
                        json_object([
                            ("agent_run_id", Value::String(request.cleanup.agent_run_id().to_string())),
                            ("root_run_id", Value::String(request.cleanup.root_run_id().to_string())),
                            ("state_revision", Value::Number(request.cleanup.state_revision().into())),
                            ("control_revision", Value::Number(request.cleanup.control_revision().into())),
                            ("proof_hash", Value::String(hash_bytes(request.cleanup.proof_hash()))),
                        ]),
                    ),
                ]);
                let (_, reassignment_request_hash) =
                    hash_json(&reassignment_value, MAX_INBOX_PAYLOAD_BYTES, "reassignment request")?;
                // Resolve a committed successor before validating the subject's now-terminal
                // state.  This makes a response-lost retry idempotent while retaining the root
                // owner/control fence and the single-successor invariant.
                let existing_successor: Option<(String, String, Option<String>)> = storage(
                    tx.query_row(
                        "SELECT agent_run_id, root_run_id, reassignment_request_hash FROM agent_runs
                         WHERE supersedes_agent_run_id = ?1 LIMIT 1",
                        params![request.agent_run_id.as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional(),
                )?;
                if let Some((existing_raw, existing_root, existing_hash)) = existing_successor {
                    if existing_root != request.root_run_id.as_str() {
                        return Err(SupervisorError::ReviewConflict);
                    }
                    let existing_id =
                        AgentRunId::new(&existing_raw).map_err(SupervisorError::from)?;
                    if existing_id != request.successor_agent_run_id {
                        return Err(SupervisorError::ReviewConflict);
                    }
                    if existing_hash.as_deref() != Some(reassignment_request_hash.as_str()) {
                        return Err(SupervisorError::IdempotencyConflict);
                    }
                    return Ok(Ok((
                        load_agent_record(tx, &existing_id)?,
                        PostCommitSignals {
                            terminal_completion_agent_run_ids: vec![request.agent_run_id.clone()],
                            ..PostCommitSignals::default()
                        },
                    )));
                }
                let (root_status, objective_revision, control_revision, _) =
                    require_root_owner(tx, &request.root_run_id, &request.worker_session_id)?;
                if root_status != RootStatus::Running {
                    return Err(SupervisorError::RootClosed);
                }
                if control_revision != request.expected_control_revision {
                    return Err(SupervisorError::StaleControlRevision);
                }
                let subject =
                    agent_owner_and_current(tx, &request.agent_run_id, &request.worker_session_id)?;
                if subject.root_run_id != request.root_run_id
                    || subject.objective_revision != objective_revision
                    || subject.execution_status != AgentExecutionStatus::Cancelling
                    || subject.state_revision != request.expected_state_revision
                {
                    return Err(SupervisorError::ReviewConflict);
                }
                if let Some(parent_id) = &subject.parent_agent_run_id {
                    let parent = load_agent_record(tx, parent_id)?;
                    if !matches!(
                        parent.execution_status,
                        AgentExecutionStatus::Running | AgentExecutionStatus::Waiting
                    ) {
                        return Err(SupervisorError::ReviewConflict);
                    }
                }
                let active_tools: i64 = storage(tx.query_row(
                    "WITH RECURSIVE descendants(agent_run_id) AS (
                         SELECT ?2
                         UNION ALL
                         SELECT child.agent_run_id FROM agent_runs child
                         JOIN descendants parent ON child.parent_agent_run_id = parent.agent_run_id
                         WHERE child.root_run_id = ?1
                     )
                     SELECT COUNT(*) FROM tool_calls
                     WHERE root_run_id = ?1 AND agent_run_id IN (SELECT agent_run_id FROM descendants)
                       AND effect_phase IN ('running','unknown')",
                    params![request.root_run_id.as_str(), request.agent_run_id.as_str()],
                    |row| row.get(0),
                ))?;
                if active_tools != 0 {
                    return Err(SupervisorError::ReviewConflict);
                }
                if request.cleanup.root_run_id() != &request.root_run_id
                    || request.cleanup.agent_run_id() != &request.agent_run_id
                    || request.cleanup.worker_session_id() != &request.worker_session_id
                    || request.cleanup.state_revision() != request.expected_state_revision
                    || request.cleanup.control_revision() != request.expected_control_revision
                {
                    return Err(SupervisorError::CleanupNotConfirmed);
                }
                storage(tx.execute(
                    "UPDATE agent_runs SET cleanup_status = 'confirmed', cleanup_lifetime = 'strong',
                            cleanup_state_revision = ?1, cleanup_control_revision = ?2,
                            cleanup_proof_hash = ?3, updated_at = CURRENT_TIMESTAMP
                     WHERE agent_run_id = ?4 AND root_run_id = ?5 AND state_revision = ?1
                       AND objective_revision = ?6",
                    params![
                        request.expected_state_revision,
                        request.cleanup.control_revision(),
                        hash_bytes(request.cleanup.proof_hash()),
                        request.agent_run_id.as_str(),
                        request.root_run_id.as_str(),
                        objective_revision,
                    ],
                ))?;
                let root = load_root_summary(tx, &request.root_run_id)?;
                if !request.cleanup.enables_reassignment(&request.agent_run_id)
                    || request.cleanup.status() != ProcessCleanupStatus::Confirmed
                    || request.cleanup.lifetime() != ProcessCleanupLifetime::Strong
                {
                    let next_state_revision =
                        root.state_revision.checked_add(1).ok_or_else(|| {
                            SupervisorError::Validation("root state revision overflow".to_string())
                        })?;
                    let changed = storage(tx.execute(
                        "UPDATE orchestrator_runs SET status = 'needs_review', state_revision = ?1,
                            updated_at = CURRENT_TIMESTAMP
                     WHERE root_run_id = ?2 AND status = ?3 AND state_revision = ?4
                       AND worker_session_id = ?5",
                        params![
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
                    let payload = json_object([
                        (
                            "status",
                            Value::String(RootStatus::NeedsReview.as_str().to_string()),
                        ),
                        (
                            "agent_run_id",
                            Value::String(request.agent_run_id.to_string()),
                        ),
                        ("reason", Value::String("cleanup_not_confirmed".to_string())),
                        ("state_revision", Value::Number(next_state_revision.into())),
                    ]);
                    insert_event_tx(
                        tx,
                        &request.root_run_id,
                        Some(&request.agent_run_id),
                        None,
                        &format!(
                            "root:{}:transition:{}",
                            request.root_run_id, next_state_revision
                        ),
                        "reassignment_cleanup_not_confirmed",
                        &payload,
                    )?;
                    insert_outbox_tx(
                        tx,
                        &request.root_run_id,
                        Some(&request.agent_run_id),
                        OutboxSignalKind::NeedsReview,
                        "cleanup_not_confirmed",
                        &format!("cleanup:needs_review:{}", request.agent_run_id),
                        &json_object([
                            (
                                "agent_run_id",
                                Value::String(request.agent_run_id.to_string()),
                            ),
                            ("reason", Value::String("cleanup_not_confirmed".to_string())),
                        ]),
                    )?;
                    return Ok(Err(SupervisorError::CleanupNotConfirmed));
                }
                let next_subject_revision =
                    subject.state_revision.checked_add(1).ok_or_else(|| {
                        SupervisorError::Validation("agent state revision overflow".to_string())
                    })?;
                let changed = storage(tx.execute(
                    "UPDATE agent_runs SET execution_status = 'superseded', state_revision = ?1,
                        cancel_cause = COALESCE(cancel_cause, 'reassign'),
                        updated_at = CURRENT_TIMESTAMP
                 WHERE agent_run_id = ?2 AND root_run_id = ?3 AND execution_status = 'cancelling'
                   AND state_revision = ?4 AND objective_revision = ?5
                   AND worker_session_id = ?6",
                    params![
                        next_subject_revision,
                        request.agent_run_id.as_str(),
                        request.root_run_id.as_str(),
                        request.expected_state_revision,
                        objective_revision,
                        request.worker_session_id.as_str(),
                    ],
                ))?;
                if changed != 1 {
                    return Err(SupervisorError::WorkerOwned);
                }
                let subject_payload = json_object([
                    (
                        "status",
                        Value::String(AgentExecutionStatus::Superseded.as_str().to_string()),
                    ),
                    (
                        "state_revision",
                        Value::Number(next_subject_revision.into()),
                    ),
                    (
                        "successor_agent_run_id",
                        Value::String(request.successor_agent_run_id.to_string()),
                    ),
                ]);
                insert_event_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.agent_run_id),
                    None,
                    &format!(
                        "agent:{}:transition:{}",
                        request.agent_run_id, next_subject_revision
                    ),
                    "agent_superseded",
                    &subject_payload,
                )?;
                increment_control_revision_tx(
                    tx,
                    &request.root_run_id,
                    request.expected_control_revision,
                )?;
                let (context_json, context_hash) = subject.context_manifest.canonical()?;
                let successor_request = BeginAgentRunRequest {
                    agent_run_id: request.successor_agent_run_id.clone(),
                    root_run_id: request.root_run_id.clone(),
                    assignment_id: subject.assignment_id.clone(),
                    parent_agent_run_id: subject.parent_agent_run_id.clone(),
                    supersedes_agent_run_id: Some(subject.agent_run_id.clone()),
                    agent_id: subject.agent_id.clone(),
                    attempt: subject.attempt.checked_add(1).ok_or_else(|| {
                        SupervisorError::Validation("attempt overflow".to_string())
                    })?,
                    objective_revision,
                    task_summary: subject.task_summary.clone(),
                    context_manifest: subject.context_manifest.clone(),
                    route: request.new_route.clone(),
                    budgets: subject.budgets.clone(),
                    worker_session_id: request.worker_session_id.clone(),
                    review_required_from_agent_run_id: subject
                        .review_required_from_agent_run_id
                        .clone(),
                    priority: subject.priority,
                };
                if successor_request.attempt > MAX_ATTEMPT {
                    return Err(SupervisorError::Validation(
                        "attempt limit reached".to_string(),
                    ));
                }
                let request_value = agent_request_value(&successor_request, &context_json)?;
                let (_, request_hash) = hash_json(
                    &request_value,
                    MAX_INBOX_PAYLOAD_BYTES,
                    "reassignment request",
                )?;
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
                    successor_request.agent_run_id.as_str(),
                    request_hash,
                    successor_request.root_run_id.as_str(),
                    successor_request.assignment_id.as_str(),
                    successor_request.parent_agent_run_id.as_ref().map(AgentRunId::as_str),
                    successor_request.supersedes_agent_run_id.as_ref().map(AgentRunId::as_str),
                    successor_request.agent_id,
                    successor_request.attempt,
                    successor_request.objective_revision,
                    successor_request.task_summary,
                    context_json,
                    context_hash,
                    successor_request.review_required_from_agent_run_id.as_ref().map(AgentRunId::as_str),
                    successor_request.route.connection_id,
                    successor_request.route.provider,
                    successor_request.route.model,
                    successor_request.route.route_source.as_str(),
                    successor_request.budgets.max_input_tokens,
                    successor_request.budgets.max_output_tokens,
                    successor_request.budgets.max_total_tokens,
                    successor_request.budgets.max_steps,
                    successor_request.budgets.max_tool_calls,
                    successor_request.budgets.max_files,
                    successor_request.budgets.max_duration_ms,
                    successor_request.priority,
                    successor_request.worker_session_id.as_str(),
                    heartbeat,
                ],
            ))?;
                storage(tx.execute(
                    "UPDATE agent_runs SET reassignment_request_hash = ?1 WHERE agent_run_id = ?2",
                    params![reassignment_request_hash, successor_request.agent_run_id.as_str()],
                ))?;
                let successor_payload = json_object([
                    (
                        "agent_run_id",
                        Value::String(request.successor_agent_run_id.to_string()),
                    ),
                    (
                        "supersedes_agent_run_id",
                        Value::String(request.agent_run_id.to_string()),
                    ),
                    ("attempt", Value::Number(successor_request.attempt.into())),
                    (
                        "route_source",
                        Value::String(RouteSource::Reassignment.as_str().to_string()),
                    ),
                    (
                        "status",
                        Value::String(AgentExecutionStatus::Queued.as_str().to_string()),
                    ),
                ]);
                insert_event_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.successor_agent_run_id),
                    None,
                    &format!("agent:{}:transition:0", request.successor_agent_run_id),
                    "agent_reassignment_queued",
                    &successor_payload,
                )?;
                insert_outbox_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.agent_run_id),
                    OutboxSignalKind::CancelAgent,
                    "reassign",
                    &format!("reassignment:cancel:{}", request.agent_run_id),
                    &json_object([(
                        "agent_run_id",
                        Value::String(request.agent_run_id.to_string()),
                    )]),
                )?;
                insert_outbox_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.successor_agent_run_id),
                    OutboxSignalKind::WorkAvailable,
                    "reassign_successor",
                    &format!("reassignment:work:{}", request.successor_agent_run_id),
                    &successor_payload,
                )?;
                insert_outbox_tx(
                    tx,
                    &request.root_run_id,
                    Some(&request.agent_run_id),
                    OutboxSignalKind::TerminalCompletion,
                    "superseded",
                    &format!("reassignment:terminal:{}", request.agent_run_id),
                    &subject_payload,
                )?;
                let successor = load_agent_record(tx, &request.successor_agent_run_id)?;
                Ok(Ok((
                    successor,
                    PostCommitSignals {
                        terminal_completion_agent_run_ids: vec![request.agent_run_id.clone()],
                        ..PostCommitSignals::default()
                    },
                )))
            },
        )?;
        result
    }
}
