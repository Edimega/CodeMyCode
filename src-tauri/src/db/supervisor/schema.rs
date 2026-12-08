pub(super) fn init_supervisor_schema(conn: &Connection) -> rusqlite::Result<()> {
    // Several v7 objects are deliberately replaced for v8.  Never silently drop an object
    // that merely happens to have the managed name: a hostile/no-op index would otherwise be
    // erased before the post-migration validator gets a chance to fail closed.
    validate_rebuildable_index(
        conn,
        "orchestrator_runs_one_live_chat",
        "create unique index",
        "on orchestrator_runs(chat_id)",
    )?;
    validate_rebuildable_index(
        conn,
        "agent_runs_one_ceo_root",
        "create unique index",
        "on agent_runs(root_run_id)",
    )?;
    validate_rebuildable_index(
        conn,
        "agent_runs_one_ceo_revision",
        "create unique index",
        "on agent_runs(root_run_id, objective_revision)",
    )?;
    validate_rebuildable_index(
        conn,
        "supervisor_outbox_pending_idx",
        "create index",
        "on supervisor_outbox(root_run_id, state, root_seq)",
    )?;
    validate_rebuildable_index(
        conn,
        "supervisor_outbox_recovery_idx",
        "create index",
        "on supervisor_outbox(state, claim_epoch_ms)",
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS workspace_metadata (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            workspace_id TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        CREATE TABLE IF NOT EXISTS orchestrator_runs (
            root_run_id TEXT PRIMARY KEY,
            start_command_id TEXT NOT NULL UNIQUE,
            start_request_hash TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            chat_id TEXT,
            turn_id INTEGER,
            objective_summary TEXT NOT NULL CHECK(length(CAST(objective_summary AS BLOB)) <= 16384),
            objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
            control_revision INTEGER NOT NULL CHECK(control_revision >= 0),
            state_revision INTEGER NOT NULL CHECK(state_revision >= 0),
            next_root_event_seq INTEGER NOT NULL CHECK(next_root_event_seq >= 1),
            next_outbox_seq INTEGER NOT NULL DEFAULT 1 CHECK(next_outbox_seq >= 1),
            status TEXT NOT NULL CHECK(status IN ('starting','running','cancelling','completed','failed','cancelled','interrupted','needs_review')),
            cancel_cause TEXT CHECK(cancel_cause IS NULL OR cancel_cause IN ('user_stop','reassign','objective_replaced','parent_cancelled','timeout','shutdown')),
            supersedes_root_run_id TEXT,
            worker_session_id TEXT,
            owner_heartbeat_ms INTEGER CHECK(owner_heartbeat_ms IS NULL OR owner_heartbeat_ms >= 0),
            start_message_id INTEGER,
            settings_revision INTEGER NOT NULL CHECK(settings_revision >= 0),
            connection_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            route_source TEXT NOT NULL CHECK(route_source IN ('chat','agent_override','reassignment')),
            safety_mode TEXT NOT NULL,
            safety_filesystem TEXT NOT NULL,
            safety_shell TEXT NOT NULL,
            safety_network TEXT NOT NULL,
            language TEXT NOT NULL,
            priority INTEGER NOT NULL DEFAULT 0 CHECK(priority >= 0 AND priority <= 1000000000000),
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            heartbeat_ms INTEGER CHECK(heartbeat_ms IS NULL OR heartbeat_ms >= 0),
            FOREIGN KEY(workspace_id) REFERENCES workspace_metadata(workspace_id),
            FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE SET NULL,
            FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE SET NULL,
            FOREIGN KEY(start_message_id) REFERENCES messages(id) ON DELETE SET NULL,
            FOREIGN KEY(supersedes_root_run_id) REFERENCES orchestrator_runs(root_run_id) ON DELETE SET NULL
        );
        DROP INDEX IF EXISTS orchestrator_runs_one_live_chat;
        CREATE UNIQUE INDEX IF NOT EXISTS orchestrator_runs_one_live_chat
            ON orchestrator_runs(chat_id) WHERE chat_id IS NOT NULL AND status IN ('starting','running','cancelling','needs_review');
        CREATE TABLE IF NOT EXISTS agent_runs (
            agent_run_id TEXT PRIMARY KEY,
            request_hash TEXT NOT NULL,
            root_run_id TEXT NOT NULL,
            assignment_id TEXT NOT NULL,
            parent_agent_run_id TEXT,
            supersedes_agent_run_id TEXT,
            agent_id TEXT NOT NULL,
            attempt INTEGER NOT NULL CHECK(attempt >= 1 AND attempt <= 1000),
            objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
            state_revision INTEGER NOT NULL CHECK(state_revision >= 0),
            task_summary TEXT NOT NULL CHECK(length(CAST(task_summary AS BLOB)) <= 16384),
            context_manifest_json TEXT NOT NULL CHECK(length(CAST(context_manifest_json AS BLOB)) <= 65536 AND json_valid(context_manifest_json) = 1 AND json_type(context_manifest_json) = 'object'),
            context_hash TEXT NOT NULL,
            execution_status TEXT NOT NULL CHECK(execution_status IN ('queued','running','waiting','cancelling','completed','failed','cancelled','interrupted','superseded')),
            review_status TEXT NOT NULL CHECK(review_status IN ('not_required','pending','accepted','corrected','retry','escalated','rejected')),
            review_required_from_agent_run_id TEXT,
            connection_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            route_source TEXT NOT NULL CHECK(route_source IN ('chat','agent_override','reassignment')),
            max_input_tokens INTEGER NOT NULL CHECK(max_input_tokens BETWEEN 0 AND 1000000000000),
            max_output_tokens INTEGER NOT NULL CHECK(max_output_tokens BETWEEN 0 AND 1000000000000),
            max_total_tokens INTEGER NOT NULL CHECK(max_total_tokens BETWEEN 0 AND 1000000000000),
            max_steps INTEGER NOT NULL CHECK(max_steps BETWEEN 0 AND 1000000000000),
            max_tool_calls INTEGER NOT NULL CHECK(max_tool_calls BETWEEN 0 AND 1000000000000),
            max_files INTEGER NOT NULL CHECK(max_files BETWEEN 0 AND 1000000000000),
            max_duration_ms INTEGER NOT NULL CHECK(max_duration_ms BETWEEN 0 AND 1000000000000),
            used_input_tokens INTEGER NOT NULL DEFAULT 0 CHECK(used_input_tokens BETWEEN 0 AND 1000000000000),
            used_output_tokens INTEGER NOT NULL DEFAULT 0 CHECK(used_output_tokens BETWEEN 0 AND 1000000000000),
            used_total_tokens INTEGER NOT NULL DEFAULT 0 CHECK(used_total_tokens BETWEEN 0 AND 1000000000000),
            used_steps INTEGER NOT NULL DEFAULT 0 CHECK(used_steps BETWEEN 0 AND 1000000000000),
            used_tool_calls INTEGER NOT NULL DEFAULT 0 CHECK(used_tool_calls BETWEEN 0 AND 1000000000000),
            used_files INTEGER NOT NULL DEFAULT 0 CHECK(used_files BETWEEN 0 AND 1000000000000),
            max_elapsed_ms INTEGER NOT NULL DEFAULT 0 CHECK(max_elapsed_ms BETWEEN 0 AND 1000000000000),
            elapsed_ms INTEGER NOT NULL DEFAULT 0 CHECK(elapsed_ms BETWEEN 0 AND 1000000000000),
            report_json TEXT CHECK(report_json IS NULL OR (length(CAST(report_json AS BLOB)) <= 131072 AND json_valid(report_json) = 1 AND json_type(report_json) = 'object')),
            report_hash TEXT,
            evidence_json TEXT CHECK(evidence_json IS NULL OR (length(CAST(evidence_json AS BLOB)) <= 131072 AND json_valid(evidence_json) = 1 AND json_type(evidence_json) = 'object')),
            evidence_hash TEXT,
            effective_report_json TEXT CHECK(effective_report_json IS NULL OR (length(CAST(effective_report_json AS BLOB)) <= 131072 AND json_valid(effective_report_json) = 1 AND json_type(effective_report_json) = 'object')),
            effective_report_hash TEXT,
            effective_evidence_json TEXT CHECK(effective_evidence_json IS NULL OR (length(CAST(effective_evidence_json AS BLOB)) <= 131072 AND json_valid(effective_evidence_json) = 1 AND json_type(effective_evidence_json) = 'object')),
            effective_evidence_hash TEXT,
            effective_report_source TEXT CHECK(effective_report_source IS NULL OR effective_report_source IN ('original','corrected')),
            cancel_cause TEXT CHECK(cancel_cause IS NULL OR cancel_cause IN ('user_stop','reassign','objective_replaced','parent_cancelled','timeout','shutdown')),
            cleanup_status TEXT NOT NULL DEFAULT 'pending' CHECK(cleanup_status IN ('pending','confirmed','unknown')),
            cleanup_lifetime TEXT CHECK(cleanup_lifetime IS NULL OR cleanup_lifetime IN ('strong','weak')),
            cleanup_state_revision INTEGER CHECK(cleanup_state_revision IS NULL OR cleanup_state_revision >= 0),
            cleanup_control_revision INTEGER CHECK(cleanup_control_revision IS NULL OR cleanup_control_revision >= 0),
            cleanup_proof_hash TEXT,
            cleanup_detail TEXT,
            reassignment_request_hash TEXT,
            priority INTEGER NOT NULL DEFAULT 0 CHECK(priority BETWEEN 0 AND 1000000000000),
            worker_session_id TEXT,
            owner_heartbeat_ms INTEGER CHECK(owner_heartbeat_ms IS NULL OR owner_heartbeat_ms >= 0),
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            heartbeat_ms INTEGER CHECK(heartbeat_ms IS NULL OR heartbeat_ms >= 0),
            CHECK((parent_agent_run_id IS NULL AND agent_id = 'ceo' AND review_status = 'not_required') OR parent_agent_run_id IS NOT NULL),
            CHECK((parent_agent_run_id IS NULL AND review_status = 'not_required') OR
                  (parent_agent_run_id IS NOT NULL AND review_status <> 'not_required')),
            CHECK(parent_agent_run_id IS NULL OR agent_id <> 'ceo'),
            CHECK((parent_agent_run_id IS NULL AND review_required_from_agent_run_id IS NULL) OR parent_agent_run_id IS NOT NULL),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(parent_agent_run_id) REFERENCES agent_runs(agent_run_id) ON DELETE SET NULL,
            FOREIGN KEY(supersedes_agent_run_id) REFERENCES agent_runs(agent_run_id) ON DELETE SET NULL,
            FOREIGN KEY(review_required_from_agent_run_id) REFERENCES agent_runs(agent_run_id) ON DELETE SET NULL,
            UNIQUE(root_run_id, assignment_id, attempt)
        );
        DROP INDEX IF EXISTS agent_runs_one_ceo_root;
        CREATE UNIQUE INDEX IF NOT EXISTS agent_runs_one_ceo_revision
            ON agent_runs(root_run_id, objective_revision) WHERE parent_agent_run_id IS NULL;
        CREATE INDEX IF NOT EXISTS agent_runs_parent_idx ON agent_runs(root_run_id, parent_agent_run_id);
        CREATE INDEX IF NOT EXISTS agent_runs_status_idx ON agent_runs(root_run_id, execution_status);
        CREATE INDEX IF NOT EXISTS agent_runs_review_idx ON agent_runs(root_run_id, review_status);
        CREATE TABLE IF NOT EXISTS supervisor_inbox (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            command_id TEXT NOT NULL UNIQUE,
            root_run_id TEXT NOT NULL,
            target_agent_run_id TEXT,
            message_id INTEGER,
            kind TEXT NOT NULL CHECK(kind IN ('instruction','replace_objective','reprioritize','cancel_root','cancel_instance','reassign_instance','status_query')),
            expected_objective_revision INTEGER NOT NULL CHECK(expected_objective_revision >= 1),
            expected_control_revision INTEGER NOT NULL CHECK(expected_control_revision >= 0),
            payload_json TEXT NOT NULL CHECK(length(CAST(payload_json AS BLOB)) <= 65536 AND json_valid(payload_json) = 1 AND json_type(payload_json) = 'object'),
            state TEXT NOT NULL CHECK(state IN ('pending','processing','applied','rejected','needs_review')),
            result_json TEXT CHECK(result_json IS NULL OR (length(CAST(result_json AS BLOB)) <= 65536 AND json_valid(result_json) = 1 AND json_type(result_json) = 'object')),
            result_hash TEXT,
            request_hash TEXT NOT NULL,
            message_was_present INTEGER NOT NULL CHECK(message_was_present IN (0,1)),
            claim_worker_session_id TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            claimed_at TEXT,
            applied_at TEXT,
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(target_agent_run_id) REFERENCES agent_runs(agent_run_id) ON DELETE SET NULL,
            FOREIGN KEY(message_id) REFERENCES messages(id) ON DELETE SET NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS supervisor_inbox_one_processing_root
            ON supervisor_inbox(root_run_id) WHERE state = 'processing';
        CREATE INDEX IF NOT EXISTS supervisor_inbox_root_seq_idx ON supervisor_inbox(root_run_id, seq);
        CREATE TABLE IF NOT EXISTS run_reviews (
            review_id TEXT PRIMARY KEY,
            request_hash TEXT NOT NULL,
            root_run_id TEXT NOT NULL,
            reviewer_agent_run_id TEXT NOT NULL,
            subject_agent_run_id TEXT NOT NULL,
            objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
            subject_report_hash TEXT NOT NULL,
            subject_evidence_hash TEXT NOT NULL,
            verdict TEXT NOT NULL CHECK(verdict IN ('accept','correct','retry','escalate','reject')),
            notes TEXT NOT NULL CHECK(length(CAST(notes AS BLOB)) <= 16384),
            corrected_report_json TEXT CHECK(corrected_report_json IS NULL OR (length(CAST(corrected_report_json AS BLOB)) <= 131072 AND json_valid(corrected_report_json) = 1 AND json_type(corrected_report_json) = 'object')),
            corrected_report_hash TEXT,
            corrected_evidence_json TEXT CHECK(corrected_evidence_json IS NULL OR (length(CAST(corrected_evidence_json AS BLOB)) <= 131072 AND json_valid(corrected_evidence_json) = 1 AND json_type(corrected_evidence_json) = 'object')),
            corrected_evidence_hash TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(reviewer_agent_run_id) REFERENCES agent_runs(agent_run_id),
            FOREIGN KEY(subject_agent_run_id) REFERENCES agent_runs(agent_run_id)
        );
        CREATE TABLE IF NOT EXISTS run_events (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            root_seq INTEGER NOT NULL CHECK(root_seq >= 1),
            event_key TEXT NOT NULL,
            root_run_id TEXT NOT NULL,
            agent_run_id TEXT,
            command_id TEXT,
            kind TEXT NOT NULL,
            schema_version INTEGER NOT NULL CHECK(schema_version = 1),
            payload_json TEXT NOT NULL CHECK(length(CAST(payload_json AS BLOB)) <= 65536 AND json_valid(payload_json) = 1 AND json_type(payload_json) = 'object'),
            payload_hash TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(root_run_id, root_seq),
            UNIQUE(root_run_id, event_key),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(agent_run_id) REFERENCES agent_runs(agent_run_id) ON DELETE SET NULL,
            FOREIGN KEY(command_id) REFERENCES supervisor_inbox(command_id) ON DELETE SET NULL
        );
        CREATE INDEX IF NOT EXISTS run_events_root_cursor_idx ON run_events(root_run_id, root_seq);
        CREATE INDEX IF NOT EXISTS run_events_agent_idx ON run_events(agent_run_id, seq);
        CREATE TABLE IF NOT EXISTS model_attempts (
            model_attempt_id INTEGER PRIMARY KEY AUTOINCREMENT,
            request_hash TEXT NOT NULL,
            root_run_id TEXT NOT NULL,
            agent_run_id TEXT NOT NULL,
            objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
            idempotency_key TEXT NOT NULL,
            connection_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            route_source TEXT NOT NULL CHECK(route_source IN ('chat','agent_override','reassignment')),
            fallback_reason TEXT CHECK(fallback_reason IS NULL OR length(CAST(fallback_reason AS BLOB)) <= 16384),
            state TEXT NOT NULL CHECK(state IN ('started','completed','failed','unknown')),
            result_json TEXT NOT NULL CHECK(length(CAST(result_json AS BLOB)) <= 65536 AND json_valid(result_json) = 1 AND json_type(result_json) = 'object'),
            result_hash TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            completed_at TEXT,
            UNIQUE(root_run_id, idempotency_key),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(agent_run_id) REFERENCES agent_runs(agent_run_id)
        );
        CREATE TABLE IF NOT EXISTS usage_deltas (
            usage_delta_id INTEGER PRIMARY KEY AUTOINCREMENT,
            request_hash TEXT NOT NULL,
            root_run_id TEXT NOT NULL,
            agent_run_id TEXT NOT NULL,
            objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
            idempotency_key TEXT NOT NULL,
            input_tokens INTEGER NOT NULL CHECK(input_tokens BETWEEN 0 AND 1000000000000),
            output_tokens INTEGER NOT NULL CHECK(output_tokens BETWEEN 0 AND 1000000000000),
            total_tokens INTEGER NOT NULL CHECK(total_tokens BETWEEN 0 AND 1000000000000),
            steps INTEGER NOT NULL CHECK(steps BETWEEN 0 AND 1000000000000),
            tool_calls INTEGER NOT NULL CHECK(tool_calls BETWEEN 0 AND 1000000000000),
            files INTEGER NOT NULL CHECK(files BETWEEN 0 AND 1000000000000),
            elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms BETWEEN 0 AND 1000000000000),
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(root_run_id, idempotency_key),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(agent_run_id) REFERENCES agent_runs(agent_run_id)
        );
        CREATE INDEX IF NOT EXISTS model_attempts_agent_idx ON model_attempts(root_run_id, agent_run_id);
        CREATE INDEX IF NOT EXISTS usage_deltas_agent_idx ON usage_deltas(root_run_id, agent_run_id);
        CREATE TABLE IF NOT EXISTS supervisor_outbox (
            signal_id TEXT PRIMARY KEY,
            idempotency_key TEXT NOT NULL,
            root_run_id TEXT NOT NULL,
            target_agent_run_id TEXT,
            kind TEXT NOT NULL CHECK(kind IN ('inbox_available','cancel_root','cancel_subtree','cancel_agent','terminal_completion','work_available','needs_review')),
            cause TEXT NOT NULL,
            root_seq INTEGER NOT NULL CHECK(root_seq >= 1),
            state TEXT NOT NULL CHECK(state IN ('pending','claimed','applied')),
            claim_worker_session_id TEXT,
            payload_json TEXT NOT NULL CHECK(length(CAST(payload_json AS BLOB)) <= 16384 AND json_valid(payload_json) = 1 AND json_type(payload_json) = 'object'),
            payload_hash TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            claimed_at TEXT,
            applied_at TEXT,
            claim_epoch_ms INTEGER,
            claim_token TEXT,
            identity_hash TEXT NOT NULL,
            UNIQUE(root_run_id, idempotency_key),
            UNIQUE(root_run_id, root_seq),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(target_agent_run_id) REFERENCES agent_runs(agent_run_id) ON DELETE SET NULL,
            CHECK((state = 'pending' AND claim_worker_session_id IS NULL) OR state <> 'pending')
        );
        CREATE INDEX IF NOT EXISTS supervisor_outbox_pending_idx
            ON supervisor_outbox(root_run_id, state, root_seq);
        CREATE INDEX IF NOT EXISTS supervisor_outbox_recovery_idx
            ON supervisor_outbox(state, claim_epoch_ms);
        CREATE TABLE IF NOT EXISTS supervisor_handoffs (
            root_run_id TEXT NOT NULL,
            objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
            request_hash TEXT NOT NULL,
            context_manifest_json TEXT,
            context_hash TEXT,
            max_input_tokens INTEGER,
            max_output_tokens INTEGER,
            max_total_tokens INTEGER,
            max_steps INTEGER,
            max_tool_calls INTEGER,
            max_files INTEGER,
            max_duration_ms INTEGER,
            budgets_unlimited INTEGER CHECK(budgets_unlimited IS NULL OR budgets_unlimited IN (0,1)),
            state TEXT NOT NULL CHECK(state IN ('pending','published')),
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            published_at TEXT,
            PRIMARY KEY(root_run_id, objective_revision),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id)
        );
        CREATE TABLE IF NOT EXISTS supervisor_incidents (
            incident_id TEXT PRIMARY KEY,
            root_run_id TEXT NOT NULL,
            kind TEXT NOT NULL CHECK(kind IN ('inbox','review','tool_unknown','model_unknown','budget','cleanup','handoff')),
            source_key TEXT NOT NULL,
            request_hash TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('open','resolved','rejected','dismissed','retry')),
            resolution_hash TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            resolved_at TEXT,
            UNIQUE(root_run_id, kind, source_key),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id)
        );
        CREATE INDEX IF NOT EXISTS supervisor_incidents_root_idx ON supervisor_incidents(root_run_id, state);
        CREATE TABLE IF NOT EXISTS supervisor_review_consumptions (
            review_id TEXT PRIMARY KEY,
            root_run_id TEXT NOT NULL,
            resolution TEXT NOT NULL CHECK(resolution IN ('resolved','rejected','dismissed')),
            consumed_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY(review_id) REFERENCES run_reviews(review_id),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id)
        );
        CREATE TABLE IF NOT EXISTS supervisor_run_finalizations (
            root_run_id TEXT PRIMARY KEY,
            request_hash TEXT NOT NULL,
            turn_id INTEGER NOT NULL,
            message_id INTEGER NOT NULL,
            terminal_status TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
            FOREIGN KEY(turn_id) REFERENCES turns(id),
            FOREIGN KEY(message_id) REFERENCES messages(id)
        );
        CREATE TRIGGER IF NOT EXISTS run_events_append_only_update
            BEFORE UPDATE ON run_events BEGIN SELECT RAISE(ABORT, 'run_events is append-only'); END;
        CREATE TRIGGER IF NOT EXISTS run_events_append_only_delete
            BEFORE DELETE ON run_events BEGIN SELECT RAISE(ABORT, 'run_events is append-only'); END;
        CREATE TRIGGER IF NOT EXISTS run_reviews_append_only_update
            BEFORE UPDATE ON run_reviews BEGIN SELECT RAISE(ABORT, 'run_reviews is append-only'); END;
        CREATE TRIGGER IF NOT EXISTS run_reviews_append_only_delete
            BEFORE DELETE ON run_reviews BEGIN SELECT RAISE(ABORT, 'run_reviews is append-only'); END;",
    )?;

    // v8 adds the per-root outbox cursor.  Keep this additive for v7 fixtures; the surrounding
    // DbManager transaction makes the migration atomic and user_version is advanced only after
    // all validation succeeds.
    DbManager::add_column_if_missing(
        conn,
        "orchestrator_runs",
        "next_outbox_seq",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    DbManager::add_column_if_missing(conn, "model_attempts", "result_hash", "TEXT")?;
    DbManager::add_column_if_missing(
        conn,
        "agent_runs",
        "cleanup_status",
        "TEXT NOT NULL DEFAULT 'pending'",
    )?;
    DbManager::add_column_if_missing(conn, "agent_runs", "cleanup_lifetime", "TEXT")?;
    DbManager::add_column_if_missing(conn, "agent_runs", "cleanup_state_revision", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "agent_runs", "cleanup_control_revision", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "agent_runs", "cleanup_proof_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "agent_runs", "cleanup_detail", "TEXT")?;
    DbManager::add_column_if_missing(conn, "agent_runs", "reassignment_request_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "supervisor_outbox", "claim_token", "TEXT")?;
    DbManager::add_column_if_missing(conn, "supervisor_outbox", "identity_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "supervisor_inbox", "result_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "run_events", "payload_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "context_manifest_json", "TEXT")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "context_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "max_input_tokens", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "max_output_tokens", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "max_total_tokens", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "max_steps", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "max_tool_calls", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "max_files", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "max_duration_ms", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "supervisor_handoffs", "budgets_unlimited", "INTEGER")?;
    let legacy_outbox_rows: Vec<(String, String, String, Option<String>, String, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT signal_id, idempotency_key, root_run_id, target_agent_run_id, kind, cause, payload_json
             FROM supervisor_outbox",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (signal_id, idempotency_key, root_run_id, target_agent_run_id, kind, cause, payload_json) in
        legacy_outbox_rows
    {
        let mut payload: Value = serde_json::from_str(&payload_json)
            .map_err(|_| schema_error("invalid legacy outbox payload".to_string()))?;
        scrub_sensitive_fields(&mut payload);
        let (safe_payload_json, payload_hash) =
            hash_json(&payload, MAX_OUTBOX_PAYLOAD_BYTES, "outbox payload")
                .map_err(|error| schema_error(error.to_string()))?;
        let identity = outbox_identity_value(
            &RootRunId::new(&root_run_id)
                .map_err(|error| schema_error(error.to_string()))?,
            target_agent_run_id
                .as_deref()
                .map(AgentRunId::new)
                .transpose()
                .map_err(|error| schema_error(error.to_string()))?,
            parse_outbox_kind(&kind).map_err(|error| schema_error(error.to_string()))?,
            &cause,
            &idempotency_key,
            &payload,
        )
        .map_err(|error| schema_error(error.to_string()))?;
        let (_, identity_hash) =
            hash_json(&identity, MAX_OUTBOX_PAYLOAD_BYTES, "outbox identity")
                .map_err(|error| schema_error(error.to_string()))?;
        conn.execute(
            "UPDATE supervisor_outbox SET payload_json = ?1, payload_hash = ?2,
                    identity_hash = ?3 WHERE signal_id = ?4",
            params![safe_payload_json, payload_hash, identity_hash, signal_id],
        )?;
    }
    let legacy_model_rows: Vec<(i64, String)> = {
        let mut statement = conn.prepare(
            "SELECT model_attempt_id, result_json FROM model_attempts",
        )?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (model_attempt_id, result_json) in legacy_model_rows {
        let mut value: Value = serde_json::from_str(&result_json).map_err(|_| {
            rusqlite::Error::InvalidParameterName("invalid legacy model attempt result".to_string())
        })?;
        scrub_sensitive_fields(&mut value);
        let (_, result_hash) =
            hash_json(&value, MAX_INBOX_RESULT_BYTES, "model attempt result")
                .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
        let marker = canonical_json(
            &json_object([("sha256", Value::String(result_hash.clone()))]),
            MAX_INBOX_RESULT_BYTES,
            "redacted model attempt result",
        )
        .map_err(|error| schema_error(error.to_string()))?;
        conn.execute(
            "UPDATE model_attempts SET result_json = ?1, result_hash = ?2 WHERE model_attempt_id = ?3",
            params![marker, result_hash, model_attempt_id],
        )?;
    }
    migrate_supervisor_foreign_keys(conn)?;

    DbManager::add_column_if_missing(conn, "tool_calls", "root_run_id", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "agent_run_id", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "objective_revision", "INTEGER")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "operation_key", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "effect_phase", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "input_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "output_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "evidence_hash", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "started_at", "TEXT")?;
    DbManager::add_column_if_missing(conn, "tool_calls", "completed_at", "TEXT")?;
    let legacy_tool_rows: Vec<(i64, String, String, Option<String>)> = {
        let mut statement = conn.prepare(
            "SELECT id, input, output, evidence_json FROM tool_calls
             WHERE root_run_id IS NOT NULL",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (tool_id, input, output, evidence_json) in legacy_tool_rows {
        let mut input_value: Value = serde_json::from_str(&input).map_err(|_| {
            rusqlite::Error::InvalidParameterName("invalid legacy tool input".to_string())
        })?;
        scrub_sensitive_fields(&mut input_value);
        let (_, input_hash) = hash_json(&input_value, MAX_EVENT_PAYLOAD_BYTES, "tool input")
            .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
        let output_hash = hash_bytes(output.as_bytes());
        let evidence_hash = evidence_json
            .as_deref()
            .map(|raw| {
                serde_json::from_str::<Value>(raw)
                    .ok()
                    .and_then(|value| hash_json(&value, MAX_EVIDENCE_BYTES, "tool evidence").ok())
                    .map(|(_, hash)| hash)
                    .unwrap_or_else(|| hash_bytes(raw.as_bytes()))
            })
            .unwrap_or_else(|| hash_bytes(b""));
        conn.execute(
            "UPDATE tool_calls SET input = '{}', output = '{}', evidence_json = NULL,
                    input_hash = ?1, output_hash = ?2, evidence_hash = ?3 WHERE id = ?4",
            params![input_hash, output_hash, evidence_hash, tool_id],
        )?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS tool_calls_supervisor_root_idx ON tool_calls(root_run_id)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS tool_calls_supervisor_agent_idx ON tool_calls(agent_run_id)",
        [],
    )?;
    conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS tool_calls_supervisor_operation_idx
         ON tool_calls(root_run_id, operation_key) WHERE operation_key IS NOT NULL",
        [],
    )?;
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS supervisor_tool_calls_phase_insert
         BEFORE INSERT ON tool_calls
         WHEN NEW.root_run_id IS NOT NULL AND (NEW.effect_phase IS NULL OR NEW.effect_phase NOT IN ('running','completed','unknown'))
         BEGIN SELECT RAISE(ABORT, 'invalid Supervisor tool effect phase'); END;
         CREATE TRIGGER IF NOT EXISTS supervisor_tool_calls_phase_update
         BEFORE UPDATE OF effect_phase ON tool_calls
         WHEN NEW.root_run_id IS NOT NULL AND (NEW.effect_phase IS NULL OR NEW.effect_phase NOT IN ('running','completed','unknown'))
         BEGIN SELECT RAISE(ABORT, 'invalid Supervisor tool effect phase'); END;
         CREATE TRIGGER IF NOT EXISTS supervisor_tool_calls_fields_insert
         BEFORE INSERT ON tool_calls
         WHEN NEW.root_run_id IS NOT NULL AND
              (NEW.agent_run_id IS NULL OR NEW.operation_key IS NULL OR length(CAST(NEW.operation_key AS BLOB)) = 0 OR
               length(CAST(NEW.operation_key AS BLOB)) > 192 OR NEW.objective_revision IS NULL OR NEW.objective_revision < 1)
         BEGIN SELECT RAISE(ABORT, 'invalid Supervisor tool association'); END;
         CREATE TRIGGER IF NOT EXISTS supervisor_tool_calls_fields_update
         BEFORE UPDATE OF root_run_id, agent_run_id, operation_key, objective_revision ON tool_calls
         WHEN NEW.root_run_id IS NOT NULL AND
              (NEW.agent_run_id IS NULL OR NEW.operation_key IS NULL OR length(CAST(NEW.operation_key AS BLOB)) = 0 OR
               length(CAST(NEW.operation_key AS BLOB)) > 192 OR NEW.objective_revision IS NULL OR NEW.objective_revision < 1 OR
               NEW.effect_phase IS NULL OR NEW.effect_phase NOT IN ('running','completed','unknown'))
         BEGIN SELECT RAISE(ABORT, 'invalid Supervisor tool association'); END;",
    )?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS supervisor_snapshot_epochs (
            root_run_id TEXT PRIMARY KEY,
            generation INTEGER NOT NULL CHECK(generation >= 0),
            FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id) ON DELETE CASCADE
        );
        INSERT OR IGNORE INTO supervisor_snapshot_epochs(root_run_id, generation)
            SELECT root_run_id, 0 FROM orchestrator_runs;
        CREATE TRIGGER IF NOT EXISTS supervisor_snapshot_root_insert
            AFTER INSERT ON orchestrator_runs
            BEGIN
                INSERT INTO supervisor_snapshot_epochs(root_run_id, generation)
                VALUES (NEW.root_run_id, 1)
                ON CONFLICT(root_run_id) DO UPDATE SET generation = generation + 1;
            END;
        CREATE TRIGGER IF NOT EXISTS supervisor_snapshot_root_update
            AFTER UPDATE ON orchestrator_runs
            BEGIN
                UPDATE supervisor_snapshot_epochs SET generation = generation + 1
                WHERE root_run_id = NEW.root_run_id;
            END;",
    )?;
    for table in [
        "agent_runs",
        "tool_calls",
        "supervisor_inbox",
        "run_reviews",
        "run_events",
        "model_attempts",
        "supervisor_outbox",
        "supervisor_handoffs",
        "supervisor_incidents",
        "supervisor_review_consumptions",
    ] {
        for (operation, row_alias) in [("insert", "NEW"), ("update", "NEW"), ("delete", "OLD")] {
            let trigger = format!(
                "CREATE TRIGGER IF NOT EXISTS supervisor_snapshot_{table}_{operation}
                 AFTER {operation} ON {table}
                 WHEN {row_alias}.root_run_id IS NOT NULL
                 BEGIN
                     UPDATE supervisor_snapshot_epochs SET generation = generation + 1
                     WHERE root_run_id = {row_alias}.root_run_id;
                 END"
            );
            conn.execute(&trigger, [])?;
        }
    }

    let workspace_id: Option<String> = conn
        .query_row(
            "SELECT workspace_id FROM workspace_metadata WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if workspace_id.is_none() {
        let generated = WorkspaceId::generate()
            .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
        conn.execute(
            "INSERT INTO workspace_metadata (singleton, workspace_id) VALUES (1, ?1)",
            params![generated.as_str()],
        )?;
    }
    validate_supervisor_schema(conn)?;
    Ok(())
}

