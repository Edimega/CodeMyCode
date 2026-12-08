impl DbManager {
    pub fn recover_interrupted_runs(
        &self,
        worker_session_id: WorkerSessionId,
        _cutoff_ms: i64,
    ) -> SupervisorResult<RecoveryReport> {
        // Keep the legacy entry point bounded; callers that need to continue use the explicit
        // cursor returned by recover_interrupted_runs_page.
        self.recover_interrupted_runs_internal(worker_session_id, Some((None, 100)))
    }

    /// Recover at most `batch_limit` roots using the host clock.  `after_root_id` is an
    /// opaque pagination cursor; callers cannot provide a cutoff timestamp or extend a lease.
    pub fn recover_interrupted_runs_page(
        &self,
        worker_session_id: WorkerSessionId,
        after_root_id: Option<RootRunId>,
        batch_limit: i64,
    ) -> SupervisorResult<RecoveryPage> {
        if !(1..=100).contains(&batch_limit) {
            return Err(SupervisorError::Validation(
                "recovery batch limit must be in 1..=100".to_string(),
            ));
        }
        let report = self.recover_interrupted_runs_internal(
            worker_session_id,
            Some((after_root_id, batch_limit)),
        )?;
        let processed = report.recovered_roots.len() + report.skipped_owned_roots.len();
        let next_cursor = report
            .recovered_roots
            .last()
            .or_else(|| report.skipped_owned_roots.last())
            .cloned();
        Ok(RecoveryPage {
            report,
            has_more: processed == batch_limit as usize,
            next_cursor,
        })
    }

    pub fn recover_interrupted_runs_batch(
        &self,
        worker_session_id: WorkerSessionId,
        batch_limit: i64,
    ) -> SupervisorResult<RecoveryPage> {
        self.recover_interrupted_runs_page(worker_session_id, None, batch_limit)
    }

    fn recover_interrupted_runs_internal(
        &self,
        worker_session_id: WorkerSessionId,
        page: Option<(Option<RootRunId>, i64)>,
    ) -> SupervisorResult<RecoveryReport> {
        validate_worker_id(&worker_session_id)?;
        with_immediate_transaction(self, |tx| {
            let now = now_millis()?;
            let cutoff_ms = now.saturating_sub(OUTBOX_CLAIM_TTL_MS);
            let after_root_id = page
                .as_ref()
                .and_then(|(cursor, _)| cursor.as_ref())
                .map(RootRunId::as_str);
            let fetch_limit = page.as_ref().map_or(100, |(_, batch_limit)| *batch_limit);
            let roots: Vec<(String, Option<String>, Option<i64>)> = storage({
                let mut statement = tx.prepare(
                    "SELECT root_run_id, worker_session_id, owner_heartbeat_ms
                     FROM orchestrator_runs
                     WHERE status IN ('starting','running','cancelling','needs_review')
                       AND (?1 IS NULL OR root_run_id > ?1)
                     ORDER BY root_run_id ASC LIMIT ?2",
                )?;
                let values = statement
                    .query_map(params![after_root_id, fetch_limit], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>();
                values
            })?;
            let mut recovered_roots = Vec::new();
            let mut skipped_owned_roots = Vec::new();
            for (root_raw, owner_raw, owner_heartbeat) in roots {
                let root_run_id = RootRunId::new(&root_raw).map_err(SupervisorError::from)?;
                if owner_raw.is_some()
                    && owner_heartbeat.is_some_and(|heartbeat| heartbeat >= cutoff_ms)
                {
                    skipped_owned_roots.push(root_run_id);
                    continue;
                }
                let claimed = storage(tx.execute(
                    "UPDATE orchestrator_runs
                     SET worker_session_id = ?1,
                         owner_heartbeat_ms = MAX(COALESCE(owner_heartbeat_ms, 0), ?2),
                         heartbeat_ms = MAX(COALESCE(heartbeat_ms, 0), ?2),
                         updated_at = CURRENT_TIMESTAMP
                     WHERE root_run_id = ?3 AND status IN ('starting','running','cancelling','needs_review')
                       AND (worker_session_id IS NULL OR owner_heartbeat_ms IS NULL OR owner_heartbeat_ms < ?4)",
                    params![
                        worker_session_id.as_str(),
                        now,
                        root_run_id.as_str(),
                        cutoff_ms
                    ],
                ))?;
                if claimed != 1 {
                    skipped_owned_roots.push(root_run_id);
                    continue;
                }

                let agent_ids: Vec<String> = storage({
                    let mut statement = tx.prepare(
                        "SELECT agent_run_id FROM agent_runs
                         WHERE root_run_id = ?1
                           AND execution_status IN ('queued','running','waiting','cancelling')
                         ORDER BY created_at ASC, agent_run_id ASC",
                    )?;
                    let values = statement
                        .query_map(params![root_run_id.as_str()], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<_>>>();
                    values
                })?;
                for agent_raw in agent_ids {
                    let agent_run_id =
                        AgentRunId::new(&agent_raw).map_err(SupervisorError::from)?;
                    let agent_before = load_agent_record(tx, &agent_run_id)?;
                    let state_revision = agent_before.state_revision;
                    let persisted_cause = agent_before
                        .cancel_cause
                        .unwrap_or(CancellationCause::Shutdown);
                    let next_state_revision = state_revision.checked_add(1).ok_or_else(|| {
                        SupervisorError::Validation("agent state revision overflow".to_string())
                    })?;
                    let changed = storage(tx.execute(
                        "UPDATE agent_runs SET execution_status = 'cancelling', state_revision = ?1,
                                cancel_cause = COALESCE(cancel_cause, ?2),
                                cleanup_status = CASE WHEN cleanup_proof_hash IS NULL
                                    THEN 'unknown' ELSE cleanup_status END,
                                cleanup_lifetime = CASE WHEN cleanup_proof_hash IS NULL
                                    THEN NULL ELSE cleanup_lifetime END,
                                worker_session_id = ?3,
                                owner_heartbeat_ms = MAX(COALESCE(owner_heartbeat_ms, 0), ?4),
                                heartbeat_ms = MAX(COALESCE(heartbeat_ms, 0), ?4),
                                updated_at = CURRENT_TIMESTAMP
                         WHERE agent_run_id = ?5
                           AND execution_status IN ('queued','running','waiting','cancelling')",
                        params![
                            next_state_revision,
                            cancellation_cause_to_db(Some(persisted_cause)),
                            worker_session_id.as_str(),
                            now,
                            agent_run_id.as_str()
                        ],
                    ))?;
                    if changed == 1 {
                        let payload = json_object([
                            (
                                "status",
                                Value::String(
                                    AgentExecutionStatus::Cancelling.as_str().to_string(),
                                ),
                            ),
                            ("state_revision", Value::Number(next_state_revision.into())),
                            ("reason", Value::String("recovery".to_string())),
                        ]);
                        insert_event_tx(
                            tx,
                            &root_run_id,
                            Some(&agent_run_id),
                            None,
                            &format!("agent:{}:transition:{}", agent_run_id, next_state_revision),
                            "agent_recovered_cancelling",
                            &payload,
                        )?;
                        insert_outbox_tx(
                            tx,
                            &root_run_id,
                            Some(&agent_run_id),
                            OutboxSignalKind::CancelAgent,
                            cancellation_cause_to_db(Some(persisted_cause)).unwrap_or("shutdown"),
                            &format!("recovery:cancel:{}", agent_run_id),
                            &json_object([(
                                "agent_run_id",
                                Value::String(agent_run_id.to_string()),
                            )]),
                        )?;
                    }
                }

                let tool_rows: Vec<(i64, Option<String>, Option<String>)> = storage({
                    let mut statement = tx.prepare(
                        "SELECT id, operation_key, agent_run_id FROM tool_calls
                         WHERE root_run_id = ?1
                           AND (effect_phase = 'running'
                                OR (effect_phase IS NULL AND status IN ('running','waiting')))
                         ORDER BY id ASC",
                    )?;
                    let values = statement
                        .query_map(params![root_run_id.as_str()], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>();
                    values
                })?;
                for (tool_id, operation_key, agent_raw) in tool_rows {
                    let evidence = json_object([
                        ("reason", Value::String("recovery_unknown".to_string())),
                        ("tool_id", Value::Number(tool_id.into())),
                    ]);
                    let (_evidence_json, evidence_hash) =
                        hash_json(&evidence, MAX_EVIDENCE_BYTES, "tool recovery evidence")?;
                    let changed = storage(tx.execute(
                        "UPDATE tool_calls SET status = 'unknown', effect_phase = 'unknown',
                                evidence_json = NULL, evidence_hash = ?1,
                                completed_at = CURRENT_TIMESTAMP
                         WHERE id = ?2 AND root_run_id = ?3
                           AND (effect_phase = 'running'
                                OR (effect_phase IS NULL AND status IN ('running','waiting'))) ",
                        params![evidence_hash, tool_id, root_run_id.as_str()],
                    ))?;
                    if changed == 1 {
                        let key = operation_key.unwrap_or_else(|| format!("legacy_{tool_id}"));
                        let payload = json_object([
                            ("operation_key", Value::String(key.clone())),
                            (
                                "effect_phase",
                                Value::String(EffectPhase::Unknown.as_str().to_string()),
                            ),
                            ("evidence_hash", Value::String(evidence_hash.clone())),
                        ]);
                        let agent_id = agent_raw
                            .map(|value| AgentRunId::new(&value))
                            .transpose()
                            .map_err(SupervisorError::from)?;
                        insert_event_tx(
                            tx,
                            &root_run_id,
                            agent_id.as_ref(),
                            None,
                            &format!("tool:{key}:unknown"),
                            "tool_recovered_unknown",
                            &payload,
                        )?;
                        let incident_value = json_object([
                            ("operation_key", Value::String(key.clone())),
                            ("evidence_hash", Value::String(evidence_hash.clone())),
                        ]);
                        let (_, incident_hash) =
                            hash_json(&incident_value, MAX_INBOX_PAYLOAD_BYTES, "tool recovery incident")?;
                        open_incident_tx(
                            tx,
                            &root_run_id,
                            IncidentKind::ToolUnknown,
                            &key,
                            &incident_hash,
                        )?;
                    }
                }

                let model_rows: Vec<(i64, String, String, String)> = storage({
                    let mut statement = tx.prepare(
                        "SELECT model_attempt_id, idempotency_key, agent_run_id, result_hash
                         FROM model_attempts WHERE root_run_id = ?1 AND state = 'started'
                         ORDER BY model_attempt_id ASC",
                    )?;
                    let values = statement
                        .query_map(params![root_run_id.as_str()], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>();
                    values
                })?;
                for (attempt_id, idempotency_key, agent_raw, result_hash) in model_rows {
                    let changed = storage(tx.execute(
                        "UPDATE model_attempts SET state = 'unknown',
                                result_json = ?1, completed_at = CURRENT_TIMESTAMP
                         WHERE model_attempt_id = ?2 AND state = 'started'",
                        params![
                            canonical_json(
                                &json_object([("sha256", Value::String(result_hash.clone()))]),
                                MAX_INBOX_RESULT_BYTES,
                                "redacted model recovery result",
                            )?,
                            attempt_id,
                        ],
                    ))?;
                    if changed == 1 {
                        let agent_id =
                            AgentRunId::new(&agent_raw).map_err(SupervisorError::from)?;
                        let incident_value = json_object([
                            ("idempotency_key", Value::String(idempotency_key.clone())),
                            ("agent_run_id", Value::String(agent_raw.clone())),
                            ("result_hash", Value::String(result_hash.clone())),
                        ]);
                        let (_, incident_hash) =
                            hash_json(&incident_value, MAX_INBOX_PAYLOAD_BYTES, "model recovery incident")?;
                        open_incident_tx(
                            tx,
                            &root_run_id,
                            IncidentKind::ModelUnknown,
                            &idempotency_key,
                            &incident_hash,
                        )?;
                        insert_outbox_tx(
                            tx,
                            &root_run_id,
                            Some(&agent_id),
                            OutboxSignalKind::NeedsReview,
                            "model_attempt_unknown",
                            &format!("recovery:model:needs_review:{idempotency_key}"),
                            &json_object([(
                                "idempotency_key",
                                Value::String(idempotency_key.clone()),
                            )]),
                        )?;
                    }
                }

                let command_ids: Vec<String> = storage({
                    let mut statement = tx.prepare(
                        "SELECT command_id FROM supervisor_inbox
                         WHERE root_run_id = ?1 AND state IN ('pending','processing')
                         ORDER BY seq ASC",
                    )?;
                    let values = statement
                        .query_map(params![root_run_id.as_str()], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<_>>>();
                    values
                })?;
                for command_raw in command_ids {
                    let command_id = CommandId::new(&command_raw).map_err(SupervisorError::from)?;
                    let reason = json_object([(
                        "reason",
                        Value::String("recovery_command_needs_review".to_string()),
                    )]);
                    let reason_json = command_result_value(&reason)?;
                    let reason_hash = hash_bytes(reason_json.as_bytes());
                    let changed = storage(tx.execute(
                        "UPDATE supervisor_inbox SET state = 'needs_review', result_json = ?1,
                                result_hash = ?2,
                                applied_at = CURRENT_TIMESTAMP
                         WHERE command_id = ?3 AND state IN ('pending','processing')",
                        params![reason_json, reason_hash, command_id.as_str()],
                    ))?;
                    if changed == 1 {
                        let command = load_inbox_command(tx, &command_id)?;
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
                            None,
                            Some(&command_id),
                            &format!("command:{}:needs_review", command_id),
                            "command_needs_review",
                            &reason,
                        )?;
                    }
                }

                let turn_id: Option<i64> = storage(tx.query_row(
                    "SELECT turn_id FROM orchestrator_runs WHERE root_run_id = ?1",
                    params![root_run_id.as_str()],
                    |row| row.get(0),
                ))?;
                if let Some(turn_id) = turn_id {
                    let changed = storage(tx.execute(
                        "UPDATE turns SET status = 'interrupted', completed_at = CURRENT_TIMESTAMP
                         WHERE id = ?1 AND status = 'running'",
                        params![turn_id],
                    ))?;
                    if changed == 1 {
                        let payload = json_object([
                            ("turn_id", Value::Number(turn_id.into())),
                            ("status", Value::String("interrupted".to_string())),
                        ]);
                        insert_event_tx(
                            tx,
                            &root_run_id,
                            None,
                            None,
                            &format!("legacy:turn:{turn_id}:interrupted"),
                            "legacy_turn_interrupted",
                            &payload,
                        )?;
                    }
                    let activation_ids: Vec<i64> = storage({
                        let mut statement = tx.prepare(
                            "SELECT id FROM activations WHERE turn_id = ?1 AND status = 'running' ORDER BY id ASC",
                        )?;
                        let values = statement
                            .query_map(params![turn_id], |row| row.get(0))?
                            .collect::<rusqlite::Result<Vec<_>>>();
                        values
                    })?;
                    for activation_id in activation_ids {
                        let changed = storage(tx.execute(
                            "UPDATE activations SET output_response = CASE
                                    WHEN output_response IS NULL OR output_response = '' THEN ?1
                                    ELSE output_response END,
                                    status = 'interrupted'
                             WHERE id = ?2 AND status = 'running'",
                            params!["Supervisor recovery marked this activation interrupted; effect state is unknown.", activation_id],
                        ))?;
                        if changed == 1 {
                            let payload = json_object([
                                ("activation_id", Value::Number(activation_id.into())),
                                ("status", Value::String("interrupted".to_string())),
                            ]);
                            insert_event_tx(
                                tx,
                                &root_run_id,
                                None,
                                None,
                                &format!("legacy:activation:{activation_id}:interrupted"),
                                "legacy_activation_interrupted",
                                &payload,
                            )?;
                        }
                    }
                }

                let root = load_root_summary(tx, &root_run_id)?;
                let next_state_revision = root.state_revision.checked_add(1).ok_or_else(|| {
                    SupervisorError::Validation("root state revision overflow".to_string())
                })?;
                let next_status = if root.status == RootStatus::NeedsReview {
                    RootStatus::NeedsReview
                } else {
                    RootStatus::Cancelling
                };
                let changed = storage(tx.execute(
                    "UPDATE orchestrator_runs SET status = ?1, state_revision = ?2,
                            cancel_cause = COALESCE(cancel_cause, 'shutdown'),
                            worker_session_id = ?3,
                            owner_heartbeat_ms = MAX(COALESCE(owner_heartbeat_ms, 0), ?4),
                            heartbeat_ms = MAX(COALESCE(heartbeat_ms, 0), ?4),
                            updated_at = CURRENT_TIMESTAMP
                     WHERE root_run_id = ?5 AND status = ?6
                       AND worker_session_id = ?3 AND state_revision = ?7",
                    params![
                        next_status.as_str(),
                        next_state_revision,
                        worker_session_id.as_str(),
                        now,
                        root_run_id.as_str(),
                        root.status.as_str(),
                        root.state_revision
                    ],
                ))?;
                if changed != 1 {
                    return Err(SupervisorError::WorkerOwned);
                }
                let persisted_cause = root.cancel_cause.unwrap_or(CancellationCause::Shutdown);
                let payload = json_object([
                    (
                        "status",
                        Value::String(next_status.as_str().to_string()),
                    ),
                    ("state_revision", Value::Number(next_state_revision.into())),
                    ("reason", Value::String("recovery".to_string())),
                ]);
                insert_event_tx(
                    tx,
                    &root_run_id,
                    None,
                    None,
                    &format!("root:{}:transition:{}", root_run_id, next_state_revision),
                    "root_recovered_cancelling",
                    &payload,
                )?;
                insert_outbox_tx(
                    tx,
                    &root_run_id,
                    None,
                    OutboxSignalKind::CancelRoot,
                    cancellation_cause_to_db(Some(persisted_cause)).unwrap_or("shutdown"),
                    &format!("recovery:cancel:root:{root_run_id}"),
                    &json_object([(
                        "reason",
                        Value::String("recovery".to_string()),
                    )]),
                )?;
                recovered_roots.push(root_run_id);
            }
            Ok(RecoveryReport {
                recovered_roots,
                skipped_owned_roots,
            })
        })
    }
}
