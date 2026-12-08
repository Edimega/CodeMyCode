use super::{capability_to_db, execution_mode_to_db, ChatRuntimeSettings, DbManager};
use crate::run_control::{
    AgentRunId, AssignmentId, CancellationCause, CommandId,
    ProcessCleanupLifetime, ProcessCleanupStatus, ReviewId, RootRunId, RouteSnapshot, RouteSource,
    WorkerSessionId, WorkspaceId,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt::{Display, Formatter};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_OBJECTIVE_BYTES: usize = 16 * 1024;
pub const MAX_TASK_BYTES: usize = 16 * 1024;
pub const MAX_NOTES_BYTES: usize = 16 * 1024;
pub const MAX_INBOX_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_INBOX_RESULT_BYTES: usize = 64 * 1024;
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_CONTEXT_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_REPORT_BYTES: usize = 128 * 1024;
pub const MAX_EVIDENCE_BYTES: usize = 128 * 1024;
pub const MAX_OUTBOX_PAYLOAD_BYTES: usize = 16 * 1024;
pub const MAX_COUNTER: i64 = 1_000_000_000_000;
pub const MAX_ATTEMPT: i64 = 1_000;
pub const MAX_JSON_DEPTH: usize = 32;
pub const BUSY_TIMEOUT_SECONDS: u64 = 5;
/// Outbox lease expiry is a process-liveness policy, not SQLite's lock timeout.
pub const OUTBOX_CLAIM_TTL_MS: i64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupervisorError {
    Validation(String),
    NotFound(String),
    OpenRunConflict,
    StaleObjectiveRevision,
    StaleControlRevision,
    StaleStateRevision,
    IdempotencyConflict,
    InvalidTransition,
    InvalidParent,
    ReviewConflict,
    WorkerOwned,
    Storage(String),
    GateOpen,
    RootClosed,
    CommandNotClaimed,
    CleanupNotConfirmed,
    CorruptData(String),
    StaleSnapshot,
    SnapshotRevisionConflict,
    IncidentOpen,
    SnapshotTooLarge,
}

pub type SupervisorResult<T> = std::result::Result<T, SupervisorError>;

impl Display for SupervisorError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(message) => write!(formatter, "validation: {message}"),
            Self::NotFound(message) => write!(formatter, "not found: {message}"),
            Self::OpenRunConflict => formatter.write_str("an open run already owns this chat"),
            Self::StaleObjectiveRevision => formatter.write_str("objective revision is stale"),
            Self::StaleControlRevision => formatter.write_str("control revision is stale"),
            Self::StaleStateRevision => formatter.write_str("state revision is stale"),
            Self::IdempotencyConflict => {
                formatter.write_str("idempotency key has different content")
            }
            Self::InvalidTransition => formatter.write_str("invalid state transition"),
            Self::InvalidParent => formatter.write_str("parent is not a valid current run"),
            Self::ReviewConflict => formatter.write_str("review gate rejected the operation"),
            Self::WorkerOwned => formatter.write_str("run is owned by another worker session"),
            Self::Storage(message) => write!(formatter, "storage: {message}"),
            Self::GateOpen => formatter.write_str("run completion gate is open"),
            Self::RootClosed => formatter.write_str("root run is closed"),
            Self::CommandNotClaimed => formatter.write_str("command is not claimed by this worker"),
            Self::CleanupNotConfirmed => {
                formatter.write_str("process cleanup is not strongly confirmed")
            }
            Self::CorruptData(message) => write!(formatter, "corrupt durable data: {message}"),
            Self::StaleSnapshot => formatter.write_str("snapshot watermark is stale"),
            Self::SnapshotRevisionConflict => {
                formatter.write_str("snapshot revision changed between pages")
            }
            Self::IncidentOpen => formatter.write_str("unresolved supervisor incident remains"),
            Self::SnapshotTooLarge => {
                formatter.write_str("snapshot exceeds the bounded page size; use paging")
            }
        }
    }
}

impl std::error::Error for SupervisorError {}

impl From<rusqlite::Error> for SupervisorError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

impl From<crate::run_control::InvalidId> for SupervisorError {
    fn from(error: crate::run_control::InvalidId) -> Self {
        Self::Validation(error.to_string())
    }
}

fn storage<T>(result: rusqlite::Result<T>) -> SupervisorResult<T> {
    result.map_err(SupervisorError::from)
}

fn now_millis() -> SupervisorResult<i64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| SupervisorError::CorruptData("host clock predates Unix epoch".to_string()))?
        .as_millis();
    i64::try_from(millis)
        .map_err(|_| SupervisorError::Validation("host time exceeds i64 milliseconds".to_string()))
}

fn validate_non_negative(value: i64, field: &'static str) -> SupervisorResult<()> {
    if (0..=MAX_COUNTER).contains(&value) {
        Ok(())
    } else {
        Err(SupervisorError::Validation(format!(
            "{field} must be in 0..={MAX_COUNTER}"
        )))
    }
}