pub(super) fn migrate_supervisor_v10(conn: &Connection) -> rusqlite::Result<()> {
    let incident_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'supervisor_incidents'",
        [],
        |row| row.get(0),
    )?;
    let compact = incident_sql
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '"' && *character != '`')
        .collect::<String>()
        .to_ascii_lowercase();
    if !compact.contains("unique(root_run_id,kind,source_key)") {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS supervisor_snapshot_supervisor_incidents_insert;
             DROP TRIGGER IF EXISTS supervisor_snapshot_supervisor_incidents_update;
             DROP TRIGGER IF EXISTS supervisor_snapshot_supervisor_incidents_delete;
             ALTER TABLE supervisor_incidents RENAME TO supervisor_incidents_v9;
             CREATE TABLE supervisor_incidents (
                incident_id TEXT PRIMARY KEY,
                root_run_id TEXT NOT NULL,
                kind TEXT NOT NULL CHECK(kind IN ('inbox','review','tool_unknown','model_unknown','budget','cleanup','handoff')),
                source_key TEXT NOT NULL,
                request_hash TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('open','resolved','rejected','dismissed','retry')),
                resolution_hash TEXT,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                resolved_at TEXT,
                UNIQUE(root_run_id, kind, source_key),
                FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id)
             );
             INSERT INTO supervisor_incidents
                (incident_id, root_run_id, kind, source_key, request_hash, state,
                 resolution_hash, created_at, resolved_at)
             SELECT incident_id, root_run_id, kind, source_key, request_hash, state,
                    resolution_hash, created_at, resolved_at
             FROM supervisor_incidents_v9;
             DROP TABLE supervisor_incidents_v9;
             CREATE INDEX supervisor_incidents_root_idx
                ON supervisor_incidents(root_run_id, state);",
        )?;
    }
    for (operation, row_alias) in [("insert", "NEW"), ("update", "NEW"), ("delete", "OLD")] {
        conn.execute(
            &format!(
                "CREATE TRIGGER IF NOT EXISTS supervisor_snapshot_supervisor_incidents_{operation}
                 AFTER {operation} ON supervisor_incidents
                 BEGIN
                     UPDATE supervisor_snapshot_epochs SET generation = generation + 1
                     WHERE root_run_id = {row_alias}.root_run_id;
                 END"
            ),
            [],
        )?;
    }
    Ok(())
}

