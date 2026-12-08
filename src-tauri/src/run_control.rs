use crate::process_manager::ProcessCancellation;
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use tokio::sync::{watch, Notify};

pub const MAX_ID_BYTES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidId {
    pub kind: &'static str,
    pub reason: &'static str,
}

impl Display for InvalidId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid {}: {}", self.kind, self.reason)
    }
}

impl std::error::Error for InvalidId {}

fn validate_id(kind: &'static str, prefix: &'static str, value: &str) -> Result<(), InvalidId> {
    if value.is_empty() || value.len() > MAX_ID_BYTES {
        return Err(InvalidId {
            kind,
            reason: "must contain 1..=128 ASCII bytes",
        });
    }
    if value.len() <= prefix.len() || !value.starts_with(prefix) {
        return Err(InvalidId {
            kind,
            reason: "missing the type prefix",
        });
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(InvalidId {
            kind,
            reason: "contains a character outside [A-Za-z0-9_-]",
        });
    }
    Ok(())
}

fn generate_id(kind: &'static str, prefix: &'static str) -> Result<String, InvalidId> {
    let mut bytes = [0_u8; 24];
    getrandom::fill(&mut bytes).map_err(|_| InvalidId {
        kind,
        reason: "host randomness is unavailable",
    })?;
    let mut value = String::with_capacity(prefix.len() + bytes.len() * 2);
    value.push_str(prefix);
    for byte in bytes {
        value.push_str(&format!("{byte:02x}"));
    }
    Ok(value)
}

macro_rules! define_id {
    ($name:ident, $kind:literal, $prefix:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: &str) -> Result<Self, InvalidId> {
                validate_id($kind, $prefix, value)?;
                Ok(Self(value.to_owned()))
            }

            pub fn generate() -> Result<Self, InvalidId> {
                Self::new(&generate_id($kind, $prefix)?)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::new(&value).map_err(D::Error::custom)
            }
        }
    };
}

define_id!(WorkspaceId, "workspace id", "ws_");
define_id!(RootRunId, "root run id", "root_");
define_id!(AgentRunId, "agent run id", "agent_");
define_id!(AssignmentId, "assignment id", "assign_");
define_id!(CommandId, "command id", "cmd_");
define_id!(ReviewId, "review id", "review_");
define_id!(WorkerSessionId, "worker session id", "worker_");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationCause {
    UserStop,
    Reassign,
    ObjectiveReplaced,
    ParentCancelled,
    Timeout,
    Shutdown,
}

pub type CancelCause = CancellationCause;

#[derive(Clone)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

struct CancellationInner {
    cause: Mutex<Option<CancellationCause>>,
    notify: Notify,
}

impl std::fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CancellationToken")
            .field("cause", &self.cause())
            .finish()
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancellationInner {
                cause: Mutex::new(None),
                notify: Notify::new(),
            }),
        }
    }

    fn cancel(&self, cause: CancellationCause) -> bool {
        let changed = {
            let mut stored = self
                .inner
                .cause
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if stored.is_none() {
                *stored = Some(cause);
                true
            } else {
                false
            }
        };
        if changed {
            self.inner.notify.notify_waiters();
        }
        changed
    }

    pub fn cause(&self) -> Option<CancellationCause> {
        self.inner
            .cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .to_owned()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cause().is_some()
    }

    pub async fn cancelled(&self) -> CancellationCause {
        loop {
            if let Some(cause) = self.cause() {
                return cause;
            }
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(cause) = self.cause() {
                return cause;
            }
            notified.await;
        }
    }
}

impl Serialize for CancellationToken {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.cause().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CancellationToken {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let cause = Option::<CancellationCause>::deserialize(deserializer)?;
        let token = Self::new();
        if let Some(cause) = cause {
            token.cancel(cause);
        }
        Ok(token)
    }
}

