impl DbManager {
    pub fn submit_supervisor_command(
        &self,
        request: SubmitSupervisorCommandRequest,
    ) -> SupervisorResult<InboxCommand> {
        with_immediate_transaction(self, |tx| {
            let (_payload_value, payload_json, _) = request.payload.canonical()?;
            let (_, request_hash) = command_request_hash(&request)?;
            let existing: Option<(String, String)> = storage(
                tx.query_row(
                    "SELECT command_id, request_hash FROM supervisor_inbox WHERE command_id = ?1",
                    params![request.command_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional(),
            )?;
            if let Some((stored_id, stored_hash)) = existing {
                if stored_hash != request_hash {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                let stored_id = CommandId::new(&stored_id).map_err(SupervisorError::from)?;
                return load_inbox_command(tx, &stored_id);
            }
            let (root_status, _, _, _, _) = root_owner_and_state(tx, &request.root_run_id)?;
            if !root_status.is_live() {
                return Err(SupervisorError::RootClosed);
            }
            if request.expected_objective_revision < 1 || request.expected_control_revision < 0 {
                return Err(SupervisorError::Validation(
                    "expected revisions must be non-negative and objective revision starts at one"
                        .to_string(),
                ));
            }
            if let Some(target) = &request.target_agent_run_id {
                let target_record = load_agent_record(tx, target)?;
                if target_record.root_run_id != request.root_run_id {
                    return Err(SupervisorError::InvalidParent);
                }
            }
            if matches!(
                &request.payload,
                SupervisorCommandPayload::Instruction { .. }
                    | SupervisorCommandPayload::ReplaceObjective { .. }
                    | SupervisorCommandPayload::Reprioritize { .. }
            ) && request.message.is_none()
            {
                return Err(SupervisorError::Validation(
                    "textual Supervisor commands require a message".to_string(),
                ));
            }
            let message_id = if let Some(message) = &request.message {
                message.validate()?;
                let turn_id: Option<i64> = storage(tx.query_row(
                    "SELECT turn_id FROM orchestrator_runs WHERE root_run_id = ?1",
                    params![request.root_run_id.as_str()],
                    |row| row.get(0),
                ))?;
                storage(tx.execute(
                    "INSERT INTO messages (chat_id, turn_id, sender, content)
                     SELECT chat_id, ?1, ?2, ?3 FROM orchestrator_runs WHERE root_run_id = ?4",
                    params![
                        turn_id,
                        message.sender,
                        message.content,
                        request.root_run_id.as_str()
                    ],
                ))?;
                Some(tx.last_insert_rowid())
            } else {
                None
            };
            storage(tx.execute(
                "INSERT INTO supervisor_inbox
                 (command_id, root_run_id, target_agent_run_id, message_id, kind,
                  expected_objective_revision, expected_control_revision, payload_json, state,
                  request_hash, message_was_present)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10)",
                params![
                    request.command_id.as_str(),
                    request.root_run_id.as_str(),
                    request.target_agent_run_id.as_ref().map(AgentRunId::as_str),
                    message_id,
                    request.payload.kind().as_str(),
                    request.expected_objective_revision,
                    request.expected_control_revision,
                    payload_json,
                    request_hash,
                    i64::from(request.message.is_some()),
                ],
            ))?;
            let payload = json_object([
                ("command_id", Value::String(request.command_id.to_string())),
                (
                    "kind",
                    Value::String(request.payload.kind().as_str().to_string()),
                ),
                (
                    "expected_objective_revision",
                    Value::Number(request.expected_objective_revision.into()),
                ),
                (
                    "expected_control_revision",
                    Value::Number(request.expected_control_revision.into()),
                ),
            ]);
            insert_event_tx(
                tx,
                &request.root_run_id,
                request.target_agent_run_id.as_ref(),
                Some(&request.command_id),
                &format!("command:{}:submitted", request.command_id),
                "command_submitted",
                &payload,
            )?;
            insert_outbox_tx(
                tx,
                &request.root_run_id,
                request.target_agent_run_id.as_ref(),
                OutboxSignalKind::InboxAvailable,
                "command_submitted",
                &format!("inbox:{}", request.command_id),
                &json_object([
                    ("command_id", Value::String(request.command_id.to_string())),
                    (
                        "kind",
                        Value::String(request.payload.kind().as_str().to_string()),
                    ),
                ]),
            )?;
            load_inbox_command(tx, &request.command_id)
        })
    }

    pub fn claim_next_supervisor_command(
        &self,
        root_run_id: RootRunId,
        worker_session_id: WorkerSessionId,
    ) -> SupervisorResult<Option<InboxCommand>> {
        with_immediate_transaction(self, |tx| {
            let (_, objective_revision, control_revision, _) =
                require_root_owner(tx, &root_run_id, &worker_session_id)?;
            let processing: i64 = storage(tx.query_row(
                "SELECT COUNT(*) FROM supervisor_inbox WHERE root_run_id = ?1 AND state = 'processing'",
                params![root_run_id.as_str()],
                |row| row.get(0),
            ))?;
            if processing != 0 {
                return Ok(None);
            }
            let pending: Option<String> = storage(
                tx.query_row(
                    "SELECT command_id FROM supervisor_inbox
                 WHERE root_run_id = ?1 AND state = 'pending' ORDER BY seq ASC LIMIT 1",
                    params![root_run_id.as_str()],
                    |row| row.get(0),
                )
                .optional(),
            )?;
            let Some(command_id) = pending else {
                return Ok(None);
            };
            let command_id = CommandId::new(&command_id).map_err(SupervisorError::from)?;
            let command = load_inbox_command(tx, &command_id)?;
            if command.expected_objective_revision != objective_revision
                || command.expected_control_revision != control_revision
            {
                let stale = json_object([
                    (
                        "reason",
                        Value::String("expected revision is stale".to_string()),
                    ),
                    (
                        "objective_revision",
                        Value::Number(objective_revision.into()),
                    ),
                    ("control_revision", Value::Number(control_revision.into())),
                ]);
                let stale_json = command_result_value(&stale)?;
                let stale_hash = hash_bytes(stale_json.as_bytes());
                storage(tx.execute(
                    "UPDATE supervisor_inbox SET state = 'needs_review', result_json = ?1,
                            result_hash = ?2,
                            applied_at = CURRENT_TIMESTAMP
                     WHERE command_id = ?3 AND state = 'pending'",
                    params![stale_json, stale_hash, command_id.as_str()],
                ))?;
                open_incident_tx(
                    tx,
                    &root_run_id,
                    IncidentKind::Inbox,
                    command_id.as_str(),
                    &command.request_hash,
                )?;
                insert_event_tx(
                    tx,
                    &root_run_id,
                    command.target_agent_run_id.as_ref(),
                    Some(&command_id),
                    &format!("command:{}:needs_review", command_id),
                    "command_needs_review",
                    &stale,
                )?;
                let root = load_root_summary(tx, &root_run_id)?;
                if root.status != RootStatus::NeedsReview && root.status.is_live() {
                    let next_state_revision = root.state_revision.checked_add(1).ok_or_else(|| {
                        SupervisorError::Validation("root state revision overflow".to_string())
                    })?;
                    let changed = storage(tx.execute(
                        "UPDATE orchestrator_runs SET status = 'needs_review', state_revision = ?1,
                                updated_at = CURRENT_TIMESTAMP
                         WHERE root_run_id = ?2 AND status = ?3 AND state_revision = ?4",
                        params![
                            next_state_revision,
                            root_run_id.as_str(),
                            root.status.as_str(),
                            root.state_revision,
                        ],
                    ))?;
                    if changed != 1 {
                        return Err(SupervisorError::StaleStateRevision);
                    }
                    insert_event_tx(
                        tx,
                        &root_run_id,
                        None,
                        Some(&command_id),
                        &format!("root:{}:needs_review:{}", root_run_id, next_state_revision),
                        "root_needs_review",
                        &json_object([
                            ("reason", Value::String("command_needs_review".to_string())),
                            ("state_revision", Value::Number(next_state_revision.into())),
                        ]),
                    )?;
                }
                insert_outbox_tx(
                    tx,
                    &root_run_id,
                    command.target_agent_run_id.as_ref(),
                    OutboxSignalKind::NeedsReview,
                    "command_needs_review",
                    &format!("command:needs_review:{}", command_id),
                    &json_object([("command_id", Value::String(command_id.to_string()))]),
                )?;
                return Ok(Some(load_inbox_command(tx, &command_id)?));
            }
            let changed = storage(tx.execute(
                "UPDATE supervisor_inbox SET state = 'processing', claim_worker_session_id = ?1,
                        claimed_at = CURRENT_TIMESTAMP
                 WHERE command_id = ?2 AND state = 'pending'",
                params![worker_session_id.as_str(), command_id.as_str()],
            ))?;
            if changed != 1 {
                return Ok(None);
            }
            let payload = json_object([
                ("command_id", Value::String(command_id.to_string())),
                (
                    "worker_session_id",
                    Value::String(worker_session_id.to_string()),
                ),
            ]);
            insert_event_tx(
                tx,
                &root_run_id,
                command.target_agent_run_id.as_ref(),
                Some(&command_id),
                &format!("command:{}:claimed", command_id),
                "command_claimed",
                &payload,
            )?;
            load_inbox_command(tx, &command_id).map(Some)
        })
    }

    pub fn apply_supervisor_command(
        &self,
        request: ApplySupervisorCommandRequest,
    ) -> SupervisorResult<InboxCommand> {
        let result = with_immediate_transaction(
            self,
            |tx| -> SupervisorResult<SupervisorResult<InboxCommand>> {
                let command = load_inbox_command(tx, &request.command_id)?;
                if command.root_run_id != request.root_run_id {
                    return Ok(Err(SupervisorError::InvalidParent));
                }
                if command.state != InboxState::Processing
                    || command.claim_worker_session_id.as_ref() != Some(&request.worker_session_id)
                {
                    return Ok(Err(SupervisorError::CommandNotClaimed));
                }
                let (root_status, objective_revision, control_revision, _) =
                    require_root_owner(tx, &request.root_run_id, &request.worker_session_id)?;
                if command.expected_objective_revision != objective_revision {
                    let stale = json_object([(
                        "reason",
                        Value::String("stale objective revision".to_string()),
                    )]);
                    let stale_json = command_result_value(&stale)?;
                    mark_command_terminal_tx(
                        tx,
                        &command,
                        InboxState::Rejected,
                        &stale_json,
                        "command_rejected",
                    )?;
                    return Ok(Err(SupervisorError::StaleObjectiveRevision));
                }
                if command.expected_control_revision != control_revision {
                    let stale = json_object([(
                        "reason",
                        Value::String("stale control revision".to_string()),
                    )]);
                    let stale_json = command_result_value(&stale)?;
                    mark_command_terminal_tx(
                        tx,
                        &command,
                        InboxState::Rejected,
                        &stale_json,
                        "command_rejected",
                    )?;
                    return Ok(Err(SupervisorError::StaleControlRevision));
                }
                let payload_json = serde_json::to_string(&command.payload).map_err(|_| {
                    SupervisorError::CorruptData(
                        "command payload could not be re-serialized".to_string(),
                    )
                })?;
                let payload = command_payload_from_json(&payload_json, command.kind)?;
                if matches!(payload, SupervisorCommandPayload::ReplaceObjective { .. })
                    && root_status != RootStatus::Running
                {
                    return Ok(Err(SupervisorError::RootClosed));
                }
                let mut cancelled = Vec::new();
                let should_increment_control = match &payload {
                    SupervisorCommandPayload::CancelRoot => {
                        cancelled = set_root_cancelling_tx(
                            tx,
                            &request.root_run_id,
                            CancellationCause::UserStop,
                        )?;
                        true
                    }
                    SupervisorCommandPayload::CancelInstance { agent_run_id }
                    | SupervisorCommandPayload::ReassignInstance { agent_run_id, .. } => {
                        if command.target_agent_run_id.as_ref() != Some(agent_run_id) {
                            let invalid = json_object([(
                                "reason",
                                Value::String("target does not match payload".to_string()),
                            )]);
                            let invalid_json = command_result_value(&invalid)?;
                            mark_command_terminal_tx(
                                tx,
                                &command,
                                InboxState::Rejected,
                                &invalid_json,
                                "command_rejected",
                            )?;
                            return Ok(Err(SupervisorError::InvalidParent));
                        }
                        let target = load_agent_record(tx, agent_run_id)?;
                        if target.root_run_id != request.root_run_id {
                            let invalid = json_object([(
                                "reason",
                                Value::String("target belongs to another root".to_string()),
                            )]);
                            let invalid_json = command_result_value(&invalid)?;
                            mark_command_terminal_tx(
                                tx,
                                &command,
                                InboxState::Rejected,
                                &invalid_json,
                                "command_rejected",
                            )?;
                            return Ok(Err(SupervisorError::InvalidParent));
                        }
                        let descendants =
                            descendant_agent_ids_tx(tx, &request.root_run_id, agent_run_id)?;
                        for (index, descendant) in descendants.iter().enumerate() {
                            let cause = if index == 0 {
                                if matches!(
                                    &payload,
                                    SupervisorCommandPayload::ReassignInstance { .. }
                                ) {
                                    CancellationCause::Reassign
                                } else {
                                    CancellationCause::UserStop
                                }
                            } else {
                                CancellationCause::ParentCancelled
                            };
                            cancel_agent_tx(tx, descendant, cause)?;
                            cancelled.push(descendant.clone());
                        }
                        true
                    }
                    SupervisorCommandPayload::ReplaceObjective {
                        objective,
                        context_manifest,
                        budgets,
                        budgets_unlimited,
                    } => {
                        validate_required_text(objective, MAX_OBJECTIVE_BYTES, "objective")?;
                        let (context_manifest_json, context_hash) = context_manifest.canonical()?;
                        budgets.validate()?;
                        let pending_handoffs: i64 = storage(tx.query_row(
                            "SELECT COUNT(*) FROM supervisor_handoffs
                             WHERE root_run_id = ?1 AND state = 'pending'",
                            params![request.root_run_id.as_str()],
                            |row| row.get(0),
                        ))?;
                        if pending_handoffs != 0 {
                            return Ok(Err(SupervisorError::OpenRunConflict));
                        }
                        let root = load_root_summary(tx, &request.root_run_id)?;
                        let next_objective_revision =
                            root.objective_revision.checked_add(1).ok_or_else(|| {
                                SupervisorError::Validation(
                                    "objective revision overflow".to_string(),
                                )
                            })?;
                        let next_control_revision =
                            control_revision.checked_add(1).ok_or_else(|| {
                                SupervisorError::Validation("control revision overflow".to_string())
                            })?;
                        let changed = storage(tx.execute(
                        "UPDATE orchestrator_runs SET objective_summary = ?1, objective_revision = ?2,
                                control_revision = ?3, updated_at = CURRENT_TIMESTAMP
                         WHERE root_run_id = ?4 AND objective_revision = ?5 AND control_revision = ?6",
                        params![
                            objective,
                            next_objective_revision,
                            next_control_revision,
                            request.root_run_id.as_str(),
                            root.objective_revision,
                            control_revision,
                        ],
                    ))?;
                        if changed != 1 {
                            let stale = json_object([(
                                "reason",
                                Value::String(
                                    "root revision changed while applying objective".to_string(),
                                ),
                            )]);
                            let stale_json = command_result_value(&stale)?;
                            mark_command_terminal_tx(
                                tx,
                                &command,
                                InboxState::Rejected,
                                &stale_json,
                                "command_rejected",
                            )?;
                            return Ok(Err(SupervisorError::StaleControlRevision));
                        }
                        let old_agents: Vec<String> = storage({
                            let mut statement = tx.prepare(
                                "SELECT agent_run_id FROM agent_runs
                             WHERE root_run_id = ?1 AND objective_revision = ?2
                               AND execution_status IN ('queued','running','waiting','cancelling')",
                            )?;
                            let values = statement
                                .query_map(
                                    params![request.root_run_id.as_str(), root.objective_revision],
                                    |row| row.get(0),
                                )?
                                .collect::<rusqlite::Result<Vec<_>>>();
                            values
                        })?;
                        for raw in old_agents {
                            let agent = AgentRunId::new(&raw).map_err(SupervisorError::from)?;
                            cancel_agent_tx(tx, &agent, CancellationCause::ObjectiveReplaced)?;
                            cancelled.push(agent);
                        }
                        let handoff_value = json_object([
                            ("root_run_id", Value::String(request.root_run_id.to_string())),
                            ("objective_revision", Value::Number(next_objective_revision.into())),
                            ("objective", Value::String(objective.clone())),
                            (
                                "context_manifest",
                                Value::String(context_manifest_json.clone()),
                            ),
                            (
                                "budgets",
                                serde_json::to_value(budgets).map_err(|_| {
                                    SupervisorError::Validation(
                                        "CEO budgets cannot be serialized".to_string(),
                                    )
                                })?,
                            ),
                            ("budgets_unlimited", Value::Bool(*budgets_unlimited)),
                        ]);
                        let (_, handoff_hash) =
                            hash_json(&handoff_value, MAX_INBOX_PAYLOAD_BYTES, "objective handoff")?;
                        storage(tx.execute(
                            "INSERT INTO supervisor_handoffs
                             (root_run_id, objective_revision, request_hash,
                              context_manifest_json, context_hash, max_input_tokens,
                              max_output_tokens, max_total_tokens, max_steps, max_tool_calls,
                              max_files, max_duration_ms, budgets_unlimited, state)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'pending')",
                            params![
                                request.root_run_id.as_str(),
                                next_objective_revision,
                                handoff_hash,
                                context_manifest_json,
                                context_hash,
                                budgets.max_input_tokens,
                                budgets.max_output_tokens,
                                budgets.max_total_tokens,
                                budgets.max_steps,
                                budgets.max_tool_calls,
                                budgets.max_files,
                                budgets.max_duration_ms,
                                i64::from(*budgets_unlimited),
                            ],
                        ))?;
                        false
                    }
                    SupervisorCommandPayload::Reprioritize { priority } => {
                        let Some(target) = command.target_agent_run_id.as_ref() else {
                            let invalid = json_object([(
                                "reason",
                                Value::String("reprioritize requires a target".to_string()),
                            )]);
                            let invalid_json = command_result_value(&invalid)?;
                            mark_command_terminal_tx(
                                tx,
                                &command,
                                InboxState::Rejected,
                                &invalid_json,
                                "command_rejected",
                            )?;
                            return Ok(Err(SupervisorError::InvalidParent));
                        };
                        let target_record = load_agent_record(tx, target)?;
                        if target_record.root_run_id != request.root_run_id
                            || target_record.execution_status != AgentExecutionStatus::Queued
                        {
                            let invalid = json_object([(
                                "reason",
                                Value::String("target is not queued".to_string()),
                            )]);
                            let invalid_json = command_result_value(&invalid)?;
                            mark_command_terminal_tx(
                                tx,
                                &command,
                                InboxState::Rejected,
                                &invalid_json,
                                "command_rejected",
                            )?;
                            return Ok(Err(SupervisorError::InvalidTransition));
                        }
                        storage(tx.execute(
                            "UPDATE agent_runs SET priority = ?, updated_at = CURRENT_TIMESTAMP
                         WHERE agent_run_id = ? AND execution_status = 'queued'",
                            params![priority, target.as_str()],
                        ))?;
                        true
                    }
                    SupervisorCommandPayload::Instruction { .. } => request.plan_changed,
                    SupervisorCommandPayload::StatusQuery => false,
                };
                match &payload {
                    SupervisorCommandPayload::CancelRoot => {
                        let persisted_cause = load_root_summary(tx, &request.root_run_id)?
                            .cancel_cause
                            .unwrap_or(CancellationCause::UserStop);
                        insert_outbox_tx(
                            tx,
                            &request.root_run_id,
                            None,
                            OutboxSignalKind::CancelRoot,
                            cancellation_cause_to_db(Some(persisted_cause)).ok_or_else(|| {
                                SupervisorError::CorruptData(
                                    "invalid persisted root cancellation cause".to_string(),
                                )
                            })?,
                            &format!("cancel:root:{}", command.command_id),
                            &json_object([(
                                "command_id",
                                Value::String(command.command_id.to_string()),
                            )]),
                        )?;
                    }
                    SupervisorCommandPayload::CancelInstance { agent_run_id }
                    | SupervisorCommandPayload::ReassignInstance { agent_run_id, .. } => {
                        let kind = if cancelled.len() > 1 {
                            OutboxSignalKind::CancelSubtree
                        } else {
                            OutboxSignalKind::CancelAgent
                        };
                        for target in &cancelled {
                            let persisted_cause = load_agent_record(tx, target)?
                                .cancel_cause
                                .or_else(|| {
                                    if matches!(
                                        &payload,
                                        SupervisorCommandPayload::ReassignInstance { .. }
                                    ) {
                                        Some(CancellationCause::Reassign)
                                    } else {
                                        Some(CancellationCause::UserStop)
                                    }
                                })
                                .ok_or_else(|| {
                                    SupervisorError::CorruptData(
                                        "cancelled agent has no persisted cancellation cause"
                                            .to_string(),
                                    )
                                })?;
                            insert_outbox_tx(
                                tx,
                                &request.root_run_id,
                                Some(target),
                                kind,
                                cancellation_cause_to_db(Some(persisted_cause)).ok_or_else(|| {
                                    SupervisorError::CorruptData(
                                        "invalid persisted cancellation cause".to_string(),
                                    )
                                })?,
                                &format!("cancel:{}:{}", command.command_id, target),
                                &json_object([
                                    ("command_id", Value::String(command.command_id.to_string())),
                                    ("target_agent_run_id", Value::String(target.to_string())),
                                    (
                                        "requested_agent_run_id",
                                        Value::String(agent_run_id.to_string()),
                                    ),
                                    (
                                        "new_route",
                                        match &payload {
                                            SupervisorCommandPayload::ReassignInstance {
                                                new_route,
                                                ..
                                            } => serde_json::to_value(new_route).map_err(|_| {
                                                SupervisorError::Validation(
                                                    "reassignment route cannot be serialized"
                                                        .to_string(),
                                                )
                                            })?,
                                            _ => Value::Null,
                                        },
                                    ),
                                ]),
                            )?;
                        }
                    }
                    SupervisorCommandPayload::ReplaceObjective { .. } => {
                        for target in &cancelled {
                            insert_outbox_tx(
                                tx,
                                &request.root_run_id,
                                Some(target),
                                OutboxSignalKind::CancelAgent,
                                "objective_replaced",
                                &format!("cancel:objective:{}:{}", command.command_id, target),
                                &json_object([(
                                    "target_agent_run_id",
                                    Value::String(target.to_string()),
                                )]),
                            )?;
                        }
                    }
                    _ => {}
                }
                if should_increment_control
                    && !matches!(payload, SupervisorCommandPayload::ReplaceObjective { .. })
                {
                    increment_control_revision_tx(tx, &request.root_run_id, control_revision)?;
                }
                let result_json = command_result_value(&request.result)?;
                mark_command_terminal_tx(
                    tx,
                    &command,
                    InboxState::Applied,
                    &result_json,
                    "command_applied",
                )?;
                let mut applied = load_inbox_command(tx, &request.command_id)?;
                applied.result = Some(request.result);
                Ok(Ok(applied))
            },
        )?;
        result
    }
}

fn review_successor_if_present(
    tx: &Transaction<'_>,
    subject_agent_run_id: &AgentRunId,
) -> SupervisorResult<Option<AgentRunRecord>> {
    let successor: Option<String> = storage(tx.query_row(
        "SELECT agent_run_id FROM agent_runs WHERE supersedes_agent_run_id = ?1 ORDER BY attempt ASC LIMIT 1",
        params![subject_agent_run_id.as_str()],
        |row| row.get(0),
    ).optional())?;
    successor
        .map(|value| {
            let id = AgentRunId::new(&value).map_err(SupervisorError::from)?;
            load_agent_record(tx, &id)
        })
        .transpose()
}

fn validate_hash(value: &str, field: &'static str) -> SupervisorResult<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(SupervisorError::Validation(format!(
            "{field} must be lowercase SHA-256 hex"
        )));
    }
    Ok(())
}