pub(super) fn validate_current_supervisor_schema(conn: &Connection) -> rusqlite::Result<()> {
    validate_supervisor_schema(conn)?;
    for table in [
        "supervisor_snapshot_epochs",
        "supervisor_review_consumptions",
        "application_schema_manifest",
    ] {
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
            params![table],
            |row| row.get(0),
        )?;
        if exists != 1 {
            return Err(schema_error(format!(
                "Supervisor schema drift detected in {table}"
            )));
        }
    }
    let incident_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'supervisor_incidents'",
        [],
        |row| row.get(0),
    )?;
    let compact = incident_sql
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '"' && *character != '`')
        .collect::<String>()
        .to_ascii_lowercase();
    if !compact.contains("unique(root_run_id,kind,source_key)") {
        return Err(schema_error(
            "Supervisor incident identity schema drift detected".to_string(),
        ));
    }
    Ok(())
}

fn schema_error(message: String) -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName(message)
}

fn validate_rebuildable_index(
    conn: &Connection,
    name: &str,
    required_prefix: &str,
    required_marker: &str,
) -> rusqlite::Result<()> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
            params![name],
            |row| row.get(0),
        )
        .optional()?;
    let Some(sql) = sql else {
        return Ok(());
    };
    let normalized = sql.to_ascii_lowercase().replace(' ', "");
    let prefix = required_prefix.to_ascii_lowercase().replace(' ', "");
    let marker = required_marker.to_ascii_lowercase().replace(' ', "");
    if !normalized.contains(&prefix) || !normalized.contains(&marker) {
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "Supervisor schema index drift detected: {name}"
        )));
    }
    Ok(())
}

