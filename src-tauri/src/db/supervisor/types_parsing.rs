fn parse_effect_phase(value: Option<String>) -> SupervisorResult<EffectPhase> {
    match value.as_deref() {
        Some("running") => Ok(EffectPhase::Running),
        Some("completed") => Ok(EffectPhase::Completed),
        Some("unknown") => Ok(EffectPhase::Unknown),
        _ => Err(SupervisorError::CorruptData(
            "invalid tool effect phase".to_string(),
        )),
    }
}

fn parse_outbox_kind(value: &str) -> SupervisorResult<OutboxSignalKind> {
    match value {
        "inbox_available" => Ok(OutboxSignalKind::InboxAvailable),
        "cancel_root" => Ok(OutboxSignalKind::CancelRoot),
        "cancel_subtree" => Ok(OutboxSignalKind::CancelSubtree),
        "cancel_agent" => Ok(OutboxSignalKind::CancelAgent),
        "terminal_completion" => Ok(OutboxSignalKind::TerminalCompletion),
        "work_available" => Ok(OutboxSignalKind::WorkAvailable),
        "needs_review" => Ok(OutboxSignalKind::NeedsReview),
        _ => Err(SupervisorError::CorruptData(
            "invalid outbox signal kind".to_string(),
        )),
    }
}

fn parse_outbox_state(value: &str) -> SupervisorResult<OutboxState> {
    match value {
        "pending" => Ok(OutboxState::Pending),
        "claimed" => Ok(OutboxState::Claimed),
        "applied" => Ok(OutboxState::Applied),
        _ => Err(SupervisorError::CorruptData(
            "invalid outbox signal state".to_string(),
        )),
    }
}

fn parse_inbox_kind(value: &str) -> SupervisorResult<InboxKind> {
    match value {
        "instruction" => Ok(InboxKind::Instruction),
        "replace_objective" => Ok(InboxKind::ReplaceObjective),
        "reprioritize" => Ok(InboxKind::Reprioritize),
        "cancel_root" => Ok(InboxKind::CancelRoot),
        "cancel_instance" => Ok(InboxKind::CancelInstance),
        "reassign_instance" => Ok(InboxKind::ReassignInstance),
        "status_query" => Ok(InboxKind::StatusQuery),
        _ => Err(SupervisorError::CorruptData(
            "invalid inbox kind".to_string(),
        )),
    }
}

fn parse_inbox_state(value: &str) -> SupervisorResult<InboxState> {
    match value {
        "pending" => Ok(InboxState::Pending),
        "processing" => Ok(InboxState::Processing),
        "applied" => Ok(InboxState::Applied),
        "rejected" => Ok(InboxState::Rejected),
        "needs_review" => Ok(InboxState::NeedsReview),
        _ => Err(SupervisorError::CorruptData(
            "invalid inbox state".to_string(),
        )),
    }
}

fn parse_model_attempt_state(value: &str) -> SupervisorResult<ModelAttemptState> {
    match value {
        "started" => Ok(ModelAttemptState::Started),
        "completed" => Ok(ModelAttemptState::Completed),
        "failed" => Ok(ModelAttemptState::Failed),
        "unknown" => Ok(ModelAttemptState::Unknown),
        _ => Err(SupervisorError::CorruptData(
            "invalid model attempt state".to_string(),
        )),
    }
}

fn validate_transition(from: RootStatus, to: RootStatus) -> bool {
    matches!(
        (from, to),
        (
            RootStatus::Starting,
            RootStatus::Running
                | RootStatus::Cancelling
                | RootStatus::Failed
                | RootStatus::Interrupted
                | RootStatus::NeedsReview
        ) | (
            RootStatus::Running,
            RootStatus::Cancelling
                | RootStatus::Completed
                | RootStatus::Failed
                | RootStatus::Interrupted
                | RootStatus::NeedsReview
        ) | (
            RootStatus::Cancelling,
            RootStatus::Cancelled | RootStatus::Interrupted | RootStatus::NeedsReview
        ) | (
            RootStatus::NeedsReview,
            RootStatus::Cancelling
                | RootStatus::Completed
                | RootStatus::Failed
                | RootStatus::Cancelled
                | RootStatus::Interrupted
        )
    )
}

fn validate_agent_transition(from: AgentExecutionStatus, to: AgentExecutionStatus) -> bool {
    matches!(
        (from, to),
        (
            AgentExecutionStatus::Queued,
            AgentExecutionStatus::Running
                | AgentExecutionStatus::Cancelling
                | AgentExecutionStatus::Cancelled
                | AgentExecutionStatus::Failed
                | AgentExecutionStatus::Interrupted
        ) | (
            AgentExecutionStatus::Running,
            AgentExecutionStatus::Waiting
                | AgentExecutionStatus::Cancelling
                | AgentExecutionStatus::Completed
                | AgentExecutionStatus::Failed
                | AgentExecutionStatus::Interrupted
        ) | (
            AgentExecutionStatus::Waiting,
            AgentExecutionStatus::Running
                | AgentExecutionStatus::Cancelling
                | AgentExecutionStatus::Completed
                | AgentExecutionStatus::Failed
                | AgentExecutionStatus::Interrupted
        ) | (
            AgentExecutionStatus::Cancelling,
            AgentExecutionStatus::Cancelled | AgentExecutionStatus::Interrupted
        )
    )
}
