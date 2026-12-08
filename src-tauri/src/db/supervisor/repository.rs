impl DbManager {
    pub fn get_active_run(&self, chat_id: &str) -> SupervisorResult<Option<RunSummary>> {
        validate_required_text(chat_id, 128, "chat id")?;
        let connection = self
            .conn
            .lock()
            .map_err(|_| SupervisorError::Storage("database mutex is poisoned".to_string()))?;
        let root: Option<String> = storage(
            connection
                .query_row(
                    "SELECT root_run_id FROM orchestrator_runs
                     WHERE chat_id = ?1
                       AND status IN ('starting','running','cancelling','needs_review')
                     ORDER BY created_at DESC, root_run_id DESC LIMIT 1",
                    params![chat_id],
                    |row| row.get(0),
                )
                .optional(),
        )?;
        root.map(|raw| {
            let root_run_id = RootRunId::new(&raw).map_err(SupervisorError::from)?;
            load_root_summary(&connection, &root_run_id)
        })
        .transpose()
    }

    pub fn list_outbox(
        &self,
        root_run_id: RootRunId,
        after_root_seq: i64,
        limit: i64,
    ) -> SupervisorResult<OutboxPage> {
        if after_root_seq < 0 {
            return Err(SupervisorError::Validation(
                "outbox cursor cannot be negative".to_string(),
            ));
        }
        if !(1..=200).contains(&limit) {
            return Err(SupervisorError::Validation(
                "outbox limit must be in 1..=200".to_string(),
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
            "SELECT signal_id FROM supervisor_outbox
             WHERE root_run_id = ?1 AND root_seq > ?2
             ORDER BY root_seq ASC LIMIT ?3",
        ))?;
        let ids = storage(statement.query_map(
            params![root_run_id.as_str(), after_root_seq, limit + 1],
            |row| row.get::<_, String>(0),
        ))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = ids.len() > limit as usize;
        let ids = ids.into_iter().take(limit as usize).collect::<Vec<_>>();
        let mut signals = Vec::with_capacity(ids.len());
        for id in ids {
            signals.push(load_outbox_signal(&connection, &id)?);
        }
        let next_cursor = signals.last().map(|signal| signal.root_seq);
        Ok(OutboxPage {
            signals,
            has_more,
            next_cursor,
        })
    }

    pub fn claim_outbox(
        &self,
        root_run_id: RootRunId,
        worker_session_id: WorkerSessionId,
        limit: i64,
    ) -> SupervisorResult<Vec<OutboxSignal>> {
        if !(1..=100).contains(&limit) {
            return Err(SupervisorError::Validation(
                "outbox claim limit must be in 1..=100".to_string(),
            ));
        }
        validate_worker_id(&worker_session_id)?;
        with_immediate_transaction(self, |tx| {
            let root: Option<(String, Option<String>, Option<i64>)> = storage(
                tx.query_row(
                    "SELECT status, worker_session_id, owner_heartbeat_ms
                     FROM orchestrator_runs WHERE root_run_id = ?1",
                    params![root_run_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional(),
            )?;
            let Some((status_raw, mut owner, heartbeat)) = root else {
                return Err(SupervisorError::NotFound("root run".to_string()));
            };
            let status = parse_root_status(&status_raw)?;
            if owner.as_deref() != Some(worker_session_id.as_str()) {
                let now = now_millis()?;
                let stale_before = now.saturating_sub(OUTBOX_CLAIM_TTL_MS);
                if !status.is_terminal() || heartbeat.unwrap_or(0) >= stale_before {
                    return Err(SupervisorError::WorkerOwned);
                }
                let changed = storage(tx.execute(
                    "UPDATE orchestrator_runs SET worker_session_id = ?1,
                            owner_heartbeat_ms = ?2, heartbeat_ms = ?2,
                            updated_at = CURRENT_TIMESTAMP
                     WHERE root_run_id = ?3 AND status = ?4
                       AND worker_session_id IS ?5
                       AND COALESCE(owner_heartbeat_ms, 0) < ?6",
                    params![
                        worker_session_id.as_str(),
                        now,
                        root_run_id.as_str(),
                        status.as_str(),
                        owner.as_deref(),
                        stale_before,
                    ],
                ))?;
                if changed != 1 {
                    return Err(SupervisorError::WorkerOwned);
                }
                owner = Some(worker_session_id.to_string());
            }
            if owner.as_deref() != Some(worker_session_id.as_str()) {
                return Err(SupervisorError::WorkerOwned);
            }
            let ids: Vec<String> = storage({
                let mut statement = tx.prepare(
                    "SELECT signal_id FROM supervisor_outbox AS candidate
                     WHERE candidate.root_run_id = ?1 AND candidate.state = 'pending'
                       AND NOT EXISTS (
                           SELECT 1 FROM supervisor_outbox AS earlier
                           WHERE earlier.root_run_id = candidate.root_run_id
                             AND earlier.root_seq < candidate.root_seq
                             AND earlier.state <> 'applied'
                       )
                     ORDER BY candidate.root_seq ASC LIMIT 1",
                )?;
                let values = statement
                    .query_map(params![root_run_id.as_str()], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>();
                values
            })?;
            let mut signals = Vec::with_capacity(ids.len());
            for id in ids {
                let claim_token = new_outbox_claim_token()?;
                let changed = storage(tx.execute(
                    "UPDATE supervisor_outbox SET state = 'claimed', claim_worker_session_id = ?1,
                            claimed_at = CURRENT_TIMESTAMP, claim_epoch_ms = ?2, claim_token = ?3
                     WHERE signal_id = ?4 AND state = 'pending'",
                    params![worker_session_id.as_str(), now_millis()?, claim_token, id],
                ))?;
                if changed == 1 {
                    signals.push(load_outbox_signal(tx, &id)?);
                }
            }
            Ok(signals)
        })
    }

    pub fn ack_outbox(
        &self,
        signal_id: String,
        worker_session_id: WorkerSessionId,
        claim_token: String,
    ) -> SupervisorResult<OutboxSignal> {
        validate_required_text(&signal_id, 128, "outbox signal id")?;
        validate_worker_id(&worker_session_id)?;
        validate_required_text(&claim_token, 128, "outbox claim token")?;
        with_immediate_transaction(self, |tx| {
            let existing = load_outbox_signal(tx, &signal_id)?;
            let (_, owner, _, _, _) = root_owner_and_state(tx, &existing.root_run_id)?;
            if owner.as_ref() != Some(&worker_session_id) {
                return Err(SupervisorError::WorkerOwned);
            }
            if existing.state == OutboxState::Applied {
                if existing.claim_worker_session_id.as_ref() == Some(&worker_session_id)
                    && existing.claim_token.as_deref() == Some(claim_token.as_str())
                {
                    return Ok(existing);
                }
                return Err(SupervisorError::WorkerOwned);
            }
            if existing.state != OutboxState::Claimed
                || existing.claim_worker_session_id.as_ref() != Some(&worker_session_id)
                || existing.claim_token.as_deref() != Some(claim_token.as_str())
            {
                return Err(SupervisorError::WorkerOwned);
            }
            let changed = storage(tx.execute(
                "UPDATE supervisor_outbox SET state = 'applied', applied_at = CURRENT_TIMESTAMP
                 WHERE signal_id = ?1 AND state = 'claimed' AND claim_worker_session_id = ?2
                   AND claim_token = ?3",
                params![signal_id, worker_session_id.as_str(), claim_token],
            ))?;
            if changed != 1 {
                return Err(SupervisorError::WorkerOwned);
            }
            try_resume_root_tx(tx, &existing.root_run_id)?;
            load_outbox_signal(tx, &signal_id)
        })
    }

    pub fn release_outbox(
        &self,
        signal_id: String,
        worker_session_id: WorkerSessionId,
        claim_token: String,
    ) -> SupervisorResult<OutboxSignal> {
        validate_required_text(&signal_id, 128, "outbox signal id")?;
        validate_worker_id(&worker_session_id)?;
        validate_required_text(&claim_token, 128, "outbox claim token")?;
        with_immediate_transaction(self, |tx| {
            let existing = load_outbox_signal(tx, &signal_id)?;
            let (_, owner, _, _, _) = root_owner_and_state(tx, &existing.root_run_id)?;
            if owner.as_ref() != Some(&worker_session_id) {
                return Err(SupervisorError::WorkerOwned);
            }
            if existing.state == OutboxState::Pending {
                return Err(SupervisorError::WorkerOwned);
            }
            if existing.state == OutboxState::Applied {
                if existing.claim_worker_session_id.as_ref() == Some(&worker_session_id)
                    && existing.claim_token.as_deref() == Some(claim_token.as_str())
                {
                    return Ok(existing);
                }
                return Err(SupervisorError::WorkerOwned);
            }
            if existing.claim_worker_session_id.as_ref() != Some(&worker_session_id) {
                return Err(SupervisorError::WorkerOwned);
            }
            if existing.claim_token.as_deref() != Some(claim_token.as_str()) {
                return Err(SupervisorError::WorkerOwned);
            }
            storage(tx.execute(
                "UPDATE supervisor_outbox SET state = 'pending', claim_worker_session_id = NULL,
                        claimed_at = NULL, claim_epoch_ms = NULL, claim_token = NULL
                 WHERE signal_id = ?1 AND state = 'claimed' AND claim_worker_session_id = ?2
                   AND claim_token = ?3",
                params![signal_id, worker_session_id.as_str(), claim_token],
            ))?;
            load_outbox_signal(tx, &signal_id)
        })
    }

    pub fn recover_outbox_claims(
        &self,
        worker_session_id: WorkerSessionId,
        batch_limit: i64,
    ) -> SupervisorResult<OutboxPage> {
        if !(1..=100).contains(&batch_limit) {
            return Err(SupervisorError::Validation(
                "outbox recovery batch must be in 1..=100".to_string(),
            ));
        }
        validate_worker_id(&worker_session_id)?;
        let now = now_millis()?;
        let stale_before = now.saturating_sub(OUTBOX_CLAIM_TTL_MS);
        with_immediate_transaction(self, |tx| {
            let ids: Vec<String> = storage({
                let mut statement = tx.prepare(
                    "SELECT o.signal_id FROM supervisor_outbox o
                     JOIN orchestrator_runs r ON r.root_run_id = o.root_run_id
                     WHERE o.state = 'claimed' AND o.claim_epoch_ms IS NOT NULL
                       AND o.claim_epoch_ms < ?1 AND r.worker_session_id = ?2
                     ORDER BY o.claim_epoch_ms ASC, o.root_seq ASC LIMIT ?3",
                )?;
                let values = statement
                    .query_map(
                        params![stale_before, worker_session_id.as_str(), batch_limit],
                        |row| row.get(0),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>();
                values
            })?;
            let mut signals = Vec::with_capacity(ids.len());
            for id in ids {
                storage(tx.execute(
                    "UPDATE supervisor_outbox SET state = 'pending', claim_worker_session_id = NULL,
                            claimed_at = NULL, claim_epoch_ms = NULL, claim_token = NULL
                     WHERE signal_id = ?1 AND state = 'claimed' AND claim_epoch_ms < ?2",
                    params![id, stale_before],
                ))?;
                signals.push(load_outbox_signal(tx, &id)?);
            }
            Ok(OutboxPage {
                has_more: signals.len() == batch_limit as usize,
                next_cursor: signals.last().map(|signal| signal.root_seq),
                signals,
            })
        })
    }

    pub fn list_pending_outbox(
        &self,
        root_run_id: RootRunId,
        limit: i64,
    ) -> SupervisorResult<OutboxPage> {
        if !(1..=200).contains(&limit) {
            return Err(SupervisorError::Validation(
                "pending outbox limit must be in 1..=200".to_string(),
            ));
        }
        let connection = self
            .conn
            .lock()
            .map_err(|_| SupervisorError::Storage("database mutex is poisoned".to_string()))?;
        let mut statement = storage(connection.prepare(
            "SELECT signal_id FROM supervisor_outbox
             WHERE root_run_id = ?1 AND state = 'pending'
             ORDER BY root_seq ASC LIMIT ?2",
        ))?;
        let ids = storage(statement.query_map(params![root_run_id.as_str(), limit + 1], |row| row.get::<_, String>(0)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = ids.len() > limit as usize;
        let mut signals = Vec::new();
        for id in ids.into_iter().take(limit as usize) {
            signals.push(load_outbox_signal(&connection, &id)?);
        }
        Ok(OutboxPage { next_cursor: signals.last().map(|signal| signal.root_seq), signals, has_more })
    }

    pub fn workspace_id(&self) -> SupervisorResult<WorkspaceId> {
        let connection = self
            .conn
            .lock()
            .map_err(|_| SupervisorError::Storage("database mutex is poisoned".to_string()))?;
        workspace_id_conn(&connection)
    }

    pub fn start_chat_run(
        &self,
        request: StartChatRunRequest,
    ) -> SupervisorResult<StartChatRunResult> {
        with_immediate_transaction(self, |tx| {
            let workspace_id = workspace_id_conn(tx)?;
            let request_value = start_request_value(&request, &workspace_id)?;
            let (_, request_hash) =
                hash_json(&request_value, MAX_INBOX_PAYLOAD_BYTES, "start request")?;

            let existing: Option<(String, String, Option<i64>, Option<i64>)> = storage(
                tx.query_row(
                    "SELECT root_run_id, start_request_hash, start_message_id, turn_id
             FROM orchestrator_runs WHERE start_command_id = ?1",
                    params![request.start_command_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional(),
            )?;
            if let Some((stored_root, stored_hash, message_id, turn_id)) = existing {
                if stored_hash != request_hash {
                    return Err(SupervisorError::IdempotencyConflict);
                }
                let root_run_id = RootRunId::new(&stored_root).map_err(SupervisorError::from)?;
                let ceo_raw: String = storage(tx.query_row(
                "SELECT agent_run_id FROM agent_runs WHERE root_run_id = ?1 AND parent_agent_run_id IS NULL",
                params![root_run_id.as_str()],
                |row| row.get(0),
            ))?;
                let ceo_agent_run_id = AgentRunId::new(&ceo_raw).map_err(SupervisorError::from)?;
                return Ok(StartChatRunResult {
                    root_run_id,
                    message_id,
                    turn_id,
                    ceo_agent_run_id,
                });
            }

            let chat_exists: Option<String> = storage(
                tx.query_row(
                    "SELECT id FROM chats WHERE id = ?1",
                    params![request.chat_id],
                    |row| row.get(0),
                )
                .optional(),
            )?;
            if chat_exists.is_none() {
                return Err(SupervisorError::NotFound("chat".to_string()));
            }
            let actual_settings =
                storage(DbManager::chat_runtime_settings_conn(&tx, &request.chat_id))?;
            validate_settings_match(&request.settings, &actual_settings)?;

            let live_root: Option<String> = storage(
                tx.query_row(
                    "SELECT root_run_id FROM orchestrator_runs
             WHERE chat_id = ?1 AND status IN ('starting','running','cancelling','needs_review') LIMIT 1",
                    params![request.chat_id],
                    |row| row.get(0),
                )
                .optional(),
            )?;
            if live_root.is_some() {
                return Err(SupervisorError::OpenRunConflict);
            }
            if let Some(supersedes) = &request.supersedes_root_run_id {
                validate_supersedes_root(&tx, supersedes, &workspace_id, &request.chat_id)?;
            }

            let root_run_id = RootRunId::generate().map_err(SupervisorError::from)?;
            let ceo_agent_run_id = AgentRunId::generate().map_err(SupervisorError::from)?;
            let branch_id = DbManager::ensure_chat_defaults_conn(
                &tx,
                &request.chat_id,
                Some(&request.settings),
            )?;
            let active_turn_id: Option<i64> = storage(
                tx.query_row(
                    "SELECT active_turn_id FROM chats WHERE id = ?1",
                    params![request.chat_id],
                    |row| row.get(0),
                )
                .optional(),
            )?
            .flatten();
            let branch_id = if request.history_mode == HistoryMode::Fork {
                if let Some(parent_id) = active_turn_id {
                    let fork_branch_id = format!("branch_{}_fork", root_run_id);
                    let parent_ordinal =
                        DbManager::turn_ordinal_conn(&tx, parent_id)?.unwrap_or(parent_id);
                    storage(tx.execute(
                        "UPDATE branches SET is_active = 0 WHERE chat_id = ?1",
                        params![request.chat_id],
                    ))?;
                    storage(tx.execute(
                    "INSERT INTO branches (id, chat_id, name, created_from_turn_id, head_turn_id, is_active)
                     VALUES (?1, ?2, ?3, ?4, ?4, 1)",
                    params![fork_branch_id, request.chat_id, format!("Fork from #{parent_ordinal}"), parent_id],
                ))?;
                    storage(tx.execute(
                        "UPDATE chats SET active_branch_id = ?1 WHERE id = ?2",
                        params![fork_branch_id, request.chat_id],
                    ))?;
                    fork_branch_id
                } else {
                    branch_id
                }
            } else {
                DbManager::prune_future_turns_conn(
                    &tx,
                    &request.chat_id,
                    &branch_id,
                    active_turn_id,
                )?;
                branch_id
            };
            let parent_ordinal = match active_turn_id {
                Some(parent_id) => DbManager::turn_ordinal_conn(&tx, parent_id)?
                    .map_or(parent_id, |ordinal| ordinal),
                None => 0,
            };
            let ordinal = parent_ordinal
                .checked_add(1)
                .ok_or_else(|| SupervisorError::Validation("turn ordinal overflow".to_string()))?;
            storage(tx.execute(
                "INSERT INTO turns
             (chat_id, branch_id, parent_turn_id, ordinal, user_prompt, status,
              route_connection_id, route_model, policy_revision, snapshot_mode,
              snapshot_filesystem, snapshot_shell, snapshot_network, snapshot_language)
             VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    request.chat_id,
                    branch_id,
                    active_turn_id,
                    ordinal,
                    request.message,
                    request.settings.route.connection_id,
                    request.settings.route.model,
                    request.settings.revision,
                    execution_mode_to_db(&request.settings.policy.mode),
                    capability_to_db(&request.settings.policy.filesystem),
                    capability_to_db(&request.settings.policy.shell),
                    capability_to_db(&request.settings.policy.network),
                    request.settings.language,
                ],
            ))?;
            let turn_id = tx.last_insert_rowid();
            storage(tx.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content) VALUES (?1, ?2, 'user', ?3)",
            params![request.chat_id, turn_id, request.message],
        ))?;
            let message_id = tx.last_insert_rowid();
            storage(tx.execute(
                "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
                params![branch_id, turn_id, request.chat_id],
            ))?;
            storage(tx.execute(
                "UPDATE branches SET head_turn_id = ?1, is_active = 1 WHERE id = ?2",
                params![turn_id, branch_id],
            ))?;
            let safety = SafetySnapshot::from_settings(&request.settings);
            let heartbeat = now_millis()?;
            storage(tx.execute(
                "INSERT INTO orchestrator_runs
             (root_run_id, start_command_id, start_request_hash, workspace_id, chat_id, turn_id,
              objective_summary, objective_revision, control_revision, state_revision,
              next_root_event_seq, status, cancel_cause, supersedes_root_run_id, worker_session_id,
              owner_heartbeat_ms, start_message_id, settings_revision, connection_id, provider,
              model, route_source, safety_mode, safety_filesystem, safety_shell, safety_network,
              language, heartbeat_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 0, 0, 1, 'starting', NULL, ?8, ?9, ?10,
                     ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?10)",
                params![
                root_run_id.as_str(),
                request.start_command_id.as_str(),
                request_hash,
                workspace_id.as_str(),
                request.chat_id,
                turn_id,
                request.objective,
                request.supersedes_root_run_id.as_ref().map(RootRunId::as_str),
                request.worker_session_id.as_str(),
                heartbeat,
                message_id,
                request.settings.revision,
                request.route.connection_id,
                request.route.provider,
                request.route.model,
                request.route.route_source.as_str(),
                safety.mode,
                safety.filesystem,
                safety.shell,
                safety.network,
                request.settings.language,
            ],
            ))?;
            let root_started = json_object([
                ("root_run_id", Value::String(root_run_id.to_string())),
                (
                    "status",
                    Value::String(RootStatus::Starting.as_str().to_string()),
                ),
                ("objective_revision", Value::Number(1_i64.into())),
            ]);
            insert_event_tx(
                &tx,
                &root_run_id,
                None,
                None,
                &format!("root:{}:transition:0", root_run_id),
                "root_started",
                &root_started,
            )?;
            insert_ceo_agent_tx(&tx, &request, &root_run_id, &ceo_agent_run_id, 1)?;
            Ok(StartChatRunResult {
                root_run_id,
                message_id: Some(message_id),
                turn_id: Some(turn_id),
                ceo_agent_run_id,
            })
        })
    }
}

fn new_outbox_claim_token() -> SupervisorResult<String> {
    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce)
        .map_err(|_| SupervisorError::Validation("outbox claim randomness unavailable".to_string()))?;
    Ok(hash_bytes(&nonce))
}

fn load_root_summary(conn: &Connection, root_run_id: &RootRunId) -> SupervisorResult<RunSummary> {
    let row: (
        String,
        String,
        Option<String>,
        Option<i64>,
        String,
        i64,
        i64,
        i64,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        i64,
        Option<i64>,
        String,
        String,
    ) = storage(conn.query_row(
        "SELECT root_run_id, workspace_id, chat_id, turn_id, objective_summary,
                objective_revision, control_revision, state_revision, next_root_event_seq,
                status, cancel_cause, supersedes_root_run_id, worker_session_id,
                settings_revision, connection_id, provider, model, route_source,
                safety_mode, safety_filesystem, safety_shell, safety_network, language,
                priority, heartbeat_ms, created_at, updated_at
         FROM orchestrator_runs WHERE root_run_id = ?1",
        params![root_run_id.as_str()],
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
                row.get(15)?,
                row.get(16)?,
                row.get(17)?,
                row.get(18)?,
                row.get(19)?,
                row.get(20)?,
                row.get(21)?,
                row.get(22)?,
                row.get(23)?,
                row.get(24)?,
                row.get(25)?,
                row.get(26)?,
            ))
        },
    ))?;
    let stored_root = RootRunId::new(&row.0).map_err(SupervisorError::from)?;
    if stored_root != *root_run_id {
        return Err(SupervisorError::CorruptData(
            "root primary key does not round-trip".to_string(),
        ));
    }
    let workspace_id = WorkspaceId::new(&row.1).map_err(SupervisorError::from)?;
    let status = parse_root_status(&row.9)?;
    let cancel_cause = parse_cancel_cause(row.10)?;
    let supersedes_root_run_id = row
        .11
        .map(|value| RootRunId::new(&value))
        .transpose()
        .map_err(SupervisorError::from)?;
    let worker_session_id = row
        .12
        .map(|value| WorkerSessionId::new(&value))
        .transpose()
        .map_err(SupervisorError::from)?;
    let route_source = parse_route_source(&row.17)?;
    let route = RouteSnapshot {
        connection_id: row.14,
        provider: row.15,
        model: row.16,
        route_source,
    };
    route
        .validate()
        .map_err(|message| SupervisorError::CorruptData(message.to_string()))?;
    Ok(RunSummary {
        root_run_id: stored_root,
        workspace_id,
        chat_id: row.2,
        turn_id: row.3,
        objective_summary: row.4,
        objective_revision: row.5,
        control_revision: row.6,
        state_revision: row.7,
        next_root_event_seq: row.8,
        status,
        cancel_cause,
        supersedes_root_run_id,
        worker_session_id,
        settings_revision: row.13,
        route,
        safety: SafetySnapshot {
            mode: row.18,
            filesystem: row.19,
            shell: row.20,
            network: row.21,
        },
        language: row.22,
        priority: row.23,
        heartbeat_ms: row.24,
        created_at: row.25,
        updated_at: row.26,
    })
}

fn optional_json(
    raw: Option<String>,
    max_bytes: usize,
    field: &'static str,
) -> SupervisorResult<Option<Value>> {
    raw.map(|value| parse_json_object(&value, max_bytes, field))
        .transpose()
}

fn validate_json_hash(
    raw: &Option<String>,
    stored_hash: &Option<String>,
    max_bytes: usize,
    field: &'static str,
) -> SupervisorResult<()> {
    match (raw, stored_hash) {
        (None, None) => Ok(()),
        (Some(raw), Some(stored_hash)) => {
            let value = parse_json_object(raw, max_bytes, field)?;
            validate_hash(stored_hash, field)?;
            let (_, computed_hash) = hash_json(&value, max_bytes, field)?;
            if computed_hash != *stored_hash {
                return Err(SupervisorError::CorruptData(format!(
                    "{field} hash does not match its canonical JSON"
                )));
            }
            Ok(())
        }
        _ => Err(SupervisorError::CorruptData(format!(
            "{field} and its hash must be present together"
        ))),
    }
}

fn load_agent_record(
    conn: &Connection,
    agent_run_id: &AgentRunId,
) -> SupervisorResult<AgentRunRecord> {
    let row: (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
        i64,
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
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        Option<String>,
        Option<i64>,
        String,
        String,
    ) = storage(conn.query_row(
        "SELECT agent_run_id, root_run_id, assignment_id, parent_agent_run_id,
                supersedes_agent_run_id, agent_id, attempt, objective_revision, state_revision,
                task_summary, context_manifest_json, context_hash, execution_status,
                review_status, review_required_from_agent_run_id, connection_id, provider, model,
                route_source, max_input_tokens, max_output_tokens, max_total_tokens, max_steps,
                max_tool_calls, max_files, max_duration_ms, used_input_tokens, used_output_tokens,
                used_total_tokens, used_steps, used_tool_calls, used_files, max_elapsed_ms,
                elapsed_ms, report_json, report_hash, evidence_json, evidence_hash,
                effective_report_json, effective_report_hash, effective_evidence_json,
                effective_evidence_hash, effective_report_source, cancel_cause, priority,
                worker_session_id, heartbeat_ms, created_at, updated_at
         FROM agent_runs WHERE agent_run_id = ?1",
        params![agent_run_id.as_str()],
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
                row.get(15)?,
                row.get(16)?,
                row.get(17)?,
                row.get(18)?,
                row.get(19)?,
                row.get(20)?,
                row.get(21)?,
                row.get(22)?,
                row.get(23)?,
                row.get(24)?,
                row.get(25)?,
                row.get(26)?,
                row.get(27)?,
                row.get(28)?,
                row.get(29)?,
                row.get(30)?,
                row.get(31)?,
                row.get(32)?,
                row.get(33)?,
                row.get(34)?,
                row.get(35)?,
                row.get(36)?,
                row.get(37)?,
                row.get(38)?,
                row.get(39)?,
                row.get(40)?,
                row.get(41)?,
                row.get(42)?,
                row.get(43)?,
                row.get(44)?,
                row.get(45)?,
                row.get(46)?,
                row.get(47)?,
                row.get(48)?,
            ))
        },
    ))?;
    let stored_id = AgentRunId::new(&row.0).map_err(SupervisorError::from)?;
    if stored_id != *agent_run_id {
        return Err(SupervisorError::CorruptData(
            "agent primary key does not round-trip".to_string(),
        ));
    }
    let root_run_id = RootRunId::new(&row.1).map_err(SupervisorError::from)?;
    let assignment_id = AssignmentId::new(&row.2).map_err(SupervisorError::from)?;
    let parent_agent_run_id = row
        .3
        .map(|value| AgentRunId::new(&value))
        .transpose()
        .map_err(SupervisorError::from)?;
    let supersedes_agent_run_id = row
        .4
        .map(|value| AgentRunId::new(&value))
        .transpose()
        .map_err(SupervisorError::from)?;
    let review_required_from_agent_run_id = row
        .14
        .map(|value| AgentRunId::new(&value))
        .transpose()
        .map_err(SupervisorError::from)?;
    let context_value = parse_json_object(&row.10, MAX_CONTEXT_MANIFEST_BYTES, "context manifest")?;
    let context_manifest: ContextManifest =
        serde_json::from_value(context_value).map_err(|_| {
            SupervisorError::CorruptData("context manifest shape is invalid".to_string())
        })?;
    let (_, computed_context_hash) = context_manifest.canonical()?;
    if computed_context_hash != row.11 {
        return Err(SupervisorError::CorruptData(
            "context manifest hash does not match its canonical JSON".to_string(),
        ));
    }
    let route = RouteSnapshot {
        connection_id: row.15.clone(),
        provider: row.16.clone(),
        model: row.17.clone(),
        route_source: parse_route_source(&row.18)?,
    };
    route
        .validate()
        .map_err(|message| SupervisorError::CorruptData(message.to_string()))?;
    validate_json_hash(&row.34, &row.35, MAX_REPORT_BYTES, "report")?;
    validate_json_hash(&row.36, &row.37, MAX_EVIDENCE_BYTES, "evidence")?;
    validate_json_hash(&row.38, &row.39, MAX_REPORT_BYTES, "effective report")?;
    validate_json_hash(&row.40, &row.41, MAX_EVIDENCE_BYTES, "effective evidence")?;
    Ok(AgentRunRecord {
        agent_run_id: stored_id,
        root_run_id,
        assignment_id,
        parent_agent_run_id,
        supersedes_agent_run_id,
        agent_id: row.5,
        attempt: row.6,
        objective_revision: row.7,
        state_revision: row.8,
        task_summary: row.9,
        context_manifest,
        context_hash: row.11,
        execution_status: parse_agent_status(&row.12)?,
        review_status: parse_review_status(&row.13)?,
        review_required_from_agent_run_id,
        route,
        budgets: BudgetLimits {
            max_input_tokens: row.19,
            max_output_tokens: row.20,
            max_total_tokens: row.21,
            max_steps: row.22,
            max_tool_calls: row.23,
            max_files: row.24,
            max_duration_ms: row.25,
        },
        usage: UsageTotals {
            input_tokens: row.26,
            output_tokens: row.27,
            total_tokens: row.28,
            steps: row.29,
            tool_calls: row.30,
            files: row.31,
            elapsed_ms: row.33,
        },
        report: optional_json(row.34, MAX_REPORT_BYTES, "report")?,
        report_hash: row.35,
        evidence: optional_json(row.36, MAX_EVIDENCE_BYTES, "evidence")?,
        evidence_hash: row.37,
        effective_report: optional_json(row.38, MAX_REPORT_BYTES, "effective report")?,
        effective_report_hash: row.39,
        effective_evidence: optional_json(row.40, MAX_EVIDENCE_BYTES, "effective evidence")?,
        effective_evidence_hash: row.41,
        effective_report_source: row.42,
        cancel_cause: parse_cancel_cause(row.43)?,
        priority: row.44,
        worker_session_id: row
            .45
            .map(|value| WorkerSessionId::new(&value))
            .transpose()
            .map_err(SupervisorError::from)?,
        heartbeat_ms: row.46,
        created_at: row.47,
        updated_at: row.48,
    })
}

