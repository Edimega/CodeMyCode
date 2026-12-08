fn load_run_tool(conn: &Connection, tool_id: i64) -> SupervisorResult<RunToolRecord> {
    let row: (
        i64,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = storage(conn.query_row(
        "SELECT id, root_run_id, agent_run_id, objective_revision, operation_key,
                tool_name, effect_phase, status, input_hash, output_hash, evidence_json,
                evidence_hash, started_at, completed_at
         FROM tool_calls WHERE id = ?1 AND root_run_id IS NOT NULL",
        params![tool_id],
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
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
                row.get(13)?,
            ))
        },
    ))?;
    if let Some(input_hash) = row.8.as_deref() {
        validate_hash(input_hash, "tool input hash")?;
    }
    if let Some(output_hash) = row.9.as_deref() {
        validate_hash(output_hash, "tool output hash")?;
    }
    let evidence_hash = match (row.10.as_deref(), row.11.as_deref()) {
        (None, None) => None,
        // New supervisor rows intentionally redact the evidence body after hashing it.  In
        // that case only the digest is durable and there is no JSON value to re-hash here.
        (None, Some(stored_hash)) => {
            validate_hash(stored_hash, "tool evidence hash")?;
            Some(stored_hash.to_string())
        }
        (Some(raw), Some(stored_hash)) => {
            let value = parse_json_object(raw, MAX_EVIDENCE_BYTES, "tool evidence")?;
            validate_hash(stored_hash, "tool evidence hash")?;
            let (_, computed_hash) = hash_json(&value, MAX_EVIDENCE_BYTES, "tool evidence")?;
            if computed_hash != stored_hash {
                return Err(SupervisorError::CorruptData(
                    "tool evidence hash does not match canonical JSON".to_string(),
                ));
            }
            Some(stored_hash.to_string())
        }
        _ => {
            return Err(SupervisorError::CorruptData(
                "tool evidence and hash must be present together".to_string(),
            ))
        }
    };
    let effect_phase = match row.6 {
        Some(value) => parse_effect_phase(Some(value))?,
        None if matches!(row.7.as_str(), "running" | "waiting") => EffectPhase::Running,
        None => EffectPhase::Unknown,
    };
    let operation_key = row.4.unwrap_or_else(|| format!("legacy:{}", row.0));
    Ok(RunToolRecord {
        id: row.0,
        root_run_id: RootRunId::new(&row.1).map_err(SupervisorError::from)?,
        agent_run_id: row
            .2
            .map(|value| AgentRunId::new(&value))
            .transpose()
            .map_err(SupervisorError::from)?,
        objective_revision: row.3,
        operation_key,
        tool_name: row.5,
        effect_phase,
        status: row.7,
        evidence_hash,
        started_at: row.12,
        completed_at: row.13,
    })
}

fn load_model_attempt(conn: &Connection, id: i64) -> SupervisorResult<ModelAttemptRecord> {
    let row: (
        i64,
        String,
        String,
        i64,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        String,
        Option<String>,
    ) = storage(conn.query_row(
        "SELECT model_attempt_id, root_run_id, agent_run_id, objective_revision,
                idempotency_key, connection_id, provider, model, route_source,
                fallback_reason, state, result_json, result_hash, created_at, completed_at
         FROM model_attempts WHERE model_attempt_id = ?1",
        params![id],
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
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
                row.get(13)?,
                row.get(14)?,
            ))
        },
    ))?;
    let route = RouteSnapshot {
        connection_id: row.5,
        provider: row.6,
        model: row.7,
        route_source: parse_route_source(&row.8)?,
    };
    route
        .validate()
        .map_err(|message| SupervisorError::CorruptData(message.to_string()))?;
    let result = parse_json_object(&row.11, MAX_INBOX_RESULT_BYTES, "model attempt result")?;
    validate_hash(&row.12, "model attempt result hash")?;
    let (_, computed_result_hash) =
        hash_json(&result, MAX_INBOX_RESULT_BYTES, "model attempt result")?;
    let redacted_result = result.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("sha256")
                .and_then(Value::as_str)
                .is_some_and(|digest| digest == row.12)
    });
    if computed_result_hash != row.12 && !redacted_result {
        return Err(SupervisorError::CorruptData(
            "model attempt result hash does not match its canonical JSON".to_string(),
        ));
    }
    Ok(ModelAttemptRecord {
        model_attempt_id: row.0,
        root_run_id: RootRunId::new(&row.1).map_err(SupervisorError::from)?,
        agent_run_id: AgentRunId::new(&row.2).map_err(SupervisorError::from)?,
        objective_revision: row.3,
        idempotency_key: row.4,
        route,
        fallback_reason: row.9,
        state: parse_model_attempt_state(&row.10)?,
        result,
        result_hash: row.12,
        created_at: row.13,
        completed_at: row.14,
    })
}