impl ProcessCancellation for CancellationToken {
    fn is_cancelled(&self) -> bool {
        CancellationToken::is_cancelled(self)
    }

    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = CancellationToken::cancelled(self).await;
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSource {
    Chat,
    AgentOverride,
    Reassignment,
}

impl RouteSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::AgentOverride => "agent_override",
            Self::Reassignment => "reassignment",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteSnapshot {
    pub connection_id: String,
    pub provider: String,
    pub model: String,
    pub route_source: RouteSource,
}

impl RouteSnapshot {
    pub fn validate(&self) -> Result<(), &'static str> {
        for value in [&self.connection_id, &self.provider, &self.model] {
            if value.is_empty()
                || value.len() > MAX_ID_BYTES
                || !value.is_ascii()
                || value.chars().any(char::is_control)
                || value.chars().any(char::is_whitespace)
            {
                return Err("route fields must contain 1..=128 bytes and no NUL");
            }
            let normalized = value.to_ascii_lowercase();
            if normalized.contains("api_key")
                || normalized.contains("oauth")
                || normalized.contains("authorization")
                || normalized.starts_with("sk-")
                || normalized.contains("bearer ")
            {
                return Err("route snapshots cannot contain credential material");
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct CompletionLatch {
    inner: Arc<LatchInner>,
}

struct LatchInner {
    completed: std::sync::atomic::AtomicBool,
    notify: Notify,
}

impl std::fmt::Debug for CompletionLatch {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CompletionLatch")
            .field("completed", &self.is_completed())
            .finish()
    }
}

impl Default for CompletionLatch {
    fn default() -> Self {
        Self::new()
    }
}

impl CompletionLatch {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(LatchInner {
                completed: std::sync::atomic::AtomicBool::new(false),
                notify: Notify::new(),
            }),
        }
    }

    pub fn complete(&self) -> bool {
        let changed = self
            .inner
            .completed
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok();
        if changed {
            self.inner.notify.notify_waiters();
        }
        changed
    }

    pub fn is_completed(&self) -> bool {
        self.inner
            .completed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn wait(&self) {
        loop {
            if self.is_completed() {
                return;
            }
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_completed() {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    DuplicateAgent(AgentRunId),
    MissingParent(AgentRunId),
}

impl Display for RegistryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateAgent(id) => write!(formatter, "agent run already registered: {id}"),
            Self::MissingParent(id) => {
                write!(formatter, "agent run parent is not registered: {id}")
            }
        }
    }
}

impl std::error::Error for RegistryError {}

#[derive(Clone)]
pub struct AgentRunControl {
    agent_run_id: AgentRunId,
    parent_agent_run_id: Option<AgentRunId>,
    assignment_id: AssignmentId,
    attempt: i64,
    route_snapshot: RouteSnapshot,
    cancellation: CancellationToken,
    process_exited: CompletionLatch,
    joins_completed: CompletionLatch,
    cleanup_done: CompletionLatch,
    terminal_completion: CompletionLatch,
}

impl std::fmt::Debug for AgentRunControl {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentRunControl")
            .field("agent_run_id", &self.agent_run_id)
            .field("parent_agent_run_id", &self.parent_agent_run_id)
            .field("assignment_id", &self.assignment_id)
            .field("attempt", &self.attempt)
            .field("route_snapshot", &self.route_snapshot)
            .field("cancellation", &self.cancellation)
            .field("cleanup_done", &self.cleanup_done.is_completed())
            .field(
                "terminal_completion",
                &self.terminal_completion.is_completed(),
            )
            .finish()
    }
}

impl AgentRunControl {
    pub fn new(
        agent_run_id: AgentRunId,
        parent_agent_run_id: Option<AgentRunId>,
        assignment_id: AssignmentId,
        attempt: i64,
        route_snapshot: RouteSnapshot,
    ) -> Result<Self, &'static str> {
        if !(1..=1_000).contains(&attempt) {
            return Err("attempt must be in 1..=1000");
        }
        route_snapshot.validate()?;
        Ok(Self {
            agent_run_id,
            parent_agent_run_id,
            assignment_id,
            attempt,
            route_snapshot,
            cancellation: CancellationToken::new(),
            process_exited: CompletionLatch::new(),
            joins_completed: CompletionLatch::new(),
            cleanup_done: CompletionLatch::new(),
            terminal_completion: CompletionLatch::new(),
        })
    }

    pub fn agent_run_id(&self) -> &AgentRunId {
        &self.agent_run_id
    }

    pub fn parent_agent_run_id(&self) -> Option<&AgentRunId> {
        self.parent_agent_run_id.as_ref()
    }

    pub fn assignment_id(&self) -> &AssignmentId {
        &self.assignment_id
    }

    pub fn attempt(&self) -> i64 {
        self.attempt
    }

    pub fn route_snapshot(&self) -> &RouteSnapshot {
        &self.route_snapshot
    }

    pub fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub fn mark_cleanup_done(&self) -> bool {
        self.cleanup_done.complete()
    }

    pub fn mark_process_exited(&self) -> bool {
        self.process_exited.complete()
    }

    pub fn mark_joins_completed(&self) -> bool {
        self.joins_completed.complete()
    }

    pub fn cleanup_done(&self) -> bool {
        self.cleanup_done.is_completed()
    }

    pub async fn wait_cleanup_done(&self) {
        self.cleanup_done.wait().await;
    }