/// Add the root/agent ownership constraints that were absent from the v7 attempt/usage tables.
/// SQLite cannot add a foreign key with ALTER TABLE, so an old table is rebuilt in the same
/// migration transaction.  Copying with foreign-key enforcement enabled deliberately fails
/// closed if a legacy database contains an orphaned row; the surrounding init transaction then
/// rolls back without advancing user_version.
fn migrate_supervisor_foreign_keys(conn: &Connection) -> rusqlite::Result<()> {
    if !has_foreign_key(conn, "model_attempts", "root_run_id", "orchestrator_runs", "root_run_id")?
        || !has_foreign_key(conn, "model_attempts", "agent_run_id", "agent_runs", "agent_run_id")?
    {
        conn.execute_batch(
            "CREATE TABLE model_attempts__v8 (
                model_attempt_id INTEGER PRIMARY KEY AUTOINCREMENT,
                request_hash TEXT NOT NULL,
                root_run_id TEXT NOT NULL,
                agent_run_id TEXT NOT NULL,
                objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
                idempotency_key TEXT NOT NULL,
                connection_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                route_source TEXT NOT NULL CHECK(route_source IN ('chat','agent_override','reassignment')),
                fallback_reason TEXT CHECK(fallback_reason IS NULL OR length(CAST(fallback_reason AS BLOB)) <= 16384),
                state TEXT NOT NULL CHECK(state IN ('started','completed','failed','unknown')),
                result_json TEXT NOT NULL CHECK(length(CAST(result_json AS BLOB)) <= 65536 AND json_valid(result_json) = 1 AND json_type(result_json) = 'object'),
                result_hash TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                completed_at TEXT,
                UNIQUE(root_run_id, idempotency_key),
                FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
                FOREIGN KEY(agent_run_id) REFERENCES agent_runs(agent_run_id)
            );
            INSERT INTO model_attempts__v8
                (model_attempt_id, request_hash, root_run_id, agent_run_id, objective_revision,
                 idempotency_key, connection_id, provider, model, route_source, fallback_reason,
                 state, result_json, result_hash, created_at, completed_at)
            SELECT model_attempt_id, request_hash, root_run_id, agent_run_id, objective_revision,
                   idempotency_key, connection_id, provider, model, route_source, fallback_reason,
                   state, result_json, result_hash, created_at, completed_at
            FROM model_attempts;
            DROP TABLE model_attempts;
            ALTER TABLE model_attempts__v8 RENAME TO model_attempts;
            CREATE INDEX IF NOT EXISTS model_attempts_agent_idx ON model_attempts(root_run_id, agent_run_id);",
        )?;
    }
    if !has_foreign_key(conn, "usage_deltas", "root_run_id", "orchestrator_runs", "root_run_id")?
        || !has_foreign_key(conn, "usage_deltas", "agent_run_id", "agent_runs", "agent_run_id")?
    {
        conn.execute_batch(
            "CREATE TABLE usage_deltas__v8 (
                usage_delta_id INTEGER PRIMARY KEY AUTOINCREMENT,
                request_hash TEXT NOT NULL,
                root_run_id TEXT NOT NULL,
                agent_run_id TEXT NOT NULL,
                objective_revision INTEGER NOT NULL CHECK(objective_revision >= 1),
                idempotency_key TEXT NOT NULL,
                input_tokens INTEGER NOT NULL CHECK(input_tokens BETWEEN 0 AND 1000000000000),
                output_tokens INTEGER NOT NULL CHECK(output_tokens BETWEEN 0 AND 1000000000000),
                total_tokens INTEGER NOT NULL CHECK(total_tokens BETWEEN 0 AND 1000000000000),
                steps INTEGER NOT NULL CHECK(steps BETWEEN 0 AND 1000000000000),
                tool_calls INTEGER NOT NULL CHECK(tool_calls BETWEEN 0 AND 1000000000000),
                files INTEGER NOT NULL CHECK(files BETWEEN 0 AND 1000000000000),
                elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms BETWEEN 0 AND 1000000000000),
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(root_run_id, idempotency_key),
                FOREIGN KEY(root_run_id) REFERENCES orchestrator_runs(root_run_id),
                FOREIGN KEY(agent_run_id) REFERENCES agent_runs(agent_run_id)
            );
            INSERT INTO usage_deltas__v8
                (usage_delta_id, request_hash, root_run_id, agent_run_id, objective_revision,
                 idempotency_key, input_tokens, output_tokens, total_tokens, steps, tool_calls,
                 files, elapsed_ms, created_at)
            SELECT usage_delta_id, request_hash, root_run_id, agent_run_id, objective_revision,
                   idempotency_key, input_tokens, output_tokens, total_tokens, steps, tool_calls,
                   files, elapsed_ms, created_at
            FROM usage_deltas;
            DROP TABLE usage_deltas;
            ALTER TABLE usage_deltas__v8 RENAME TO usage_deltas;
            CREATE INDEX IF NOT EXISTS usage_deltas_agent_idx ON usage_deltas(root_run_id, agent_run_id);",
        )?;
    }
    Ok(())
}