fn load_inbox_command(conn: &Connection, command_id: &CommandId) -> SupervisorResult<InboxCommand> {
    let row: (
        i64,
        String,
        String,
        Option<String>,
        Option<i64>,
        String,
        i64,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
    ) = storage(conn.query_row(
        "SELECT seq, command_id, root_run_id, target_agent_run_id, message_id, kind,
                expected_objective_revision, expected_control_revision, payload_json, state,
                result_json, result_hash, request_hash, message_was_present, claim_worker_session_id,
                created_at, claimed_at, applied_at
         FROM supervisor_inbox WHERE command_id = ?1",
        params![command_id.as_str()],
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
                row.get(15)?,
                row.get(16)?,
                row.get(17)?,
            ))
        },
    ))?;
    let stored_id = CommandId::new(&row.1).map_err(SupervisorError::from)?;
    let root_run_id = RootRunId::new(&row.2).map_err(SupervisorError::from)?;
    let target_agent_run_id = row
        .3
        .map(|value| AgentRunId::new(&value))
        .transpose()
        .map_err(SupervisorError::from)?;
    let payload = parse_json_object(&row.8, MAX_INBOX_PAYLOAD_BYTES, "inbox payload")?;
    validate_json_hash(&row.10, &row.11, MAX_INBOX_RESULT_BYTES, "inbox result")?;
    let result = optional_json(row.10, MAX_INBOX_RESULT_BYTES, "inbox result")?;
    Ok(InboxCommand {
        seq: row.0,
        command_id: stored_id,
        root_run_id,
        target_agent_run_id,
        message_id: row.4,
        kind: parse_inbox_kind(&row.5)?,
        expected_objective_revision: row.6,
        expected_control_revision: row.7,
        payload,
        state: parse_inbox_state(&row.9)?,
        result,
        result_hash: row.11,
        request_hash: row.12,
        message_was_present: row.13 != 0,
        claim_worker_session_id: row
            .14
            .map(|value| WorkerSessionId::new(&value))
            .transpose()
            .map_err(SupervisorError::from)?,
        created_at: row.15,
        claimed_at: row.16,
        applied_at: row.17,
    })
}