    pub async fn wait_process_exited(&self) {
        self.process_exited.wait().await;
    }

    pub async fn wait_joins_completed(&self) {
        self.joins_completed.wait().await;
    }

    pub fn mark_terminal_completion(&self) -> bool {
        self.terminal_completion.complete()
    }

    pub fn terminal_completed(&self) -> bool {
        self.terminal_completion.is_completed()
    }

    pub async fn wait_terminal_completion(&self) {
        self.terminal_completion.wait().await;
    }
}

#[derive(Clone, Copy)]
struct CancellationMark {
    sequence: u64,
    cause: CancellationCause,
}

struct RootTreeState {
    next_sequence: u64,
    root_mark: Option<CancellationMark>,
    agent_marks: std::collections::HashMap<AgentRunId, CancellationMark>,
    agents: std::collections::HashMap<AgentRunId, Arc<AgentRunControl>>,
    cleanup_nonces: std::collections::HashMap<AgentRunId, [u8; 32]>,
    consumed_cleanup_nonces: std::collections::HashSet<AgentRunId>,
}

pub struct RootControl {
    root_run_id: RootRunId,
    root_cancellation: CancellationToken,
    inbox_generation: watch::Sender<u64>,
    tree: Mutex<RootTreeState>,
}

impl std::fmt::Debug for RootControl {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let agent_count = self
            .tree
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .agents
            .len();
        formatter
            .debug_struct("RootControl")
            .field("root_run_id", &self.root_run_id)
            .field("agent_count", &agent_count)
            .field("root_cause", &self.root_cancellation.cause())
            .finish()
    }
}

impl RootControl {
    pub fn new(root_run_id: RootRunId) -> Self {
        let (inbox_generation, _) = watch::channel(0_u64);
        Self {
            root_run_id,
            root_cancellation: CancellationToken::new(),
            inbox_generation,
            tree: Mutex::new(RootTreeState {
                next_sequence: 1,
                root_mark: None,
                agent_marks: std::collections::HashMap::new(),
                agents: std::collections::HashMap::new(),
                cleanup_nonces: std::collections::HashMap::new(),
                consumed_cleanup_nonces: std::collections::HashSet::new(),
            }),
        }
    }

    pub fn root_run_id(&self) -> &RootRunId {
        &self.root_run_id
    }

    pub fn root_cancellation(&self) -> CancellationToken {
        self.root_cancellation.clone()
    }

    pub fn subscribe_inbox(&self) -> watch::Receiver<u64> {
        self.inbox_generation.subscribe()
    }

    pub fn notify_inbox(&self) -> u64 {
        let mut generation = *self.inbox_generation.borrow();
        generation = generation.saturating_add(1);
        self.inbox_generation.send_replace(generation);
        generation
    }

    pub fn register_agent(
        &self,
        control: AgentRunControl,
    ) -> Result<Arc<AgentRunControl>, RegistryError> {
        let control = Arc::new(control);
        {
            let mut tree = self
                .tree
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if tree.agents.contains_key(control.agent_run_id()) {
                return Err(RegistryError::DuplicateAgent(
                    control.agent_run_id().clone(),
                ));
            }
            if let Some(parent) = control.parent_agent_run_id() {
                if !tree.agents.contains_key(parent) {
                    return Err(RegistryError::MissingParent(parent.clone()));
                }
            }
            // The tree lock is also the linearization point for registration.  If a
            // cancellation mark already exists, install that exact cause while holding the
            // same critical section that chose it; a late registration can therefore never
            // observe a mark and receive a later cause from an unrelated cancellation.
            let cancel_cause = self.effective_mark_locked(
                &tree,
                control.agent_run_id(),
                control.parent_agent_run_id(),
            );
            tree.agents
                .insert(control.agent_run_id().clone(), Arc::clone(&control));
            if let Some(mark) = cancel_cause {
                control.cancellation.cancel(mark.cause);
            }
        }
        Ok(control)
    }

    pub fn agent(&self, agent_run_id: &AgentRunId) -> Option<Arc<AgentRunControl>> {
        self.tree
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .agents
            .get(agent_run_id)
            .cloned()
    }

    pub fn agent_ids(&self) -> Vec<AgentRunId> {
        self.tree
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .agents
            .keys()
            .cloned()
            .collect()
    }

    fn next_mark(tree: &mut RootTreeState, cause: CancellationCause) -> CancellationMark {
        let sequence = tree.next_sequence;
        tree.next_sequence = tree.next_sequence.saturating_add(1);
        CancellationMark { sequence, cause }
    }