fn validate_text(value: &str, max_bytes: usize, field: &'static str) -> SupervisorResult<()> {
    if value.len() > max_bytes || value.contains('\0') {
        return Err(SupervisorError::Validation(format!(
            "{field} exceeds {max_bytes} UTF-8 bytes or contains NUL"
        )));
    }
    Ok(())
}

fn validate_required_text(
    value: &str,
    max_bytes: usize,
    field: &'static str,
) -> SupervisorResult<()> {
    if value.trim().is_empty() {
        return Err(SupervisorError::Validation(format!(
            "{field} cannot be empty"
        )));
    }
    validate_text(value, max_bytes, field)
}

fn canonical_json_inner(value: &Value, depth: usize, output: &mut String) -> SupervisorResult<()> {
    if depth > MAX_JSON_DEPTH {
        return Err(SupervisorError::Validation(format!(
            "JSON depth exceeds {MAX_JSON_DEPTH}"
        )));
    }
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => {
            if number.as_i64().is_none() && number.as_u64().is_none() {
                return Err(SupervisorError::Validation(
                    "floating-point JSON numbers are not allowed".to_string(),
                ));
            }
            output.push_str(&number.to_string());
        }
        Value::String(value) => {
            output.push_str(&serde_json::to_string(value).map_err(|_| {
                SupervisorError::Validation("string cannot be canonically escaped".to_string())
            })?);
        }
        Value::Array(values) => {
            output.push('[');
            for (index, child) in values.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                canonical_json_inner(child, depth + 1, output)?;
            }
            output.push(']');
        }
        Value::Object(values) => {
            let mut keys = values.keys().collect::<Vec<_>>();
            keys.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
            output.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(key).map_err(|_| {
                    SupervisorError::Validation(
                        "object key cannot be canonically escaped".to_string(),
                    )
                })?);
                output.push(':');
                let child = values.get(key).ok_or_else(|| {
                    SupervisorError::CorruptData(
                        "JSON object key disappeared during canonicalization".to_string(),
                    )
                })?;
                canonical_json_inner(child, depth + 1, output)?;
            }
            output.push('}');
        }
    }
    Ok(())
}

fn normalized_json_key(key: &str) -> String {
    key.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn is_sensitive_json_key(key: &str) -> bool {
    matches!(
        normalized_json_key(key).as_str(),
        "apikey"
            | "xapikey"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "oauthtoken"
            | "clientsecret"
            | "privatekey"
            | "cookie"
            | "cookies"
            | "setcookie"
            | "authorization"
            | "proxyauthorization"
            | "headers"
            | "header"
            | "password"
            | "passphrase"
            | "secret"
            | "credential"
            | "credentials"
    )
}

fn scrub_sensitive_fields(value: &mut Value) -> bool {
    match value {
        Value::Object(fields) => {
            let sensitive = fields
                .keys()
                .filter(|key| is_sensitive_json_key(key))
                .cloned()
                .collect::<Vec<_>>();
            let mut changed = !sensitive.is_empty();
            for key in sensitive {
                fields.remove(&key);
            }
            for child in fields.values_mut() {
                changed |= scrub_sensitive_fields(child);
            }
            changed
        }
        Value::Array(values) => values
            .iter_mut()
            .fold(false, |changed, child| changed | scrub_sensitive_fields(child)),
        _ => false,
    }
}

fn reject_secret_fields(value: &Value) -> SupervisorResult<()> {
    match value {
        Value::Object(fields) => {
            for (key, child) in fields {
                // Treat separators and case as presentation details.  This closes the
                // apiKey/access-token/private_key/clientSecret variants without attempting to
                // inspect arbitrary string bodies (which would create false positives and still
                // miss encoded secrets).
                if is_sensitive_json_key(key) {
                    return Err(SupervisorError::Validation(
                        "secret-bearing JSON fields are not durable Supervisor data".to_string(),
                    ));
                }
                reject_secret_fields(child)?;
            }
        }
        Value::Array(values) => {
            for child in values {
                reject_secret_fields(child)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn canonical_json(
    value: &Value,
    max_bytes: usize,
    field: &'static str,
) -> SupervisorResult<String> {
    if !value.is_object() {
        return Err(SupervisorError::Validation(format!(
            "{field} must be a JSON object"
        )));
    }
    reject_secret_fields(value)?;
    let mut output = String::new();
    canonical_json_inner(value, 0, &mut output)?;
    if output.len() > max_bytes {
        return Err(SupervisorError::Validation(format!(
            "{field} exceeds {max_bytes} UTF-8 bytes"
        )));
    }
    Ok(output)
}

fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash_json(
    value: &Value,
    max_bytes: usize,
    field: &'static str,
) -> SupervisorResult<(String, String)> {
    let canonical = canonical_json(value, max_bytes, field)?;
    Ok((canonical.clone(), hash_bytes(canonical.as_bytes())))
}

fn json_object(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let mut object = Map::new();
    for (key, value) in entries {
        object.insert(key.to_string(), value);
    }
    Value::Object(object)
}

fn parse_json_object(raw: &str, max_bytes: usize, field: &'static str) -> SupervisorResult<Value> {
    if raw.len() > max_bytes {
        return Err(SupervisorError::CorruptData(format!(
            "{field} exceeds its durable limit"
        )));
    }
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| SupervisorError::CorruptData(format!("{field} is not valid JSON")))?;
    canonical_json(&value, max_bytes, field)?;
    Ok(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryMode {
    Replace,
    Fork,
}

impl HistoryMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Fork => "fork",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootStatus {
    Starting,
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    NeedsReview,
}

impl RootStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::NeedsReview => "needs_review",
        }
    }

    pub const fn is_live(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::Cancelling | Self::NeedsReview
        )
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_live()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentExecutionStatus {
    Queued,
    Running,
    Waiting,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Superseded,
}

impl AgentExecutionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Superseded => "superseded",
        }
    }

    pub const fn is_live(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Running | Self::Waiting | Self::Cancelling
        )
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_live()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentReviewStatus {
    NotRequired,
    Pending,
    Accepted,
    Corrected,
    Retry,
    Escalated,
    Rejected,
}

impl AgentReviewStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not_required",
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Corrected => "corrected",
            Self::Retry => "retry",
            Self::Escalated => "escalated",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Accept,
    Correct,
    Retry,
    Escalate,
    Reject,
}

impl ReviewVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Correct => "correct",
            Self::Retry => "retry",
            Self::Escalate => "escalate",
            Self::Reject => "reject",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Instruction,
    ReplaceObjective,
    Reprioritize,
    CancelRoot,
    CancelInstance,
    ReassignInstance,
    StatusQuery,
}