fn process_review_tx(
    tx: &Transaction<'_>,
    request: &RecordReviewRequest,
) -> SupervisorResult<ReviewOutcome> {
    validate_worker_id(&request.worker_session_id)?;
    validate_non_negative(request.objective_revision, "objective_revision")?;
    if request.objective_revision < 1 {
        return Err(SupervisorError::Validation(
            "objective revision starts at one".to_string(),
        ));
    }
    validate_hash(&request.subject_report_hash, "subject report hash")?;
    validate_hash(&request.subject_evidence_hash, "subject evidence hash")?;
    validate_text(&request.notes, MAX_NOTES_BYTES, "review notes")?;
    let corrected_report = request
        .corrected_report
        .as_ref()
        .map(|value| hash_json(value, MAX_REPORT_BYTES, "corrected report"))
        .transpose()?;
    let corrected_evidence = request
        .corrected_evidence
        .as_ref()
        .map(|value| hash_json(value, MAX_EVIDENCE_BYTES, "corrected evidence"))
        .transpose()?;
    if request.verdict == ReviewVerdict::Correct
        && (corrected_report.is_none() || corrected_evidence.is_none())
    {
        return Err(SupervisorError::Validation(
            "correct requires corrected report and evidence".to_string(),
        ));
    }
    if request.verdict != ReviewVerdict::Correct
        && (corrected_report.is_some() || corrected_evidence.is_some())
    {
        return Err(SupervisorError::Validation(
            "corrected report/evidence are only valid for correct".to_string(),
        ));
    }
    let corrected_report_json = corrected_report.as_ref().map(|value| value.0.as_str());
    let corrected_evidence_json = corrected_evidence.as_ref().map(|value| value.0.as_str());
    let request_value =
        review_request_value(request, corrected_report_json, corrected_evidence_json)?;
    let (_, request_hash) = hash_json(&request_value, MAX_INBOX_PAYLOAD_BYTES, "review request")?;
    let (_, owner, _, _, _) = root_owner_and_state(tx, &request.root_run_id)?;
    if owner.as_ref() != Some(&request.worker_session_id) {
        return Err(SupervisorError::WorkerOwned);
    }
    let existing: Option<String> = storage(
        tx.query_row(
            "SELECT request_hash FROM run_reviews WHERE review_id = ?1",
            params![request.review_id.as_str()],
            |row| row.get(0),
        )
        .optional(),
    )?;
    if let Some(existing_hash) = existing {
        if existing_hash != request_hash {
            return Err(SupervisorError::IdempotencyConflict);
        }
        let (_, root_objective_revision, _, _) = require_root_durable_owner(
            tx,
            &request.root_run_id,
            &request.worker_session_id,
        )?;
        let reviewer = durable_agent_owner(
            tx,
            &request.reviewer_agent_run_id,
            &request.worker_session_id,
        )?;
        let subject = durable_agent_owner(
            tx,
            &request.subject_agent_run_id,
            &request.worker_session_id,
        )?;
        if root_objective_revision != request.objective_revision
            || reviewer.root_run_id != request.root_run_id
            || subject.root_run_id != request.root_run_id
            || reviewer.objective_revision != request.objective_revision
            || subject.objective_revision != request.objective_revision
        {
            return Err(SupervisorError::IdempotencyConflict);
        }
        let review = load_review(tx, &request.review_id)?;
        let successor = review_successor_if_present(tx, &request.subject_agent_run_id)?;
        return Ok(ReviewOutcome { review, successor });
    }

    let (root_objective_revision, _, _) = require_root_running_for_new_work(
        tx,
        &request.root_run_id,
        &request.worker_session_id,
    )?;
    if root_objective_revision != request.objective_revision {
        return Err(SupervisorError::StaleObjectiveRevision);
    }
    let reviewer = agent_owner_and_current(
        tx,
        &request.reviewer_agent_run_id,
        &request.worker_session_id,
    )?;
    let subject = agent_owner_and_current(
        tx,
        &request.subject_agent_run_id,
        &request.worker_session_id,
    )?;
    if reviewer.root_run_id != request.root_run_id
        || subject.root_run_id != request.root_run_id
        || reviewer.objective_revision != request.objective_revision
        || subject.objective_revision != request.objective_revision
        || subject.review_required_from_agent_run_id.as_ref()
            != Some(&request.reviewer_agent_run_id)
        || reviewer.report_hash.is_some()
        || reviewer.execution_status.is_terminal()
        || subject.review_status != AgentReviewStatus::Pending
        || subject.execution_status == AgentExecutionStatus::Superseded
        || subject.execution_status == AgentExecutionStatus::Cancelled
        || subject.execution_status == AgentExecutionStatus::Interrupted
    {
        return Err(SupervisorError::ReviewConflict);
    }
    let latest_attempt: i64 = storage(tx.query_row(
        "SELECT MAX(attempt) FROM agent_runs
         WHERE root_run_id = ?1 AND assignment_id = ?2 AND objective_revision = ?3",
        params![
            request.root_run_id.as_str(),
            subject.assignment_id.as_str(),
            request.objective_revision,
        ],
        |row| row.get(0),
    ))?;
    if latest_attempt != subject.attempt {
        return Err(SupervisorError::ReviewConflict);
    }
    if subject.report_hash.as_deref() != Some(request.subject_report_hash.as_str())
        || subject.evidence_hash.as_deref() != Some(request.subject_evidence_hash.as_str())
    {
        return Err(SupervisorError::ReviewConflict);
    }
    match request.verdict {
        ReviewVerdict::Accept | ReviewVerdict::Correct
            if subject.execution_status != AgentExecutionStatus::Completed =>
        {
            return Err(SupervisorError::ReviewConflict);
        }
        ReviewVerdict::Retry | ReviewVerdict::Escalate | ReviewVerdict::Reject
            if !matches!(
                subject.execution_status,
                AgentExecutionStatus::Completed | AgentExecutionStatus::Failed
            ) =>
        {
            return Err(SupervisorError::ReviewConflict);
        }
        _ => {}
    }

    let (
        review_status,
        effective_report_json,
        effective_report_hash,
        effective_evidence_json,
        effective_evidence_hash,
        effective_source,
    ) = match request.verdict {
        ReviewVerdict::Accept => {
            let report = subject
                .report
                .as_ref()
                .ok_or_else(|| SupervisorError::ReviewConflict)?;
            let evidence = subject
                .evidence
                .as_ref()
                .ok_or_else(|| SupervisorError::ReviewConflict)?;
            let report_json = canonical_json(report, MAX_REPORT_BYTES, "effective report")?;
            let evidence_json = canonical_json(evidence, MAX_EVIDENCE_BYTES, "effective evidence")?;
            (
                AgentReviewStatus::Accepted,
                Some(report_json),
                subject.report_hash.clone(),
                Some(evidence_json),
                subject.evidence_hash.clone(),
                Some("original"),
            )
        }
        ReviewVerdict::Correct => (
            AgentReviewStatus::Corrected,
            Some(
                corrected_report
                    .as_ref()
                    .ok_or_else(|| SupervisorError::ReviewConflict)?
                    .0
                    .clone(),
            ),
            Some(
                corrected_report
                    .as_ref()
                    .ok_or_else(|| SupervisorError::ReviewConflict)?
                    .1
                    .clone(),
            ),
            Some(
                corrected_evidence
                    .as_ref()
                    .ok_or_else(|| SupervisorError::ReviewConflict)?
                    .0
                    .clone(),
            ),
            Some(
                corrected_evidence
                    .as_ref()
                    .ok_or_else(|| SupervisorError::ReviewConflict)?
                    .1
                    .clone(),
            ),
            Some("corrected"),
        ),
        ReviewVerdict::Retry => (AgentReviewStatus::Retry, None, None, None, None, None),
        ReviewVerdict::Escalate => (AgentReviewStatus::Escalated, None, None, None, None, None),
        ReviewVerdict::Reject => (AgentReviewStatus::Rejected, None, None, None, None, None),
    };
    let (
        corrected_report_json,
        corrected_report_hash,
        corrected_evidence_json,
        corrected_evidence_hash,
    ) = match (&corrected_report, &corrected_evidence) {
        (Some((report_json, report_hash)), Some((evidence_json, evidence_hash))) => (
            Some(report_json.as_str()),
            Some(report_hash.as_str()),
            Some(evidence_json.as_str()),
            Some(evidence_hash.as_str()),
        ),
        _ => (None, None, None, None),
    };
    storage(tx.execute(
        "INSERT INTO run_reviews
         (review_id, request_hash, root_run_id, reviewer_agent_run_id, subject_agent_run_id,
          objective_revision, subject_report_hash, subject_evidence_hash, verdict, notes,
          corrected_report_json, corrected_report_hash, corrected_evidence_json,
          corrected_evidence_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            request.review_id.as_str(),
            request_hash,
            request.root_run_id.as_str(),
            request.reviewer_agent_run_id.as_str(),
            request.subject_agent_run_id.as_str(),
            request.objective_revision,
            request.subject_report_hash,
            request.subject_evidence_hash,
            request.verdict.as_str(),
            request.notes,
            corrected_report_json,
            corrected_report_hash,
            corrected_evidence_json,
            corrected_evidence_hash,
        ],
    ))?;
    if matches!(request.verdict, ReviewVerdict::Escalate | ReviewVerdict::Reject) {
        open_incident_tx(
            tx,
            &request.root_run_id,
            IncidentKind::Review,
            request.review_id.as_str(),
            &request_hash,
        )?;
    }
    let successor = if request.verdict == ReviewVerdict::Retry {
        let existing_later: i64 = storage(tx.query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE supersedes_agent_run_id = ?1",
            params![request.subject_agent_run_id.as_str()],
            |row| row.get(0),
        ))?;
        if existing_later != 0 {
            return Err(SupervisorError::ReviewConflict);
        }
        if subject.attempt >= MAX_ATTEMPT {
            return Err(SupervisorError::Validation(
                "attempt limit reached".to_string(),
            ));
        }
        let successor_id = AgentRunId::generate().map_err(SupervisorError::from)?;
        let successor_attempt = subject.attempt + 1;
        let context_json = serde_json::to_string(&subject.context_manifest).map_err(|_| {
            SupervisorError::Validation("context manifest cannot be serialized".to_string())
        })?;
        let successor_request = BeginAgentRunRequest {
            agent_run_id: successor_id.clone(),
            root_run_id: subject.root_run_id.clone(),
            assignment_id: subject.assignment_id.clone(),
            parent_agent_run_id: subject.parent_agent_run_id.clone(),
            supersedes_agent_run_id: Some(subject.agent_run_id.clone()),
            agent_id: subject.agent_id.clone(),
            attempt: successor_attempt,
            objective_revision: subject.objective_revision,
            task_summary: subject.task_summary.clone(),
            context_manifest: subject.context_manifest.clone(),
            route: subject.route.clone(),
            budgets: subject.budgets.clone(),
            worker_session_id: request.worker_session_id.clone(),
            review_required_from_agent_run_id: subject.review_required_from_agent_run_id.clone(),
            priority: subject.priority,
        };
        let request_value = agent_request_value(&successor_request, &context_json)?;
        let (_, successor_hash) =
            hash_json(&request_value, MAX_INBOX_PAYLOAD_BYTES, "agent request")?;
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
                    successor_id.as_str(),
                    successor_hash,
                    successor_request.root_run_id.as_str(),
                    successor_request.assignment_id.as_str(),
                    successor_request
                        .parent_agent_run_id
                        .as_ref()
                        .map(AgentRunId::as_str),
                    successor_request
                        .supersedes_agent_run_id
                        .as_ref()
                        .map(AgentRunId::as_str),
                    successor_request.agent_id,
                    successor_request.attempt,
                    successor_request.objective_revision,
                    successor_request.task_summary,
                    context_json,
                    subject.context_hash,
                    successor_request
                        .review_required_from_agent_run_id
                        .as_ref()
                        .map(AgentRunId::as_str),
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
        let payload = json_object([
            ("agent_run_id", Value::String(successor_id.to_string())),
            (
                "supersedes_agent_run_id",
                Value::String(subject.agent_run_id.to_string()),
            ),
            ("attempt", Value::Number(successor_attempt.into())),
            (
                "status",
                Value::String(AgentExecutionStatus::Queued.as_str().to_string()),
            ),
        ]);
        insert_event_tx(
            tx,
            &subject.root_run_id,
            Some(&successor_id),
            None,
            &format!("agent:{}:transition:0", successor_id),
            "agent_retry_queued",
            &payload,
        )?;
        Some(load_agent_record(tx, &successor_id)?)
    } else {
        None
    };

    if request.verdict != ReviewVerdict::Retry {
        storage(tx.execute(
            "UPDATE agent_runs SET review_status = ?1, effective_report_json = ?2,
                    effective_report_hash = ?3, effective_evidence_json = ?4,
                    effective_evidence_hash = ?5, effective_report_source = ?6,
                    updated_at = CURRENT_TIMESTAMP
             WHERE agent_run_id = ?7 AND review_status = 'pending'",
            params![
                review_status.as_str(),
                effective_report_json.as_deref(),
                effective_report_hash.as_deref(),
                effective_evidence_json.as_deref(),
                effective_evidence_hash.as_deref(),
                effective_source,
                subject.agent_run_id.as_str(),
            ],
        ))?;
    } else {
        storage(tx.execute(
            "UPDATE agent_runs SET review_status = 'retry', updated_at = CURRENT_TIMESTAMP
             WHERE agent_run_id = ?1 AND review_status = 'pending'",
            params![subject.agent_run_id.as_str()],
        ))?;
    }
    let review_payload = json_object([
        ("review_id", Value::String(request.review_id.to_string())),
        (
            "subject_agent_run_id",
            Value::String(request.subject_agent_run_id.to_string()),
        ),
        (
            "verdict",
            Value::String(request.verdict.as_str().to_string()),
        ),
    ]);
    insert_event_tx(
        tx,
        &request.root_run_id,
        Some(&request.subject_agent_run_id),
        None,
        &format!("review:{}", request.review_id),
        "review_recorded",
        &review_payload,
    )?;
    if matches!(request.verdict, ReviewVerdict::Escalate | ReviewVerdict::Reject) {
        let root = load_root_summary(tx, &request.root_run_id)?;
        if root.status != RootStatus::NeedsReview && root.status.is_live() {
            let next_state_revision = root.state_revision.checked_add(1).ok_or_else(|| {
                SupervisorError::Validation("root state revision overflow".to_string())
            })?;
            let changed = storage(tx.execute(
                "UPDATE orchestrator_runs SET status = 'needs_review', state_revision = ?1,
                        updated_at = CURRENT_TIMESTAMP
                 WHERE root_run_id = ?2 AND status = ?3 AND state_revision = ?4",
                params![
                    next_state_revision,
                    request.root_run_id.as_str(),
                    root.status.as_str(),
                    root.state_revision,
                ],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::StaleStateRevision);
            }
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&request.subject_agent_run_id),
                None,
                &format!("root:{}:needs_review:{}", request.root_run_id, next_state_revision),
                "root_needs_review",
                &json_object([
                    ("reason", Value::String(request.verdict.as_str().to_string())),
                    (
                        "subject_agent_run_id",
                        Value::String(request.subject_agent_run_id.to_string()),
                    ),
                    ("state_revision", Value::Number(next_state_revision.into())),
                ]),
            )?;
        }
        insert_outbox_tx(
            tx,
            &request.root_run_id,
            Some(&request.subject_agent_run_id),
            OutboxSignalKind::NeedsReview,
            request.verdict.as_str(),
            &format!("review:needs_review:{}", request.review_id),
            &json_object([
                ("review_id", Value::String(request.review_id.to_string())),
                (
                    "subject_agent_run_id",
                    Value::String(request.subject_agent_run_id.to_string()),
                ),
            ]),
        )?;
    }
    if let Some(successor_record) = &successor {
        insert_outbox_tx(
            tx,
            &request.root_run_id,
            Some(&successor_record.agent_run_id),
            OutboxSignalKind::WorkAvailable,
            "review_retry",
            &format!("review:work:{}", request.review_id),
            &json_object([
                (
                    "agent_run_id",
                    Value::String(successor_record.agent_run_id.to_string()),
                ),
                (
                    "objective_revision",
                    Value::Number(request.objective_revision.into()),
                ),
            ]),
        )?;
    }
    let review = load_review(tx, &request.review_id)?;
    Ok(ReviewOutcome { review, successor })
}