fn has_foreign_key(
    conn: &Connection,
    table: &str,
    from: &str,
    parent: &str,
    to: &str,
) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare(&format!("PRAGMA foreign_key_list({table})"))?;
    let foreign_keys = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(foreign_keys
        .into_iter()
        .any(|(actual_parent, actual_from, actual_to)| {
            actual_parent == parent && actual_from == from && actual_to == to
        }))
}

fn workspace_id_conn(conn: &Connection) -> SupervisorResult<WorkspaceId> {
    let value: String = storage(conn.query_row(
        "SELECT workspace_id FROM workspace_metadata WHERE singleton = 1",
        [],
        |row| row.get(0),
    ))?;
    WorkspaceId::new(&value).map_err(SupervisorError::from)
}

fn validate_supervisor_schema(conn: &Connection) -> rusqlite::Result<()> {
    const REQUIRED: &[(&str, &[&str])] = &[
        (
            "orchestrator_runs",
            &[
                "root_run_id",
                "next_root_event_seq",
                "next_outbox_seq",
                "status",
            ],
        ),
        (
            "agent_runs",
            &[
                "agent_run_id",
                "root_run_id",
                "objective_revision",
                "execution_status",
                "cleanup_status",
                "cleanup_lifetime",
                "cleanup_state_revision",
                "cleanup_control_revision",
                "cleanup_proof_hash",
                "reassignment_request_hash",
            ],
        ),
        (
            "supervisor_inbox",
            &[
                "command_id",
                "root_run_id",
                "payload_json",
                "request_hash",
                "state",
            ],
        ),
        (
            "run_events",
            &["root_run_id", "root_seq", "payload_json", "event_key"],
        ),
        (
            "run_reviews",
            &[
                "review_id",
                "root_run_id",
                "subject_report_hash",
                "subject_evidence_hash",
            ],
        ),
        (
            "model_attempts",
            &[
                "model_attempt_id",
                "root_run_id",
                "idempotency_key",
                "state",
            ],
        ),
        (
            "supervisor_outbox",
            &[
                "signal_id",
                "idempotency_key",
                "root_run_id",
                "root_seq",
                "state",
                "payload_hash",
                "claim_token",
                "identity_hash",
            ],
        ),
        ("supervisor_handoffs", &["root_run_id", "objective_revision", "request_hash", "state"]),
        ("supervisor_incidents", &["incident_id", "root_run_id", "kind", "source_key", "request_hash", "state"]),
    ];
    for (table, columns) in REQUIRED {
        let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let actual = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if actual.is_empty()
            || columns
                .iter()
                .any(|column| !actual.iter().any(|value| value == column))
        {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "Supervisor schema drift detected in {table}"
            )));
        }
    }
    for (table, from, parent, to, on_delete) in [
        (
            "orchestrator_runs",
            "workspace_id",
            "workspace_metadata",
            "workspace_id",
            "NO ACTION",
        ),
        ("orchestrator_runs", "chat_id", "chats", "id", "SET NULL"),
        ("orchestrator_runs", "turn_id", "turns", "id", "SET NULL"),
        (
            "supervisor_inbox",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
        (
            "run_events",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
        (
            "run_reviews",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
        (
            "model_attempts",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
        (
            "usage_deltas",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
        (
            "supervisor_outbox",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
        (
            "supervisor_outbox",
            "target_agent_run_id",
            "agent_runs",
            "agent_run_id",
            "SET NULL",
        ),
        (
            "supervisor_handoffs",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
        (
            "supervisor_incidents",
            "root_run_id",
            "orchestrator_runs",
            "root_run_id",
            "NO ACTION",
        ),
    ] {
        validate_foreign_key(conn, table, from, parent, to, on_delete)?;
    }
    let object_sql: Vec<(String, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT type, name, COALESCE(sql, '') FROM sqlite_master
             WHERE name IN ('agent_runs_one_ceo_revision','orchestrator_runs_one_live_chat','supervisor_outbox_pending_idx',
                            'supervisor_outbox_recovery_idx','supervisor_incidents_root_idx','run_events_append_only_update',
                            'run_events_append_only_delete','run_reviews_append_only_update',
                            'run_reviews_append_only_delete','supervisor_tool_calls_phase_insert',
                            'supervisor_tool_calls_phase_update','supervisor_tool_calls_fields_insert',
                            'supervisor_tool_calls_fields_update')",
        )?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let required_sql = [
        (
            "orchestrator_runs_one_live_chat",
            "index",
            "create unique index",
            "status in ('starting','running','cancelling','needs_review')",
        ),
        (
            "agent_runs_one_ceo_revision",
            "index",
            "create unique index",
            "agent_runs(root_run_id, objective_revision)",
        ),
        (
            "supervisor_outbox_pending_idx",
            "index",
            "create index",
            "on supervisor_outbox(root_run_id, state, root_seq)",
        ),
        (
            "supervisor_outbox_recovery_idx",
            "index",
            "create index",
            "on supervisor_outbox(state, claim_epoch_ms)",
        ),
        (
            "supervisor_incidents_root_idx",
            "index",
            "create index",
            "on supervisor_incidents(root_run_id, state)",
        ),
        (
            "run_events_append_only_update",
            "trigger",
            "create trigger",
            "run_events is append-only",
        ),
        (
            "run_events_append_only_delete",
            "trigger",
            "create trigger",
            "run_events is append-only",
        ),
        (
            "run_reviews_append_only_update",
            "trigger",
            "create trigger",
            "run_reviews is append-only",
        ),
        (
            "run_reviews_append_only_delete",
            "trigger",
            "create trigger",
            "run_reviews is append-only",
        ),
        (
            "supervisor_tool_calls_phase_insert",
            "trigger",
            "create trigger",
            "invalid supervisor tool effect phase",
        ),
        (
            "supervisor_tool_calls_phase_update",
            "trigger",
            "create trigger",
            "invalid supervisor tool effect phase",
        ),
        (
            "supervisor_tool_calls_fields_insert",
            "trigger",
            "create trigger",
            "invalid supervisor tool association",
        ),
        (
            "supervisor_tool_calls_fields_update",
            "trigger",
            "create trigger",
            "invalid supervisor tool association",
        ),
    ];
    for (name, kind, prefix, marker) in required_sql {
        let Some((actual_kind, _, sql)) = object_sql
            .iter()
            .find(|(_, actual_name, _)| actual_name == name)
        else {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "Supervisor schema object missing: {name}"
            )));
        };
        let sql_lower = sql.to_ascii_lowercase();
        if !actual_kind.eq_ignore_ascii_case(kind)
            || !sql_lower.contains(prefix)
            || !sql_lower.contains(&marker.to_ascii_lowercase())
        {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "Supervisor schema object drifted: {name}"
            )));
        }
    }
    Ok(())
}