fn load_review(conn: &Connection, review_id: &ReviewId) -> SupervisorResult<RunReview> {
    let row: (
        String,
        String,
        String,
        String,
        i64,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) = storage(conn.query_row(
        "SELECT review_id, root_run_id, reviewer_agent_run_id, subject_agent_run_id,
                objective_revision, subject_report_hash, subject_evidence_hash, verdict, notes,
                corrected_report_json, corrected_report_hash, corrected_evidence_json,
                corrected_evidence_hash, created_at
         FROM run_reviews WHERE review_id = ?1",
        params![review_id.as_str()],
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
    validate_hash(&row.5, "subject report hash")?;
    validate_hash(&row.6, "subject evidence hash")?;
    validate_json_hash(&row.9, &row.10, MAX_REPORT_BYTES, "corrected report")?;
    validate_json_hash(&row.11, &row.12, MAX_EVIDENCE_BYTES, "corrected evidence")?;
    let corrected_report = optional_json(row.9, MAX_REPORT_BYTES, "corrected report")?;
    let corrected_evidence = optional_json(row.11, MAX_EVIDENCE_BYTES, "corrected evidence")?;
    Ok(RunReview {
        review_id: ReviewId::new(&row.0).map_err(SupervisorError::from)?,
        root_run_id: RootRunId::new(&row.1).map_err(SupervisorError::from)?,
        reviewer_agent_run_id: AgentRunId::new(&row.2).map_err(SupervisorError::from)?,
        subject_agent_run_id: AgentRunId::new(&row.3).map_err(SupervisorError::from)?,
        objective_revision: row.4,
        subject_report_hash: row.5,
        subject_evidence_hash: row.6,
        verdict: match row.7.as_str() {
            "accept" => ReviewVerdict::Accept,
            "correct" => ReviewVerdict::Correct,
            "retry" => ReviewVerdict::Retry,
            "escalate" => ReviewVerdict::Escalate,
            "reject" => ReviewVerdict::Reject,
            _ => {
                return Err(SupervisorError::CorruptData(
                    "invalid review verdict".to_string(),
                ))
            }
        },
        notes: row.8,
        corrected_report,
        corrected_report_hash: row.10,
        corrected_evidence,
        corrected_evidence_hash: row.12,
        created_at: row.13,
    })
}

fn load_event(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(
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
)> {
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
    ))
}

fn agent_request_value(
    request: &BeginAgentRunRequest,
    context_json: &str,
) -> SupervisorResult<Value> {
    let budgets = serde_json::to_value(&request.budgets).map_err(|_| {
        SupervisorError::Validation("agent budgets cannot be serialized".to_string())
    })?;
    let route = serde_json::to_value(&request.route)
        .map_err(|_| SupervisorError::Validation("agent route cannot be serialized".to_string()))?;
    Ok(json_object([
        (
            "agent_run_id",
            Value::String(request.agent_run_id.to_string()),
        ),
        (
            "root_run_id",
            Value::String(request.root_run_id.to_string()),
        ),
        (
            "assignment_id",
            Value::String(request.assignment_id.to_string()),
        ),
        (
            "parent_agent_run_id",
            request
                .parent_agent_run_id
                .as_ref()
                .map_or(Value::Null, |id| Value::String(id.to_string())),
        ),
        (
            "supersedes_agent_run_id",
            request
                .supersedes_agent_run_id
                .as_ref()
                .map_or(Value::Null, |id| Value::String(id.to_string())),
        ),
        ("agent_id", Value::String(request.agent_id.clone())),
        ("attempt", Value::Number(request.attempt.into())),
        (
            "objective_revision",
            Value::Number(request.objective_revision.into()),
        ),
        ("task_summary", Value::String(request.task_summary.clone())),
        ("context_manifest", Value::String(context_json.to_string())),
        ("route", route),
        ("budgets", budgets),
        ("priority", Value::Number(request.priority.into())),
    ]))
}

fn command_request_hash(
    request: &SubmitSupervisorCommandRequest,
) -> SupervisorResult<(Value, String)> {
    let (payload, payload_json, _) = request.payload.canonical()?;
    let message = match &request.message {
        None => Value::Null,
        Some(message) => {
            message.validate()?;
            serde_json::to_value(message).map_err(|_| {
                SupervisorError::Validation("command message cannot be serialized".to_string())
            })?
        }
    };
    let value = json_object([
        (
            "kind",
            Value::String(request.payload.kind().as_str().to_string()),
        ),
        (
            "root_run_id",
            Value::String(request.root_run_id.to_string()),
        ),
        (
            "target_agent_run_id",
            request
                .target_agent_run_id
                .as_ref()
                .map_or(Value::Null, |id| Value::String(id.to_string())),
        ),
        (
            "expected_objective_revision",
            Value::Number(request.expected_objective_revision.into()),
        ),
        (
            "expected_control_revision",
            Value::Number(request.expected_control_revision.into()),
        ),
        ("payload", payload),
        ("payload_json", Value::String(payload_json)),
        (
            "message_was_present",
            Value::Bool(request.message.is_some()),
        ),
        ("message", message),
    ]);
    let (_, hash) = hash_json(&value, MAX_INBOX_PAYLOAD_BYTES, "command request")?;
    Ok((value, hash))
}

fn review_request_value(
    request: &RecordReviewRequest,
    corrected_report_json: Option<&str>,
    corrected_evidence_json: Option<&str>,
) -> SupervisorResult<Value> {
    Ok(json_object([
        ("review_id", Value::String(request.review_id.to_string())),
        (
            "root_run_id",
            Value::String(request.root_run_id.to_string()),
        ),
        (
            "reviewer_agent_run_id",
            Value::String(request.reviewer_agent_run_id.to_string()),
        ),
        (
            "subject_agent_run_id",
            Value::String(request.subject_agent_run_id.to_string()),
        ),
        (
            "objective_revision",
            Value::Number(request.objective_revision.into()),
        ),
        (
            "subject_report_hash",
            Value::String(request.subject_report_hash.clone()),
        ),
        (
            "subject_evidence_hash",
            Value::String(request.subject_evidence_hash.clone()),
        ),
        (
            "verdict",
            Value::String(request.verdict.as_str().to_string()),
        ),
        ("notes", Value::String(request.notes.clone())),
        (
            "corrected_report_json",
            corrected_report_json.map_or(Value::Null, |value| Value::String(value.to_string())),
        ),
        (
            "corrected_evidence_json",
            corrected_evidence_json.map_or(Value::Null, |value| Value::String(value.to_string())),
        ),
    ]))
}

fn has_unreviewed_assignment(
    tx: &Transaction<'_>,
    parent_agent_run_id: &AgentRunId,
    root_run_id: &RootRunId,
    objective_revision: i64,
) -> SupervisorResult<bool> {
    let exists: i64 = storage(tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM agent_runs child
             WHERE child.root_run_id = ?1
               AND child.parent_agent_run_id = ?2
               AND child.objective_revision = ?3
               AND child.attempt = (
                   SELECT MAX(newer.attempt) FROM agent_runs newer
                   WHERE newer.root_run_id = child.root_run_id
                     AND newer.assignment_id = child.assignment_id
                     AND newer.objective_revision = child.objective_revision
               )
               AND (child.effective_report_hash IS NULL OR child.review_status NOT IN ('accepted','corrected'))
               AND NOT (
                   child.review_status = 'rejected' AND EXISTS (
                       SELECT 1 FROM run_reviews r
                       JOIN supervisor_review_consumptions c ON c.review_id = r.review_id
                       WHERE r.subject_agent_run_id = child.agent_run_id
                   )
               )
         )",
        params![root_run_id.as_str(), parent_agent_run_id.as_str(), objective_revision],
        |row| row.get(0),
    ))?;
    Ok(exists != 0)
}