impl DbManager {
    pub fn record_review(&self, request: RecordReviewRequest) -> SupervisorResult<ReviewOutcome> {
        with_immediate_transaction(self, |tx| process_review_tx(tx, &request))
    }

    pub fn record_reviews_batch(
        &self,
        requests: Vec<RecordReviewRequest>,
    ) -> SupervisorResult<Vec<ReviewOutcome>> {
        if requests.is_empty() {
            return Err(SupervisorError::Validation(
                "review batch cannot be empty".to_string(),
            ));
        }
        with_immediate_transaction(self, |tx| {
            let mut outcomes = Vec::with_capacity(requests.len());
            for request in &requests {
                outcomes.push(process_review_tx(tx, request)?);
            }
            Ok(outcomes)
        })
    }

    /// Completes a pending ReplaceObjective barrier. No revision-N+1 CEO is published until all
    /// previous work has reached a terminal, strongly reconciled state and cancellation signals
    /// have been acknowledged.
    pub fn complete_objective_handoff(
        &self,
        request: ObjectiveHandoffRequest,
    ) -> SupervisorResult<ObjectiveHandoffResult> {
        with_immediate_transaction(self, |tx| {
            let (status, objective_revision, control_revision, _) =
                require_root_owner(tx, &request.root_run_id, &request.worker_session_id)?;
            if status != RootStatus::Running {
                return Err(SupervisorError::ReviewConflict);
            }
            if control_revision != request.expected_control_revision {
                return Err(SupervisorError::StaleControlRevision);
            }
            let handoff: Option<(
                String,
                Option<String>,
                Option<String>,
                Option<i64>,
                Option<i64>,
                Option<i64>,
                Option<i64>,
                Option<i64>,
                Option<i64>,
                Option<i64>,
                Option<i64>,
            )> = storage(
                tx.query_row(
                    "SELECT state, context_manifest_json, context_hash, max_input_tokens,
                            max_output_tokens, max_total_tokens, max_steps, max_tool_calls,
                            max_files, max_duration_ms, budgets_unlimited
                     FROM supervisor_handoffs
                     WHERE root_run_id = ?1 AND objective_revision = ?2",
                    params![request.root_run_id.as_str(), objective_revision],
                    |row| {
                        Ok((
                            row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?,
                            row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?,
                            row.get(10)?,
                        ))
                    },
                )
                .optional(),
            )?;
            let Some((
                state,
                context_manifest_json,
                context_hash,
                max_input_tokens,
                max_output_tokens,
                max_total_tokens,
                max_steps,
                max_tool_calls,
                max_files,
                max_duration_ms,
                budgets_unlimited,
            )) = handoff else {
                return Err(SupervisorError::NotFound("objective handoff".to_string()));
            };
            if state == "published" {
                let ceo_raw: String = storage(tx.query_row(
                    "SELECT agent_run_id FROM agent_runs
                     WHERE root_run_id = ?1 AND parent_agent_run_id IS NULL
                       AND objective_revision = ?2",
                    params![request.root_run_id.as_str(), objective_revision],
                    |row| row.get(0),
                ))?;
                return Ok(ObjectiveHandoffResult {
                    root_run_id: request.root_run_id.clone(),
                    objective_revision,
                    ceo_agent_run_id: AgentRunId::new(&ceo_raw).map_err(SupervisorError::from)?,
                });
            }
            let blockers: i64 = storage(tx.query_row(
                "SELECT
                    (SELECT COUNT(*) FROM agent_runs WHERE root_run_id = ?1
                       AND objective_revision < ?2
                       AND (execution_status IN ('queued','running','waiting','cancelling')
                            OR cleanup_status <> 'confirmed' OR cleanup_lifetime <> 'strong'))
                  + (SELECT COUNT(*) FROM tool_calls WHERE root_run_id = ?1
                       AND objective_revision < ?2 AND effect_phase IN ('running','unknown'))
                  + (SELECT COUNT(*) FROM model_attempts WHERE root_run_id = ?1
                       AND objective_revision < ?2 AND state IN ('started','unknown'))
                  + (SELECT COUNT(*) FROM supervisor_outbox WHERE root_run_id = ?1
                       AND state IN ('pending','claimed')
                       AND kind IN ('cancel_root','cancel_subtree','cancel_agent'))",
                params![request.root_run_id.as_str(), objective_revision],
                |row| row.get(0),
            ))?;
            if blockers != 0 {
                return Err(SupervisorError::GateOpen);
            }
            let context_manifest_json = context_manifest_json.ok_or_else(|| {
                SupervisorError::CorruptData("handoff context manifest is missing".to_string())
            })?;
            let context_value = parse_json_object(
                &context_manifest_json,
                MAX_CONTEXT_MANIFEST_BYTES,
                "handoff context manifest",
            )?;
            let manifest: ContextManifest = serde_json::from_value(context_value).map_err(|_| {
                SupervisorError::CorruptData("handoff context manifest shape is invalid".to_string())
            })?;
            let (_, computed_context_hash) = manifest.canonical()?;
            if context_hash.as_deref() != Some(computed_context_hash.as_str()) {
                return Err(SupervisorError::CorruptData(
                    "handoff context manifest hash mismatch".to_string(),
                ));
            }
            let budgets = BudgetLimits {
                max_input_tokens: max_input_tokens.ok_or_else(|| {
                    SupervisorError::CorruptData("handoff budget is missing".to_string())
                })?,
                max_output_tokens: max_output_tokens.ok_or_else(|| {
                    SupervisorError::CorruptData("handoff budget is missing".to_string())
                })?,
                max_total_tokens: max_total_tokens.ok_or_else(|| {
                    SupervisorError::CorruptData("handoff budget is missing".to_string())
                })?,
                max_steps: max_steps.ok_or_else(|| {
                    SupervisorError::CorruptData("handoff budget is missing".to_string())
                })?,
                max_tool_calls: max_tool_calls.ok_or_else(|| {
                    SupervisorError::CorruptData("handoff budget is missing".to_string())
                })?,
                max_files: max_files.ok_or_else(|| {
                    SupervisorError::CorruptData("handoff budget is missing".to_string())
                })?,
                max_duration_ms: max_duration_ms.ok_or_else(|| {
                    SupervisorError::CorruptData("handoff budget is missing".to_string())
                })?,
            };
            budgets.validate()?;
            let root = load_root_summary(tx, &request.root_run_id)?;
            let ceo_agent_run_id = insert_revision_ceo_tx(
                tx,
                &root,
                &request.worker_session_id,
                &manifest,
                &budgets,
                budgets_unlimited == Some(1),
            )?;
            storage(tx.execute(
                "UPDATE supervisor_handoffs SET state = 'published', published_at = CURRENT_TIMESTAMP
                 WHERE root_run_id = ?1 AND objective_revision = ?2 AND state = 'pending'",
                params![request.root_run_id.as_str(), objective_revision],
            ))?;
            insert_event_tx(
                tx,
                &request.root_run_id,
                Some(&ceo_agent_run_id),
                None,
                &format!("handoff:{}", objective_revision),
                "objective_handoff_published",
                &json_object([
                    ("objective_revision", Value::Number(objective_revision.into())),
                    ("agent_run_id", Value::String(ceo_agent_run_id.to_string())),
                ]),
            )?;
            Ok(ObjectiveHandoffResult {
                root_run_id: request.root_run_id,
                objective_revision,
                ceo_agent_run_id,
            })
        })
    }
}