fn validate_foreign_key(
    conn: &Connection,
    table: &str,
    from: &str,
    parent: &str,
    to: &str,
    on_delete: &str,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare(&format!("PRAGMA foreign_key_list({table})"))?;
    let matches = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .any(|(actual_parent, actual_from, actual_to, actual_delete)| {
            actual_parent == parent
                && actual_from == from
                && actual_to == to
                && actual_delete.eq_ignore_ascii_case(on_delete)
        });
    if !matches {
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "Supervisor schema foreign key drift detected: {table}.{from}"
        )));
    }
    Ok(())
}

fn validate_settings_match(
    expected: &ChatRuntimeSettings,
    actual: &ChatRuntimeSettings,
) -> SupervisorResult<()> {
    if expected.chat_id != actual.chat_id
        || expected.route != actual.route
        || expected.policy != actual.policy
        || expected.language != actual.language
        || expected.revision != actual.revision
    {
        return Err(SupervisorError::Validation(
            "chat runtime settings snapshot is stale".to_string(),
        ));
    }
    Ok(())
}

fn validate_route_against_settings(
    route: &RouteSnapshot,
    settings: &ChatRuntimeSettings,
) -> SupervisorResult<()> {
    route
        .validate()
        .map_err(|message| SupervisorError::Validation(message.to_string()))?;
    if route.connection_id != settings.route.connection_id
        || route.route_source != RouteSource::Chat
    {
        return Err(SupervisorError::Validation(
            "CEO start route must match the chat route and use route_source=chat".to_string(),
        ));
    }
    Ok(())
}