fn parse_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunEvent> {
    let raw: (
        i64,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
        String,
        String,
        String,
    ) = load_event(row)?;
    let payload = parse_json_object(&raw.8, MAX_EVENT_PAYLOAD_BYTES, "event payload")
        .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
    validate_hash(&raw.9, "event payload hash")
        .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
    let (_, computed_hash) = hash_json(&payload, MAX_EVENT_PAYLOAD_BYTES, "event payload")
        .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
    if computed_hash != raw.9 {
        return Err(rusqlite::Error::InvalidParameterName(
            "event payload hash does not match canonical JSON".to_string(),
        ));
    }
    Ok(RunEvent {
        seq: raw.0,
        root_seq: raw.1,
        event_key: raw.2,
        root_run_id: RootRunId::new(&raw.3)
            .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?,
        agent_run_id: raw
            .4
            .map(|value| AgentRunId::new(&value))
            .transpose()
            .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?,
        command_id: raw
            .5
            .map(|value| CommandId::new(&value))
            .transpose()
            .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?,
        kind: raw.6,
        schema_version: raw.7,
        payload,
        payload_hash: raw.9,
        created_at: raw.10,
    })
}

fn usage_next(current: i64, delta: i64, field: &'static str) -> SupervisorResult<i64> {
    validate_non_negative(current, field)?;
    validate_non_negative(delta, field)?;
    current
        .checked_add(delta)
        .filter(|value| *value <= MAX_COUNTER)
        .ok_or_else(|| SupervisorError::Validation(format!("{field} exceeds {MAX_COUNTER}")))
}

fn route_value(route: &RouteSnapshot) -> SupervisorResult<Value> {
    route
        .validate()
        .map_err(|message| SupervisorError::Validation(message.to_string()))?;
    serde_json::to_value(route)
        .map_err(|_| SupervisorError::Validation("route cannot be serialized".to_string()))
}

