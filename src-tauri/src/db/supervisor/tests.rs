#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "codemycode-supervisor-{name}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("test clock must be after epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("test root must be created");
        root
    }

    fn route(settings: &ChatRuntimeSettings, source: RouteSource) -> RouteSnapshot {
        RouteSnapshot {
            connection_id: settings.route.connection_id.clone(),
            provider: "openrouter".to_string(),
            model: settings.route.model.clone(),
            route_source: source,
        }
    }

    fn start_request(
        settings: &ChatRuntimeSettings,
        start_command_id: &str,
        worker: &str,
        message: &str,
    ) -> StartChatRunRequest {
        StartChatRunRequest {
            start_command_id: CommandId::new(start_command_id).expect("valid command id"),
            worker_session_id: WorkerSessionId::new(worker).expect("valid worker id"),
            chat_id: settings.chat_id.clone(),
            message: message.to_string(),
            objective: "build the durable supervisor foundation".to_string(),
            history_mode: HistoryMode::Replace,
            settings: settings.clone(),
            route: route(settings, RouteSource::Chat),
            context_manifest: ContextManifest::default(),
            budgets: BudgetLimits {
                max_input_tokens: 100_000,
                max_output_tokens: 100_000,
                max_total_tokens: 200_000,
                max_steps: 1_000,
                max_tool_calls: 1_000,
                max_files: 1_000,
                max_duration_ms: 3_600_000,
            },
            budgets_unlimited: false,
            supersedes_root_run_id: None,
        }
    }

    fn drain_outbox(db: &DbManager, root_run_id: RootRunId, worker: WorkerSessionId) {
        loop {
            let claimed = db
                .claim_outbox(root_run_id.clone(), worker.clone(), 1)
                .expect("outbox claims");
            let Some(signal) = claimed.into_iter().next() else {
                break;
            };
            let token = signal.claim_token.clone().expect("claim token");
            db.ack_outbox(signal.signal_id, worker.clone(), token)
                .expect("outbox applies");
        }
    }

    fn running_fixture(
        name: &str,
    ) -> (
        std::path::PathBuf,
        DbManager,
        ChatRuntimeSettings,
        WorkerSessionId,
        StartChatRunResult,
        AgentRunRecord,
    ) {
        let root = temp_root(name);
        let db = DbManager::new(&root).expect("database opens");
        let chat_id = format!("chat-{name}");
        db.create_chat(&chat_id, name).expect("chat creates");
        let settings = db
            .get_chat_runtime_settings(&chat_id)
            .expect("settings exist");
        let worker = WorkerSessionId::new(&format!("worker_{}", name.replace('-', "_")))
            .expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                &format!("cmd_{}_start", name.replace('-', "_")),
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        let ceo = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 0,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Running,
            })
            .expect("CEO runs");
        (root, db, settings, worker, start, ceo)
    }

    #[test]
    fn start_is_idempotent_and_root_events_begin_at_one() {
        let root = temp_root("start");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-supervisor", "Supervisor")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-supervisor")
            .expect("settings exist");
        let request = start_request(
            &settings,
            "cmd_start_one",
            "worker_first",
            "hello supervisor",
        );
        let first = db.start_chat_run(request.clone()).expect("start commits");
        let retry = db
            .start_chat_run(request)
            .expect("same start is idempotent");
        assert_eq!(retry, first);
        let summary = db
            .get_run_snapshot(first.root_run_id.clone())
            .expect("snapshot loads");
        assert_eq!(summary.root.objective_revision, 1);
        assert_eq!(summary.root.control_revision, 0);
        assert_eq!(summary.root.state_revision, 0);
        assert_eq!(summary.root.next_root_event_seq, 3);
        assert_eq!(summary.last_root_seq, 2);
        let events = db
            .list_run_events(first.root_run_id.clone(), 0, 200)
            .expect("events list");
        assert_eq!(
            events
                .iter()
                .map(|event| event.root_seq)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(events[0].kind, "root_started");
        assert_eq!(events[1].kind, "agent_started");

        let mut conflict = start_request(
            &settings,
            "cmd_start_one",
            "worker_first",
            "different message",
        );
        conflict.objective = "different objective".to_string();
        assert_eq!(
            db.start_chat_run(conflict),
            Err(SupervisorError::IdempotencyConflict)
        );
        let second = start_request(&settings, "cmd_start_two", "worker_first", "second");
        assert_eq!(
            db.start_chat_run(second),
            Err(SupervisorError::OpenRunConflict)
        );
        let workspace_before = db.workspace_id().expect("workspace id");
        drop(db);
        let reopened = DbManager::new(&root).expect("database reopens");
        assert_eq!(
            reopened.workspace_id().expect("workspace id"),
            workspace_before
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn snapshot_pages_reject_stale_watermarks() {
        let root = temp_root("snapshot-watermark");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-snapshot-watermark", "Snapshot")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-snapshot-watermark")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_snapshot").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_snapshot_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        let first = db
            .get_run_snapshot_page(
                start.root_run_id.clone(),
                RunSnapshotPageRequest {
                    limit: 1,
                    ..RunSnapshotPageRequest::default()
                },
            )
            .expect("first page loads");
        db.submit_supervisor_command(SubmitSupervisorCommandRequest {
            command_id: CommandId::new("cmd_snapshot_mutation").expect("command id"),
            root_run_id: start.root_run_id.clone(),
            target_agent_run_id: None,
            expected_objective_revision: 1,
            expected_control_revision: 0,
            payload: SupervisorCommandPayload::Instruction {
                text: "mutate watermark".to_string(),
            },
            message: Some(SupervisorMessage {
                sender: "user".to_string(),
                content: "mutate".to_string(),
            }),
        })
        .expect("mutation commits");
        assert_eq!(
            db.get_run_snapshot_page(
                start.root_run_id,
                RunSnapshotPageRequest {
                    limit: 1,
                    snapshot_token: Some(first.snapshot_token),
                    ..RunSnapshotPageRequest::default()
                },
            ),
            Err(SupervisorError::SnapshotRevisionConflict)
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn needs_review_incident_resolution_reconciles_effect_and_resumes() {
        let root = temp_root("incident-resolution");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-incident", "Incident")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-incident")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_incident").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_incident_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        db.transition_agent(AgentTransitionRequest {
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            expected_objective_revision: 1,
            to: AgentExecutionStatus::Running,
        })
        .expect("CEO runs");
        let started = RecordModelAttemptRequest {
            root_run_id: start.root_run_id.clone(),
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            idempotency_key: "model_incident".to_string(),
            route: route(&settings, RouteSource::Chat),
            fallback_reason: None,
            state: ModelAttemptState::Started,
            result: json_object([("provider_status", Value::String("started".to_string()))]),
        };
        db.record_model_attempt(started.clone())
            .expect("model starts");
        let mut unknown = started;
        unknown.state = ModelAttemptState::Unknown;
        db.record_model_attempt(unknown)
            .expect("model becomes unknown");
        assert_eq!(
            db.get_run_snapshot(start.root_run_id.clone())
                .expect("snapshot loads")
                .root
                .status,
            RootStatus::NeedsReview
        );
        db.transition_agent(AgentTransitionRequest {
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 1,
            expected_objective_revision: 1,
            to: AgentExecutionStatus::Completed,
        })
        .expect("parked owner can close the live agent before resume");
        let incident_id = incident_id_for(
            &start.root_run_id,
            IncidentKind::ModelUnknown,
            "model_incident",
        );
        let incident = db
            .resolve_incident(ResolveIncidentRequest {
                incident_id,
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_control_revision: 0,
                resolution: IncidentResolution::Dismiss,
                note: "model result was reconciled as failed".to_string(),
            })
            .expect("incident resolves");
        assert_eq!(incident.state, "dismissed");
        drain_outbox(&db, start.root_run_id.clone(), worker);
        assert_eq!(
            db.get_run_snapshot(start.root_run_id)
                .expect("snapshot reloads")
                .root
                .status,
            RootStatus::Running
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn outbox_replays_after_release_and_ack_is_idempotent_across_reopen() {
        let root = temp_root("outbox-replay");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-outbox", "Outbox")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-outbox")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_outbox").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_outbox_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        let first = db
            .list_outbox(start.root_run_id.clone(), 0, 20)
            .expect("outbox lists");
        assert_eq!(first.signals.len(), 1);
        assert_eq!(first.signals[0].kind, OutboxSignalKind::WorkAvailable);
        let claimed = db
            .claim_outbox(start.root_run_id.clone(), worker.clone(), 10)
            .expect("outbox claims");
        assert_eq!(claimed.len(), 1);
        let released = db
            .release_outbox(
                claimed[0].signal_id.clone(),
                worker.clone(),
                claimed[0].claim_token.clone().expect("claim token"),
            )
            .expect("outbox releases");
        assert_eq!(released.state, OutboxState::Pending);
        drop(db);
        let reopened = DbManager::new(&root).expect("database reopens");
        let claimed_again = reopened
            .claim_outbox(start.root_run_id.clone(), worker.clone(), 10)
            .expect("outbox reclaims");
        let applied = reopened
            .ack_outbox(
                claimed_again[0].signal_id.clone(),
                worker.clone(),
                claimed_again[0].claim_token.clone().expect("claim token"),
            )
            .expect("outbox acks");
        assert_eq!(applied.state, OutboxState::Applied);
        assert_eq!(
            reopened
                .ack_outbox(
                    applied.signal_id.clone(),
                    worker,
                    applied.claim_token.clone().expect("claim token"),
                )
                .expect("ack retry is idempotent"),
            applied
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn outbox_enforces_owner_head_of_line_tokens_and_pending_filter() {
        let root = temp_root("outbox-fences");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-outbox-fences", "Outbox fences")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-outbox-fences")
            .expect("settings exist");
        let owner = WorkerSessionId::new("worker_outbox_owner").expect("worker id");
        let thief = WorkerSessionId::new("worker_outbox_thief").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_outbox_fences_start",
                owner.as_str(),
                "start",
            ))
            .expect("start commits");
        db.submit_supervisor_command(SubmitSupervisorCommandRequest {
            command_id: CommandId::new("cmd_outbox_fences_instruction").expect("command id"),
            root_run_id: start.root_run_id.clone(),
            target_agent_run_id: None,
            expected_objective_revision: 1,
            expected_control_revision: 0,
            payload: SupervisorCommandPayload::Instruction {
                text: "durable instruction".to_string(),
            },
            message: Some(SupervisorMessage {
                sender: "user".to_string(),
                content: "do it".to_string(),
            }),
        })
        .expect("second signal commits");
        assert_eq!(
            db.claim_outbox(start.root_run_id.clone(), thief.clone(), 1),
            Err(SupervisorError::WorkerOwned)
        );
        let first = db
            .claim_outbox(start.root_run_id.clone(), owner.clone(), 1)
            .expect("first signal claims");
        assert_eq!(first.len(), 1);
        let old_token = first[0].claim_token.clone().expect("claim token");
        assert_eq!(
            db.claim_outbox(start.root_run_id.clone(), owner.clone(), 1)
                .expect("HOL claim is checked"),
            Vec::<OutboxSignal>::new()
        );
        assert_eq!(
            db.list_pending_outbox(start.root_run_id.clone(), 20)
                .expect("pending list")
                .signals
                .len(),
            1
        );
        assert_eq!(
            db.ack_outbox(
                first[0].signal_id.clone(),
                owner.clone(),
                "wrong-token".to_string()
            ),
            Err(SupervisorError::WorkerOwned)
        );
        {
            let connection = db.conn.lock().expect("database mutex");
            connection
                .execute(
                    "UPDATE supervisor_outbox SET claim_epoch_ms = 1 WHERE signal_id = ?1",
                    rusqlite::params![first[0].signal_id.as_str()],
                )
                .expect("claim becomes stale");
        }
        assert!(db
            .recover_outbox_claims(thief, 10)
            .expect("unowned stale claims are ignored")
            .signals
            .is_empty());
        let recovered = db
            .recover_outbox_claims(owner.clone(), 10)
            .expect("the durable owner recovers its stale claim");
        assert_eq!(recovered.signals.len(), 1);
        assert_eq!(
            db.ack_outbox(first[0].signal_id.clone(), owner.clone(), old_token),
            Err(SupervisorError::WorkerOwned)
        );
        let reclaimed = db
            .claim_outbox(start.root_run_id.clone(), owner.clone(), 1)
            .expect("owner reclaims")
            .pop()
            .expect("reclaimed signal");
        assert_ne!(reclaimed.claim_token, first[0].claim_token);
        db.ack_outbox(
            reclaimed.signal_id,
            owner.clone(),
            reclaimed.claim_token.expect("new claim token"),
        )
        .expect("reclaimed signal applies");
        let second = db
            .claim_outbox(start.root_run_id.clone(), owner.clone(), 1)
            .expect("second signal claims")
            .pop()
            .expect("second signal");
        db.ack_outbox(
            second.signal_id,
            owner,
            second.claim_token.expect("second token"),
        )
        .expect("second signal applies");
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn child_report_review_and_root_completion_obey_the_gate() {
        let root = temp_root("review-gate");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-review", "Review")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-review")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_review").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_review_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        let mut root_summary = db
            .get_run_snapshot(start.root_run_id.clone())
            .expect("snapshot loads")
            .root;
        root_summary = db
            .transition_root(RootTransitionRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: root_summary.state_revision,
                to: RootStatus::Running,
            })
            .expect("root runs");
        let ceo = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 0,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Running,
            })
            .expect("CEO runs");
        let child_id = AgentRunId::new("agent_child_review").expect("agent id");
        let child = db
            .begin_agent_run(BeginAgentRunRequest {
                agent_run_id: child_id.clone(),
                root_run_id: start.root_run_id.clone(),
                assignment_id: AssignmentId::new("assign_review").expect("assignment id"),
                parent_agent_run_id: Some(ceo.agent_run_id.clone()),
                supersedes_agent_run_id: None,
                agent_id: "worker".to_string(),
                attempt: 1,
                objective_revision: 1,
                task_summary: "perform reviewed work".to_string(),
                context_manifest: ContextManifest::default(),
                route: route(&settings, RouteSource::AgentOverride),
                budgets: BudgetLimits::default(),
                worker_session_id: worker.clone(),
                review_required_from_agent_run_id: Some(ceo.agent_run_id.clone()),
                priority: 0,
            })
            .expect("child queues");
        assert_eq!(child.review_status, AgentReviewStatus::Pending);
        let child = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: child_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 0,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Running,
            })
            .expect("child runs");
        let child = db
            .record_agent_report(RecordAgentReportRequest {
                agent_run_id: child_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: child.state_revision,
                expected_objective_revision: 1,
                execution_status: AgentExecutionStatus::Completed,
                report: json_object([("result", Value::String("done".to_string()))]),
                evidence: json_object([("proof", Value::String("observed".to_string()))]),
            })
            .expect("child report commits");
        assert_eq!(child.review_status, AgentReviewStatus::Pending);
        assert_eq!(
            db.record_review(RecordReviewRequest {
                review_id: ReviewId::new("review_child_one").expect("review id"),
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                reviewer_agent_run_id: ceo.agent_run_id.clone(),
                subject_agent_run_id: child_id.clone(),
                objective_revision: 1,
                subject_report_hash: child.report_hash.clone().expect("report hash"),
                subject_evidence_hash: child.evidence_hash.clone().expect("evidence hash"),
                verdict: ReviewVerdict::Accept,
                notes: "accepted".to_string(),
                corrected_report: None,
                corrected_evidence: None,
            })
            .expect("review commits")
            .review
            .verdict,
            ReviewVerdict::Accept
        );
        let ceo = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: ceo.state_revision,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Completed,
            })
            .expect("CEO closes");
        let ceo = db
            .record_agent_report(RecordAgentReportRequest {
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: ceo.state_revision,
                expected_objective_revision: 1,
                execution_status: AgentExecutionStatus::Completed,
                report: json_object([("summary", Value::String("all reviewed".to_string()))]),
                evidence: json_object([("count", Value::Number(1_i64.into()))]),
            })
            .expect("CEO report commits");
        assert!(ceo.effective_report_hash.is_some());
        db.record_agent_cleanup(RecordAgentCleanupRequest {
            agent_run_id: child_id.clone(),
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: child.state_revision,
            expected_objective_revision: 1,
            cleanup: &crate::run_control::VerifiedCleanup::for_test(
                child_id,
                start.root_run_id.clone(),
                worker.clone(),
                child.state_revision,
                0,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            ),
        })
        .expect("child cleanup commits");
        db.record_agent_cleanup(RecordAgentCleanupRequest {
            agent_run_id: ceo.agent_run_id.clone(),
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: ceo.state_revision,
            expected_objective_revision: 1,
            cleanup: &crate::run_control::VerifiedCleanup::for_test(
                ceo.agent_run_id.clone(),
                start.root_run_id.clone(),
                worker.clone(),
                ceo.state_revision,
                0,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            ),
        })
        .expect("CEO cleanup commits");
        drain_outbox(&db, start.root_run_id.clone(), worker.clone());
        let completed = db
            .transition_root(RootTransitionRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker,
                expected_state_revision: root_summary.state_revision,
                to: RootStatus::Completed,
            })
            .expect("root completes");
        assert_eq!(completed.status, RootStatus::Completed);
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn root_terminal_gate_requires_durable_cleanup_and_cleanup_retry_is_exact() {
        let root = temp_root("cleanup-gate");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-cleanup-gate", "Cleanup gate")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-cleanup-gate")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_cleanup_gate").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_cleanup_gate_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        db.transition_agent(AgentTransitionRequest {
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            expected_objective_revision: 1,
            to: AgentExecutionStatus::Running,
        })
        .expect("CEO runs");
        let ceo = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 1,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Completed,
            })
            .expect("CEO closes");
        let ceo = db
            .record_agent_report(RecordAgentReportRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: ceo.state_revision,
                expected_objective_revision: 1,
                execution_status: AgentExecutionStatus::Completed,
                report: json_object([("summary", Value::String("done".to_string()))]),
                evidence: json_object([("proof", Value::String("observed".to_string()))]),
            })
            .expect("CEO report commits");
        assert_eq!(
            db.transition_root(RootTransitionRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 1,
                to: RootStatus::Completed,
            }),
            Err(SupervisorError::GateOpen)
        );
        let registry = crate::run_control::RootControl::new(start.root_run_id.clone());
        let process_control = registry
            .register_agent(
                crate::run_control::AgentRunControl::new(
                    start.ceo_agent_run_id.clone(),
                    None,
                    ceo.assignment_id.clone(),
                    ceo.attempt,
                    ceo.route.clone(),
                )
                .expect("process control is valid"),
            )
            .expect("process control registers");
        process_control.mark_process_exited();
        process_control.mark_joins_completed();
        process_control.mark_cleanup_done();
        let receipt = registry
            .issue_cleanup_confirmation(
                &start.ceo_agent_run_id,
                &worker,
                ceo.state_revision,
                0,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            )
            .expect("normal completion issues a real cleanup receipt");
        let cleanup = registry
            .consume_cleanup_confirmation(
                receipt,
                &start.ceo_agent_run_id,
                &worker,
                ceo.state_revision,
                0,
            )
            .expect("normal completion verifies cleanup");
        let cleaned = db
            .record_agent_cleanup(RecordAgentCleanupRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: ceo.state_revision,
                expected_objective_revision: 1,
                cleanup: &cleanup,
            })
            .expect("cleanup commits");
        let retry = db
            .record_agent_cleanup(RecordAgentCleanupRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: ceo.state_revision,
                expected_objective_revision: 1,
                cleanup: &cleanup,
            })
            .expect("same cleanup proof retries");
        assert_eq!(retry, cleaned);
        drain_outbox(&db, start.root_run_id.clone(), worker.clone());
        let completed = db
            .transition_root(RootTransitionRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker,
                expected_state_revision: 1,
                to: RootStatus::Completed,
            })
            .expect("root closes after durable cleanup");
        assert_eq!(completed.status, RootStatus::Completed);
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn objective_handoff_waits_for_old_cleanup_and_cancellation_ack_and_is_idempotent() {
        let root = temp_root("objective-handoff");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-handoff", "Handoff")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-handoff")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_handoff").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_handoff_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        db.transition_agent(AgentTransitionRequest {
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            expected_objective_revision: 1,
            to: AgentExecutionStatus::Running,
        })
        .expect("old CEO runs");
        let command = SubmitSupervisorCommandRequest {
            command_id: CommandId::new("cmd_handoff_replace").expect("command id"),
            root_run_id: start.root_run_id.clone(),
            target_agent_run_id: None,
            expected_objective_revision: 1,
            expected_control_revision: 0,
            payload: SupervisorCommandPayload::ReplaceObjective {
                objective: "second objective".to_string(),
                context_manifest: ContextManifest::default(),
                budgets: BudgetLimits {
                    max_input_tokens: 50_000,
                    max_output_tokens: 50_000,
                    max_total_tokens: 100_000,
                    max_steps: 500,
                    max_tool_calls: 500,
                    max_files: 500,
                    max_duration_ms: 1_800_000,
                },
                budgets_unlimited: false,
            },
            message: Some(SupervisorMessage {
                sender: "user".to_string(),
                content: "replace".to_string(),
            }),
        };
        db.submit_supervisor_command(command)
            .expect("replacement submits");
        let claimed = db
            .claim_next_supervisor_command(start.root_run_id.clone(), worker.clone())
            .expect("replacement claims")
            .expect("replacement exists");
        db.apply_supervisor_command(ApplySupervisorCommandRequest {
            root_run_id: start.root_run_id.clone(),
            command_id: claimed.command_id,
            worker_session_id: worker.clone(),
            result: json_object([("accepted", Value::Bool(true))]),
            plan_changed: true,
        })
        .expect("replacement applies");
        let after_replace = db
            .get_run_snapshot(start.root_run_id.clone())
            .expect("snapshot loads");
        assert_eq!(after_replace.root.objective_revision, 2);
        assert_eq!(
            after_replace
                .agents
                .iter()
                .find(|agent| agent.agent_run_id == start.ceo_agent_run_id)
                .expect("old CEO remains durable")
                .execution_status,
            AgentExecutionStatus::Cancelling
        );
        let work_signals_before = db
            .list_outbox(start.root_run_id.clone(), 0, 200)
            .expect("outbox lists")
            .signals
            .into_iter()
            .filter(|signal| signal.kind == OutboxSignalKind::WorkAvailable)
            .collect::<Vec<_>>();
        assert_eq!(work_signals_before.len(), 1);
        assert_eq!(
            work_signals_before[0].payload["objective_revision"],
            Value::Number(1_i64.into())
        );
        assert_eq!(
            db.complete_objective_handoff(ObjectiveHandoffRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_control_revision: 1,
            }),
            Err(SupervisorError::GateOpen)
        );
        let old = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 2,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Cancelled,
            })
            .expect("old revision cancellation reconciles");
        db.record_agent_cleanup(RecordAgentCleanupRequest {
            agent_run_id: start.ceo_agent_run_id.clone(),
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: old.state_revision,
            expected_objective_revision: 1,
            cleanup: &crate::run_control::VerifiedCleanup::for_test(
                start.ceo_agent_run_id.clone(),
                start.root_run_id.clone(),
                worker.clone(),
                old.state_revision,
                1,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            ),
        })
        .expect("old cleanup reconciles");
        drain_outbox(&db, start.root_run_id.clone(), worker.clone());
        let published = db
            .complete_objective_handoff(ObjectiveHandoffRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_control_revision: 1,
            })
            .expect("handoff publishes new CEO");
        let retried = db
            .complete_objective_handoff(ObjectiveHandoffRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_control_revision: 1,
            })
            .expect("handoff retry is idempotent");
        assert_eq!(retried, published);
        let work_signals_after = db
            .list_outbox(start.root_run_id, 0, 200)
            .expect("outbox reloads")
            .signals
            .into_iter()
            .filter(|signal| signal.kind == OutboxSignalKind::WorkAvailable)
            .collect::<Vec<_>>();
        assert_eq!(work_signals_after.len(), 2);
        assert_eq!(
            work_signals_after
                .iter()
                .filter(|signal| signal.payload["objective_revision"] == Value::Number(2_i64.into()))
                .count(),
            1
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn inbox_is_idempotent_and_apply_is_the_only_terminal_effect() {
        let root = temp_root("inbox");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-inbox", "Inbox").expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-inbox")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_inbox").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_inbox_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        let command_request = SubmitSupervisorCommandRequest {
            command_id: CommandId::new("cmd_instruction").expect("command id"),
            root_run_id: start.root_run_id.clone(),
            target_agent_run_id: None,
            expected_objective_revision: 1,
            expected_control_revision: 0,
            payload: SupervisorCommandPayload::Instruction {
                text: "add a durable context note".to_string(),
            },
            message: Some(SupervisorMessage {
                sender: "user".to_string(),
                content: "please prioritize this".to_string(),
            }),
        };
        let submitted = db
            .submit_supervisor_command(command_request.clone())
            .expect("command submits");
        let duplicate = db
            .submit_supervisor_command(command_request)
            .expect("duplicate command is idempotent");
        assert_eq!(duplicate.seq, submitted.seq);
        assert_eq!(duplicate.message_id, submitted.message_id);
        let mut different = SubmitSupervisorCommandRequest {
            command_id: submitted.command_id.clone(),
            root_run_id: submitted.root_run_id.clone(),
            target_agent_run_id: None,
            expected_objective_revision: 1,
            expected_control_revision: 0,
            payload: SupervisorCommandPayload::Instruction {
                text: "different".to_string(),
            },
            message: None,
        };
        assert_eq!(
            db.submit_supervisor_command(different.clone()),
            Err(SupervisorError::IdempotencyConflict)
        );
        different.command_id = CommandId::new("cmd_instruction_two").expect("command id");
        different.message = Some(SupervisorMessage {
            sender: "user".to_string(),
            content: "a second instruction".to_string(),
        });
        let _ = db
            .submit_supervisor_command(different)
            .expect("second command submits");
        let claimed = db
            .claim_next_supervisor_command(start.root_run_id.clone(), worker.clone())
            .expect("claim succeeds")
            .expect("first command exists");
        assert_eq!(claimed.command_id, submitted.command_id);
        assert!(db
            .claim_next_supervisor_command(start.root_run_id.clone(), worker.clone())
            .expect("second claim succeeds")
            .is_none());
        let applied = db
            .apply_supervisor_command(ApplySupervisorCommandRequest {
                root_run_id: start.root_run_id.clone(),
                command_id: claimed.command_id.clone(),
                worker_session_id: worker.clone(),
                result: json_object([("changed", Value::Bool(true))]),
                plan_changed: true,
            })
            .expect("apply commits");
        assert_eq!(applied.state, InboxState::Applied);
        assert_eq!(
            db.get_run_snapshot(start.root_run_id.clone())
                .expect("snapshot loads")
                .root
                .control_revision,
            1
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn tools_model_attempts_and_usage_are_first_wins_and_redacted_from_snapshots() {
        let root = temp_root("effects");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-effects", "Effects")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-effects")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_effects").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_effects_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        db.transition_agent(AgentTransitionRequest {
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            expected_objective_revision: 1,
            to: AgentExecutionStatus::Running,
        })
        .expect("CEO runs");
        let tool_request = BeginRunToolRequest {
            root_run_id: start.root_run_id.clone(),
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            operation_key: "op_read_one".to_string(),
            tool_name: "read_file".to_string(),
            input: json_object([("path", Value::String("src/lib.rs".to_string()))]),
        };
        let started = db
            .begin_run_tool(tool_request.clone())
            .expect("tool intent commits");
        assert_eq!(started.effect_phase, EffectPhase::Running);
        let finished_request = FinishRunToolRequest {
            root_run_id: start.root_run_id.clone(),
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            operation_key: "op_read_one".to_string(),
            outcome: json_object([("content", Value::String("TOOL_OUTPUT_SENTINEL".to_string()))]),
            evidence: json_object([("kind", Value::String("filesystem".to_string()))]),
            phase: EffectPhase::Completed,
        };
        let finished = db
            .finish_run_tool(finished_request.clone())
            .expect("tool outcome commits");
        assert_eq!(finished.effect_phase, EffectPhase::Completed);
        assert_eq!(
            db.finish_run_tool(finished_request.clone())
                .expect("tool finish retries"),
            finished
        );
        let mut changed_finish = FinishRunToolRequest {
            operation_key: "op_read_one".to_string(),
            root_run_id: start.root_run_id.clone(),
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            outcome: json_object([("content", Value::String("different".to_string()))]),
            evidence: json_object([("kind", Value::String("filesystem".to_string()))]),
            phase: EffectPhase::Completed,
        };
        assert_eq!(
            db.finish_run_tool(changed_finish.clone()),
            Err(SupervisorError::IdempotencyConflict)
        );
        changed_finish.operation_key = "op_read_two".to_string();
        let usage_request = RecordUsageDeltaRequest {
            root_run_id: start.root_run_id.clone(),
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            idempotency_key: "usage_one".to_string(),
            delta: UsageTotals {
                input_tokens: 3,
                output_tokens: 4,
                total_tokens: 7,
                steps: 1,
                tool_calls: 0,
                files: 1,
                elapsed_ms: 10,
            },
        };
        let used = db
            .record_usage_delta(usage_request.clone())
            .expect("usage commits");
        assert_eq!(used.usage.total_tokens, 7);
        assert_eq!(
            db.record_usage_delta(usage_request.clone())
                .expect("usage retries")
                .usage
                .total_tokens,
            7
        );
        let attempt_request = RecordModelAttemptRequest {
            root_run_id: start.root_run_id.clone(),
            agent_run_id: start.ceo_agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            idempotency_key: "model_one".to_string(),
            route: route(&settings, RouteSource::Chat),
            fallback_reason: Some("primary unavailable".to_string()),
            state: ModelAttemptState::Started,
            result: json_object([("provider_status", Value::String("ok".to_string()))]),
        };
        let mut direct_terminal = attempt_request.clone();
        direct_terminal.state = ModelAttemptState::Completed;
        assert_eq!(
            db.record_model_attempt(direct_terminal),
            Err(SupervisorError::ReviewConflict)
        );
        let started_attempt = db
            .record_model_attempt(attempt_request.clone())
            .expect("model attempt starts");
        assert_eq!(started_attempt.state, ModelAttemptState::Started);
        let mut terminal_attempt = attempt_request.clone();
        terminal_attempt.state = ModelAttemptState::Completed;
        let attempt = db
            .record_model_attempt(terminal_attempt.clone())
            .expect("model attempt commits");
        assert_eq!(attempt.state, ModelAttemptState::Completed);
        let report_request = RecordAgentReportRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: WorkerSessionId::new("worker_effects").expect("worker id"),
                expected_state_revision: 1,
                expected_objective_revision: 1,
                execution_status: AgentExecutionStatus::Completed,
                report: json_object([(
                    "content",
                    Value::String("REPORT_SENTINEL_SHOULD_NOT_LEAK".to_string()),
                )]),
                evidence: json_object([(
                    "content",
                    Value::String("EVIDENCE_SENTINEL_SHOULD_NOT_LEAK".to_string()),
                )]),
            };
        let reported = db
            .record_agent_report(report_request.clone())
            .expect("report commits");
        assert!(reported.report_hash.is_some());
        let snapshot = db
            .get_run_snapshot(start.root_run_id.clone())
            .expect("snapshot loads");
        assert_eq!(snapshot.tools.len(), 1);
        let snapshot_json = serde_json::to_string(&snapshot).expect("snapshot serializes");
        assert!(!snapshot_json.contains("src/lib.rs"));
        assert!(!snapshot_json.contains("TOOL_OUTPUT_SENTINEL"));
        assert!(!snapshot_json.contains("REPORT_SENTINEL_SHOULD_NOT_LEAK"));
        assert!(!snapshot_json.contains("EVIDENCE_SENTINEL_SHOULD_NOT_LEAK"));
        db.record_agent_cleanup(RecordAgentCleanupRequest {
            agent_run_id: start.ceo_agent_run_id.clone(),
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: reported.state_revision,
            expected_objective_revision: 1,
            cleanup: &crate::run_control::VerifiedCleanup::for_test(
                start.ceo_agent_run_id.clone(),
                start.root_run_id.clone(),
                worker.clone(),
                reported.state_revision,
                0,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            ),
        })
        .expect("cleanup commits");
        drain_outbox(&db, start.root_run_id.clone(), worker.clone());
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 1,
            to: RootStatus::Completed,
        })
        .expect("root closes before response-lost retries");
        assert_eq!(
            db.begin_run_tool(tool_request)
                .expect("begin tool retry after close"),
            finished
        );
        assert_eq!(
            db.finish_run_tool(finished_request)
                .expect("finish tool retry after close"),
            finished
        );
        assert_eq!(
            db.record_usage_delta(usage_request)
                .expect("usage retry after close")
                .usage,
            used.usage
        );
        assert_eq!(
            db.record_model_attempt(terminal_attempt)
                .expect("model retry after close"),
            attempt
        );
        assert_eq!(
            db.record_agent_report(report_request)
                .expect("report retry after close"),
            reported
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn explicit_recovery_reclaims_only_stale_roots_and_is_idempotent() {
        let root = temp_root("recovery");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-recovery", "Recovery")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-recovery")
            .expect("settings exist");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_recovery_start",
                "worker_old",
                "start",
            ))
            .expect("start commits");
        let turn_id = start.turn_id.expect("start turn exists");
        let activation_id = db
            .add_activation_for_turn(
                "chat-recovery",
                Some(turn_id),
                "worker",
                "ceo",
                "external effect",
                "running",
            )
            .expect("activation starts");
        let tool_id = db
            .add_tool_call(
                "chat-recovery",
                Some(turn_id),
                "ceo",
                "write_file",
                "{}",
                "running",
            )
            .expect("legacy tool starts");
        {
            let connection = db.conn.lock().expect("database mutex");
            connection
                .execute(
                    "UPDATE orchestrator_runs SET owner_heartbeat_ms = 1, heartbeat_ms = 1
                     WHERE root_run_id = ?1",
                    rusqlite::params![start.root_run_id.as_str()],
                )
                .expect("root becomes stale");
            connection
                .execute(
                    "UPDATE tool_calls SET root_run_id = ?1, agent_run_id = ?2,
                            objective_revision = 1, operation_key = 'legacy_recovery_tool',
                            effect_phase = 'running'
                     WHERE id = ?3",
                    rusqlite::params![
                        start.root_run_id.as_str(),
                        start.ceo_agent_run_id.as_str(),
                        tool_id,
                    ],
                )
                .expect("legacy tool associates with root");
        }
        let worker = WorkerSessionId::new("worker_new").expect("worker id");
        let report = db
            .recover_interrupted_runs(worker.clone(), 1000)
            .expect("recovery commits");
        assert_eq!(report.recovered_roots, vec![start.root_run_id.clone()]);
        let snapshot = db
            .get_run_snapshot(start.root_run_id.clone())
            .expect("snapshot loads");
        assert_eq!(snapshot.root.status, RootStatus::Cancelling);
        assert_eq!(
            snapshot.root.worker_session_id,
            Some(worker.clone())
        );
        assert!(
            db.list_outbox(start.root_run_id.clone(), 0, 200)
                .expect("recovery outbox loads")
                .signals
                .iter()
                .any(|signal| {
                    signal.kind == OutboxSignalKind::CancelRoot
                        && signal.state == OutboxState::Pending
                })
        );
        assert_eq!(snapshot.tools[0].effect_phase, EffectPhase::Unknown);
        assert_eq!(
            db.get_chat_state("chat-recovery")
                .expect("legacy state loads")
                .turns
                .iter()
                .find(|turn| turn.id == turn_id)
                .expect("turn exists")
                .status,
            "interrupted"
        );
        assert_eq!(
            db.get_activations("chat-recovery")
                .expect("activation loads")
                .iter()
                .find(|activation| activation.id == Some(activation_id))
                .expect("activation exists")
                .status,
            "interrupted"
        );
        let last_seq = snapshot.last_root_seq;
        let second = db
            .recover_interrupted_runs(worker, 1000)
            .expect("second recovery is idempotent");
        assert!(second.recovered_roots.is_empty());
        assert_eq!(
            db.get_run_snapshot(start.root_run_id)
                .expect("snapshot reloads")
                .last_root_seq,
            last_seq
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn reassignment_requires_strong_cleanup_and_creates_one_successor() {
        let root = temp_root("reassignment");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-reassign", "Reassign")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-reassign")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_reassign").expect("worker id");
        let start = db
            .start_chat_run(start_request(
                &settings,
                "cmd_reassign_start",
                worker.as_str(),
                "start",
            ))
            .expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        let ceo = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 0,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Running,
            })
            .expect("CEO runs");
        let agent_id = AgentRunId::new("agent_reassign_target").expect("agent id");
        db.begin_agent_run(BeginAgentRunRequest {
            agent_run_id: agent_id.clone(),
            root_run_id: start.root_run_id.clone(),
            assignment_id: AssignmentId::new("assign_reassign").expect("assignment id"),
            parent_agent_run_id: Some(ceo.agent_run_id.clone()),
            supersedes_agent_run_id: None,
            agent_id: "worker".to_string(),
            attempt: 1,
            objective_revision: 1,
            task_summary: "reassign this work".to_string(),
            context_manifest: ContextManifest::default(),
            route: route(&settings, RouteSource::AgentOverride),
            budgets: BudgetLimits::default(),
            worker_session_id: worker.clone(),
            review_required_from_agent_run_id: Some(ceo.agent_run_id.clone()),
            priority: 0,
        })
        .expect("agent queues");
        db.transition_agent(AgentTransitionRequest {
            agent_run_id: agent_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            expected_objective_revision: 1,
            to: AgentExecutionStatus::Running,
        })
        .expect("agent runs");
        let cancelling = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: agent_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 1,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Cancelling,
            })
            .expect("agent cancels");
        let successor_id = AgentRunId::new("agent_reassign_successor").expect("agent id");
        let (successor, signals) = db
            .supersede_and_begin_reassignment(ReassignmentRequest {
                root_run_id: start.root_run_id.clone(),
                agent_run_id: agent_id.clone(),
                successor_agent_run_id: successor_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: cancelling.state_revision,
                expected_control_revision: 0,
                new_route: route(&settings, RouteSource::Reassignment),
                cleanup: crate::run_control::VerifiedCleanup::for_test(
                    agent_id.clone(),
                    start.root_run_id.clone(),
                    worker.clone(),
                    cancelling.state_revision,
                    0,
                    ProcessCleanupStatus::Confirmed,
                    ProcessCleanupLifetime::Strong,
                ),
            })
            .expect("reassignment commits");
        assert_eq!(successor.agent_run_id, successor_id);
        assert_eq!(successor.attempt, 2);
        assert_eq!(successor.execution_status, AgentExecutionStatus::Queued);
        assert_eq!(successor.route.route_source, RouteSource::Reassignment);
        assert_eq!(signals.terminal_completion_agent_run_ids.len(), 1);
        let snapshot = db
            .get_run_snapshot(start.root_run_id.clone())
            .expect("snapshot loads");
        assert_eq!(snapshot.root.control_revision, 1);
        assert_eq!(
            snapshot
                .agents
                .iter()
                .filter(|agent| agent.assignment_id == successor.assignment_id)
                .count(),
            2
        );
        let retry = db
            .retry_reassignment(ReassignmentRetryRequest {
                root_run_id: start.root_run_id.clone(),
                agent_run_id: agent_id.clone(),
                successor_agent_run_id: successor_id.clone(),
                worker_session_id: worker,
            })
            .expect("response-lost retry returns durable successor");
        assert_eq!(retry.0, successor);
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn needs_review_is_a_hard_resume_and_new_work_barrier_but_owner_heartbeat_renews() {
        let (root, db, settings, worker, start, ceo) = running_fixture("needs-review-barrier");
        let started = RecordModelAttemptRequest {
            root_run_id: start.root_run_id.clone(),
            agent_run_id: ceo.agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            idempotency_key: "model_barrier".to_string(),
            route: route(&settings, RouteSource::Chat),
            fallback_reason: None,
            state: ModelAttemptState::Started,
            result: json_object([("state", Value::String("started".to_string()))]),
        };
        db.record_model_attempt(started.clone())
            .expect("model starts");
        let mut unknown = started;
        unknown.state = ModelAttemptState::Unknown;
        db.record_model_attempt(unknown)
            .expect("unknown attempt parks root");
        let parked = db
            .get_run_snapshot(start.root_run_id.clone())
            .expect("snapshot loads")
            .root;
        assert_eq!(parked.status, RootStatus::NeedsReview);
        assert_eq!(
            db.transition_root(RootTransitionRequest {
                root_run_id: start.root_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: parked.state_revision,
                to: RootStatus::Running,
            }),
            Err(SupervisorError::InvalidTransition)
        );
        assert_eq!(
            db.begin_run_tool(BeginRunToolRequest {
                root_run_id: start.root_run_id.clone(),
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                objective_revision: 1,
                operation_key: "tool_barrier".to_string(),
                tool_name: "read_file".to_string(),
                input: json_object([("path", Value::String("src/lib.rs".to_string()))]),
            }),
            Err(SupervisorError::RootClosed)
        );
        assert_eq!(
            db.record_model_attempt(RecordModelAttemptRequest {
                root_run_id: start.root_run_id.clone(),
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                objective_revision: 1,
                idempotency_key: "model_barrier_new".to_string(),
                route: route(&settings, RouteSource::Chat),
                fallback_reason: None,
                state: ModelAttemptState::Started,
                result: json_object([("state", Value::String("started".to_string()))]),
            }),
            Err(SupervisorError::RootClosed)
        );
        assert_eq!(
            db.begin_agent_run(BeginAgentRunRequest {
                agent_run_id: AgentRunId::new("agent_barrier_child").unwrap(),
                root_run_id: start.root_run_id.clone(),
                assignment_id: AssignmentId::new("assign_barrier_child").unwrap(),
                parent_agent_run_id: Some(ceo.agent_run_id.clone()),
                supersedes_agent_run_id: None,
                agent_id: "worker".to_string(),
                attempt: 1,
                objective_revision: 1,
                task_summary: "must not start".to_string(),
                context_manifest: ContextManifest::default(),
                route: route(&settings, RouteSource::AgentOverride),
                budgets: BudgetLimits::default(),
                worker_session_id: worker.clone(),
                review_required_from_agent_run_id: Some(ceo.agent_run_id.clone()),
                priority: 0,
            }),
            Err(SupervisorError::RootClosed)
        );
        let heartbeat = db
            .heartbeat_root(worker.clone(), start.root_run_id.clone(), 1)
            .expect("parked owner heartbeat renews");
        assert!(heartbeat.worker_owned);
        let recovery = db
            .recover_interrupted_runs(WorkerSessionId::new("worker_barrier_other").unwrap(), 60_000)
            .expect("fresh parked owner is not stolen");
        assert!(recovery.recovered_roots.is_empty());
        assert_eq!(
            db.heartbeat_root(
                WorkerSessionId::new("worker_barrier_other").unwrap(),
                start.root_run_id,
                1,
            ),
            Err(SupervisorError::WorkerOwned)
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn model_terminalization_authenticates_exact_worker_and_exact_retry_survives_root_close() {
        let (root, db, settings, worker, start, ceo) = running_fixture("model-owner-retry");
        let started = RecordModelAttemptRequest {
            root_run_id: start.root_run_id.clone(),
            agent_run_id: ceo.agent_run_id.clone(),
            worker_session_id: worker.clone(),
            objective_revision: 1,
            idempotency_key: "model_owner".to_string(),
            route: route(&settings, RouteSource::Chat),
            fallback_reason: None,
            state: ModelAttemptState::Started,
            result: json_object([("state", Value::String("started".to_string()))]),
        };
        db.record_model_attempt(started.clone())
            .expect("model starts");
        let mut terminal = started;
        terminal.state = ModelAttemptState::Completed;
        terminal.result = json_object([("state", Value::String("completed".to_string()))]);
        let mut wrong_worker = terminal.clone();
        wrong_worker.worker_session_id = WorkerSessionId::new("worker_model_intruder").unwrap();
        assert_eq!(
            db.record_model_attempt(wrong_worker.clone()),
            Err(SupervisorError::WorkerOwned)
        );
        let committed = db
            .record_model_attempt(terminal.clone())
            .expect("owner terminalizes model");
        let closed_agent = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: ceo.state_revision,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Completed,
            })
            .expect("CEO closes");
        let reported = db
            .record_agent_report(RecordAgentReportRequest {
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: closed_agent.state_revision,
                expected_objective_revision: 1,
                execution_status: AgentExecutionStatus::Completed,
                report: json_object([("summary", Value::String("done".to_string()))]),
                evidence: json_object([("proof", Value::String("observed".to_string()))]),
            })
            .expect("report commits");
        let cleanup = crate::run_control::VerifiedCleanup::for_test(
            ceo.agent_run_id.clone(),
            start.root_run_id.clone(),
            worker.clone(),
            reported.state_revision,
            0,
            ProcessCleanupStatus::Confirmed,
            ProcessCleanupLifetime::Strong,
        );
        db.record_agent_cleanup(RecordAgentCleanupRequest {
            agent_run_id: ceo.agent_run_id.clone(),
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: reported.state_revision,
            expected_objective_revision: 1,
            cleanup: &cleanup,
        })
        .expect("cleanup commits");
        drain_outbox(&db, start.root_run_id.clone(), worker.clone());
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 1,
            to: RootStatus::Completed,
        })
        .expect("root closes");
        assert_eq!(
            db.record_model_attempt(terminal)
                .expect("owner exact retry reads committed result"),
            committed
        );
        assert_eq!(
            db.record_model_attempt(wrong_worker),
            Err(SupervisorError::WorkerOwned)
        );
        fs::remove_dir_all(root).expect("test root is removable");
    }

    #[test]
    fn budget_exceed_parks_and_cancels_durably_until_ack_terminal_and_strong_cleanup() {
        let root = temp_root("budget-cancellation-gate");
        let db = DbManager::new(&root).expect("database opens");
        db.create_chat("chat-budget-cancellation", "Budget")
            .expect("chat creates");
        let settings = db
            .get_chat_runtime_settings("chat-budget-cancellation")
            .expect("settings exist");
        let worker = WorkerSessionId::new("worker_budget_cancellation").unwrap();
        let mut request = start_request(
            &settings,
            "cmd_budget_cancellation_start",
            worker.as_str(),
            "start",
        );
        request.budgets.max_input_tokens = 1;
        let start = db.start_chat_run(request).expect("start commits");
        db.transition_root(RootTransitionRequest {
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: 0,
            to: RootStatus::Running,
        })
        .expect("root runs");
        let ceo = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: start.ceo_agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: 0,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Running,
            })
            .expect("CEO runs");
        let cancelling = db
            .record_usage_delta(RecordUsageDeltaRequest {
                root_run_id: start.root_run_id.clone(),
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                objective_revision: 1,
                idempotency_key: "usage_budget_exceeded".to_string(),
                delta: UsageTotals {
                    input_tokens: 2,
                    output_tokens: 0,
                    total_tokens: 2,
                    steps: 0,
                    tool_calls: 0,
                    files: 0,
                    elapsed_ms: 0,
                },
            })
            .expect("actual usage commits with durable cancellation");
        assert_eq!(cancelling.execution_status, AgentExecutionStatus::Cancelling);
        assert_eq!(cancelling.cancel_cause, Some(CancellationCause::Timeout));
        let snapshot = db
            .get_run_snapshot(start.root_run_id.clone())
            .expect("snapshot loads");
        assert_eq!(snapshot.root.status, RootStatus::NeedsReview);
        let signals = db
            .list_outbox(start.root_run_id.clone(), 0, 200)
            .expect("outbox lists")
            .signals;
        assert!(signals
            .iter()
            .any(|signal| signal.kind == OutboxSignalKind::CancelAgent));
        assert!(signals
            .iter()
            .any(|signal| signal.kind == OutboxSignalKind::NeedsReview));
        let incident = db
            .list_incidents(start.root_run_id.clone(), None, 20)
            .expect("incident is public")
            .incidents
            .into_iter()
            .find(|incident| incident.kind == IncidentKind::Budget)
            .expect("budget incident exists");
        let resolution = ResolveIncidentRequest {
            incident_id: incident.incident_id.clone(),
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_control_revision: 0,
            resolution: IncidentResolution::Resolve,
            note: "budget cancellation reconciled".to_string(),
        };
        assert_eq!(
            db.resolve_incident(resolution.clone()),
            Err(SupervisorError::GateOpen)
        );
        drain_outbox(&db, start.root_run_id.clone(), worker.clone());
        assert_eq!(
            db.get_run_snapshot(start.root_run_id.clone())
                .expect("snapshot reloads")
                .root
                .status,
            RootStatus::NeedsReview
        );
        let cancelled = db
            .transition_agent(AgentTransitionRequest {
                agent_run_id: ceo.agent_run_id.clone(),
                worker_session_id: worker.clone(),
                expected_state_revision: cancelling.state_revision,
                expected_objective_revision: 1,
                to: AgentExecutionStatus::Cancelled,
            })
            .expect("agent cancellation becomes terminal");
        assert_eq!(
            db.resolve_incident(resolution.clone()),
            Err(SupervisorError::GateOpen)
        );
        let cleanup = crate::run_control::VerifiedCleanup::for_test(
            ceo.agent_run_id.clone(),
            start.root_run_id.clone(),
            worker.clone(),
            cancelled.state_revision,
            0,
            ProcessCleanupStatus::Confirmed,
            ProcessCleanupLifetime::Strong,
        );
        db.record_agent_cleanup(RecordAgentCleanupRequest {
            agent_run_id: ceo.agent_run_id,
            root_run_id: start.root_run_id.clone(),
            worker_session_id: worker.clone(),
            expected_state_revision: cancelled.state_revision,
            expected_objective_revision: 1,
            cleanup: &cleanup,
        })
        .expect("strong cleanup commits");
        assert_eq!(
            db.resolve_incident(resolution)
                .expect("fully reconciled budget incident resolves")
                .state,
            "resolved"
        );
        let resumed = db
            .get_run_snapshot(start.root_run_id)
            .expect("root resumes after every blocker");
        assert_eq!(resumed.root.status, RootStatus::Running, "{resumed:?}");
        fs::remove_dir_all(root).expect("test root is removable");
    }
}