    fn effective_mark_locked(
        &self,
        tree: &RootTreeState,
        agent_run_id: &AgentRunId,
        parent_agent_run_id: Option<&AgentRunId>,
    ) -> Option<CancellationMark> {
        let mut candidates = Vec::new();
        if let Some(mark) = tree.root_mark {
            candidates.push(mark);
        }
        if let Some(mark) = tree.agent_marks.get(agent_run_id).copied() {
            candidates.push(mark);
        }
        let mut ancestor = parent_agent_run_id.cloned();
        while let Some(ancestor_id) = ancestor {
            if let Some(mark) = tree.agent_marks.get(&ancestor_id).copied() {
                candidates.push(CancellationMark {
                    sequence: mark.sequence,
                    cause: CancellationCause::ParentCancelled,
                });
            }
            ancestor = tree
                .agents
                .get(&ancestor_id)
                .and_then(|control| control.parent_agent_run_id().cloned());
        }
        candidates.into_iter().min_by_key(|mark| mark.sequence)
    }

    pub fn cancel_root(&self, cause: CancellationCause) -> usize {
        let changed = {
            let mut tree = self
                .tree
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Select the winning mark and deliver the very same cause before releasing the
            // mutex.  `CancellationToken::cancel` is synchronous and never awaits, so this
            // does not create a lock/await cycle.
            let mark = if let Some(mark) = tree.root_mark {
                mark
            } else {
                let mark = Self::next_mark(&mut tree, cause);
                tree.root_mark = Some(mark);
                mark
            };
            let mut changed = usize::from(self.root_cancellation.cancel(mark.cause));
            for control in tree.agents.values() {
                changed += usize::from(control.cancellation().cancel(mark.cause));
            }
            changed
        };
        changed
    }

    fn mark_agent_locked(
        tree: &mut RootTreeState,
        agent_run_id: &AgentRunId,
        cause: CancellationCause,
    ) -> CancellationMark {
        if let Some(mark) = tree.agent_marks.get(agent_run_id).copied() {
            mark
        } else {
            let mark = Self::next_mark(tree, cause);
            tree.agent_marks.insert(agent_run_id.clone(), mark);
            mark
        }
    }

    pub fn cancel_agent(&self, agent_run_id: &AgentRunId, cause: CancellationCause) -> bool {
        let changed = {
            let mut tree = self
                .tree
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mark = Self::mark_agent_locked(&mut tree, agent_run_id, cause);
            tree.agents
                .get(agent_run_id)
                .map_or(false, |control| control.cancellation().cancel(mark.cause))
        };
        changed
    }

    pub fn cancel_subtree(&self, agent_run_id: &AgentRunId, cause: CancellationCause) -> usize {
        let changed = {
            let mut tree = self
                .tree
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mark = Self::mark_agent_locked(&mut tree, agent_run_id, cause);
            let mut descendants = vec![agent_run_id.clone()];
            let mut changed = true;
            while changed {
                changed = false;
                for (id, control) in &tree.agents {
                    if descendants.contains(control.parent_agent_run_id().unwrap_or(id))
                        && !descendants.contains(id)
                    {
                        descendants.push(id.clone());
                        changed = true;
                    }
                }
            }
            let mut changed = 0;
            for (index, id) in descendants.iter().enumerate() {
                let effective_mark = if index == 0 {
                    mark
                } else {
                    // Descendants inherit the parent mark's sequence but carry the typed
                    // parent-cancellation cause.  This is recorded while the tree is locked,
                    // so a later root cancellation cannot overwrite it.
                    let inherited = CancellationMark {
                        sequence: mark.sequence,
                        cause: CancellationCause::ParentCancelled,
                    };
                    tree.agent_marks.entry(id.clone()).or_insert(inherited);
                    inherited
                };
                if let Some(control) = tree.agents.get(id) {
                    changed += usize::from(control.cancellation().cancel(effective_mark.cause));
                }
            }
            changed
        };
        changed
    }