fn validate_budget_and_usage(budgets: &BudgetLimits, usage: &UsageTotals) -> SupervisorResult<()> {
    budgets.validate()?;
    usage.validate()?;
    Ok(())
}

fn validate_agent_name(agent_id: &str) -> SupervisorResult<()> {
    validate_required_text(agent_id, 128, "agent id")?;
    if !agent_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b' '))
    {
        return Err(SupervisorError::Validation(
            "agent id contains an unsupported character".to_string(),
        ));
    }
    Ok(())
}

fn validate_operation_key(value: &str, field: &'static str) -> SupervisorResult<()> {
    validate_required_text(value, 192, field)?;
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
    {
        return Err(SupervisorError::Validation(format!(
            "{field} contains an unsupported character"
        )));
    }
    Ok(())
}

fn agent_owner_and_current(
    tx: &Transaction<'_>,
    agent_run_id: &AgentRunId,
    worker_session_id: &WorkerSessionId,
) -> SupervisorResult<AgentRunRecord> {
    let record = load_agent_record(tx, agent_run_id)?;
    let (root_status, owner, _, _, _) = root_owner_and_state(tx, &record.root_run_id)?;
    if !root_status.is_live() {
        return Err(SupervisorError::RootClosed);
    }
    if owner.as_ref() != Some(worker_session_id)
        || record.worker_session_id.as_ref() != Some(worker_session_id)
    {
        return Err(SupervisorError::WorkerOwned);
    }
    Ok(record)
}

fn durable_agent_owner(
    tx: &Transaction<'_>,
    agent_run_id: &AgentRunId,
    worker_session_id: &WorkerSessionId,
) -> SupervisorResult<AgentRunRecord> {
    validate_worker_id(worker_session_id)?;
    let record = load_agent_record(tx, agent_run_id)?;
    let (_, owner, _, _, _) = root_owner_and_state(tx, &record.root_run_id)?;
    if owner.as_ref() != Some(worker_session_id)
        || record.worker_session_id.as_ref() != Some(worker_session_id)
    {
        return Err(SupervisorError::WorkerOwned);
    }
    Ok(record)
}

fn agent_owner_running_for_new_work(
    tx: &Transaction<'_>,
    agent_run_id: &AgentRunId,
    worker_session_id: &WorkerSessionId,
) -> SupervisorResult<AgentRunRecord> {
    let record = durable_agent_owner(tx, agent_run_id, worker_session_id)?;
    let (status, _, _, _, _) = root_owner_and_state(tx, &record.root_run_id)?;
    if status != RootStatus::Running {
        return Err(SupervisorError::RootClosed);
    }
    Ok(record)
}