impl InboxKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instruction => "instruction",
            Self::ReplaceObjective => "replace_objective",
            Self::Reprioritize => "reprioritize",
            Self::CancelRoot => "cancel_root",
            Self::CancelInstance => "cancel_instance",
            Self::ReassignInstance => "reassign_instance",
            Self::StatusQuery => "status_query",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxState {
    Pending,
    Processing,
    Applied,
    Rejected,
    NeedsReview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxSignalKind {
    InboxAvailable,
    CancelRoot,
    CancelSubtree,
    CancelAgent,
    TerminalCompletion,
    WorkAvailable,
    NeedsReview,
}

impl OutboxSignalKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InboxAvailable => "inbox_available",
            Self::CancelRoot => "cancel_root",
            Self::CancelSubtree => "cancel_subtree",
            Self::CancelAgent => "cancel_agent",
            Self::TerminalCompletion => "terminal_completion",
            Self::WorkAvailable => "work_available",
            Self::NeedsReview => "needs_review",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxState {
    Pending,
    Claimed,
    Applied,
}

impl OutboxState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Applied => "applied",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxSignal {
    pub signal_id: String,
    pub idempotency_key: String,
    pub root_run_id: RootRunId,
    pub target_agent_run_id: Option<AgentRunId>,
    pub kind: OutboxSignalKind,
    pub cause: String,
    pub root_seq: i64,
    pub state: OutboxState,
    pub claim_worker_session_id: Option<WorkerSessionId>,
    pub payload_hash: String,
    pub payload: Value,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub applied_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxPage {
    pub signals: Vec<OutboxSignal>,
    pub has_more: bool,
    pub next_cursor: Option<i64>,
}

impl InboxState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Processing => "processing",
            Self::Applied => "applied",
            Self::Rejected => "rejected",
            Self::NeedsReview => "needs_review",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectPhase {
    Running,
    Completed,
    Unknown,
}

impl EffectPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAttemptState {
    Started,
    Completed,
    Failed,
    Unknown,
}

impl ModelAttemptState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetySnapshot {
    pub mode: String,
    pub filesystem: String,
    pub shell: String,
    pub network: String,
}

impl SafetySnapshot {
    fn from_settings(settings: &ChatRuntimeSettings) -> Self {
        Self {
            mode: execution_mode_to_db(&settings.policy.mode).to_string(),
            filesystem: capability_to_db(&settings.policy.filesystem).to_string(),
            shell: capability_to_db(&settings.policy.shell).to_string(),
            network: capability_to_db(&settings.policy.network).to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetLimits {
    pub max_input_tokens: i64,
    pub max_output_tokens: i64,
    pub max_total_tokens: i64,
    pub max_steps: i64,
    pub max_tool_calls: i64,
    pub max_files: i64,
    pub max_duration_ms: i64,
}

impl Default for BudgetLimits {
    fn default() -> Self {
        Self {
            max_input_tokens: 0,
            max_output_tokens: 0,
            max_total_tokens: 0,
            max_steps: 0,
            max_tool_calls: 0,
            max_files: 0,
            max_duration_ms: 0,
        }
    }
}

impl BudgetLimits {
    fn validate(&self) -> SupervisorResult<()> {
        for (field, value) in [
            ("max_input_tokens", self.max_input_tokens),
            ("max_output_tokens", self.max_output_tokens),
            ("max_total_tokens", self.max_total_tokens),
            ("max_steps", self.max_steps),
            ("max_tool_calls", self.max_tool_calls),
            ("max_files", self.max_files),
            ("max_duration_ms", self.max_duration_ms),
        ] {
            validate_non_negative(value, field)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UsageTotals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub steps: i64,
    pub tool_calls: i64,
    pub files: i64,
    pub elapsed_ms: i64,
}

impl UsageTotals {
    fn validate(&self) -> SupervisorResult<()> {
        for (field, value) in [
            ("input_tokens", self.input_tokens),
            ("output_tokens", self.output_tokens),
            ("total_tokens", self.total_tokens),
            ("steps", self.steps),
            ("tool_calls", self.tool_calls),
            ("files", self.files),
            ("elapsed_ms", self.elapsed_ms),
        ] {
            validate_non_negative(value, field)?;
        }
        let derived_total = self
            .input_tokens
            .checked_add(self.output_tokens)
            .ok_or_else(|| SupervisorError::Validation("token total overflow".to_string()))?;
        if derived_total != self.total_tokens {
            return Err(SupervisorError::Validation(
                "total_tokens must equal input_tokens + output_tokens".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextReference {
    pub path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ContextManifest {
    pub references: Vec<ContextReference>,
}

impl ContextManifest {
    fn value(&self) -> SupervisorResult<Value> {
        const MAX_REFERENCES: usize = 128;
        const MAX_TOTAL_PATH_BYTES: usize = 32 * 1024;
        if self.references.len() > MAX_REFERENCES {
            return Err(SupervisorError::Validation(
                "context manifest contains too many references".to_string(),
            ));
        }
        let mut total_path_bytes = 0_usize;
        for reference in &self.references {
            validate_required_text(&reference.path, 4096, "context path")?;
            if reference.path.starts_with('/')
                || reference.path.starts_with("\\")
                || reference.path.contains("..")
                || reference.path.contains("://")
                || reference.path.starts_with("data:")
                || reference.path.contains('\0')
            {
                return Err(SupervisorError::Validation(
                    "context path must be a canonical relative reference".to_string(),
                ));
            }
            total_path_bytes = total_path_bytes
                .checked_add(reference.path.len())
                .ok_or_else(|| {
                    SupervisorError::Validation("context manifest path bytes overflow".to_string())
                })?;
            if reference.start_line < 1 || reference.end_line < reference.start_line {
                return Err(SupervisorError::Validation(
                    "context line range is invalid".to_string(),
                ));
            }
            validate_required_text(&reference.digest, 128, "context digest")?;
            validate_hash(&reference.digest, "context digest")?;
        }
        if total_path_bytes > MAX_TOTAL_PATH_BYTES {
            return Err(SupervisorError::Validation(
                "context manifest paths exceed the durable limit".to_string(),
            ));
        }
        serde_json::to_value(self).map_err(|_| {
            SupervisorError::Validation("context manifest cannot be serialized".to_string())
        })
    }

    fn canonical(&self) -> SupervisorResult<(String, String)> {
        let value = self.value()?;
        hash_json(&value, MAX_CONTEXT_MANIFEST_BYTES, "context manifest")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartChatRunRequest {
    pub start_command_id: CommandId,
    pub worker_session_id: WorkerSessionId,
    pub chat_id: String,
    pub message: String,
    pub objective: String,
    pub history_mode: HistoryMode,
    pub settings: ChatRuntimeSettings,
    pub route: RouteSnapshot,
    pub context_manifest: ContextManifest,
    pub budgets: BudgetLimits,
    pub budgets_unlimited: bool,
    pub supersedes_root_run_id: Option<RootRunId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartChatRunResult {
    pub root_run_id: RootRunId,
    pub message_id: Option<i64>,
    pub turn_id: Option<i64>,
    pub ceo_agent_run_id: AgentRunId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginAgentRunRequest {
    pub agent_run_id: AgentRunId,
    pub root_run_id: RootRunId,
    pub assignment_id: AssignmentId,
    pub parent_agent_run_id: Option<AgentRunId>,
    pub supersedes_agent_run_id: Option<AgentRunId>,
    pub agent_id: String,
    pub attempt: i64,
    pub objective_revision: i64,
    pub task_summary: String,
    pub context_manifest: ContextManifest,
    pub route: RouteSnapshot,
    pub budgets: BudgetLimits,
    pub worker_session_id: WorkerSessionId,
    pub review_required_from_agent_run_id: Option<AgentRunId>,
    pub priority: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootTransitionRequest {
    pub root_run_id: RootRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_state_revision: i64,
    pub to: RootStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinalizeChatRunRequest {
    pub root_run_id: RootRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_state_revision: i64,
    pub expected_objective_revision: i64,
    pub terminal_status: RootStatus,
    pub response: String,
    pub checkpoint_after_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizeChatRunResult {
    pub root: RunSummary,
    pub turn_id: i64,
    pub message_id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTransitionRequest {
    pub agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_state_revision: i64,
    pub expected_objective_revision: i64,
    pub to: AgentExecutionStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordAgentReportRequest {
    pub agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_state_revision: i64,
    pub expected_objective_revision: i64,
    pub execution_status: AgentExecutionStatus,
    pub report: Value,
    pub evidence: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorMessage {
    pub sender: String,
    pub content: String,
}

impl SupervisorMessage {
    fn validate(&self) -> SupervisorResult<()> {
        validate_required_text(&self.sender, 128, "message sender")?;
        validate_text(&self.content, MAX_INBOX_PAYLOAD_BYTES, "message content")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum SupervisorCommandPayload {
    Instruction { text: String },
    ReplaceObjective {
        objective: String,
        context_manifest: ContextManifest,
        budgets: BudgetLimits,
        budgets_unlimited: bool,
    },
    Reprioritize { priority: i64 },
    CancelRoot,
    CancelInstance { agent_run_id: AgentRunId },
    ReassignInstance {
        agent_run_id: AgentRunId,
        new_route: RouteSnapshot,
    },
    StatusQuery,
}

impl SupervisorCommandPayload {
    pub const fn kind(&self) -> InboxKind {
        match self {
            Self::Instruction { .. } => InboxKind::Instruction,
            Self::ReplaceObjective { .. } => InboxKind::ReplaceObjective,
            Self::Reprioritize { .. } => InboxKind::Reprioritize,
            Self::CancelRoot => InboxKind::CancelRoot,
            Self::CancelInstance { .. } => InboxKind::CancelInstance,
            Self::ReassignInstance { .. } => InboxKind::ReassignInstance,
            Self::StatusQuery => InboxKind::StatusQuery,
        }
    }

    fn validate(&self) -> SupervisorResult<()> {
        match self {
            Self::Instruction { text } => validate_text(text, MAX_OBJECTIVE_BYTES, "instruction"),
            Self::ReplaceObjective {
                objective,
                context_manifest,
                budgets,
                budgets_unlimited,
            } => {
                validate_required_text(objective, MAX_OBJECTIVE_BYTES, "objective")?;
                context_manifest.canonical()?;
                budgets.validate()?;
                if !*budgets_unlimited
                    && [
                        budgets.max_input_tokens,
                        budgets.max_output_tokens,
                        budgets.max_total_tokens,
                        budgets.max_steps,
                        budgets.max_tool_calls,
                        budgets.max_files,
                        budgets.max_duration_ms,
                    ]
                    .contains(&0)
                {
                    return Err(SupervisorError::Validation(
                        "zero CEO budget requires explicit unlimited intent".to_string(),
                    ));
                }
                Ok(())
            }
            Self::Reprioritize { priority } => validate_non_negative(*priority, "priority"),
            Self::CancelRoot | Self::StatusQuery => Ok(()),
            Self::CancelInstance { agent_run_id } => {
                let _ = agent_run_id;
                Ok(())
            }
            Self::ReassignInstance {
                agent_run_id,
                new_route,
            } => {
                let _ = agent_run_id;
                new_route
                    .validate()
                    .map_err(|message| SupervisorError::Validation(message.to_string()))
            }
        }
    }

    fn canonical(&self) -> SupervisorResult<(Value, String, String)> {
        self.validate()?;
        let value = serde_json::to_value(self).map_err(|_| {
            SupervisorError::Validation("command payload cannot be serialized".to_string())
        })?;
        let (canonical, hash) = hash_json(&value, MAX_INBOX_PAYLOAD_BYTES, "command payload")?;
        Ok((value, canonical, hash))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitSupervisorCommandRequest {
    pub command_id: CommandId,
    pub root_run_id: RootRunId,
    pub target_agent_run_id: Option<AgentRunId>,
    pub expected_objective_revision: i64,
    pub expected_control_revision: i64,
    pub payload: SupervisorCommandPayload,
    pub message: Option<SupervisorMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplySupervisorCommandRequest {
    pub root_run_id: RootRunId,
    pub command_id: CommandId,
    pub worker_session_id: WorkerSessionId,
    pub result: Value,
    pub plan_changed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordReviewRequest {
    pub review_id: ReviewId,
    pub root_run_id: RootRunId,
    pub worker_session_id: WorkerSessionId,
    pub reviewer_agent_run_id: AgentRunId,
    pub subject_agent_run_id: AgentRunId,
    pub objective_revision: i64,
    pub subject_report_hash: String,
    pub subject_evidence_hash: String,
    pub verdict: ReviewVerdict,
    pub notes: String,
    pub corrected_report: Option<Value>,
    pub corrected_evidence: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub review: RunReview,
    pub successor: Option<AgentRunRecord>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ReassignmentRequest {
    pub root_run_id: RootRunId,
    pub agent_run_id: AgentRunId,
    pub successor_agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_state_revision: i64,
    pub expected_control_revision: i64,
    pub new_route: RouteSnapshot,
    pub cleanup: crate::run_control::VerifiedCleanup,
}

/// Identity-only retry for a reassignment whose response may have been lost after commit. The
/// initial request consumes a one-shot `VerifiedCleanup`; a retry therefore uses the durable
/// successor identity instead of attempting to replay that capability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReassignmentRetryRequest {
    pub root_run_id: RootRunId,
    pub agent_run_id: AgentRunId,
    pub successor_agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecordAgentCleanupRequest<'a> {
    pub agent_run_id: AgentRunId,
    pub root_run_id: RootRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_state_revision: i64,
    pub expected_objective_revision: i64,
    pub cleanup: &'a crate::run_control::VerifiedCleanup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordCleanupObservationRequest {
    pub agent_run_id: AgentRunId,
    pub root_run_id: RootRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_state_revision: i64,
    pub expected_objective_revision: i64,
    pub status: ProcessCleanupStatus,
    pub lifetime: ProcessCleanupLifetime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind {
    Inbox,
    Review,
    ToolUnknown,
    ModelUnknown,
    Budget,
    Cleanup,
    Handoff,
}

impl IncidentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Review => "review",
            Self::ToolUnknown => "tool_unknown",
            Self::ModelUnknown => "model_unknown",
            Self::Budget => "budget",
            Self::Cleanup => "cleanup",
            Self::Handoff => "handoff",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentResolution {
    Resolve,
    Reject,
    Dismiss,
    Retry,
}

impl IncidentResolution {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolve => "resolve",
            Self::Reject => "reject",
            Self::Dismiss => "dismiss",
            Self::Retry => "retry",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveIncidentRequest {
    pub incident_id: String,
    pub root_run_id: RootRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_control_revision: i64,
    pub resolution: IncidentResolution,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentRecord {
    pub incident_id: String,
    pub root_run_id: RootRunId,
    pub kind: IncidentKind,
    pub source_key: String,
    pub request_hash: String,
    pub state: String,
    pub resolution_hash: Option<String>,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentPage {
    pub incidents: Vec<IncidentRecord>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectiveHandoffRequest {
    pub root_run_id: RootRunId,
    pub worker_session_id: WorkerSessionId,
    pub expected_control_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectiveHandoffResult {
    pub root_run_id: RootRunId,
    pub objective_revision: i64,
    pub ceo_agent_run_id: AgentRunId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginRunToolRequest {
    pub root_run_id: RootRunId,
    pub agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
    pub objective_revision: i64,
    pub operation_key: String,
    pub tool_name: String,
    pub input: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishRunToolRequest {
    pub root_run_id: RootRunId,
    pub agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
    pub objective_revision: i64,
    pub operation_key: String,
    pub outcome: Value,
    pub evidence: Value,
    pub phase: EffectPhase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordModelAttemptRequest {
    pub root_run_id: RootRunId,
    pub agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
    pub objective_revision: i64,
    pub idempotency_key: String,
    pub route: RouteSnapshot,
    pub fallback_reason: Option<String>,
    pub state: ModelAttemptState,
    pub result: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordUsageDeltaRequest {
    pub root_run_id: RootRunId,
    pub agent_run_id: AgentRunId,
    pub worker_session_id: WorkerSessionId,
    pub objective_revision: i64,
    pub idempotency_key: String,
    pub delta: UsageTotals,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatResult {
    pub updated: bool,
    pub worker_owned: bool,
    pub heartbeat_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub recovered_roots: Vec<RootRunId>,
    pub skipped_owned_roots: Vec<RootRunId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryPage {
    pub report: RecoveryReport,
    pub has_more: bool,
    pub next_cursor: Option<RootRunId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PostCommitSignals {
    pub cancelled_agent_run_ids: Vec<AgentRunId>,
    pub terminal_completion_agent_run_ids: Vec<AgentRunId>,
    pub inbox_generation: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub root_run_id: RootRunId,
    pub workspace_id: WorkspaceId,
    pub chat_id: Option<String>,
    pub turn_id: Option<i64>,
    pub objective_summary: String,
    pub objective_revision: i64,
    pub control_revision: i64,
    pub state_revision: i64,
    pub next_root_event_seq: i64,
    pub status: RootStatus,
    pub cancel_cause: Option<CancellationCause>,
    pub supersedes_root_run_id: Option<RootRunId>,
    pub worker_session_id: Option<WorkerSessionId>,
    pub settings_revision: i64,
    pub route: RouteSnapshot,
    pub safety: SafetySnapshot,
    pub language: String,
    pub priority: i64,
    pub heartbeat_ms: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunRecord {
    pub agent_run_id: AgentRunId,
    pub root_run_id: RootRunId,
    pub assignment_id: AssignmentId,
    pub parent_agent_run_id: Option<AgentRunId>,
    pub supersedes_agent_run_id: Option<AgentRunId>,
    pub agent_id: String,
    pub attempt: i64,
    pub objective_revision: i64,
    pub state_revision: i64,
    pub task_summary: String,
    pub context_manifest: ContextManifest,
    pub context_hash: String,
    pub execution_status: AgentExecutionStatus,
    pub review_status: AgentReviewStatus,
    pub review_required_from_agent_run_id: Option<AgentRunId>,
    pub route: RouteSnapshot,
    pub budgets: BudgetLimits,
    pub usage: UsageTotals,
    pub report: Option<Value>,
    pub report_hash: Option<String>,
    pub evidence: Option<Value>,
    pub evidence_hash: Option<String>,
    pub effective_report: Option<Value>,
    pub effective_report_hash: Option<String>,
    pub effective_evidence: Option<Value>,
    pub effective_evidence_hash: Option<String>,
    pub effective_report_source: Option<String>,
    pub cancel_cause: Option<CancellationCause>,
    pub priority: i64,
    pub worker_session_id: Option<WorkerSessionId>,
    pub heartbeat_ms: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxCommand {
    pub seq: i64,
    pub command_id: CommandId,
    pub root_run_id: RootRunId,
    pub target_agent_run_id: Option<AgentRunId>,
    pub message_id: Option<i64>,
    pub kind: InboxKind,
    pub expected_objective_revision: i64,
    pub expected_control_revision: i64,
    pub payload: Value,
    pub state: InboxState,
    pub result: Option<Value>,
    pub result_hash: Option<String>,
    pub request_hash: String,
    pub message_was_present: bool,
    pub claim_worker_session_id: Option<WorkerSessionId>,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub applied_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReview {
    pub review_id: ReviewId,
    pub root_run_id: RootRunId,
    pub reviewer_agent_run_id: AgentRunId,
    pub subject_agent_run_id: AgentRunId,
    pub objective_revision: i64,
    pub subject_report_hash: String,
    pub subject_evidence_hash: String,
    pub verdict: ReviewVerdict,
    pub notes: String,
    pub corrected_report: Option<Value>,
    pub corrected_report_hash: Option<String>,
    pub corrected_evidence: Option<Value>,
    pub corrected_evidence_hash: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEvent {
    pub seq: i64,
    pub root_seq: i64,
    pub event_key: String,
    pub root_run_id: RootRunId,
    pub agent_run_id: Option<AgentRunId>,
    pub command_id: Option<CommandId>,
    pub kind: String,
    pub schema_version: i64,
    pub payload: Value,
    pub payload_hash: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunToolRecord {
    pub id: i64,
    pub root_run_id: RootRunId,
    pub agent_run_id: Option<AgentRunId>,
    pub objective_revision: Option<i64>,
    pub operation_key: String,
    pub tool_name: String,
    pub effect_phase: EffectPhase,
    pub status: String,
    pub evidence_hash: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAttemptRecord {
    pub model_attempt_id: i64,
    pub root_run_id: RootRunId,
    pub agent_run_id: AgentRunId,
    pub objective_revision: i64,
    pub idempotency_key: String,
    pub route: RouteSnapshot,
    pub fallback_reason: Option<String>,
    pub state: ModelAttemptState,
    pub result: Value,
    pub result_hash: String,
    pub created_at: String,
    pub completed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub root: RunSummary,
    pub agents: Vec<AgentRunRecord>,
    pub tools: Vec<RunToolRecord>,
    pub commands: Vec<InboxCommand>,
    pub reviews: Vec<RunReview>,
    pub model_attempts: Vec<ModelAttemptRecord>,
    pub outbox: Vec<OutboxSignal>,
    pub incidents: Vec<IncidentRecord>,
    pub last_root_seq: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshotPageRequest {
    pub limit: i64,
    pub agents_after: Option<String>,
    pub tools_after: Option<i64>,
    pub commands_after: Option<i64>,
    pub reviews_after: Option<String>,
    pub model_attempts_after: Option<i64>,
    pub outbox_after: Option<i64>,
    pub incidents_after: Option<String>,
    pub snapshot_token: Option<String>,
}

impl Default for RunSnapshotPageRequest {
    fn default() -> Self {
        Self {
            limit: 200,
            agents_after: None,
            tools_after: None,
            commands_after: None,
            reviews_after: None,
            model_attempts_after: None,
            outbox_after: None,
            incidents_after: None,
            snapshot_token: None,
        }
    }
}

impl RunSnapshotPageRequest {
    fn validate(&self) -> SupervisorResult<()> {
        if !(1..=200).contains(&self.limit) {
            return Err(SupervisorError::Validation(
                "snapshot page limit must be in 1..=200".to_string(),
            ));
        }
        if self.tools_after.is_some_and(|cursor| cursor < 0)
            || self.commands_after.is_some_and(|cursor| cursor < 0)
            || self.model_attempts_after.is_some_and(|cursor| cursor < 0)
            || self.outbox_after.is_some_and(|cursor| cursor < 0)
        {
            return Err(SupervisorError::Validation(
                "snapshot cursors cannot be negative".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshotPage {
    pub root: RunSummary,
    pub agents: Vec<AgentRunRecord>,
    pub tools: Vec<RunToolRecord>,
    pub commands: Vec<InboxCommand>,
    pub reviews: Vec<RunReview>,
    pub model_attempts: Vec<ModelAttemptRecord>,
    pub outbox: Vec<OutboxSignal>,
    pub incidents: Vec<IncidentRecord>,
    pub last_root_seq: i64,
    pub agents_has_more: bool,
    pub tools_has_more: bool,
    pub commands_has_more: bool,
    pub reviews_has_more: bool,
    pub model_attempts_has_more: bool,
    pub outbox_has_more: bool,
    pub incidents_has_more: bool,
    pub agents_next_cursor: Option<String>,
    pub tools_next_cursor: Option<i64>,
    pub commands_next_cursor: Option<i64>,
    pub reviews_next_cursor: Option<String>,
    pub model_attempts_next_cursor: Option<i64>,
    pub outbox_next_cursor: Option<i64>,
    pub incidents_next_cursor: Option<String>,
    pub snapshot_token: String,
}

fn parse_root_status(value: &str) -> SupervisorResult<RootStatus> {
    match value {
        "starting" => Ok(RootStatus::Starting),
        "running" => Ok(RootStatus::Running),
        "cancelling" => Ok(RootStatus::Cancelling),
        "completed" => Ok(RootStatus::Completed),
        "failed" => Ok(RootStatus::Failed),
        "cancelled" => Ok(RootStatus::Cancelled),
        "interrupted" => Ok(RootStatus::Interrupted),
        "needs_review" => Ok(RootStatus::NeedsReview),
        _ => Err(SupervisorError::CorruptData(
            "invalid root status".to_string(),
        )),
    }
}

fn parse_agent_status(value: &str) -> SupervisorResult<AgentExecutionStatus> {
    match value {
        "queued" => Ok(AgentExecutionStatus::Queued),
        "running" => Ok(AgentExecutionStatus::Running),
        "waiting" => Ok(AgentExecutionStatus::Waiting),
        "cancelling" => Ok(AgentExecutionStatus::Cancelling),
        "completed" => Ok(AgentExecutionStatus::Completed),
        "failed" => Ok(AgentExecutionStatus::Failed),
        "cancelled" => Ok(AgentExecutionStatus::Cancelled),
        "interrupted" => Ok(AgentExecutionStatus::Interrupted),
        "superseded" => Ok(AgentExecutionStatus::Superseded),
        _ => Err(SupervisorError::CorruptData(
            "invalid agent execution status".to_string(),
        )),
    }
}

fn parse_review_status(value: &str) -> SupervisorResult<AgentReviewStatus> {
    match value {
        "not_required" => Ok(AgentReviewStatus::NotRequired),
        "pending" => Ok(AgentReviewStatus::Pending),
        "accepted" => Ok(AgentReviewStatus::Accepted),
        "corrected" => Ok(AgentReviewStatus::Corrected),
        "retry" => Ok(AgentReviewStatus::Retry),
        "escalated" => Ok(AgentReviewStatus::Escalated),
        "rejected" => Ok(AgentReviewStatus::Rejected),
        _ => Err(SupervisorError::CorruptData(
            "invalid review status".to_string(),
        )),
    }
}

fn parse_cancel_cause(value: Option<String>) -> SupervisorResult<Option<CancellationCause>> {
    match value.as_deref() {
        None => Ok(None),
        Some("user_stop") => Ok(Some(CancellationCause::UserStop)),
        Some("reassign") => Ok(Some(CancellationCause::Reassign)),
        Some("objective_replaced") => Ok(Some(CancellationCause::ObjectiveReplaced)),
        Some("parent_cancelled") => Ok(Some(CancellationCause::ParentCancelled)),
        Some("timeout") => Ok(Some(CancellationCause::Timeout)),
        Some("shutdown") => Ok(Some(CancellationCause::Shutdown)),
        Some(_) => Err(SupervisorError::CorruptData(
            "invalid cancellation cause".to_string(),
        )),
    }
}

fn cancellation_cause_to_db(cause: Option<CancellationCause>) -> Option<&'static str> {
    cause.map(|cause| match cause {
        CancellationCause::UserStop => "user_stop",
        CancellationCause::Reassign => "reassign",
        CancellationCause::ObjectiveReplaced => "objective_replaced",
        CancellationCause::ParentCancelled => "parent_cancelled",
        CancellationCause::Timeout => "timeout",
        CancellationCause::Shutdown => "shutdown",
    })
}

fn parse_route_source(value: &str) -> SupervisorResult<RouteSource> {
    match value {
        "chat" => Ok(RouteSource::Chat),
        "agent_override" => Ok(RouteSource::AgentOverride),
        "reassignment" => Ok(RouteSource::Reassignment),
        _ => Err(SupervisorError::CorruptData(
            "invalid route source".to_string(),
        )),
    }
}