    /// Issue an opaque cleanup receipt after the registered control has observed both cleanup
    /// and terminal completion.  This is crate-private on purpose: IPC callers cannot fabricate
    /// a receipt; ProcessManager integration must obtain one from the owning RootControl.
    pub(crate) fn issue_cleanup_confirmation(
        &self,
        agent_run_id: &AgentRunId,
        worker_session_id: &WorkerSessionId,
        state_revision: i64,
        control_revision: i64,
        status: ProcessCleanupStatus,
        lifetime: ProcessCleanupLifetime,
    ) -> Result<CleanupConfirmation, CleanupReceiptError> {
        if state_revision < 0 || control_revision < 0 {
            return Err(CleanupReceiptError::InvalidRevision);
        }
        if status != ProcessCleanupStatus::Confirmed || lifetime != ProcessCleanupLifetime::Strong {
            return Err(CleanupReceiptError::NotStronglyConfirmed);
        }
        let mut tree = self
            .tree
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let control = tree
            .agents
            .get(agent_run_id)
            .ok_or_else(|| CleanupReceiptError::UnknownAgent(agent_run_id.clone()))?;
        if !control.process_exited.is_completed()
            || !control.joins_completed.is_completed()
            || !control.cleanup_done()
        {
            return Err(CleanupReceiptError::LatchNotObserved);
        }
        if tree.cleanup_nonces.contains_key(agent_run_id)
            || tree.consumed_cleanup_nonces.contains(agent_run_id)
        {
            return Err(CleanupReceiptError::AlreadyIssued);
        }
        let mut nonce = [0_u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| CleanupReceiptError::RandomnessUnavailable)?;
        tree.cleanup_nonces.insert(agent_run_id.clone(), nonce);
        Ok(CleanupConfirmation {
            agent_run_id: agent_run_id.clone(),
            root_run_id: self.root_run_id.clone(),
            worker_session_id: worker_session_id.clone(),
            state_revision,
            control_revision,
            status,
            lifetime,
            nonce,
        })
    }