fn validate_worker_id(worker: &WorkerSessionId) -> SupervisorResult<()> {
    let _ = worker;
    Ok(())
}

fn start_request_value(
    request: &StartChatRunRequest,
    workspace_id: &WorkspaceId,
) -> SupervisorResult<Value> {
    validate_text(&request.message, MAX_INBOX_PAYLOAD_BYTES, "start message")?;
    validate_required_text(&request.objective, MAX_OBJECTIVE_BYTES, "objective")?;
    request
        .settings
        .validate(&request.chat_id)
        .map_err(|error| SupervisorError::Validation(error.to_string()))?;
    validate_route_against_settings(&request.route, &request.settings)?;
    let (context_manifest, _) = request.context_manifest.canonical()?;
    request.budgets.validate()?;
    if !request.budgets_unlimited
        && [
            request.budgets.max_input_tokens,
            request.budgets.max_output_tokens,
            request.budgets.max_total_tokens,
            request.budgets.max_steps,
            request.budgets.max_tool_calls,
            request.budgets.max_files,
            request.budgets.max_duration_ms,
        ]
        .contains(&0)
    {
        return Err(SupervisorError::Validation(
            "zero CEO budget requires explicit unlimited intent".to_string(),
        ));
    }
    Ok(json_object([
        ("workspace_id", Value::String(workspace_id.to_string())),
        ("chat_id", Value::String(request.chat_id.clone())),
        ("message", Value::String(request.message.clone())),
        ("message_was_present", Value::Bool(true)),
        ("objective", Value::String(request.objective.clone())),
        (
            "history_mode",
            Value::String(request.history_mode.as_str().to_string()),
        ),
        (
            "settings_revision",
            Value::Number(request.settings.revision.into()),
        ),
        (
            "route",
            serde_json::to_value(&request.route).map_err(|_| {
                SupervisorError::Validation("route cannot be serialized".to_string())
            })?,
        ),
        ("context_manifest", Value::String(context_manifest)),
        (
            "budgets",
            serde_json::to_value(&request.budgets).map_err(|_| {
                SupervisorError::Validation("CEO budgets cannot be serialized".to_string())
            })?,
        ),
        (
            "budgets_unlimited",
            Value::Bool(request.budgets_unlimited),
        ),
        (
            "safety",
            serde_json::to_value(SafetySnapshot::from_settings(&request.settings)).map_err(
                |_| SupervisorError::Validation("safety snapshot cannot be serialized".to_string()),
            )?,
        ),
        ("language", Value::String(request.settings.language.clone())),
        (
            "supersedes_root_run_id",
            request
                .supersedes_root_run_id
                .as_ref()
                .map_or(Value::Null, |id| Value::String(id.to_string())),
        ),
    ]))
}

fn with_immediate_transaction<T>(
    manager: &DbManager,
    operation: impl FnOnce(&Transaction<'_>) -> SupervisorResult<T>,
) -> SupervisorResult<T> {
    let mut connection = manager
        .conn
        .lock()
        .map_err(|_| SupervisorError::Storage("database mutex is poisoned".to_string()))?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SupervisorError::from)?;
    let value = operation(&transaction)?;
    transaction.commit().map_err(SupervisorError::from)?;
    Ok(value)
}