fn snapshot_page_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    request: &RunSnapshotPageRequest,
) -> SupervisorResult<RunSnapshotPage> {
    let root = load_root_summary(tx, root_run_id)?;
    let snapshot_token = snapshot_watermark_tx(tx, &root)?;
    if let Some(expected) = request.snapshot_token.as_deref() {
        if expected != snapshot_token {
            return Err(SupervisorError::SnapshotRevisionConflict);
        }
    }
    let limit = request.limit;
    let agent_ids: Vec<String> = storage({
        let mut statement = tx.prepare(
            "SELECT agent_run_id FROM agent_runs
             WHERE root_run_id = ?1 AND (?2 IS NULL OR agent_run_id > ?2)
             ORDER BY agent_run_id ASC LIMIT ?3",
        )?;
        let values = statement
            .query_map(
                params![
                    root_run_id.as_str(),
                    request.agents_after.as_deref(),
                    limit + 1
                ],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let agents_has_more = agent_ids.len() > limit as usize;
    let agent_ids = agent_ids
        .into_iter()
        .take(limit as usize)
        .collect::<Vec<_>>();
    let agents = agent_ids
        .iter()
        .map(|raw| {
            load_agent_record(tx, &AgentRunId::new(raw).map_err(SupervisorError::from)?)
                .map(redact_agent_snapshot)
        })
        .collect::<SupervisorResult<Vec<_>>>()?;

    let tool_ids: Vec<i64> = storage({
        let mut statement = tx.prepare(
            "SELECT id FROM tool_calls WHERE root_run_id = ?1 AND (?2 IS NULL OR id > ?2)
             ORDER BY id ASC LIMIT ?3",
        )?;
        let values = statement
            .query_map(
                params![root_run_id.as_str(), request.tools_after, limit + 1],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let tools_has_more = tool_ids.len() > limit as usize;
    let tool_ids = tool_ids
        .into_iter()
        .take(limit as usize)
        .collect::<Vec<_>>();
    let tools = tool_ids
        .iter()
        .map(|id| load_run_tool(tx, *id))
        .collect::<SupervisorResult<Vec<_>>>()?;

    let command_rows: Vec<(i64, String)> = storage({
        let mut statement = tx.prepare(
            "SELECT seq, command_id FROM supervisor_inbox
             WHERE root_run_id = ?1 AND (?2 IS NULL OR seq > ?2)
             ORDER BY seq ASC LIMIT ?3",
        )?;
        let values = statement
            .query_map(
                params![root_run_id.as_str(), request.commands_after, limit + 1],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let commands_has_more = command_rows.len() > limit as usize;
    let command_rows = command_rows
        .into_iter()
        .take(limit as usize)
        .collect::<Vec<_>>();
    let commands = command_rows
        .iter()
        .map(|(_, raw)| {
            load_inbox_command(tx, &CommandId::new(raw).map_err(SupervisorError::from)?)
                .map(redact_command_snapshot)
        })
        .collect::<SupervisorResult<Vec<_>>>()?;

    let review_ids: Vec<String> = storage({
        let mut statement = tx.prepare(
            "SELECT review_id FROM run_reviews
             WHERE root_run_id = ?1 AND (?2 IS NULL OR review_id > ?2)
             ORDER BY review_id ASC LIMIT ?3",
        )?;
        let values = statement
            .query_map(
                params![
                    root_run_id.as_str(),
                    request.reviews_after.as_deref(),
                    limit + 1
                ],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let reviews_has_more = review_ids.len() > limit as usize;
    let review_ids = review_ids
        .into_iter()
        .take(limit as usize)
        .collect::<Vec<_>>();
    let reviews = review_ids
        .iter()
        .map(|raw| {
            load_review(tx, &ReviewId::new(raw).map_err(SupervisorError::from)?)
                .map(redact_review_snapshot)
        })
        .collect::<SupervisorResult<Vec<_>>>()?;

    let model_ids: Vec<i64> = storage({
        let mut statement = tx.prepare(
            "SELECT model_attempt_id FROM model_attempts
             WHERE root_run_id = ?1 AND (?2 IS NULL OR model_attempt_id > ?2)
             ORDER BY model_attempt_id ASC LIMIT ?3",
        )?;
        let values = statement
            .query_map(
                params![
                    root_run_id.as_str(),
                    request.model_attempts_after,
                    limit + 1
                ],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let model_attempts_has_more = model_ids.len() > limit as usize;
    let model_ids = model_ids
        .into_iter()
        .take(limit as usize)
        .collect::<Vec<_>>();
    let model_attempts = model_ids
        .iter()
        .map(|id| load_model_attempt(tx, *id))
        .collect::<SupervisorResult<Vec<_>>>()?;

    let outbox_ids: Vec<(i64, String)> = storage({
        let mut statement = tx.prepare(
            "SELECT root_seq, signal_id FROM supervisor_outbox
             WHERE root_run_id = ?1 AND (?2 IS NULL OR root_seq > ?2)
             ORDER BY root_seq ASC LIMIT ?3",
        )?;
        let values = statement
            .query_map(
                params![root_run_id.as_str(), request.outbox_after, limit + 1],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let outbox_has_more = outbox_ids.len() > limit as usize;
    let outbox_ids = outbox_ids
        .into_iter()
        .take(limit as usize)
        .collect::<Vec<_>>();
    let outbox = outbox_ids
        .iter()
        .map(|(_, id)| load_outbox_signal(tx, id).map(redact_outbox_snapshot))
        .collect::<SupervisorResult<Vec<_>>>()?;

    let incident_ids: Vec<String> = storage({
        let mut statement = tx.prepare(
            "SELECT incident_id FROM supervisor_incidents
             WHERE root_run_id = ?1 AND (?2 IS NULL OR incident_id > ?2)
             ORDER BY incident_id ASC LIMIT ?3",
        )?;
        let values = statement
            .query_map(
                params![
                    root_run_id.as_str(),
                    request.incidents_after.as_deref(),
                    limit + 1
                ],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
        values
    })?;
    let incidents_has_more = incident_ids.len() > limit as usize;
    let incident_ids = incident_ids
        .into_iter()
        .take(limit as usize)
        .collect::<Vec<_>>();
    let incidents = incident_ids
        .iter()
        .map(|id| load_incident(tx, id))
        .collect::<SupervisorResult<Vec<_>>>()?;

    let last_root_seq: i64 = storage(tx.query_row(
        "SELECT COALESCE(MAX(root_seq), 0) FROM run_events WHERE root_run_id = ?1",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    Ok(RunSnapshotPage {
        root,
        agents,
        tools,
        commands,
        reviews,
        model_attempts,
        outbox,
        incidents,
        last_root_seq,
        agents_has_more,
        tools_has_more,
        commands_has_more,
        reviews_has_more,
        model_attempts_has_more,
        outbox_has_more,
        incidents_has_more,
        agents_next_cursor: agents_has_more.then(|| agent_ids.last().cloned()).flatten(),
        tools_next_cursor: tools_has_more.then(|| tool_ids.last().copied()).flatten(),
        commands_next_cursor: commands_has_more
            .then(|| command_rows.last().map(|(seq, _)| *seq))
            .flatten(),
        reviews_next_cursor: reviews_has_more
            .then(|| review_ids.last().cloned())
            .flatten(),
        model_attempts_next_cursor: model_attempts_has_more
            .then(|| model_ids.last().copied())
            .flatten(),
        outbox_next_cursor: outbox_has_more
            .then(|| outbox_ids.last().map(|(seq, _)| *seq))
            .flatten(),
        incidents_next_cursor: incidents_has_more
            .then(|| incident_ids.last().cloned())
            .flatten(),
        snapshot_token,
    })
}

fn redacted_hash_value(hash: Option<&String>) -> Option<Value> {
    hash.map(|digest| json_object([("sha256", Value::String(digest.clone()))]))
}

fn snapshot_watermark_tx(
    tx: &Transaction<'_>,
    root: &RunSummary,
) -> SupervisorResult<String> {
    let generation: i64 = storage(tx.query_row(
        "SELECT generation FROM supervisor_snapshot_epochs WHERE root_run_id = ?1",
        params![root.root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    Ok(hash_bytes(
        format!("{}:{generation}", root.root_run_id).as_bytes(),
    ))
}

fn redact_agent_snapshot(mut record: AgentRunRecord) -> AgentRunRecord {
    record.report = redacted_hash_value(record.report_hash.as_ref());
    record.evidence = redacted_hash_value(record.evidence_hash.as_ref());
    record.effective_report = redacted_hash_value(record.effective_report_hash.as_ref());
    record.effective_evidence = redacted_hash_value(record.effective_evidence_hash.as_ref());
    record
}

fn redact_review_snapshot(mut review: RunReview) -> RunReview {
    review.corrected_report = redacted_hash_value(review.corrected_report_hash.as_ref());
    review.corrected_evidence = redacted_hash_value(review.corrected_evidence_hash.as_ref());
    review
}

fn redact_outbox_snapshot(mut signal: OutboxSignal) -> OutboxSignal {
    signal.claim_token = None;
    signal
}

fn redact_command_snapshot(mut command: InboxCommand) -> InboxCommand {
    // Command outcomes can contain provider/tool bodies.  The durable command row retains the
    // state and request hash; a snapshot never exports that arbitrary result body.
    command.result = None;
    command
}

impl DbManager {
    pub fn list_run_events(
        &self,
        root_run_id: RootRunId,
        after_root_seq: i64,
        limit: i64,
    ) -> SupervisorResult<Vec<RunEvent>> {
        if after_root_seq < 0 {
            return Err(SupervisorError::Validation(
                "event cursor cannot be negative".to_string(),
            ));
        }
        if !(1..=200).contains(&limit) {
            return Err(SupervisorError::Validation(
                "event limit must be in 1..=200".to_string(),
            ));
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
        let mut statement = storage(connection.prepare(
            "SELECT seq, root_seq, event_key, root_run_id, agent_run_id, command_id,
                    kind, schema_version, payload_json, payload_hash, created_at
             FROM run_events
             WHERE root_run_id = ?1 AND root_seq > ?2
             ORDER BY root_seq ASC LIMIT ?3",
        ))?;
        let rows = storage(statement.query_map(
            params![root_run_id.as_str(), after_root_seq, limit],
            parse_event_row,
        ))?;
        let mut events = Vec::new();
        for row in rows {
            events.push(storage(row)?);
        }
        Ok(events)
    }

    pub fn get_run_snapshot(&self, root_run_id: RootRunId) -> SupervisorResult<RunSnapshot> {
        let mut connection = self
            .conn
            .lock()
            .map_err(|_| SupervisorError::Storage("database mutex is poisoned".to_string()))?;
        // A deferred read transaction pins one SQLite snapshot for the root header and every
        // paged collection.  `unchecked_transaction` would default to a connection-dependent
        // mode and make the consistency guarantee implicit.
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(SupervisorError::from)?;
        let page = snapshot_page_tx(
            &transaction,
            &root_run_id,
            &RunSnapshotPageRequest::default(),
        )?;
        if page.agents_has_more
            || page.tools_has_more
            || page.commands_has_more
            || page.reviews_has_more
            || page.model_attempts_has_more
            || page.outbox_has_more
            || page.incidents_has_more
        {
            return Err(SupervisorError::SnapshotTooLarge);
        }
        transaction.commit().map_err(SupervisorError::from)?;
        Ok(RunSnapshot {
            root: page.root,
            agents: page.agents,
            tools: page.tools,
            commands: page.commands,
            reviews: page.reviews,
            model_attempts: page.model_attempts,
            outbox: page.outbox,
            incidents: page.incidents,
            last_root_seq: page.last_root_seq,
        })
    }

    pub fn get_run_snapshot_page(
        &self,
        root_run_id: RootRunId,
        request: RunSnapshotPageRequest,
    ) -> SupervisorResult<RunSnapshotPage> {
        request.validate()?;
        let mut connection = self
            .conn
            .lock()
            .map_err(|_| SupervisorError::Storage("database mutex is poisoned".to_string()))?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(SupervisorError::from)?;
        let page = snapshot_page_tx(&transaction, &root_run_id, &request)?;
        transaction.commit().map_err(SupervisorError::from)?;
        Ok(page)
    }

    pub fn heartbeat_root(
        &self,
        worker_session_id: WorkerSessionId,
        root_run_id: RootRunId,
        _heartbeat_ms: i64,
    ) -> SupervisorResult<HeartbeatResult> {
        with_immediate_transaction(self, |tx| {
            let heartbeat_ms = now_millis()?;
            let (status, owner, _, _, _) = root_owner_and_state(tx, &root_run_id)?;
            if !status.is_live() {
                return Err(SupervisorError::RootClosed);
            }
            if owner.as_ref() != Some(&worker_session_id) {
                return Err(SupervisorError::WorkerOwned);
            }
            let stored: Option<i64> = storage(tx.query_row(
                "SELECT owner_heartbeat_ms FROM orchestrator_runs WHERE root_run_id = ?1",
                params![root_run_id.as_str()],
                |row| row.get(0),
            ))?;
            let previous = stored.map_or(0, |value| value);
            let effective = previous.max(heartbeat_ms);
            let changed = storage(tx.execute(
                "UPDATE orchestrator_runs
                 SET owner_heartbeat_ms = ?1, heartbeat_ms = ?1,
                     updated_at = CURRENT_TIMESTAMP
                 WHERE root_run_id = ?2 AND status IN ('starting','running','needs_review','cancelling')
                   AND worker_session_id = ?3",
                params![effective, root_run_id.as_str(), worker_session_id.as_str()],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::WorkerOwned);
            }
            Ok(HeartbeatResult {
                updated: effective != previous,
                worker_owned: true,
                heartbeat_ms: effective,
            })
        })
    }
}