    pub(crate) fn consume_cleanup_confirmation(
        &self,
        receipt: CleanupConfirmation,
        expected_agent_run_id: &AgentRunId,
        expected_worker_session_id: &WorkerSessionId,
        expected_state_revision: i64,
        expected_control_revision: i64,
    ) -> Result<VerifiedCleanup, CleanupReceiptError> {
        if receipt.agent_run_id() != expected_agent_run_id
            || receipt.root_run_id() != &self.root_run_id
            || receipt.worker_session_id() != expected_worker_session_id
            || receipt.state_revision() != expected_state_revision
            || receipt.control_revision() != expected_control_revision
        {
            return Err(CleanupReceiptError::MismatchedBinding);
        }
        if receipt.status() != ProcessCleanupStatus::Confirmed
            || receipt.lifetime() != ProcessCleanupLifetime::Strong
        {
            return Err(CleanupReceiptError::NotStronglyConfirmed);
        }
        let mut tree = self
            .tree
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match tree.cleanup_nonces.get(expected_agent_run_id).copied() {
            Some(nonce) if nonce == *receipt.nonce() => {
                tree.cleanup_nonces.remove(expected_agent_run_id);
                tree.consumed_cleanup_nonces
                    .insert(expected_agent_run_id.clone());
                Ok(VerifiedCleanup {
                    agent_run_id: receipt.agent_run_id,
                    root_run_id: receipt.root_run_id,
                    worker_session_id: receipt.worker_session_id,
                    state_revision: receipt.state_revision,
                    control_revision: receipt.control_revision,
                    status: receipt.status,
                    lifetime: receipt.lifetime,
                    proof_hash: nonce,
                })
            }
            _ => Err(CleanupReceiptError::UnknownOrReplayed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessCleanupStatus {
    Confirmed,
    NotApplicable,
    BestEffortNoObservedProcesses,
    Unconfirmed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessCleanupLifetime {
    Strong,
    Weak,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CleanupConfirmation {
    agent_run_id: AgentRunId,
    root_run_id: RootRunId,
    worker_session_id: WorkerSessionId,
    state_revision: i64,
    control_revision: i64,
    status: ProcessCleanupStatus,
    lifetime: ProcessCleanupLifetime,
    nonce: [u8; 32],
}

/// A consumed, one-shot cleanup capability. It is intentionally neither Clone nor
/// deserializable; only RootControl can construct it after checking the owning latches and
/// consuming the corresponding nonce.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedCleanup {
    agent_run_id: AgentRunId,
    root_run_id: RootRunId,
    worker_session_id: WorkerSessionId,
    state_revision: i64,
    control_revision: i64,
    status: ProcessCleanupStatus,
    lifetime: ProcessCleanupLifetime,
    proof_hash: [u8; 32],
}

impl VerifiedCleanup {
    pub fn agent_run_id(&self) -> &AgentRunId {
        &self.agent_run_id
    }

    pub fn root_run_id(&self) -> &RootRunId {
        &self.root_run_id
    }

    pub fn worker_session_id(&self) -> &WorkerSessionId {
        &self.worker_session_id
    }

    pub fn state_revision(&self) -> i64 {
        self.state_revision
    }

    pub fn control_revision(&self) -> i64 {
        self.control_revision
    }

    pub fn status(&self) -> ProcessCleanupStatus {
        self.status
    }

    pub fn lifetime(&self) -> ProcessCleanupLifetime {
        self.lifetime
    }

    pub(crate) fn proof_hash(&self) -> &[u8; 32] {
        &self.proof_hash
    }

    pub(crate) fn enables_reassignment(&self, expected_agent_run_id: &AgentRunId) -> bool {
        self.agent_run_id == *expected_agent_run_id
            && self.status == ProcessCleanupStatus::Confirmed
            && self.lifetime == ProcessCleanupLifetime::Strong
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        agent_run_id: AgentRunId,
        root_run_id: RootRunId,
        worker_session_id: WorkerSessionId,
        state_revision: i64,
        control_revision: i64,
        status: ProcessCleanupStatus,
        lifetime: ProcessCleanupLifetime,
    ) -> Self {
        Self {
            agent_run_id,
            root_run_id,
            worker_session_id,
            state_revision,
            control_revision,
            status,
            lifetime,
            proof_hash: [0; 32],
        }
    }
}

impl CleanupConfirmation {
    pub fn agent_run_id(&self) -> &AgentRunId {
        &self.agent_run_id
    }

    pub fn root_run_id(&self) -> &RootRunId {
        &self.root_run_id
    }

    pub fn worker_session_id(&self) -> &WorkerSessionId {
        &self.worker_session_id
    }

    pub fn state_revision(&self) -> i64 {
        self.state_revision
    }

    pub fn control_revision(&self) -> i64 {
        self.control_revision
    }

    pub fn status(&self) -> ProcessCleanupStatus {
        self.status
    }

    pub fn lifetime(&self) -> ProcessCleanupLifetime {
        self.lifetime
    }

    pub(crate) fn nonce(&self) -> &[u8; 32] {
        &self.nonce
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        agent_run_id: AgentRunId,
        root_run_id: RootRunId,
        worker_session_id: WorkerSessionId,
        state_revision: i64,
        control_revision: i64,
        status: ProcessCleanupStatus,
        lifetime: ProcessCleanupLifetime,
    ) -> Self {
        Self {
            agent_run_id,
            root_run_id,
            worker_session_id,
            state_revision,
            control_revision,
            status,
            lifetime,
            nonce: [0; 32],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanupReceiptError {
    InvalidRevision,
    UnknownAgent(AgentRunId),
    LatchNotObserved,
    AlreadyIssued,
    NotStronglyConfirmed,
    RandomnessUnavailable,
    MismatchedBinding,
    UnknownOrReplayed,
}

impl Display for CleanupReceiptError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRevision => formatter.write_str("cleanup revisions must be non-negative"),
            Self::UnknownAgent(id) => write!(formatter, "agent is not registered: {id}"),
            Self::LatchNotObserved => {
                formatter.write_str("cleanup and terminal latches were not observed")
            }
            Self::AlreadyIssued => {
                formatter.write_str("cleanup proof was already issued for this agent lifecycle")
            }
            Self::NotStronglyConfirmed => formatter.write_str("cleanup is not Strong+Confirmed"),
            Self::RandomnessUnavailable => formatter.write_str("host randomness is unavailable"),
            Self::MismatchedBinding => {
                formatter.write_str("cleanup receipt binding does not match")
            }
            Self::UnknownOrReplayed => {
                formatter.write_str("cleanup receipt is unknown or already consumed")
            }
        }
    }
}

impl std::error::Error for CleanupReceiptError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_require_their_own_prefix_and_reject_oid_like_values() {
        assert!(WorkspaceId::new("ws_valid-1").is_ok());
        assert!(WorkspaceId::new("root_valid-1").is_err());
        assert!(RootRunId::new("0123456789abcdef0123456789abcdef").is_err());
        assert!(AgentRunId::new(&format!("agent_{}", "a".repeat(123))).is_err());
    }

    #[tokio::test]
    async fn cancellation_before_wait_preserves_the_first_cause() {
        let token = CancellationToken::new();
        assert!(token.cancel(CancellationCause::Timeout));
        assert!(!token.cancel(CancellationCause::Shutdown));
        assert_eq!(token.cause(), Some(CancellationCause::Timeout));
        assert_eq!(token.cancelled().await, CancellationCause::Timeout);
        let encoded = serde_json::to_string(&token).expect("token serializes");
        let restored: CancellationToken = serde_json::from_str(&encoded).expect("token restores");
        assert_eq!(restored.cause(), Some(CancellationCause::Timeout));
        assert!(!restored.cancel(CancellationCause::Shutdown));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_cancellation_wakes_one_hundred_waiters() {
        let token = CancellationToken::new();
        let mut waiters = Vec::new();
        for _ in 0..100 {
            let token = token.clone();
            waiters.push(tokio::spawn(async move { token.cancelled().await }));
        }
        tokio::task::yield_now().await;
        assert!(token.cancel(CancellationCause::UserStop));
        for waiter in waiters {
            assert_eq!(
                waiter.await.expect("waiter task must finish"),
                CancellationCause::UserStop
            );
        }
    }

    #[tokio::test]
    async fn root_and_local_cancellation_keep_the_first_effective_cause() {
        let root_id = RootRunId::new("root_test").expect("valid root id");
        let root = RootControl::new(root_id);
        let parent_id = AgentRunId::new("agent_parent").expect("valid parent id");
        let child_id = AgentRunId::new("agent_child").expect("valid child id");
        let parent = AgentRunControl::new(
            parent_id.clone(),
            None,
            AssignmentId::new("assign_parent").expect("valid assignment"),
            1,
            RouteSnapshot {
                connection_id: "connection".into(),
                provider: "provider".into(),
                model: "model".into(),
                route_source: RouteSource::Chat,
            },
        )
        .expect("valid control");
        let parent = root.register_agent(parent).expect("parent registers");
        let child = AgentRunControl::new(
            child_id.clone(),
            Some(parent_id),
            AssignmentId::new("assign_child").expect("valid assignment"),
            1,
            parent.route_snapshot().clone(),
        )
        .expect("valid control");
        let child = root.register_agent(child).expect("child registers");

        assert!(child.cancellation().cancel(CancellationCause::Timeout));
        root.cancel_root(CancellationCause::Shutdown);
        assert_eq!(
            child.cancellation().cause(),
            Some(CancellationCause::Timeout)
        );
        assert_eq!(
            parent.cancellation().cause(),
            Some(CancellationCause::Shutdown)
        );

        let root_id = RootRunId::new("root_test_two").expect("valid root id");
        let root = RootControl::new(root_id);
        let agent_id = AgentRunId::new("agent_only").expect("valid agent id");
        let control = AgentRunControl::new(
            agent_id.clone(),
            None,
            AssignmentId::new("assign_only").expect("valid assignment"),
            1,
            RouteSnapshot {
                connection_id: "connection".into(),
                provider: "provider".into(),
                model: "model".into(),
                route_source: RouteSource::Chat,
            },
        )
        .expect("valid control");
        let control = root.register_agent(control).expect("agent registers");
        root.cancel_root(CancellationCause::UserStop);
        control.cancellation().cancel(CancellationCause::Timeout);
        assert_eq!(
            control.cancellation().cause(),
            Some(CancellationCause::UserStop)
        );
    }

    #[tokio::test]
    async fn subtree_does_not_cancel_siblings_and_latches_are_not_lost() {
        let root = RootControl::new(RootRunId::new("root_tree").expect("valid root"));
        let parent_id = AgentRunId::new("agent_parent2").expect("valid parent");
        let child_id = AgentRunId::new("agent_child2").expect("valid child");
        let sibling_id = AgentRunId::new("agent_sibling").expect("valid sibling");
        let route = RouteSnapshot {
            connection_id: "connection".into(),
            provider: "provider".into(),
            model: "model".into(),
            route_source: RouteSource::Chat,
        };
        root.register_agent(
            AgentRunControl::new(
                parent_id.clone(),
                None,
                AssignmentId::new("assign_parent2").expect("valid assignment"),
                1,
                route.clone(),
            )
            .expect("valid control"),
        )
        .expect("parent registers");
        root.register_agent(
            AgentRunControl::new(
                child_id.clone(),
                Some(parent_id.clone()),
                AssignmentId::new("assign_child2").expect("valid assignment"),
                1,
                route.clone(),
            )
            .expect("valid control"),
        )
        .expect("child registers");
        let sibling = root
            .register_agent(
                AgentRunControl::new(
                    sibling_id,
                    None,
                    AssignmentId::new("assign_sibling").expect("valid assignment"),
                    1,
                    route,
                )
                .expect("valid control"),
            )
            .expect("sibling registers");
        let parent = root.agent(&parent_id).expect("parent exists");
        let child = root.agent(&child_id).expect("child exists");
        assert_eq!(
            root.cancel_subtree(&parent_id, CancellationCause::Reassign),
            2
        );
        assert_eq!(
            parent.cancellation().cause(),
            Some(CancellationCause::Reassign)
        );
        assert_eq!(
            child.cancellation().cause(),
            Some(CancellationCause::ParentCancelled)
        );
        assert_eq!(sibling.cancellation().cause(), None);

        assert!(parent.mark_cleanup_done());
        assert!(parent.cleanup_done());
        parent.mark_terminal_completion();
        assert!(parent.terminal_completed());
        parent.wait_cleanup_done().await;
        parent.wait_terminal_completion().await;

        let late_id = AgentRunId::new("agent_late").expect("valid late id");
        let late = root
            .register_agent(
                AgentRunControl::new(
                    late_id,
                    Some(parent_id),
                    AssignmentId::new("assign_late").expect("valid assignment"),
                    1,
                    child.route_snapshot().clone(),
                )
                .expect("valid control"),
            )
            .expect("late agent registers");
        assert_eq!(
            late.cancellation().cause(),
            Some(CancellationCause::ParentCancelled)
        );

        assert!(late.cancellation().is_cancelled());
    }

    #[test]
    fn cleanup_receipt_is_strongly_bound_and_single_use() {
        let root = RootControl::new(RootRunId::new("root_receipt").expect("valid root"));
        let agent_id = AgentRunId::new("agent_receipt").expect("valid agent");
        let worker_id = WorkerSessionId::new("worker_receipt").expect("valid worker");
        let control = AgentRunControl::new(
            agent_id.clone(),
            None,
            AssignmentId::new("assign_receipt").expect("valid assignment"),
            1,
            RouteSnapshot {
                connection_id: "connection".into(),
                provider: "provider".into(),
                model: "model".into(),
                route_source: RouteSource::Chat,
            },
        )
        .expect("valid control");
        let control = root.register_agent(control).expect("agent registers");
        assert_eq!(
            root.issue_cleanup_confirmation(
                &agent_id,
                &worker_id,
                2,
                3,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            ),
            Err(CleanupReceiptError::LatchNotObserved)
        );
        control.mark_process_exited();
        control.mark_joins_completed();
        control.mark_cleanup_done();
        let receipt = root
            .issue_cleanup_confirmation(
                &agent_id,
                &worker_id,
                2,
                3,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            )
            .expect("strong receipt");
        assert_eq!(receipt.agent_run_id(), &agent_id);
        assert_eq!(receipt.worker_session_id(), &worker_id);
        root.consume_cleanup_confirmation(receipt, &agent_id, &worker_id, 2, 3)
            .expect("receipt verifies");
        assert_eq!(
            root.issue_cleanup_confirmation(
                &agent_id,
                &worker_id,
                2,
                3,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            ),
            Err(CleanupReceiptError::AlreadyIssued)
        );
        assert_eq!(
            root.consume_cleanup_confirmation(
                CleanupConfirmation::for_test(
                    agent_id.clone(),
                    RootRunId::new("root_receipt").expect("valid root"),
                    worker_id.clone(),
                    2,
                    3,
                    ProcessCleanupStatus::Confirmed,
                    ProcessCleanupLifetime::Strong,
                ),
                &agent_id,
                &worker_id,
                2,
                3,
            ),
            Err(CleanupReceiptError::UnknownOrReplayed)
        );
    }

    #[test]
    fn cancelled_agent_can_issue_the_same_strong_cleanup_capability() {
        let root = RootControl::new(RootRunId::new("root_cancel_cleanup").expect("valid root"));
        let agent_id = AgentRunId::new("agent_cancel_cleanup").expect("valid agent");
        let worker_id = WorkerSessionId::new("worker_cancel_cleanup").expect("valid worker");
        let control = root
            .register_agent(
                AgentRunControl::new(
                    agent_id.clone(),
                    None,
                    AssignmentId::new("assign_cancel_cleanup").expect("valid assignment"),
                    1,
                    RouteSnapshot {
                        connection_id: "connection".into(),
                        provider: "provider".into(),
                        model: "model".into(),
                        route_source: RouteSource::Chat,
                    },
                )
                .expect("valid control"),
            )
            .expect("agent registers");
        root.cancel_agent(&agent_id, CancellationCause::Timeout);
        control.mark_process_exited();
        control.mark_joins_completed();
        control.mark_cleanup_done();
        let receipt = root
            .issue_cleanup_confirmation(
                &agent_id,
                &worker_id,
                1,
                4,
                ProcessCleanupStatus::Confirmed,
                ProcessCleanupLifetime::Strong,
            )
            .expect("cancel cleanup receipt");
        root.consume_cleanup_confirmation(receipt, &agent_id, &worker_id, 1, 4)
            .expect("cancel cleanup verifies");
    }
}