fn insert_event_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    agent_run_id: Option<&AgentRunId>,
    command_id: Option<&CommandId>,
    event_key: &str,
    kind: &str,
    payload: &Value,
) -> SupervisorResult<i64> {
    validate_required_text(event_key, 256, "event key")?;
    validate_required_text(kind, 128, "event kind")?;
    let (canonical, payload_hash) = hash_json(payload, MAX_EVENT_PAYLOAD_BYTES, "event payload")?;
    let existing: Option<i64> = storage(
        tx.query_row(
            "SELECT seq FROM run_events
         WHERE root_run_id = ?1 AND event_key = ?2",
            params![root_run_id.as_str(), event_key],
            |row| row.get(0),
        )
        .optional(),
    )?;
    if existing.is_some() {
        return Err(SupervisorError::IdempotencyConflict);
    }

    let next_seq: i64 = storage(tx.query_row(
        "SELECT next_root_event_seq FROM orchestrator_runs WHERE root_run_id = ?1",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    if next_seq < 1 {
        return Err(SupervisorError::CorruptData(
            "root next_root_event_seq is below one".to_string(),
        ));
    }
    let following = next_seq
        .checked_add(1)
        .ok_or_else(|| SupervisorError::Validation("root event sequence overflow".to_string()))?;
    let changed = storage(tx.execute(
        "UPDATE orchestrator_runs SET next_root_event_seq = ?1, updated_at = CURRENT_TIMESTAMP
         WHERE root_run_id = ?2 AND next_root_event_seq = ?3",
        params![following, root_run_id.as_str(), next_seq],
    ))?;
    if changed != 1 {
        return Err(SupervisorError::StaleStateRevision);
    }
    storage(tx.execute(
        "INSERT INTO run_events
         (root_seq, event_key, root_run_id, agent_run_id, command_id, kind, schema_version,
          payload_json, payload_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8)",
        params![
            next_seq,
            event_key,
            root_run_id.as_str(),
            agent_run_id.map(AgentRunId::as_str),
            command_id.map(CommandId::as_str),
            kind,
            canonical,
            payload_hash,
        ],
    ))?;
    Ok(storage(tx.query_row(
        "SELECT seq FROM run_events WHERE root_run_id = ?1 AND root_seq = ?2",
        params![root_run_id.as_str(), next_seq],
        |row| row.get(0),
    ))?)
}

fn outbox_identity_value(
    root_run_id: &RootRunId,
    target_agent_run_id: Option<AgentRunId>,
    kind: OutboxSignalKind,
    cause: &str,
    idempotency_key: &str,
    payload: &Value,
) -> SupervisorResult<Value> {
    Ok(json_object([
        ("root_run_id", Value::String(root_run_id.to_string())),
        (
            "target_agent_run_id",
            target_agent_run_id.map_or(Value::Null, |id| Value::String(id.to_string())),
        ),
        ("kind", Value::String(kind.as_str().to_string())),
        ("cause", Value::String(cause.to_string())),
        (
            "idempotency_key",
            Value::String(idempotency_key.to_string()),
        ),
        ("payload", payload.clone()),
    ]))
}

fn stable_outbox_signal_id(root_run_id: &RootRunId, idempotency_key: &str) -> String {
    let digest = hash_bytes(format!("{}:{idempotency_key}", root_run_id).as_bytes());
    format!("outbox_{digest}")
}

fn insert_outbox_tx(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    target_agent_run_id: Option<&AgentRunId>,
    kind: OutboxSignalKind,
    cause: &str,
    idempotency_key: &str,
    payload: &Value,
) -> SupervisorResult<OutboxSignal> {
    validate_required_text(cause, 128, "outbox cause")?;
    validate_operation_key(idempotency_key, "outbox idempotency key")?;
    let (payload_json, payload_hash) =
        hash_json(payload, MAX_OUTBOX_PAYLOAD_BYTES, "outbox payload")?;
    let identity = outbox_identity_value(
        root_run_id,
        target_agent_run_id.cloned(),
        kind,
        cause,
        idempotency_key,
        payload,
    )?;
    let (_, identity_hash) = hash_json(&identity, MAX_OUTBOX_PAYLOAD_BYTES, "outbox identity")?;
    let signal_id = stable_outbox_signal_id(root_run_id, idempotency_key);
    let existing: Option<(String, String, String)> = storage(
        tx.query_row(
            "SELECT root_run_id, payload_hash, COALESCE(identity_hash, '') FROM supervisor_outbox WHERE signal_id = ?1",
            params![signal_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional(),
    )?;
    if let Some((stored_root, stored_hash, stored_identity_hash)) = existing {
        if stored_root != root_run_id.as_str()
            || stored_hash != payload_hash
            || (!stored_identity_hash.is_empty() && stored_identity_hash != identity_hash)
        {
            return Err(SupervisorError::IdempotencyConflict);
        }
        return load_outbox_signal(tx, &signal_id);
    }
    let next_seq: i64 = storage(tx.query_row(
        "SELECT next_outbox_seq FROM orchestrator_runs WHERE root_run_id = ?1",
        params![root_run_id.as_str()],
        |row| row.get(0),
    ))?;
    if next_seq < 1 {
        return Err(SupervisorError::CorruptData(
            "root next_outbox_seq is below one".to_string(),
        ));
    }
    let following = next_seq
        .checked_add(1)
        .ok_or_else(|| SupervisorError::Validation("outbox sequence overflow".to_string()))?;
    let changed = storage(tx.execute(
        "UPDATE orchestrator_runs SET next_outbox_seq = ?1, updated_at = CURRENT_TIMESTAMP
         WHERE root_run_id = ?2 AND next_outbox_seq = ?3",
        params![following, root_run_id.as_str(), next_seq],
    ))?;
    if changed != 1 {
        return Err(SupervisorError::StaleStateRevision);
    }
    storage(tx.execute(
        "INSERT INTO supervisor_outbox
         (signal_id, idempotency_key, root_run_id, target_agent_run_id, kind, cause, root_seq,
          state, payload_json, payload_hash, identity_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?10)",
        params![
            signal_id,
            idempotency_key,
            root_run_id.as_str(),
            target_agent_run_id.map(AgentRunId::as_str),
            kind.as_str(),
            cause,
            next_seq,
            payload_json,
            payload_hash,
            identity_hash,
        ],
    ))?;
    load_outbox_signal(tx, &stable_outbox_signal_id(root_run_id, idempotency_key))
}

fn load_outbox_signal(conn: &Connection, signal_id: &str) -> SupervisorResult<OutboxSignal> {
    let row: (
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        i64,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    ) = storage(conn.query_row(
        "SELECT signal_id, idempotency_key, root_run_id, target_agent_run_id, kind, cause,
                root_seq, state, claim_worker_session_id, payload_json, payload_hash,
                created_at, claimed_at, applied_at, identity_hash, claim_token
         FROM supervisor_outbox WHERE signal_id = ?1",
        params![signal_id],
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
            ))
        },
    ))?;
    let root_run_id = RootRunId::new(&row.2).map_err(SupervisorError::from)?;
    let payload = parse_json_object(&row.9, MAX_OUTBOX_PAYLOAD_BYTES, "outbox payload")?;
    let (_, computed_hash) = hash_json(&payload, MAX_OUTBOX_PAYLOAD_BYTES, "outbox payload")?;
    validate_hash(&row.10, "outbox payload hash")?;
    if computed_hash != row.10 {
        return Err(SupervisorError::CorruptData(
            "outbox payload hash does not match its canonical JSON".to_string(),
        ));
    }
    let identity = outbox_identity_value(
        &root_run_id,
        row.3
            .as_deref()
            .map(AgentRunId::new)
            .transpose()
            .map_err(SupervisorError::from)?,
        parse_outbox_kind(&row.4)?,
        &row.5,
        &row.1,
        &payload,
    )?;
    let (_, computed_identity_hash) =
        hash_json(&identity, MAX_OUTBOX_PAYLOAD_BYTES, "outbox identity")?;
    validate_hash(&row.14, "outbox identity hash")?;
    if computed_identity_hash != row.14 {
        return Err(SupervisorError::CorruptData(
            "outbox identity hash does not match its canonical identity".to_string(),
        ));
    }
    Ok(OutboxSignal {
        signal_id: row.0,
        idempotency_key: row.1,
        root_run_id,
        target_agent_run_id: row
            .3
            .map(|value| AgentRunId::new(&value))
            .transpose()
            .map_err(SupervisorError::from)?,
        kind: parse_outbox_kind(&row.4)?,
        cause: row.5,
        root_seq: row.6,
        state: parse_outbox_state(&row.7)?,
        claim_worker_session_id: row
            .8
            .map(|value| WorkerSessionId::new(&value))
            .transpose()
            .map_err(SupervisorError::from)?,
        payload_hash: row.10,
        payload,
        created_at: row.11,
        claimed_at: row.12,
        applied_at: row.13,
        claim_token: row.15,
    })
}

fn root_owner_and_state(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
) -> SupervisorResult<(RootStatus, Option<WorkerSessionId>, i64, i64, i64)> {
    let row: Option<(String, Option<String>, i64, i64, i64)> = storage(
        tx.query_row(
            "SELECT status, worker_session_id, objective_revision, control_revision, state_revision
         FROM orchestrator_runs WHERE root_run_id = ?1",
            params![root_run_id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional(),
    )?;
    let Some((status, owner, objective_revision, control_revision, state_revision)) = row else {
        return Err(SupervisorError::NotFound("root run".to_string()));
    };
    let status = parse_root_status(&status)?;
    let owner = owner
        .map(|value| WorkerSessionId::new(&value))
        .transpose()
        .map_err(SupervisorError::from)?;
    Ok((
        status,
        owner,
        objective_revision,
        control_revision,
        state_revision,
    ))
}

fn require_root_owner(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    worker_session_id: &WorkerSessionId,
) -> SupervisorResult<(RootStatus, i64, i64, i64)> {
    validate_worker_id(worker_session_id)?;
    let (status, owner, objective_revision, control_revision, state_revision) =
        root_owner_and_state(tx, root_run_id)?;
    if !status.is_live() {
        return Err(SupervisorError::RootClosed);
    }
    if owner.as_ref() != Some(worker_session_id) {
        return Err(SupervisorError::WorkerOwned);
    }
    Ok((status, objective_revision, control_revision, state_revision))
}

fn require_root_durable_owner(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    worker_session_id: &WorkerSessionId,
) -> SupervisorResult<(RootStatus, i64, i64, i64)> {
    validate_worker_id(worker_session_id)?;
    let (status, owner, objective_revision, control_revision, state_revision) =
        root_owner_and_state(tx, root_run_id)?;
    if owner.as_ref() != Some(worker_session_id) {
        return Err(SupervisorError::WorkerOwned);
    }
    Ok((status, objective_revision, control_revision, state_revision))
}

fn require_root_running_for_new_work(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    worker_session_id: &WorkerSessionId,
) -> SupervisorResult<(i64, i64, i64)> {
    let (status, objective_revision, control_revision, state_revision) =
        require_root_durable_owner(tx, root_run_id, worker_session_id)?;
    if status != RootStatus::Running {
        return Err(SupervisorError::RootClosed);
    }
    Ok((objective_revision, control_revision, state_revision))
}

fn validate_supersedes_root(
    tx: &Transaction<'_>,
    root_run_id: &RootRunId,
    workspace_id: &WorkspaceId,
    chat_id: &str,
) -> SupervisorResult<()> {
    let row: Option<(String, Option<String>, Option<String>)> = storage(
        tx.query_row(
            "SELECT workspace_id, chat_id, status FROM orchestrator_runs WHERE root_run_id = ?1",
            params![root_run_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional(),
    )?;
    let Some((stored_workspace, stored_chat, status)) = row else {
        return Err(SupervisorError::NotFound("superseded root run".to_string()));
    };
    if stored_workspace != workspace_id.as_str() || stored_chat.as_deref() != Some(chat_id) {
        return Err(SupervisorError::Validation(
            "superseded root belongs to another workspace or chat".to_string(),
        ));
    }
    if matches!(
        status.as_deref(),
        Some("starting" | "running" | "cancelling" | "needs_review")
    ) {
        return Err(SupervisorError::OpenRunConflict);
    }
    Ok(())
}
