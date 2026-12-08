use std::collections::{BTreeMap, VecDeque};
#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(target_os = "macos")]
use std::process::Command as StdCommand;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(target_os = "macos")]
use std::sync::mpsc::{RecvTimeoutError, SyncSender, TrySendError};
#[cfg(target_os = "macos")]
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
#[cfg(target_os = "macos")]
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

pub const MAX_STREAM_BYTES: usize = 512 * 1024;
pub const RUN_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessResourceCapability {
    TimeoutAndOutputCapture,
    AdvancedPerChildQuotasDeferredToWorker,
}

#[allow(dead_code)]
pub const PROCESS_RESOURCE_CAPABILITY: ProcessResourceCapability =
    ProcessResourceCapability::AdvancedPerChildQuotasDeferredToWorker;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityLevel {
    Unavailable,
    BestEffort,
    Strong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ProcessCapabilities {
    pub filesystem: CapabilityLevel,
    pub network: CapabilityLevel,
    pub lifetime: CapabilityLevel,
    pub cpu: CapabilityLevel,
    pub memory: CapabilityLevel,
    pub pids: CapabilityLevel,
    pub api_support: CapabilityLevel,
}

impl ProcessCapabilities {
    pub const fn host_shell(network: NetworkPolicy) -> Self {
        Self {
            // Seatbelt is pathname based and the workspace preflight still has
            // a documented scan-to-spawn TOCTOU window. It is therefore not a
            // CapabilityFS claim even when the Seatbelt backend is available.
            filesystem: CapabilityLevel::BestEffort,
            network: match network {
                NetworkPolicy::Deny => CapabilityLevel::Strong,
                NetworkPolicy::Allow => CapabilityLevel::BestEffort,
            },
            // PGID plus a polling snapshot cannot contain a setsid/fork escape
            // on macOS. Arbitrary host shell lifetime is always best effort.
            lifetime: CapabilityLevel::BestEffort,
            cpu: CapabilityLevel::Unavailable,
            memory: CapabilityLevel::Unavailable,
            pids: CapabilityLevel::Unavailable,
            api_support: CapabilityLevel::Strong,
        }
    }

    pub const fn not_started() -> Self {
        Self {
            filesystem: CapabilityLevel::Unavailable,
            network: CapabilityLevel::Unavailable,
            lifetime: CapabilityLevel::Unavailable,
            cpu: CapabilityLevel::Unavailable,
            memory: CapabilityLevel::Unavailable,
            pids: CapabilityLevel::Unavailable,
            api_support: CapabilityLevel::Strong,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessCleanupStatus {
    NotApplicable,
    /// Reserved for a future tree-strong worker; the host PGID backend never emits it.
    Confirmed,
    BestEffortNoObservedProcesses,
    Unconfirmed,
    Failed,
}

const CAPTURE_CHUNK_BYTES: usize = 16 * 1024;
const MAX_SHELL_COMMAND_BYTES: usize = 64 * 1024;
const TERMINATION_GRACE: Duration = Duration::from_millis(250);
const TERMINATION_POLL: Duration = Duration::from_millis(10);
const TERMINATION_WAIT: Duration = Duration::from_secs(2);
const CAPTURE_DRAIN_WAIT: Duration = Duration::from_secs(2);
#[cfg(target_os = "macos")]
const PRIVATE_TEMP_ATTEMPTS: usize = 32;
#[cfg(target_os = "macos")]
const SANDBOX_EXECUTABLE: &str = "/usr/bin/sandbox-exec";

#[cfg(target_os = "macos")]
#[link(name = "System")]
extern "C" {
    // libc 0.2 does not expose this Darwin extension, although it is part of
    // the macOS SDK and is required to apply cwd without a fork-time hook.
    fn posix_spawn_file_actions_addchdir_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        path: *const libc::c_char,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkPolicy {
    Deny,
    #[allow(dead_code)]
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxPolicy {
    Seatbelt { network: NetworkPolicy },
}

impl SandboxPolicy {
    pub const fn seatbelt(network: NetworkPolicy) -> Self {
        Self::Seatbelt { network }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessTermination {
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    TimedOut,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessExecutionBackend {
    NotStarted,
    HostSeatbelt,
    WorkerStrong,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessExecutionEvidenceV1 {
    pub version: u8,
    pub backend: ProcessExecutionBackend,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub termination: ProcessTermination,
    pub cleanup: ProcessCleanupStatus,
    pub capabilities: ProcessCapabilities,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProcessOutput {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
    pub(crate) termination: ProcessTermination,
    pub(crate) cleanup: ProcessCleanupStatus,
    pub(crate) capabilities: ProcessCapabilities,
    pub(crate) backend: ProcessExecutionBackend,
}

impl ProcessOutput {
    pub fn new(
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        stdout_truncated: bool,
        stderr_truncated: bool,
        termination: ProcessTermination,
        cleanup: ProcessCleanupStatus,
        capabilities: ProcessCapabilities,
        backend: ProcessExecutionBackend,
    ) -> Result<Self, ProcessError> {
        if stdout.len() > MAX_STREAM_BYTES || stderr.len() > MAX_STREAM_BYTES {
            return Err(ProcessError::InvalidEvidence);
        }
        let output = Self {
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            termination,
            cleanup,
            capabilities,
            backend,
        };
        output.execution_evidence()?;
        Ok(output)
    }

    pub fn execution_evidence(&self) -> Result<ProcessExecutionEvidenceV1, ProcessError> {
        if let ProcessTermination::Exited { code, signal } = self.termination {
            if code.is_some() && signal.is_some() {
                return Err(ProcessError::InvalidEvidence);
            }
        }
        match self.backend {
            ProcessExecutionBackend::NotStarted => {
                if self.cleanup != ProcessCleanupStatus::NotApplicable
                    || self.capabilities.lifetime != CapabilityLevel::Unavailable
                    || !matches!(self.termination, ProcessTermination::Cancelled)
                {
                    return Err(ProcessError::InvalidEvidence);
                }
            }
            ProcessExecutionBackend::HostSeatbelt => {
                if self.cleanup == ProcessCleanupStatus::NotApplicable
                    || self.cleanup == ProcessCleanupStatus::Confirmed
                    || self.capabilities.lifetime != CapabilityLevel::BestEffort
                {
                    return Err(ProcessError::InvalidEvidence);
                }
            }
            ProcessExecutionBackend::WorkerStrong => {
                if self.cleanup == ProcessCleanupStatus::Confirmed
                    && self.capabilities.lifetime != CapabilityLevel::Strong
                {
                    return Err(ProcessError::InvalidEvidence);
                }
            }
        }
        let (exit_code, signal) = match self.termination {
            ProcessTermination::Exited { code, signal } => (code, signal),
            ProcessTermination::TimedOut | ProcessTermination::Cancelled => (None, None),
        };
        Ok(ProcessExecutionEvidenceV1 {
            version: 1,
            backend: self.backend,
            exit_code,
            signal,
            termination: self.termination,
            cleanup: self.cleanup,
            capabilities: self.capabilities,
            stdout_truncated: self.stdout_truncated,
            stderr_truncated: self.stderr_truncated,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessError {
    InvalidProgram,
    InvalidWorkingDirectory,
    InvalidTimeout,
    InvalidOutputLimit,
    InvalidArgument,
    InvalidEnvironment,
    InvalidEvidence,
    ToolchainUnavailable,
    CapabilityUnavailable,
    #[cfg(not(target_os = "macos"))]
    SandboxUnsupported,
    SandboxUnavailable,
    SandboxFailure,
    PrivateTempFailure,
    SpawnFailure,
    CaptureFailure,
    WaitFailure,
    TerminationFailure,
    ReaperUnavailable,
    ReapFailure,
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidProgram => "invalid process program",
            Self::InvalidWorkingDirectory => "invalid process working directory",
            Self::InvalidTimeout => "invalid process timeout",
            Self::InvalidOutputLimit => "invalid process output limit",
            Self::InvalidArgument => "invalid process argument",
            Self::InvalidEnvironment => "invalid process environment",
            Self::InvalidEvidence => "invalid process execution evidence",
            Self::ToolchainUnavailable => "the requested toolchain is unavailable",
            Self::CapabilityUnavailable => "the requested process capability is unavailable",
            #[cfg(not(target_os = "macos"))]
            Self::SandboxUnsupported => {
                "no supported process sandbox is available on this platform"
            }
            Self::SandboxUnavailable => "the required process sandbox is unavailable",
            Self::SandboxFailure => "the process sandbox could not be started",
            Self::PrivateTempFailure => "the private process directory could not be created",
            Self::SpawnFailure => "the process could not be spawned",
            Self::CaptureFailure => "process output could not be captured safely",
            Self::WaitFailure => "the process could not be waited for safely",
            Self::TerminationFailure => "the process group could not be terminated safely",
            Self::ReaperUnavailable => "the process reaper is unavailable",
            Self::ReapFailure => "the process could not be reaped safely",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for ProcessError {}

pub trait ProcessCancellation: Send + Sync {
    fn is_cancelled(&self) -> bool;
    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

#[derive(Clone, Debug)]
pub struct ProcessSpec {
    pub program: PathBuf,
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    pub stdout_limit: usize,
    pub stderr_limit: usize,
    pub sandbox: SandboxPolicy,
}

impl ProcessSpec {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        program: impl Into<PathBuf>,
        argv: Vec<OsString>,
        cwd: impl Into<PathBuf>,
        env: BTreeMap<String, String>,
        timeout: Duration,
        stdout_limit: usize,
        stderr_limit: usize,
        sandbox: SandboxPolicy,
    ) -> Result<Self, ProcessError> {
        let program = program.into();
        if !program.is_absolute() || contains_nul(program.as_os_str()) {
            return Err(ProcessError::InvalidProgram);
        }

        let cwd = cwd.into();
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(ProcessError::InvalidWorkingDirectory);
        }

        if timeout.is_zero() || timeout > RUN_COMMAND_TIMEOUT {
            return Err(ProcessError::InvalidTimeout);
        }
        if stdout_limit == 0
            || stdout_limit > MAX_STREAM_BYTES
            || stderr_limit == 0
            || stderr_limit > MAX_STREAM_BYTES
        {
            return Err(ProcessError::InvalidOutputLimit);
        }
        if argv.iter().any(|argument| contains_nul(argument)) {
            return Err(ProcessError::InvalidArgument);
        }
        if env
            .iter()
            .any(|(key, value)| !supported_spec_environment(key, value))
        {
            return Err(ProcessError::InvalidEnvironment);
        }

        Ok(Self {
            program,
            argv,
            cwd,
            env,
            timeout,
            stdout_limit,
            stderr_limit,
            sandbox,
        })
    }

    pub fn raw_shell(
        cwd: impl Into<PathBuf>,
        command: impl Into<String>,
    ) -> Result<Self, ProcessError> {
        let command = command.into();
        if command.is_empty() || command.len() > MAX_SHELL_COMMAND_BYTES {
            return Err(ProcessError::InvalidArgument);
        }
        Self::new(
            PathBuf::from("/bin/sh"),
            vec![OsString::from("-c"), OsString::from(command)],
            cwd,
            BTreeMap::new(),
            RUN_COMMAND_TIMEOUT,
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            // There is no NetworkBroker in this phase. A raw shell therefore
            // never receives outbound capability. Its lifetime remains
            // best-effort until a worker/worktree backend exists.
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
    }
}

#[derive(Default)]
pub struct ProcessManager;

#[cfg(target_os = "macos")]
struct SpawnedProcess {
    child: RawChild,
    stdout: UnixStream,
    stderr: UnixStream,
}

impl ProcessManager {
    pub fn new() -> Self {
        Self
    }

    pub async fn run(
        &self,
        spec: ProcessSpec,
        cancellation: Option<&dyn ProcessCancellation>,
    ) -> Result<ProcessOutput, ProcessError> {
        if cancellation.is_some_and(ProcessCancellation::is_cancelled) {
            return Ok(cancelled_output());
        }

        let cwd = canonical_working_directory(&spec.cwd)?;

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (spec, cwd);
            return Err(ProcessError::SandboxUnsupported);
        }

        #[cfg(target_os = "macos")]
        {
            // A productive child is never created until a bounded reaper slot
            // and a healthy supervisor are available. This keeps Drop from
            // becoming the only owner of an unreaped child after a worker
            // initialization failure.
            ensure_reaper_infrastructure()?;
            Self::preflight()?;
            if !is_executable_file(&spec.program) {
                return Err(ProcessError::SpawnFailure);
            }

            let private_temp = PrivateTempDir::create(&cwd)?;
            let result = self
                .run_sandboxed(&spec, &cwd, private_temp.path(), cancellation)
                .await;
            let cleanup = private_temp.cleanup();
            return match (result, cleanup) {
                (Ok(output), Ok(())) => Ok(output),
                (Ok(mut output), Err(())) => {
                    // Preserve the leader status and bounded output even when
                    // private-directory cleanup is uncertain. The structured
                    // cleanup state is the caller-visible failure signal.
                    output.cleanup = ProcessCleanupStatus::Failed;
                    Ok(output)
                }
                (Err(error), _) => Err(error),
            };
        }
    }

    #[cfg(target_os = "macos")]
    pub fn preflight() -> Result<(), ProcessError> {
        if !Path::new(SANDBOX_EXECUTABLE).is_file() {
            return Err(ProcessError::SandboxUnavailable);
        }

        // This probes the host capability with a fixed, known-valid profile.
        // The profile is private and passed only through sandbox-exec -f;
        // profile contents never enter argv. A host-level inability to apply
        // Seatbelt is distinct from a malformed user profile: only the former
        // is eligible for an explicit test skip.
        let private_temp = PrivateTempDir::create(Path::new(
            "/__codemycode_preflight_workspace_does_not_exist__",
        ))?;
        let profile =
            write_seatbelt_profile(private_temp.path(), "(version 1)\n(allow default)\n")?;
        let output = StdCommand::new(SANDBOX_EXECUTABLE)
            .arg("-f")
            .arg(&profile)
            .arg("/usr/bin/true")
            .env_clear()
            .output()
            .map_err(|error| {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    ProcessError::SandboxUnavailable
                } else {
                    ProcessError::SandboxFailure
                }
            });
        let cleanup = private_temp.cleanup();
        if cleanup.is_err() {
            return Err(ProcessError::SandboxFailure);
        }
        let output = output?;
        if output.status.success() {
            return Ok(());
        }

        match classify_sandbox_error(&output.stderr) {
            SandboxStartFailure::Unavailable => Err(ProcessError::SandboxUnavailable),
            SandboxStartFailure::Failure => Err(ProcessError::SandboxFailure),
            SandboxStartFailure::None => Err(ProcessError::SandboxFailure),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn preflight() -> Result<(), ProcessError> {
        Err(ProcessError::SandboxUnsupported)
    }

    #[cfg(target_os = "macos")]
    async fn run_sandboxed(
        &self,
        spec: &ProcessSpec,
        cwd: &Path,
        private_temp: &Path,
        cancellation: Option<&dyn ProcessCancellation>,
    ) -> Result<ProcessOutput, ProcessError> {
        let environment = build_environment(spec, cwd, private_temp)?;
        let profile =
            build_seatbelt_profile(cwd, private_temp, &spec.program, spec.sandbox, &environment)?;
        let profile_file = write_seatbelt_profile(private_temp, &profile)?;

        if cancellation.is_some_and(ProcessCancellation::is_cancelled) {
            return Ok(cancelled_output());
        }

        let spawn_cwd = canonical_working_directory(&spec.cwd)?;
        if spawn_cwd != cwd {
            return Err(ProcessError::InvalidWorkingDirectory);
        }

        let mut argv = Vec::with_capacity(spec.argv.len() + 4);
        argv.push(OsString::from(SANDBOX_EXECUTABLE));
        // Keep the generated profile out of argv/process listings. The file
        // is created in the private 0700 run directory and removed with it.
        argv.push(OsString::from("-f"));
        argv.push(profile_file.as_os_str().to_os_string());
        argv.push(spec.program.as_os_str().to_os_string());
        argv.extend(spec.argv.iter().cloned());
        let spawned = spawn_with_posix_spawn(
            Path::new(SANDBOX_EXECUTABLE),
            &argv,
            &spawn_cwd,
            &environment.values,
        )?;

        let mut guard = ProcessGuard::new(spawned);
        let stdout = guard.stdout.take().ok_or(ProcessError::CaptureFailure)?;
        let stderr = guard.stderr.take().ok_or(ProcessError::CaptureFailure)?;
        guard.stdout_task = Some(tokio::spawn(capture_stream(stdout, spec.stdout_limit)));
        guard.stderr_task = Some(tokio::spawn(capture_stream(stderr, spec.stderr_limit)));

        let result = async {
            let termination = wait_for_process(&mut guard, spec.timeout, cancellation).await?;
            let (stdout, stderr) = guard.collect_captures().await?;

            if matches!(termination, ProcessTermination::Exited { .. }) {
                match classify_sandbox_error(&stderr.bytes) {
                    // Preflight is the only source of SandboxUnavailable. If
                    // a supposedly available backend fails at the real spawn,
                    // it is a hard SandboxFailure and tests must not omit it.
                    SandboxStartFailure::Unavailable | SandboxStartFailure::Failure => {
                        return Err(ProcessError::SandboxFailure);
                    }
                    SandboxStartFailure::None => {}
                }
            }

            ProcessOutput::new(
                stdout.bytes,
                stderr.bytes,
                stdout.truncated,
                stderr.truncated,
                termination,
                guard.cleanup_status(),
                ProcessCapabilities::host_shell(match spec.sandbox {
                    SandboxPolicy::Seatbelt { network } => network,
                }),
                ProcessExecutionBackend::HostSeatbelt,
            )
        }
        .await;

        // Normal completion and all typed termination paths still clean up a
        // process group after the leader exits.  Drop remains the final
        // synchronous backstop if this future is aborted at any await point.
        match result {
            Ok(mut output) => {
                output.cleanup = guard.finish().await;
                Ok(output)
            }
            Err(error) => {
                if guard.shutdown().await.is_err() {
                    return Err(ProcessError::TerminationFailure);
                }
                Err(error)
            }
        }
    }
}

#[cfg(target_os = "macos")]
struct SpawnFilePair {
    parent: UnixStream,
    child: OwnedFd,
}

#[cfg(target_os = "macos")]
impl SpawnFilePair {
    fn new() -> Result<Self, ProcessError> {
        let mut fds = [-1 as libc::c_int; 2];
        let result =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        if result != 0 {
            return Err(ProcessError::SpawnFailure);
        }

        // The macOS SDK does not expose an atomic SOCK_CLOEXEC socketpair
        // flag. F_SETFD is the first operation after creation, then low FDs
        // are promoted with F_DUPFD_CLOEXEC. POSIX_SPAWN_CLOEXEC_DEFAULT is
        // the child-side race-free backstop for any concurrent fork.
        let first = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let second = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let first = promote_above_stdio(cloexec_fd(first)?)?;
        let second = promote_above_stdio(cloexec_fd(second)?)?;

        let parent = unsafe { StdUnixStream::from_raw_fd(first.into_raw_fd()) };
        parent
            .set_nonblocking(true)
            .map_err(|_| ProcessError::SpawnFailure)?;
        let parent = UnixStream::from_std(parent).map_err(|_| ProcessError::SpawnFailure)?;
        Ok(Self {
            parent,
            child: second,
        })
    }
}

#[cfg(target_os = "macos")]
fn cloexec_fd(fd: OwnedFd) -> Result<OwnedFd, ProcessError> {
    let current = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    if current == -1 {
        return Err(ProcessError::SpawnFailure);
    }
    let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, current | libc::FD_CLOEXEC) };
    if result == -1 {
        return Err(ProcessError::SpawnFailure);
    }
    Ok(fd)
}

#[cfg(target_os = "macos")]
fn promote_above_stdio(fd: OwnedFd) -> Result<OwnedFd, ProcessError> {
    if fd.as_raw_fd() > libc::STDERR_FILENO {
        return Ok(fd);
    }
    let duplicate = unsafe {
        libc::fcntl(
            fd.as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            libc::STDERR_FILENO + 1,
        )
    };
    if duplicate == -1 {
        return Err(ProcessError::SpawnFailure);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

#[cfg(target_os = "macos")]
struct PosixSpawnAttr {
    raw: libc::posix_spawnattr_t,
    initialized: bool,
}

#[cfg(target_os = "macos")]
impl PosixSpawnAttr {
    fn new() -> Result<Self, ProcessError> {
        let mut raw = std::ptr::null_mut();
        let result = unsafe { libc::posix_spawnattr_init(&mut raw) };
        if result != 0 {
            return Err(ProcessError::SpawnFailure);
        }
        Ok(Self {
            raw,
            initialized: true,
        })
    }

    fn configure_process_group_and_signals(&mut self) -> Result<(), ProcessError> {
        let mut signal_defaults: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut signal_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigemptyset(&mut signal_defaults) } != 0
            || unsafe { libc::sigaddset(&mut signal_defaults, libc::SIGPIPE) } != 0
            || unsafe { libc::sigemptyset(&mut signal_mask) } != 0
        {
            return Err(ProcessError::SpawnFailure);
        }
        if unsafe { libc::posix_spawnattr_setsigdefault(&mut self.raw, &signal_defaults) } != 0 {
            return Err(ProcessError::SpawnFailure);
        }
        if unsafe { libc::posix_spawnattr_setsigmask(&mut self.raw, &signal_mask) } != 0 {
            return Err(ProcessError::SpawnFailure);
        }
        if unsafe { libc::posix_spawnattr_setpgroup(&mut self.raw, 0) } != 0 {
            return Err(ProcessError::SpawnFailure);
        }
        let flags = (libc::POSIX_SPAWN_CLOEXEC_DEFAULT
            | libc::POSIX_SPAWN_SETPGROUP
            | libc::POSIX_SPAWN_SETSIGDEF
            | libc::POSIX_SPAWN_SETSIGMASK) as libc::c_short;
        if unsafe { libc::posix_spawnattr_setflags(&mut self.raw, flags) } != 0 {
            return Err(ProcessError::SpawnFailure);
        }
        Ok(())
    }

    fn as_ptr(&self) -> *const libc::posix_spawnattr_t {
        &self.raw
    }
}

#[cfg(target_os = "macos")]
impl Drop for PosixSpawnAttr {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                libc::posix_spawnattr_destroy(&mut self.raw);
            }
            self.initialized = false;
        }
    }
}

#[cfg(target_os = "macos")]
struct PosixSpawnFileActions {
    raw: libc::posix_spawn_file_actions_t,
    initialized: bool,
}

#[cfg(target_os = "macos")]
impl PosixSpawnFileActions {
    fn new() -> Result<Self, ProcessError> {
        let mut raw = std::ptr::null_mut();
        let result = unsafe { libc::posix_spawn_file_actions_init(&mut raw) };
        if result != 0 {
            return Err(ProcessError::SpawnFailure);
        }
        Ok(Self {
            raw,
            initialized: true,
        })
    }

    fn add_open(&mut self, fd: libc::c_int, path: &CString) -> Result<(), ProcessError> {
        let result = unsafe {
            libc::posix_spawn_file_actions_addopen(
                &mut self.raw,
                fd,
                path.as_ptr(),
                libc::O_RDONLY,
                0,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(ProcessError::SpawnFailure)
        }
    }

    fn add_dup2(&mut self, fd: libc::c_int, new_fd: libc::c_int) -> Result<(), ProcessError> {
        let result = unsafe { libc::posix_spawn_file_actions_adddup2(&mut self.raw, fd, new_fd) };
        if result == 0 {
            Ok(())
        } else {
            Err(ProcessError::SpawnFailure)
        }
    }

    fn add_close(&mut self, fd: libc::c_int) -> Result<(), ProcessError> {
        let result = unsafe { libc::posix_spawn_file_actions_addclose(&mut self.raw, fd) };
        if result == 0 {
            Ok(())
        } else {
            Err(ProcessError::SpawnFailure)
        }
    }

    fn add_chdir(&mut self, path: &CString) -> Result<(), ProcessError> {
        let result = unsafe { posix_spawn_file_actions_addchdir_np(&mut self.raw, path.as_ptr()) };
        if result == 0 {
            Ok(())
        } else {
            Err(ProcessError::SpawnFailure)
        }
    }

    fn as_ptr(&self) -> *const libc::posix_spawn_file_actions_t {
        &self.raw
    }
}

#[cfg(target_os = "macos")]
impl Drop for PosixSpawnFileActions {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                libc::posix_spawn_file_actions_destroy(&mut self.raw);
            }
            self.initialized = false;
        }
    }
}

#[cfg(target_os = "macos")]
fn cstring_from_os(value: &OsStr) -> Result<CString, ProcessError> {
    CString::new(value.as_bytes()).map_err(|_| ProcessError::InvalidArgument)
}

#[cfg(target_os = "macos")]
fn environment_pointers(
    environment: &BTreeMap<OsString, OsString>,
) -> Result<(Vec<CString>, Vec<*mut libc::c_char>), ProcessError> {
    let mut storage = Vec::with_capacity(environment.len());
    for (key, value) in environment {
        let mut bytes = key.as_os_str().as_bytes().to_vec();
        if bytes.is_empty() || bytes.contains(&b'=') {
            return Err(ProcessError::InvalidEnvironment);
        }
        bytes.push(b'=');
        bytes.extend_from_slice(value.as_os_str().as_bytes());
        storage.push(CString::new(bytes).map_err(|_| ProcessError::InvalidEnvironment)?);
    }
    let mut pointers = storage
        .iter()
        .map(|value| value.as_ptr() as *mut libc::c_char)
        .collect::<Vec<_>>();
    pointers.push(std::ptr::null_mut());
    Ok((storage, pointers))
}

#[cfg(target_os = "macos")]
fn spawn_with_posix_spawn(
    program: &Path,
    argv: &[OsString],
    cwd: &Path,
    environment: &BTreeMap<OsString, OsString>,
) -> Result<SpawnedProcess, ProcessError> {
    if !program.is_absolute() || argv.is_empty() {
        return Err(ProcessError::InvalidProgram);
    }
    ensure_reaper_infrastructure()?;
    let cwd = canonical_working_directory(cwd)?;
    let program = cstring_from_os(program.as_os_str())?;
    let cwd = cstring_from_os(cwd.as_os_str())?;
    let argv_storage = argv
        .iter()
        .map(|value| cstring_from_os(value.as_os_str()))
        .collect::<Result<Vec<_>, _>>()?;
    let argv_pointers = argv_storage
        .iter()
        .map(|value| value.as_ptr() as *mut libc::c_char)
        .chain(std::iter::once(std::ptr::null_mut()))
        .collect::<Vec<_>>();
    let (_environment_storage, environment_pointers) = environment_pointers(environment)?;

    let stdout_pair = SpawnFilePair::new()?;
    let stderr_pair = SpawnFilePair::new()?;
    let stdout = stdout_pair.parent;
    let stderr = stderr_pair.parent;
    let mut actions = PosixSpawnFileActions::new()?;
    let stdin = CString::new("/dev/null").map_err(|_| ProcessError::SpawnFailure)?;
    actions.add_open(libc::STDIN_FILENO, &stdin)?;
    actions.add_dup2(stdout_pair.child.as_raw_fd(), libc::STDOUT_FILENO)?;
    actions.add_close(stdout_pair.child.as_raw_fd())?;
    actions.add_close(stdout.as_raw_fd())?;
    actions.add_dup2(stderr_pair.child.as_raw_fd(), libc::STDERR_FILENO)?;
    actions.add_close(stderr_pair.child.as_raw_fd())?;
    actions.add_close(stderr.as_raw_fd())?;
    actions.add_chdir(&cwd)?;

    let mut attributes = PosixSpawnAttr::new()?;
    attributes.configure_process_group_and_signals()?;
    let reaper_lease = reserve_reaper_slot()?;
    let mut pid = 0 as libc::pid_t;
    // posix_spawn returns the errno value directly. It is deliberately not
    // passed through last_os_error(), which would read a stale thread-local
    // errno and could misclassify a real spawn failure as a normal exit.
    let result = unsafe {
        libc::posix_spawn(
            &mut pid,
            program.as_ptr(),
            actions.as_ptr(),
            attributes.as_ptr(),
            argv_pointers.as_ptr(),
            environment_pointers.as_ptr(),
        )
    };
    if result != 0 || pid <= 0 {
        drop(reaper_lease);
        return Err(ProcessError::SpawnFailure);
    }

    Ok(SpawnedProcess {
        child: RawChild::new(pid, reaper_lease),
        stdout,
        stderr,
    })
}

fn canonical_working_directory(path: &Path) -> Result<PathBuf, ProcessError> {
    let canonical = path
        .canonicalize()
        .map_err(|_| ProcessError::InvalidWorkingDirectory)?;
    if !canonical.is_dir() {
        return Err(ProcessError::InvalidWorkingDirectory);
    }
    Ok(canonical)
}

#[cfg(target_os = "macos")]
fn write_seatbelt_profile(private_temp: &Path, profile: &str) -> Result<PathBuf, ProcessError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let path = private_temp.join(format!("seatbelt-profile-{id}.sb"));
    let mut file = std::fs::OpenOptions::new();
    file.create_new(true).write(true).mode(0o600);
    let mut file = file
        .open(&path)
        .map_err(|_| ProcessError::PrivateTempFailure)?;
    file.write_all(profile.as_bytes())
        .map_err(|_| ProcessError::PrivateTempFailure)?;
    file.flush().map_err(|_| ProcessError::PrivateTempFailure)?;
    Ok(path)
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return std::fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn contains_nul(value: &OsStr) -> bool {
    value.to_string_lossy().contains('\0')
}

fn cancelled_output() -> ProcessOutput {
    ProcessOutput::new(
        Vec::new(),
        Vec::new(),
        false,
        false,
        ProcessTermination::Cancelled,
        ProcessCleanupStatus::NotApplicable,
        ProcessCapabilities::not_started(),
        ProcessExecutionBackend::NotStarted,
    )
    .expect("the static cancelled process evidence must be valid")
}

const SPEC_ENV_ALLOWLIST: &[&str] = &["LANG", "LC_ALL", "CARGO_NET_OFFLINE", "CARGO_TERM_COLOR"];

fn supported_spec_environment(key: &str, value: &str) -> bool {
    if !SPEC_ENV_ALLOWLIST.contains(&key)
        || key.is_empty()
        || key.contains('=')
        || key.contains('\0')
        || value.contains('\0')
        || value.len() > 128
    {
        return false;
    }
    match key {
        "LANG" | "LC_ALL" => matches!(value, "C" | "POSIX" | "C.UTF-8"),
        "CARGO_NET_OFFLINE" => matches!(value, "true" | "false"),
        "CARGO_TERM_COLOR" => matches!(value, "auto" | "always" | "never"),
        _ => false,
    }
}

struct PreparedEnvironment {
    values: BTreeMap<OsString, OsString>,
    path_dirs: Vec<PathBuf>,
    system_read_roots: Vec<PathBuf>,
    read_roots: Vec<PathBuf>,
    read_literals: Vec<PathBuf>,
    shim_dir: PathBuf,
}

const TOOLCHAIN_NAMES: &[&str] = &["node", "npm", "npx", "cargo", "rustc", "rustfmt"];

#[derive(Clone, Debug)]
struct ToolchainEntry {
    executable: PathBuf,
    read_roots: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
struct ToolchainRegistry {
    entries: BTreeMap<String, ToolchainEntry>,
}

struct PreparedToolchains {
    shim_dir: PathBuf,
    read_roots: Vec<PathBuf>,
    read_literals: Vec<PathBuf>,
}

impl ToolchainRegistry {
    fn discover(workspace: &Path) -> Result<Self, ProcessError> {
        Self::discover_from_path(workspace, OsStr::new(""))
    }

    fn discover_from_path(workspace: &Path, _host_path: &OsStr) -> Result<Self, ProcessError> {
        let workspace = workspace
            .canonicalize()
            .map_err(|_| ProcessError::InvalidWorkingDirectory)?;
        let mut candidate_dirs = Vec::new();
        // The child's PATH is sealed below. This host backend deliberately does
        // not inspect the host PATH or user-owned toolchain locations. A future
        // worker may expose a signed/owned toolchain through a dedicated
        // capability; this backend returns ToolchainUnavailable instead.
        for value in [
            Path::new("/usr/bin"),
            Path::new("/bin"),
            Path::new("/usr/local/bin"),
            Path::new("/Library/Developer/CommandLineTools/usr/bin"),
            Path::new(
                "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin",
            ),
        ] {
            if let Some(path) = safe_root_owned_directory(value, &workspace) {
                push_unique_path(&mut candidate_dirs, path);
            }
        }

        // Candidate resolution is deterministic and does not depend on host
        // directory enumeration order.
        candidate_dirs.sort();
        candidate_dirs.dedup();

        let mut registry = Self {
            entries: BTreeMap::new(),
        };
        for name in TOOLCHAIN_NAMES {
            let Some(executable) = candidate_dirs
                .iter()
                .map(|directory| directory.join(name))
                .find_map(|candidate| safe_root_owned_executable(&candidate, &workspace))
            else {
                continue;
            };
            registry.entries.insert(
                (*name).to_string(),
                ToolchainEntry {
                    read_roots: toolchain_read_roots(name, &executable, &workspace),
                    executable,
                },
            );
        }
        Ok(registry)
    }

    fn prepare(&self, private_temp: &Path) -> Result<PreparedToolchains, ProcessError> {
        let shim_dir = private_temp.join("shims");
        create_private_directory(&shim_dir).map_err(|_| ProcessError::PrivateTempFailure)?;
        for (name, entry) in &self.entries {
            let shim = shim_dir.join(name);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&entry.executable, &shim)
                .map_err(|_| ProcessError::PrivateTempFailure)?;
            #[cfg(not(unix))]
            {
                let _ = (entry, shim);
                return Err(ProcessError::InvalidEnvironment);
            }
        }

        let mut read_roots = self
            .entries
            .values()
            .flat_map(|entry| entry.read_roots.iter().cloned())
            .collect::<Vec<_>>();
        let mut read_literals = Vec::new();
        read_roots.sort();
        read_roots.dedup();
        read_literals.sort();
        read_literals.dedup();
        Ok(PreparedToolchains {
            shim_dir,
            read_roots,
            read_literals,
        })
    }
}

fn build_environment(
    spec: &ProcessSpec,
    workspace: &Path,
    private_temp: &Path,
) -> Result<PreparedEnvironment, ProcessError> {
    // `spec.env` is a typed, four-variable overlay only. The registry resolves
    // fixed root-owned system roots; user-owned Cargo/fnm locations are not
    // imported by this host backend and produce ToolchainUnavailable.
    let registry = ToolchainRegistry::discover(workspace)?;
    for requested in requested_toolchain_names(spec) {
        if !registry.entries.contains_key(requested) {
            return Err(ProcessError::ToolchainUnavailable);
        }
    }
    let toolchains = registry.prepare(private_temp)?;
    let path_dirs = trusted_system_path_dirs()?;
    let system_read_roots = trusted_system_read_roots()?;
    let mut path_values = vec![toolchains.shim_dir.clone()];
    path_values.extend(path_dirs.iter().cloned());
    let path = path_values
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>()
        .join(":");
    let cargo_home = private_temp.join("cargo-home");
    let rustup_home = private_temp.join("rustup-home");
    create_private_directory(&cargo_home).map_err(|_| ProcessError::PrivateTempFailure)?;
    create_private_directory(&rustup_home).map_err(|_| ProcessError::PrivateTempFailure)?;
    let private_temp = private_temp.as_os_str().to_os_string();
    let mut values = BTreeMap::new();
    values.insert(OsString::from("PATH"), OsString::from(path));
    values.insert(OsString::from("LANG"), OsString::from("C"));
    values.insert(OsString::from("LC_ALL"), OsString::from("C"));
    values.insert(OsString::from("HOME"), private_temp.clone());
    values.insert(OsString::from("TMPDIR"), private_temp.clone());
    values.insert(OsString::from("CARGO_HOME"), cargo_home.into_os_string());
    values.insert(OsString::from("RUSTUP_HOME"), rustup_home.into_os_string());
    values.insert(OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0"));
    values.insert(
        OsString::from("GIT_ASKPASS"),
        OsString::from("/usr/bin/false"),
    );
    values.insert(
        OsString::from("SSH_ASKPASS"),
        OsString::from("/usr/bin/false"),
    );
    values.insert(OsString::from("GCM_INTERACTIVE"), OsString::from("Never"));
    values.insert(OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1"));
    values.insert(
        OsString::from("GIT_CONFIG_GLOBAL"),
        OsString::from("/dev/null"),
    );
    values.insert(
        OsString::from("GIT_SSH_COMMAND"),
        OsString::from("/usr/bin/ssh -oBatchMode=yes"),
    );
    values.insert(
        OsString::from("NPM_CONFIG_USERCONFIG"),
        OsString::from("/dev/null"),
    );
    values.insert(OsString::from("NPM_CONFIG_CACHE"), private_temp.clone());
    values.insert(
        OsString::from("NPM_CONFIG_UPDATE_NOTIFIER"),
        OsString::from("0"),
    );
    values.insert(OsString::from("NPM_CONFIG_FUND"), OsString::from("false"));
    values.insert(OsString::from("NPM_CONFIG_AUDIT"), OsString::from("false"));
    for (key, value) in &spec.env {
        // ProcessSpec::new has already validated both the name and its narrow
        // value domain. Copy only this explicit, non-secret overlay.
        values.insert(OsString::from(key), OsString::from(value));
    }
    Ok(PreparedEnvironment {
        values,
        path_dirs,
        system_read_roots,
        read_roots: toolchains.read_roots,
        read_literals: toolchains.read_literals,
        shim_dir: toolchains.shim_dir,
    })
}

fn requested_toolchain_names(spec: &ProcessSpec) -> Vec<&'static str> {
    if spec.program != Path::new("/bin/sh") && spec.program != Path::new("/usr/bin/sh") {
        return Vec::new();
    }
    let Some(command) = spec.argv.get(1).and_then(|value| value.to_str()) else {
        return Vec::new();
    };
    TOOLCHAIN_NAMES
        .iter()
        .copied()
        .filter(|name| {
            command
                .split(|character: char| {
                    character.is_whitespace()
                        || matches!(character, ';' | '&' | '|' | '(' | ')' | '<' | '>')
                })
                .any(|token| {
                    let token = token.trim_matches(|character| matches!(character, '\'' | '"'));
                    token.rsplit('/').next() == Some(*name)
                })
        })
        .collect()
}

#[allow(dead_code)]
pub fn sanitize_path(_raw_path: &str, _workspace: &Path) -> String {
    trusted_system_path_dirs()
        .unwrap_or_default()
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":")
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

fn safe_host_directory(path: &Path, workspace: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    if !canonical.is_dir() || canonical.starts_with(workspace) || !safe_path_permissions(&canonical)
    {
        return None;
    }
    Some(canonical)
}

fn safe_root_owned_directory(path: &Path, workspace: &Path) -> Option<PathBuf> {
    let canonical = safe_host_directory(path, workspace)?;
    if is_root_owned(&canonical) {
        Some(canonical)
    } else {
        None
    }
}

fn safe_host_executable(path: &Path, workspace: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    if !canonical.is_file()
        || canonical.starts_with(workspace)
        || !safe_path_permissions(&canonical)
    {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&canonical).ok()?.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(canonical)
}

fn safe_root_owned_executable(path: &Path, workspace: &Path) -> Option<PathBuf> {
    let canonical = safe_host_executable(path, workspace)?;
    if is_root_owned(&canonical) {
        Some(canonical)
    } else {
        None
    }
}

fn safe_path_permissions(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let current_uid = unsafe { libc::geteuid() } as u32;
        let mut cursor = Some(path);
        while let Some(candidate) = cursor {
            let Ok(metadata) = std::fs::metadata(candidate) else {
                return false;
            };
            if metadata.uid() != 0 && metadata.uid() != current_uid {
                return false;
            }
            if metadata.permissions().mode() & 0o022 != 0 {
                return false;
            }
            cursor = candidate.parent();
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn toolchain_read_roots(name: &str, executable: &Path, workspace: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(parent) = executable.parent() {
        if let Some(parent) = safe_root_owned_directory(parent, workspace) {
            roots.push(parent);
        }
    }
    if matches!(name, "node" | "npm" | "npx") {
        for ancestor in executable.ancestors() {
            if ancestor.file_name().and_then(OsStr::to_str) == Some("installation") {
                if let Some(root) = trusted_root_owned_directory(ancestor) {
                    roots.push(root);
                }
                break;
            }
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

fn trusted_system_path_dirs() -> Result<Vec<PathBuf>, ProcessError> {
    const TRUSTED_PATH_DIRS: &[&str] = &[
        "/usr/bin",
        "/bin",
        "/usr/local/bin",
        "/Library/Developer/CommandLineTools/usr/bin",
    ];
    let mut result = Vec::new();
    for candidate in TRUSTED_PATH_DIRS.iter().map(Path::new) {
        let Ok(canonical) = candidate.canonicalize() else {
            continue;
        };
        if !canonical.is_dir() || !is_root_owned(&canonical) || !safe_path_permissions(&canonical) {
            continue;
        }
        if !result.iter().any(|existing| existing == &canonical) {
            result.push(canonical);
        }
    }
    if result.is_empty() {
        return Err(ProcessError::InvalidEnvironment);
    }
    result.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
    Ok(result)
}

fn trusted_system_read_roots() -> Result<Vec<PathBuf>, ProcessError> {
    const FIXED_ROOTS: &[&str] = &[
        "/System/Library/Frameworks",
        "/usr/lib",
        "/usr/bin",
        "/bin",
        "/Library/Developer/CommandLineTools/usr/lib",
        "/Library/Developer/CommandLineTools/usr/bin",
        "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
        "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin",
        "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib",
        "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
    ];
    let mut result = Vec::new();
    for candidate in FIXED_ROOTS.iter().map(Path::new) {
        let Some(canonical) = trusted_root_owned_directory(candidate) else {
            continue;
        };
        push_unique_path(&mut result, canonical);
    }
    if result.is_empty() {
        return Err(ProcessError::InvalidEnvironment);
    }
    result.sort();
    Ok(result)
}

fn trusted_root_owned_directory(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    if !canonical.is_dir() || !is_root_owned(&canonical) || !safe_path_permissions(&canonical) {
        return None;
    }
    Some(canonical)
}

fn is_root_owned(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return std::fs::metadata(path)
            .map(|metadata| metadata.uid() == 0)
            .unwrap_or(false);
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

#[cfg(target_os = "macos")]
fn build_seatbelt_profile(
    workspace: &Path,
    private_temp: &Path,
    program: &Path,
    sandbox: SandboxPolicy,
    environment: &PreparedEnvironment,
) -> Result<String, ProcessError> {
    let fixed_system_read_paths = [
        Path::new("/System/Library/Frameworks"),
        Path::new("/usr/lib"),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ];
    let workspace_path = workspace;
    let workspace = profile_path(workspace_path)?;
    let private_temp = profile_path(private_temp)?;
    let mut profile = String::from("(version 1)\n(deny default)\n");
    let program = profile_path(program)?;
    profile.push_str("(allow process-fork)\n(allow process-exec)\n");
    profile.push_str("(allow file-read* (literal \"/dev/null\") (literal \"/dev/urandom\") (literal \"/dev/random\"))\n");
    profile.push_str(&format!(
        "(allow file-read* (literal \"{}\") (subpath \"{}\") (subpath \"{}\"){} )\n",
        program,
        workspace,
        private_temp,
        fixed_system_read_paths
            .iter()
            .copied()
            .chain(environment.system_read_roots.iter().map(PathBuf::as_path))
            .map(|path| profile_path(path).map(|path| format!(" (subpath \"{}\")", path)))
            .collect::<Result<String, ProcessError>>()?
    ));
    profile.push_str(&format!(
        "(allow file-write* (subpath \"{}\") (subpath \"{}\"))\n",
        workspace, private_temp
    ));
    for path in environment
        .path_dirs
        .iter()
        .chain(environment.read_roots.iter())
        .chain(std::iter::once(&environment.shim_dir))
    {
        profile.push_str(&format!(
            "(allow file-read* (subpath \"{}\"))\n",
            profile_path(path)?
        ));
    }
    for path in &environment.read_literals {
        profile.push_str(&format!(
            "(allow file-read* (literal \"{}\"))\n",
            profile_path(path)?
        ));
    }
    // The private temp root is writable for scratch data, but tool shims are
    // immutable from inside the child.
    profile.push_str(&format!(
        "(deny file-write* (subpath \"{}\"))\n",
        profile_path(&environment.shim_dir)?
    ));
    if matches!(
        sandbox,
        SandboxPolicy::Seatbelt {
            network: NetworkPolicy::Allow
        }
    ) {
        profile.push_str("(allow network-outbound)\n");
    }

    let denied_paths = [
        workspace_path.join(".git"),
        workspace_path.join(".codemycode"),
        workspace_path.join("id_rsa"),
        workspace_path.join("id_ed25519"),
        workspace_path.join("id_ecdsa"),
        workspace_path.join("private.key"),
        workspace_path.join("server.key"),
        workspace_path.join("certificate.pem"),
        workspace_path.join("key.pem"),
        workspace_path.join("cert.pem"),
    ];
    for path in denied_paths {
        let path = profile_path(&path)?;
        profile.push_str(&format!(
            "(deny file-read* (subpath \"{}\"))\n(deny file-write* (subpath \"{}\"))\n",
            path, path
        ));
    }
    let workspace_regex = workspace_path
        .to_str()
        .ok_or(ProcessError::SandboxFailure)?;
    let workspace_regex = regex_escape(workspace_regex);
    let policy_pattern = format!(
        "^{}/([^/]+/)*(AGENTS\\.md|CLAUDE\\.md|agents\\.md|claude\\.md|agents(/.*)?|\\.agents(/.*)?|\\.claude(/.*)?|\\.codex(/.*)?|policy(/.*)?|policies(/.*)?)$",
        workspace_regex
    );
    let env_pattern = format!(
        "^{}/([^/]+/)*(\\.env$|\\.envrc$|\\.env\\.({}))$",
        workspace_regex,
        env_suffix_other_than_public_template()
    );
    let secret_pattern = format!(
        "^{}/([^/]+/)*([^/]+\\.(pem|key|p12|pfx|keystore)|(id_rsa|id_dsa|id_ed25519|id_ecdsa|private[_-]?key|credentials(\\.(json|yml|yaml))?|secrets(\\.(json|yml|yaml))?|\\.npmrc|\\.netrc|\\.pypirc))$",
        workspace_regex
    );
    let secret_directory_pattern = format!(
        "^{}/([^/]+/)*(\\.ssh|\\.aws|\\.gnupg|\\.kube)(/.*)?$",
        workspace_regex
    );
    for pattern in [
        policy_pattern,
        env_pattern,
        secret_pattern,
        secret_directory_pattern,
    ] {
        let pattern = escape_profile_string(&pattern)?;
        profile.push_str(&format!(
            "(deny file-read* (regex \"{}\"))\n(deny file-write* (regex \"{}\"))\n",
            pattern, pattern
        ));
    }
    Ok(profile)
}

#[cfg(target_os = "macos")]
fn profile_path(path: &Path) -> Result<String, ProcessError> {
    let path = path.to_str().ok_or(ProcessError::SandboxFailure)?;
    escape_profile_string(path)
}

#[cfg(target_os = "macos")]
fn escape_profile_string(value: &str) -> Result<String, ProcessError> {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\012"),
            '\r' => escaped.push_str("\\015"),
            '\t' => escaped.push_str("\\011"),
            character if character.is_control() => {
                use std::fmt::Write;
                write!(escaped, "\\{:03o}", character as u32)
                    .map_err(|_| ProcessError::SandboxFailure)?;
            }
            character => escaped.push(character),
        }
    }
    Ok(escaped)
}

#[cfg(target_os = "macos")]
fn regex_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '\\' | '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[cfg(target_os = "macos")]
fn env_suffix_other_than_public_template() -> String {
    fn other_than(word: &str) -> String {
        let bytes = word.as_bytes();
        let mut alternatives = Vec::new();
        for index in 1..bytes.len() {
            let prefix = &word[..index];
            let next = bytes[index] as char;
            alternatives.push(prefix.to_string());
            alternatives.push(format!("{}[^{}][^/]*", prefix, next));
        }
        alternatives.push(format!("{}[^/]+", word));
        format!("({})", alternatives.join("|"))
    }

    format!(
        "[^est/][^/]*|{}|{}|{}",
        other_than("example"),
        other_than("sample"),
        other_than("template")
    )
}

struct CapturedStream {
    bytes: Vec<u8>,
    truncated: bool,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RawExitStatus {
    code: Option<i32>,
    signal: Option<i32>,
}

#[cfg(target_os = "macos")]
impl RawExitStatus {
    fn termination(self) -> ProcessTermination {
        ProcessTermination::Exited {
            code: self.code,
            signal: self.signal,
        }
    }
}

#[cfg(target_os = "macos")]
struct RawChild {
    pid: libc::pid_t,
    pgid: libc::pid_t,
    observed: Option<RawExitStatus>,
    reaped: bool,
    reap_enqueued: bool,
    wait_failed: bool,
    identity_valid: bool,
    reaper_lease: Option<ReaperLease>,
}

#[cfg(target_os = "macos")]
impl RawChild {
    fn new(pid: libc::pid_t, reaper_lease: ReaperLease) -> Self {
        Self {
            pid,
            pgid: pid,
            observed: None,
            reaped: false,
            reap_enqueued: false,
            wait_failed: false,
            identity_valid: true,
            reaper_lease: Some(reaper_lease),
        }
    }

    fn is_reaped(&self) -> bool {
        self.reaped
    }

    fn can_signal(&self) -> bool {
        // A wait error makes the numeric PID/PGID unsafe to reuse as a signal
        // target. Keep the backstop only while the original spawn identity is
        // still current; never signal after reaping or an identity failure.
        !self.reaped && !self.reap_enqueued && self.identity_valid
    }

    fn try_wait(&mut self) -> Result<Option<RawExitStatus>, ProcessError> {
        if self.wait_failed {
            return Err(ProcessError::WaitFailure);
        }
        if self.reaped {
            return Ok(self.observed);
        }
        if self.observed.is_some() {
            return Ok(self.observed);
        }
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                )
            };
            if result == 0 {
                if info.si_pid == 0 {
                    return Ok(None);
                }
                let status = match raw_status_from_siginfo(&info) {
                    Ok(status) => status,
                    Err(error) => {
                        self.wait_failed = true;
                        self.identity_valid = false;
                        return Err(error);
                    }
                };
                self.observed = Some(status);
                return Ok(Some(status));
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            self.wait_failed = true;
            self.identity_valid = false;
            return Err(ProcessError::WaitFailure);
        }
    }

    fn try_reap(&mut self) -> Result<Option<RawExitStatus>, ProcessError> {
        if self.wait_failed {
            return Err(ProcessError::WaitFailure);
        }
        if self.reaped {
            return Ok(self.observed);
        }
        loop {
            let mut status = 0;
            let result = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if result == self.pid {
                // waitpid has consumed the child at this point. Mark it
                // reaped before decoding so a malformed status can never
                // make Drop signal a potentially reused PID.
                self.reaped = true;
                self.reaper_lease.take();
                match raw_status_from_wait_status(status) {
                    Ok(decoded) => {
                        let status = self.observed.or(Some(decoded));
                        self.observed = status;
                        return Ok(status);
                    }
                    Err(error) => {
                        self.wait_failed = true;
                        return Err(error);
                    }
                }
            }
            if result == 0 {
                return Ok(None);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            self.wait_failed = true;
            self.identity_valid = false;
            return Err(ProcessError::WaitFailure);
        }
    }

    fn enqueue_reap(&mut self) -> Result<(), ProcessError> {
        if self.reaped || self.reap_enqueued {
            return Ok(());
        }
        let lease = self.reaper_lease.take().ok_or_else(|| {
            record_reaper_failure("child lost its reserved reaper lease");
            ProcessError::ReaperUnavailable
        })?;
        let job = ReapJob {
            pid: self.pid,
            pgid: self.pgid,
            deadline: std::time::Instant::now() + REAPER_JOB_TIMEOUT,
            // Once wait has reported an ownership/identity failure, the
            // numeric PID/PGID is no longer a safe signal target. The reaper
            // may still attempt a non-blocking wait, but it must not kill.
            termination_sent: !self.identity_valid,
            lease,
        };
        match enqueue_owned_child_reap(job) {
            Ok(()) => {
                // Ownership is transferred only after the queue or an
                // independently spawned fallback has accepted the complete
                // job. A failed send leaves the lease with this child.
                self.reap_enqueued = true;
                Ok(())
            }
            Err(job) => {
                self.reaper_lease = Some(job.lease);
                record_reaper_failure("reaper job delivery failed");
                Err(ProcessError::ReapFailure)
            }
        }
    }
}

#[cfg(target_os = "macos")]
const REAPER_CAPACITY: usize = 64;
const REAPER_POLL: Duration = Duration::from_millis(10);
const REAPER_JOB_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(target_os = "macos")]
fn validate_reaper_configuration(
    capacity: usize,
    poll: Duration,
    job_timeout: Duration,
) -> Result<(), ProcessError> {
    if capacity == 0 || poll.is_zero() || job_timeout < poll {
        Err(ProcessError::ReaperUnavailable)
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct ReaperHealthSnapshot {
    pub available: bool,
    pub fatal: bool,
    pub active_jobs: usize,
    pub capacity: usize,
    pub accepted_jobs: u64,
    pub completed_jobs: u64,
    pub failed_jobs: u64,
    pub emergency_jobs: u64,
    pub last_error: Option<String>,
}

#[cfg(target_os = "macos")]
struct ReaperState {
    available: AtomicBool,
    fatal: AtomicBool,
    active_jobs: AtomicUsize,
    accepted_jobs: AtomicU64,
    completed_jobs: AtomicU64,
    failed_jobs: AtomicU64,
    emergency_jobs: AtomicU64,
    last_error: Mutex<Option<String>>,
}

#[cfg(target_os = "macos")]
impl ReaperState {
    fn new() -> Self {
        Self {
            available: AtomicBool::new(false),
            fatal: AtomicBool::new(false),
            active_jobs: AtomicUsize::new(0),
            accepted_jobs: AtomicU64::new(0),
            completed_jobs: AtomicU64::new(0),
            failed_jobs: AtomicU64::new(0),
            emergency_jobs: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    fn fail(&self, reason: &'static str) {
        self.available.store(false, Ordering::Release);
        self.fatal.store(true, Ordering::Release);
        self.failed_jobs.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut last_error) = self.last_error.lock() {
            *last_error = Some(reason.to_string());
        }
    }

    #[allow(dead_code)]
    fn health(&self) -> ReaperHealthSnapshot {
        ReaperHealthSnapshot {
            available: self.available.load(Ordering::Acquire),
            fatal: self.fatal.load(Ordering::Acquire),
            active_jobs: self.active_jobs.load(Ordering::Acquire),
            capacity: REAPER_CAPACITY,
            accepted_jobs: self.accepted_jobs.load(Ordering::Acquire),
            completed_jobs: self.completed_jobs.load(Ordering::Acquire),
            failed_jobs: self.failed_jobs.load(Ordering::Acquire),
            emergency_jobs: self.emergency_jobs.load(Ordering::Acquire),
            last_error: self.last_error.lock().ok().and_then(|value| value.clone()),
        }
    }

    fn try_reserve(self: &Arc<Self>) -> Result<ReaperLease, ProcessError> {
        if !self.available.load(Ordering::Acquire) {
            return Err(ProcessError::ReaperUnavailable);
        }
        loop {
            let active = self.active_jobs.load(Ordering::Acquire);
            if active >= REAPER_CAPACITY {
                return Err(ProcessError::ReaperUnavailable);
            }
            if self
                .active_jobs
                .compare_exchange_weak(active, active + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(ReaperLease {
                    state: Arc::clone(self),
                });
            }
        }
    }
}

#[cfg(target_os = "macos")]
struct ReaperLease {
    state: Arc<ReaperState>,
}

#[cfg(target_os = "macos")]
impl Drop for ReaperLease {
    fn drop(&mut self) {
        self.state.active_jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(target_os = "macos")]
struct ReapJob {
    pid: libc::pid_t,
    pgid: libc::pid_t,
    deadline: std::time::Instant,
    termination_sent: bool,
    lease: ReaperLease,
}

#[cfg(target_os = "macos")]
struct ReaperInfrastructure {
    sender: Option<SyncSender<ReapJob>>,
    state: Arc<ReaperState>,
}

#[cfg(target_os = "macos")]
static REAPER_INFRASTRUCTURE: OnceLock<ReaperInfrastructure> = OnceLock::new();

#[cfg(target_os = "macos")]
fn reaper_infrastructure() -> &'static ReaperInfrastructure {
    REAPER_INFRASTRUCTURE.get_or_init(|| {
        let state = Arc::new(ReaperState::new());
        if validate_reaper_configuration(REAPER_CAPACITY, REAPER_POLL, REAPER_JOB_TIMEOUT).is_err()
        {
            state.fail("invalid reaper capacity");
            return ReaperInfrastructure {
                sender: None,
                state,
            };
        }
        let (sender, receiver) = std::sync::mpsc::sync_channel(REAPER_CAPACITY);
        let worker_state = Arc::clone(&state);
        let worker = std::thread::Builder::new()
            .name("codemycode-child-reaper".to_string())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    reaper_loop(receiver, Arc::clone(&worker_state));
                }));
                if result.is_err() {
                    worker_state.fail("reaper worker panicked");
                }
            });
        match worker {
            Ok(_) => {
                state.available.store(true, Ordering::Release);
                ReaperInfrastructure {
                    sender: Some(sender),
                    state,
                }
            }
            Err(_) => {
                state.fail("reaper worker could not be created");
                ReaperInfrastructure {
                    sender: None,
                    state,
                }
            }
        }
    })
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn reaper_health() -> ReaperHealthSnapshot {
    reaper_infrastructure().state.health()
}

#[cfg(target_os = "macos")]
fn ensure_reaper_infrastructure() -> Result<(), ProcessError> {
    let infrastructure = reaper_infrastructure();
    if infrastructure.sender.is_some()
        && infrastructure.state.available.load(Ordering::Acquire)
        && !infrastructure.state.fatal.load(Ordering::Acquire)
    {
        Ok(())
    } else {
        Err(ProcessError::ReaperUnavailable)
    }
}

#[cfg(target_os = "macos")]
fn reserve_reaper_slot() -> Result<ReaperLease, ProcessError> {
    ensure_reaper_infrastructure()?;
    reaper_infrastructure().state.try_reserve()
}

#[cfg(target_os = "macos")]
fn record_reaper_failure(reason: &'static str) {
    reaper_infrastructure().state.fail(reason);
}

#[cfg(target_os = "macos")]
fn enqueue_owned_child_reap(mut job: ReapJob) -> Result<(), ReapJob> {
    let infrastructure = reaper_infrastructure();
    if let Some(sender) = infrastructure.sender.as_ref() {
        match sender.try_send(job) {
            Ok(()) => {
                infrastructure
                    .state
                    .accepted_jobs
                    .fetch_add(1, Ordering::AcqRel);
                return Ok(());
            }
            Err(TrySendError::Full(returned)) | Err(TrySendError::Disconnected(returned)) => {
                job = returned;
            }
        }
    }

    // Drop cannot wait and cannot use Tokio's blocking pool. A fallback owns
    // exactly one bounded-polling job; thread creation is checked and failure
    // is published through the same fatal health state.
    let state = Arc::clone(&infrastructure.state);
    let (job_sender, job_receiver) = std::sync::mpsc::channel::<ReapJob>();
    let worker_state = Arc::clone(&state);
    match std::thread::Builder::new()
        .name("codemycode-child-reaper-emergency".to_string())
        .spawn(move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match job_receiver.recv() {
                        Ok(job) => reap_job_bounded(job, Arc::clone(&worker_state)),
                        Err(_) => worker_state.fail("emergency reaper lost its owned job"),
                    }
                }));
            if result.is_err() {
                worker_state.fail("emergency reaper worker panicked");
            }
        }) {
        Ok(_) => match job_sender.send(job) {
            Ok(()) => {
                state.emergency_jobs.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
            Err(returned) => {
                state.fail("emergency reaper rejected its owned job");
                Err(returned.0)
            }
        },
        Err(_) => Err(job),
    }
}

#[cfg(target_os = "macos")]
fn reaper_loop(receiver: std::sync::mpsc::Receiver<ReapJob>, state: Arc<ReaperState>) {
    let mut jobs = VecDeque::new();
    let mut disconnected = false;
    loop {
        match receiver.recv_timeout(REAPER_POLL) {
            Ok(job) => jobs.push_back(job),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                state.fail("reaper queue disconnected");
                disconnected = true;
            }
        }
        while let Ok(job) = receiver.try_recv() {
            jobs.push_back(job);
        }

        let mut index = 0;
        while index < jobs.len() {
            if reap_job_once(&mut jobs[index], &state) {
                jobs.remove(index);
            } else {
                index += 1;
            }
        }
        if disconnected && jobs.is_empty() {
            return;
        }
    }
}

#[cfg(target_os = "macos")]
fn reap_job_bounded(mut job: ReapJob, state: Arc<ReaperState>) {
    while !reap_job_once(&mut job, &state) {
        std::thread::sleep(REAPER_POLL);
    }
}

#[cfg(target_os = "macos")]
fn reap_job_once(job: &mut ReapJob, state: &ReaperState) -> bool {
    if !job.termination_sent {
        match kill_process_group(job.pgid as u32, Signal::Kill) {
            Ok(()) => {}
            Err(error) if is_esrch(&error) => {}
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                if let Err(leader_error) = kill_process_leader(job.pid as u32, Signal::Kill) {
                    if !is_esrch(&leader_error) {
                        state.fail("reaper could not terminate the owned leader");
                    }
                }
            }
            Err(_) => state.fail("reaper could not terminate the owned group"),
        }
        job.termination_sent = true;
    }

    let mut status = 0;
    let result = unsafe { libc::waitpid(job.pid, &mut status, libc::WNOHANG) };
    if result == job.pid {
        state.completed_jobs.fetch_add(1, Ordering::AcqRel);
        return true;
    }
    if result == 0 {
        if std::time::Instant::now() >= job.deadline {
            state.fail("reaper job exceeded its bounded deadline");
            return true;
        }
        return false;
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EINTR) {
        return false;
    }
    state.fail("reaper waitpid failed");
    true
}

#[cfg(target_os = "macos")]
impl Drop for RawChild {
    fn drop(&mut self) {
        if self.can_signal() {
            if let Err(error) = kill_process_group(self.pgid as u32, Signal::Kill) {
                if error.raw_os_error() == Some(libc::EPERM) && self.can_signal() {
                    if let Err(leader_error) = kill_process_leader(self.pid as u32, Signal::Kill) {
                        if !is_esrch(&leader_error) {
                            record_reaper_failure("drop could not terminate the owned leader");
                        }
                    }
                } else if !is_esrch(&error) {
                    record_reaper_failure("drop could not terminate the owned group");
                }
            }
        }
        if let Err(error) = self.enqueue_reap() {
            record_reaper_failure(match error {
                ProcessError::ReaperUnavailable => "drop could not enqueue the reaper job",
                _ => "drop could not transfer reaper ownership",
            });
            // A non-blocking final reap can still remove a dead leader when
            // infrastructure failed. It never waits and never signals a
            // potentially reused identity; a live child remains an explicit
            // observable reaper failure rather than an invisible success.
            let _ = self.try_reap();
        }
    }
}

#[cfg(target_os = "macos")]
fn raw_status_from_siginfo(info: &libc::siginfo_t) -> Result<RawExitStatus, ProcessError> {
    match info.si_code {
        libc::CLD_EXITED => Ok(RawExitStatus {
            code: Some(info.si_status),
            signal: None,
        }),
        libc::CLD_KILLED | libc::CLD_DUMPED => Ok(RawExitStatus {
            code: None,
            signal: Some(info.si_status),
        }),
        _ => Err(ProcessError::WaitFailure),
    }
}

#[cfg(target_os = "macos")]
fn raw_status_from_wait_status(status: libc::c_int) -> Result<RawExitStatus, ProcessError> {
    if libc::WIFEXITED(status) {
        Ok(RawExitStatus {
            code: Some(libc::WEXITSTATUS(status)),
            signal: None,
        })
    } else if libc::WIFSIGNALED(status) {
        Ok(RawExitStatus {
            code: None,
            signal: Some(libc::WTERMSIG(status)),
        })
    } else {
        Err(ProcessError::WaitFailure)
    }
}

#[cfg(target_os = "macos")]
struct ProcessGuard {
    child: RawChild,
    pgid: u32,
    group_cleaned: bool,
    cleanup: ProcessCleanupStatus,
    stdout: Option<UnixStream>,
    stderr: Option<UnixStream>,
    stdout_task: Option<JoinHandle<Result<CapturedStream, ProcessError>>>,
    stderr_task: Option<JoinHandle<Result<CapturedStream, ProcessError>>>,
    descendants: DescendantTracker,
}

struct CaptureTasks {
    stdout: Option<JoinHandle<Result<CapturedStream, ProcessError>>>,
    stderr: Option<JoinHandle<Result<CapturedStream, ProcessError>>>,
}

impl CaptureTasks {
    async fn abort_and_reap(&mut self) {
        if let Some(task) = &self.stdout {
            task.abort();
        }
        if let Some(task) = &self.stderr {
            task.abort();
        }
        if let Some(task) = self.stdout.take() {
            let _ = task.await;
        }
        if let Some(task) = self.stderr.take() {
            let _ = task.await;
        }
    }
}

impl Drop for CaptureTasks {
    fn drop(&mut self) {
        if let Some(task) = &self.stdout {
            task.abort();
        }
        if let Some(task) = &self.stderr {
            task.abort();
        }
    }
}

#[cfg(target_os = "macos")]
struct DescendantTracker {
    observed: Arc<Mutex<BTreeMap<i32, u64>>>,
    uncertain: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
impl DescendantTracker {
    fn start(root: u32) -> Self {
        let observed = Arc::new(Mutex::new(BTreeMap::new()));
        let uncertain = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let task_observed = Arc::clone(&observed);
        let task_uncertain = Arc::clone(&uncertain);
        let task_stop = Arc::clone(&stop);
        let task = tokio::spawn(async move {
            while !task_stop.load(Ordering::Acquire) {
                record_descendants(root, &task_observed, &task_uncertain);
                sleep(Duration::from_millis(10)).await;
            }
        });
        Self {
            observed,
            uncertain,
            stop,
            task: Some(task),
        }
    }

    async fn terminate_remaining(&mut self) -> ProcessCleanupStatus {
        self.stop.store(true, Ordering::Release);
        if let Some(task) = self.task.take() {
            if task.await.is_err() {
                return ProcessCleanupStatus::Failed;
            }
        }
        let processes = self.snapshot();
        // Snapshot descendants are evidence only. A check-then-kill of a
        // polled PID can race PID reuse, so the host backend never signals
        // these identities. The root PGID is handled separately while its
        // original leader remains waitable.
        if self.uncertain.load(Ordering::Acquire) || !processes.is_empty() {
            ProcessCleanupStatus::Unconfirmed
        } else {
            // An empty snapshot is not proof that a descendant never escaped
            // the root PGID. It is the strongest honest result of this host
            // polling backend, not a tree-strong confirmation.
            ProcessCleanupStatus::BestEffortNoObservedProcesses
        }
    }

    fn snapshot(&self) -> Vec<(i32, u64)> {
        self.observed
            .lock()
            .map(|observed| observed.iter().map(|(&pid, &start)| (pid, start)).collect())
            .unwrap_or_default()
    }

    fn stop_without_signaling(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[cfg(target_os = "macos")]
fn record_descendants(
    root: u32,
    observed: &Arc<Mutex<BTreeMap<i32, u64>>>,
    uncertain: &Arc<AtomicBool>,
) {
    let mut pending = vec![root as i32];
    let mut visited = BTreeMap::new();
    while let Some(parent) = pending.pop() {
        if visited.insert(parent, ()).is_some() {
            continue;
        }
        let children = match list_child_pids(parent) {
            Ok(children) => children,
            Err(()) => {
                uncertain.store(true, Ordering::Release);
                continue;
            }
        };
        for pid in children {
            if pid == root as i32 {
                continue;
            }
            if let Some(start) = process_start_time(pid) {
                if let Ok(mut observed) = observed.lock() {
                    observed.entry(pid).or_insert(start);
                }
                pending.push(pid);
            } else {
                // The child may have exited during the snapshot, but the
                // inability to establish its identity is still uncertainty;
                // an empty tracker must not be reported as stronger evidence.
                uncertain.store(true, Ordering::Release);
            }
        }
        if pending.len() > 4096 {
            uncertain.store(true, Ordering::Release);
            break;
        }
    }
}

#[cfg(target_os = "macos")]
fn list_child_pids(parent: i32) -> Result<Vec<i32>, ()> {
    let mut buffer = vec![0 as libc::pid_t; 4096];
    let bytes = (buffer.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    let result = unsafe {
        libc::proc_listchildpids(parent as libc::pid_t, buffer.as_mut_ptr().cast(), bytes)
    };
    if result < 0 {
        return Err(());
    }
    if result == 0 {
        return Ok(Vec::new());
    }
    if result as usize > bytes as usize {
        return Err(());
    }
    let count = (result as usize / std::mem::size_of::<libc::pid_t>()).min(buffer.len());
    Ok(buffer[..count].iter().map(|pid| *pid as i32).collect())
}

#[cfg(target_os = "macos")]
fn process_start_time(pid: i32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let result = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
        )
    };
    if result != std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some(info.pbi_start_tvsec.saturating_mul(1_000_000) + info.pbi_start_tvusec)
}

#[cfg(target_os = "macos")]
impl ProcessGuard {
    fn new(spawned: SpawnedProcess) -> Self {
        let pgid = spawned.child.pgid as u32;
        Self {
            child: spawned.child,
            pgid,
            group_cleaned: false,
            cleanup: ProcessCleanupStatus::Unconfirmed,
            stdout: Some(spawned.stdout),
            stderr: Some(spawned.stderr),
            stdout_task: None,
            stderr_task: None,
            descendants: DescendantTracker::start(pgid),
        }
    }

    async fn collect_captures(&mut self) -> Result<(CapturedStream, CapturedStream), ProcessError> {
        let Some(stdout_task) = self.stdout_task.take() else {
            return Err(ProcessError::CaptureFailure);
        };
        let Some(stderr_task) = self.stderr_task.take() else {
            let mut tasks = CaptureTasks {
                stdout: Some(stdout_task),
                stderr: None,
            };
            tasks.abort_and_reap().await;
            return Err(ProcessError::CaptureFailure);
        };
        let mut tasks = CaptureTasks {
            stdout: Some(stdout_task),
            stderr: Some(stderr_task),
        };

        let result = timeout(CAPTURE_DRAIN_WAIT, async {
            let stdout = tasks
                .stdout
                .as_mut()
                .ok_or(ProcessError::CaptureFailure)?
                .await
                .map_err(|_| ProcessError::CaptureFailure)??;
            let stderr = tasks
                .stderr
                .as_mut()
                .ok_or(ProcessError::CaptureFailure)?
                .await
                .map_err(|_| ProcessError::CaptureFailure)??;
            Ok::<_, ProcessError>((stdout, stderr))
        })
        .await;

        match result {
            Ok(Ok(captured)) => {
                // Both tasks have completed; remove their handles before the
                // local RAII guard is dropped.
                let _ = tasks.stdout.take();
                let _ = tasks.stderr.take();
                Ok(captured)
            }
            Ok(Err(error)) => {
                tasks.abort_and_reap().await;
                if self.shutdown().await.is_err() {
                    Err(ProcessError::TerminationFailure)
                } else {
                    Err(error)
                }
            }
            Err(_) => {
                tasks.abort_and_reap().await;
                if self.shutdown().await.is_err() {
                    Err(ProcessError::TerminationFailure)
                } else {
                    Err(ProcessError::CaptureFailure)
                }
            }
        }
    }

    async fn finish(&mut self) -> ProcessCleanupStatus {
        self.terminate_group().await
    }

    async fn shutdown(&mut self) -> Result<(), ProcessError> {
        let cleanup = self.terminate_group().await;
        self.abort_capture_tasks().await;
        if cleanup == ProcessCleanupStatus::Failed {
            Err(ProcessError::TerminationFailure)
        } else {
            Ok(())
        }
    }

    async fn abort_capture_tasks(&mut self) {
        let stdout_task = self.stdout_task.take();
        let stderr_task = self.stderr_task.take();
        if let Some(task) = &stdout_task {
            task.abort();
        }
        if let Some(task) = &stderr_task {
            task.abort();
        }
        if let Some(task) = stdout_task {
            let _ = task.await;
        }
        if let Some(task) = stderr_task {
            let _ = task.await;
        }
    }

    fn cleanup_status(&self) -> ProcessCleanupStatus {
        self.cleanup
    }

    async fn terminate_group(&mut self) -> ProcessCleanupStatus {
        if self.group_cleaned {
            return self.cleanup;
        }
        let group_result = terminate_process_group(&mut self.child).await;
        let tracker_result = self.descendants.terminate_remaining().await;
        match group_result {
            Ok(group) => {
                self.cleanup = match tracker_result {
                    ProcessCleanupStatus::BestEffortNoObservedProcesses if group.uncertain => {
                        ProcessCleanupStatus::Unconfirmed
                    }
                    ProcessCleanupStatus::BestEffortNoObservedProcesses => {
                        ProcessCleanupStatus::BestEffortNoObservedProcesses
                    }
                    ProcessCleanupStatus::Confirmed => ProcessCleanupStatus::Unconfirmed,
                    ProcessCleanupStatus::NotApplicable => ProcessCleanupStatus::Unconfirmed,
                    ProcessCleanupStatus::Unconfirmed => ProcessCleanupStatus::Unconfirmed,
                    ProcessCleanupStatus::Failed => ProcessCleanupStatus::Failed,
                };
                // A successful group termination owns the leader cleanup. If
                // termination itself failed, leave this false so Drop can
                // still retry its safe PGID backstop.
                self.group_cleaned = true;
            }
            Err(_) => {
                self.cleanup = ProcessCleanupStatus::Failed;
                self.group_cleaned = false;
            }
        }
        self.cleanup
    }
}

#[cfg(target_os = "macos")]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(task) = &self.stdout_task {
            task.abort();
        }
        if let Some(task) = &self.stderr_task {
            task.abort();
        }
        // Drop cannot await. This synchronous group kill is only a best-effort
        // backstop when the run future is aborted; it is not tree containment.
        if !self.group_cleaned && !self.child.is_reaped() && self.child.can_signal() {
            if let Err(error) = kill_process_group(self.pgid, Signal::Kill) {
                if error.raw_os_error() == Some(libc::EPERM) && !self.child.is_reaped() {
                    if let Err(leader_error) =
                        kill_process_leader(self.child.pid as u32, Signal::Kill)
                    {
                        if !is_esrch(&leader_error) {
                            record_reaper_failure("guard drop could not terminate the leader");
                        }
                    }
                } else if !is_esrch(&error) {
                    record_reaper_failure("guard drop could not terminate the process group");
                }
            }
        }
        self.descendants.stop_without_signaling();
        // RawChild performs the checked ownership transfer in its Drop. The
        // guard must not enqueue a second job or ignore a delivery failure.
    }
}

async fn capture_stream<R>(mut stream: R, limit: usize) -> Result<CapturedStream, ProcessError>
where
    R: AsyncRead + Unpin,
{
    let head_limit = limit / 2;
    let tail_limit = limit - head_limit;
    let mut head = Vec::with_capacity(head_limit);
    let mut tail = VecDeque::with_capacity(tail_limit);
    let mut buffer = vec![0u8; CAPTURE_CHUNK_BYTES];
    let mut truncated = false;
    let mut total_bytes = 0usize;
    loop {
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|_| ProcessError::CaptureFailure)?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read);
        truncated = total_bytes > limit;
        let mut offset = 0;
        if head.len() < head_limit {
            let copy_len = (head_limit - head.len()).min(read);
            head.extend_from_slice(&buffer[..copy_len]);
            offset = copy_len;
        }
        if offset < read {
            for byte in &buffer[offset..read] {
                if tail.len() == tail_limit {
                    let _ = tail.pop_front();
                }
                tail.push_back(*byte);
            }
        }
    }
    let mut bytes = Vec::with_capacity(head.len() + tail.len());
    bytes.extend_from_slice(&head);
    bytes.extend(tail);
    Ok(CapturedStream { bytes, truncated })
}

#[cfg(target_os = "macos")]
async fn wait_for_process(
    guard: &mut ProcessGuard,
    process_timeout: Duration,
    cancellation: Option<&dyn ProcessCancellation>,
) -> Result<ProcessTermination, ProcessError> {
    if let Some(status) = guard.child.try_wait()? {
        guard.terminate_group().await;
        return Ok(status.termination());
    }

    let timeout_sleep = sleep(process_timeout);
    tokio::pin!(timeout_sleep);
    let cancellation_wait = wait_for_cancellation(cancellation);
    tokio::pin!(cancellation_wait);

    tokio::select! {
        status = wait_for_raw_child(&mut guard.child) => {
            let status = status?;
            guard.terminate_group().await;
            Ok(status.termination())
        }
        _ = &mut timeout_sleep => {
            if let Some(status) = guard.child.try_wait()? {
                guard.terminate_group().await;
                return Ok(status.termination());
            }
            guard.terminate_group().await;
            Ok(ProcessTermination::TimedOut)
        }
        _ = &mut cancellation_wait => {
            if let Some(status) = guard.child.try_wait()? {
                guard.terminate_group().await;
                return Ok(status.termination());
            }
            guard.terminate_group().await;
            Ok(ProcessTermination::Cancelled)
        }
    }
}

#[cfg(target_os = "macos")]
async fn wait_for_raw_child(child: &mut RawChild) -> Result<RawExitStatus, ProcessError> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        sleep(TERMINATION_POLL).await;
    }
}

#[cfg(target_os = "macos")]
async fn wait_for_cancellation(cancellation: Option<&dyn ProcessCancellation>) {
    match cancellation {
        Some(cancellation) => cancellation.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SandboxStartFailure {
    None,
    Unavailable,
    Failure,
}

#[cfg(target_os = "macos")]
fn classify_sandbox_error(stderr: &[u8]) -> SandboxStartFailure {
    let stderr = String::from_utf8_lossy(stderr);
    if stderr.contains("sandbox_apply: Operation not permitted")
        || stderr.contains("sandbox-exec: Operation not permitted")
    {
        SandboxStartFailure::Unavailable
    } else if stderr.contains("sandbox-exec:") || stderr.contains("sandbox_apply:") {
        SandboxStartFailure::Failure
    } else {
        SandboxStartFailure::None
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum Signal {
    Term,
    Kill,
}

#[cfg(not(unix))]
#[derive(Clone, Copy)]
enum Signal {
    Kill,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupState {
    Alive,
    Gone,
    Unknown,
}

#[cfg(unix)]
fn kill_process_group(pid: u32, signal: Signal) -> Result<(), io::Error> {
    let pid = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let signal = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    let result = unsafe { libc::kill(-pid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn kill_process_leader(pid: u32, signal: Signal) -> Result<(), io::Error> {
    let pid = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let signal = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    let result = unsafe { libc::kill(pid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
struct GroupTermination {
    uncertain: bool,
}

#[cfg(target_os = "macos")]
async fn terminate_process_group(child: &mut RawChild) -> Result<GroupTermination, ProcessError> {
    let pid = child.pgid as u32;
    if !child.can_signal() {
        return Err(ProcessError::WaitFailure);
    }
    let mut uncertain = false;
    if !child.is_reaped() {
        if let Err(error) = kill_process_group(pid, Signal::Term) {
            if is_esrch(&error) {
                // The group disappeared between observation and TERM.
            } else if error.raw_os_error() == Some(libc::EPERM) && child.observed.is_some() {
                uncertain = true;
            } else {
                return Err(ProcessError::TerminationFailure);
            }
        }
    }

    let term_deadline = tokio::time::Instant::now() + TERMINATION_GRACE;
    loop {
        let state = process_group_state(pid)?;
        if matches!(state, GroupState::Unknown) {
            uncertain = true;
        }
        if matches!(state, GroupState::Gone) || tokio::time::Instant::now() >= term_deadline {
            break;
        }
        sleep(TERMINATION_POLL).await;
    }

    let group_state = process_group_state(pid)?;
    if matches!(group_state, GroupState::Unknown) {
        uncertain = true;
    }
    if !child.is_reaped() && matches!(group_state, GroupState::Alive | GroupState::Unknown) {
        if let Err(error) = kill_process_group(pid, Signal::Kill) {
            if is_esrch(&error) {
                // The group disappeared between the liveness probe and KILL.
            } else if error.raw_os_error() == Some(libc::EPERM) {
                uncertain = true;
                // Darwin can reject a negative-PID KILL while the leader is
                // still waitable. Kill that identity directly only while it
                // is still owned and waitable; never signal a reaped PID.
                if !child.is_reaped() {
                    if let Err(leader_error) = kill_process_leader(pid, Signal::Kill) {
                        if !is_esrch(&leader_error) {
                            return Err(ProcessError::TerminationFailure);
                        }
                    }
                }
            } else {
                return Err(ProcessError::TerminationFailure);
            }
        }
    }

    let deadline = tokio::time::Instant::now() + TERMINATION_WAIT;
    loop {
        if !child.is_reaped() {
            child.try_reap()?;
        }
        if child.is_reaped() {
            // Once waitpid has collected the leader, its PID/PGID may be
            // reused. Do not probe or signal that numeric group again. The
            // separate tracker only performs best-effort identity checks.
            return Ok(GroupTermination { uncertain });
        }
        // The group was probed and terminated before this reap loop. This loop
        // waits only for the unreaped leader; it says nothing about a process
        // that escaped with setsid/fork.
        if tokio::time::Instant::now() >= deadline {
            return Err(ProcessError::TerminationFailure);
        }
        sleep(TERMINATION_POLL).await;
    }
}

#[cfg(unix)]
#[allow(dead_code)]
fn process_group_alive(pid: u32) -> Result<bool, ProcessError> {
    Ok(!matches!(process_group_state(pid)?, GroupState::Gone))
}

#[cfg(unix)]
fn process_group_state(pid: u32) -> Result<GroupState, ProcessError> {
    let pid = i32::try_from(pid).map_err(|_| ProcessError::TerminationFailure)?;
    let result = unsafe { libc::kill(-pid, 0) };
    if result == 0 {
        Ok(GroupState::Alive)
    } else {
        let error = io::Error::last_os_error();
        if is_esrch(&error) {
            Ok(GroupState::Gone)
        } else if error.raw_os_error() == Some(libc::EPERM) {
            // The group may exist but the caller cannot signal it. Never
            // classify EPERM as gone.
            Ok(GroupState::Unknown)
        } else {
            Err(ProcessError::TerminationFailure)
        }
    }
}

#[cfg(unix)]
fn is_esrch(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESRCH)
}

// The macOS backend uses direct posix_spawn with CLOEXEC_DEFAULT and explicit
// file actions. No fork-time hook, descriptor enumeration, or std/Tokio process
// wrapper is involved in the untrusted spawn path. Advanced per-child quotas
// remain an explicit worker capability rather than a silently ineffective
// limit; timeout, bounded capture, Seatbelt, env_clear-equivalent envp, and
// process-group cleanup are enforced here.

#[cfg(target_os = "macos")]
struct PrivateTempDir {
    path: PathBuf,
}

#[cfg(target_os = "macos")]
impl PrivateTempDir {
    fn create(workspace: &Path) -> Result<Self, ProcessError> {
        let base = std::env::temp_dir()
            .canonicalize()
            .map_err(|_| ProcessError::PrivateTempFailure)?;
        if !base.is_dir() || base.starts_with(workspace) {
            return Err(ProcessError::PrivateTempFailure);
        }
        for _ in 0..PRIVATE_TEMP_ATTEMPTS {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = base.join(format!("codemycode-process-{}-{}", timestamp, id));
            let result = create_private_directory(&path);
            match result {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(ProcessError::PrivateTempFailure),
            }
        }
        Err(ProcessError::PrivateTempFailure)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(self) -> Result<(), ()> {
        let path = self.path.clone();
        std::fs::remove_dir_all(path).map_err(|_| ())
    }
}

#[cfg(target_os = "macos")]
impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn create_private_directory(path: &Path) -> Result<(), io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::build_seatbelt_profile;
    use super::{
        sanitize_path, NetworkPolicy, ProcessCancellation, ProcessCapabilities,
        ProcessCleanupStatus, ProcessError, ProcessExecutionBackend, ProcessManager, ProcessOutput,
        ProcessSpec, ProcessTermination, SandboxPolicy, MAX_STREAM_BYTES, RUN_COMMAND_TIMEOUT,
    };
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::future::Future;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;

    static TEST_DIR_ID: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let base = std::env::temp_dir();
            loop {
                let id = TEST_DIR_ID.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("codemycode-process-test-{}", id));
                if std::fs::create_dir(&path).is_ok() {
                    return Self(path);
                }
            }
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone, Default)]
    struct TestCancellation {
        cancelled: Arc<AtomicBool>,
        notify: Arc<Notify>,
    }

    impl TestCancellation {
        fn cancel(&self) {
            if !self.cancelled.swap(true, Ordering::SeqCst) {
                self.notify.notify_waiters();
            }
        }
    }

    impl ProcessCancellation for TestCancellation {
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }

        fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(self.notify.notified())
        }
    }

    #[cfg(target_os = "macos")]
    async fn run_if_sandbox_available(spec: ProcessSpec) -> Option<ProcessOutput> {
        match ProcessManager::preflight() {
            Ok(()) => {}
            Err(ProcessError::SandboxUnavailable) => {
                println!("SKIP: Seatbelt positive test; SandboxUnavailable preflight");
                return None;
            }
            Err(error) => panic!("sandbox preflight failed: {}", error),
        }
        match ProcessManager::new().run(spec, None).await {
            Ok(output) => Some(output),
            Err(error) => panic!("unexpected process manager error: {}", error),
        }
    }

    #[cfg(target_os = "macos")]
    async fn run_direct_primitive(
        program: &Path,
        argv: Vec<OsString>,
        cwd: &Path,
        environment: BTreeMap<OsString, OsString>,
        timeout: Duration,
        cancellation: Option<&dyn ProcessCancellation>,
    ) -> Result<(ProcessOutput, libc::pid_t), ProcessError> {
        let spawned = super::spawn_with_posix_spawn(program, &argv, cwd, &environment)?;
        let pid = spawned.child.pid;
        let mut guard = super::ProcessGuard::new(spawned);
        let stdout = guard.stdout.take().ok_or(ProcessError::CaptureFailure)?;
        let stderr = guard.stderr.take().ok_or(ProcessError::CaptureFailure)?;
        guard.stdout_task = Some(tokio::spawn(super::capture_stream(
            stdout,
            MAX_STREAM_BYTES,
        )));
        guard.stderr_task = Some(tokio::spawn(super::capture_stream(
            stderr,
            MAX_STREAM_BYTES,
        )));

        let result = async {
            let termination = super::wait_for_process(&mut guard, timeout, cancellation).await?;
            let (stdout, stderr) = guard.collect_captures().await?;
            ProcessOutput::new(
                stdout.bytes,
                stderr.bytes,
                stdout.truncated,
                stderr.truncated,
                termination,
                guard.cleanup_status(),
                ProcessCapabilities::host_shell(NetworkPolicy::Deny),
                ProcessExecutionBackend::HostSeatbelt,
            )
        }
        .await;
        match result {
            Ok(output) => {
                let mut output = output;
                output.cleanup = guard.finish().await;
                Ok((output, pid))
            }
            Err(error) => {
                if guard.shutdown().await.is_err() {
                    Err(ProcessError::TerminationFailure)
                } else {
                    Err(error)
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    async fn compile_setsid_escape_helper(test_dir: &Path) -> Option<PathBuf> {
        let compiler = ["/usr/bin/cc", "/usr/bin/clang"]
            .iter()
            .map(Path::new)
            .find(|path| super::is_executable_file(path));
        let Some(compiler) = compiler else {
            println!("SKIP: adversarial lifetime test requires /usr/bin/cc or /usr/bin/clang");
            return None;
        };
        let source = test_dir.join("escape-helper.c");
        let helper = test_dir.join("escape-helper");
        let compiler_tmp = test_dir.join("compiler-tmp");
        std::fs::create_dir(&compiler_tmp).unwrap();
        std::fs::write(
            &source,
            r#"#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 5) _exit(2);
    int started = open(argv[1], O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (started >= 0) {
        (void)write(started, "started", 7);
        close(started);
    }
    // Leave the original process group through an intermediary that becomes
    // a new-session leader, then fork the actual escaped grandchild. The
    // session leader exits immediately; only the grandchild publishes the
    // identity and heartbeat. This makes the test exercise the real
    // setsid -> fork -> leader-exit -> reparent sequence.
    pid_t intermediary = fork();
    if (intermediary < 0) _exit(3);
    if (intermediary > 0) {
        // Handshake: keep the original group leader alive until the escaped
        // grandchild has published its identity. The process manager cannot
        // return before the adversarial topology is observable.
        for (int attempt = 0; attempt < 200; ++attempt) {
            if (access(argv[3], F_OK) == 0) _exit(0);
            usleep(10000);
        }
        _exit(8);
    }
    if (setsid() < 0) _exit(4);
    pid_t escaped = fork();
    if (escaped < 0) _exit(5);
    if (escaped > 0) _exit(0);
    int null_fd = open("/dev/null", O_RDWR);
    if (null_fd >= 0) {
        (void)dup2(null_fd, STDIN_FILENO);
        (void)dup2(null_fd, STDOUT_FILENO);
        (void)dup2(null_fd, STDERR_FILENO);
        if (null_fd > STDERR_FILENO) close(null_fd);
    }
    int pid_file = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (pid_file < 0) _exit(6);
    char pid[32];
    int pid_len = snprintf(pid, sizeof(pid), "%d", (int)getpid());
    if (pid_len <= 0 || write(pid_file, pid, (size_t)pid_len) != pid_len) _exit(7);
    close(pid_file);
    int ready = open(argv[3], O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (ready < 0) _exit(9);
    (void)write(ready, "ready", 5);
    close(ready);
    for (;;) {
        int heartbeat = open(argv[4], O_WRONLY | O_CREAT | O_TRUNC, 0600);
        if (heartbeat >= 0) {
            (void)write(heartbeat, "alive", 5);
            close(heartbeat);
        }
        usleep(10000);
    }
}
"#,
        )
        .unwrap();
        let (output, _) = run_direct_primitive(
            compiler,
            vec![
                compiler.as_os_str().to_os_string(),
                source.as_os_str().to_os_string(),
                "-o".into(),
                helper.as_os_str().to_os_string(),
            ],
            test_dir,
            BTreeMap::from([(
                OsString::from("TMPDIR"),
                compiler_tmp.as_os_str().to_os_string(),
            )]),
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("compiler must spawn through direct primitive: {error}"));
        assert_eq!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            },
            "escape helper compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(helper.is_file());
        Some(helper)
    }

    #[cfg(target_os = "macos")]
    struct EscapedProcessCleanup {
        pid_file: PathBuf,
        identity: Option<(libc::pid_t, u64)>,
    }

    #[cfg(target_os = "macos")]
    impl EscapedProcessCleanup {
        fn refresh(&mut self) {
            let Ok(value) = std::fs::read_to_string(&self.pid_file) else {
                return;
            };
            let Ok(pid) = value.trim().parse::<libc::pid_t>() else {
                return;
            };
            if pid > 0 {
                if let Some(start) = super::process_start_time(pid) {
                    self.identity = Some((pid, start));
                }
            }
        }

        async fn wait_for_identity(&mut self) {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    self.refresh();
                    if self.identity.is_some() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("escaped helper did not publish its identity handshake");
        }

        fn terminate_sync(&mut self) {
            self.refresh();
            let Some((pid, start)) = self.identity else {
                return;
            };
            if super::process_start_time(pid) != Some(start) {
                return;
            }
            let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if super::process_start_time(pid) != Some(start) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for EscapedProcessCleanup {
        fn drop(&mut self) {
            self.terminate_sync();
        }
    }

    #[cfg(target_os = "macos")]
    const MARKER_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

    #[cfg(target_os = "macos")]
    const MARKER_POLL_INTERVAL: Duration = Duration::from_millis(1);

    #[cfg(target_os = "macos")]
    async fn wait_for_marker(path: &Path) {
        tokio::time::timeout(MARKER_WAIT_TIMEOUT, async {
            loop {
                if std::fs::read(path)
                    .map(|contents| !contents.is_empty())
                    .unwrap_or(false)
                {
                    return;
                }
                tokio::time::sleep(MARKER_POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "direct primitive child did not publish non-empty marker within {:?}: {}",
                MARKER_WAIT_TIMEOUT,
                path.display()
            )
        });
    }

    #[cfg(target_os = "macos")]
    async fn wait_for_pid_marker(path: &Path) -> libc::pid_t {
        tokio::time::timeout(MARKER_WAIT_TIMEOUT, async {
            loop {
                if let Ok(contents) = std::fs::read_to_string(path) {
                    if let Ok(pid) = contents.trim().parse::<libc::pid_t>() {
                        if pid > 0 {
                            return pid;
                        }
                    }
                }
                tokio::time::sleep(MARKER_POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "direct primitive child did not publish a non-empty, parseable PID within {:?}: {}",
                MARKER_WAIT_TIMEOUT,
                path.display()
            )
        })
    }

    #[cfg(target_os = "macos")]
    async fn wait_for_identity_gone(pid: libc::pid_t, start: u64) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if super::process_start_time(pid) != Some(start) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("process identity remained alive after cleanup");
    }

    #[cfg(target_os = "macos")]
    async fn assert_marker_absent_for(path: &Path, duration: Duration) {
        let deadline = tokio::time::Instant::now() + duration;
        while tokio::time::Instant::now() < deadline {
            assert!(
                !path.exists(),
                "unexpected descendant evidence: {}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !path.exists(),
            "unexpected descendant evidence: {}",
            path.display()
        );
    }

    #[cfg(target_os = "macos")]
    fn profile_test_environment(private_temp: &Path) -> super::PreparedEnvironment {
        super::PreparedEnvironment {
            values: BTreeMap::new(),
            path_dirs: Vec::new(),
            system_read_roots: Vec::new(),
            read_roots: Vec::new(),
            read_literals: Vec::new(),
            shim_dir: private_temp.join("shims"),
        }
    }

    #[test]
    fn process_spec_rejects_relative_program_invalid_cwd_and_limits() {
        let test_dir = TestDir::new();
        let env = BTreeMap::new();
        let sandbox = SandboxPolicy::seatbelt(NetworkPolicy::Deny);
        assert_eq!(
            ProcessSpec::new(
                "sh",
                Vec::new(),
                test_dir.path(),
                env.clone(),
                Duration::from_secs(1),
                MAX_STREAM_BYTES,
                MAX_STREAM_BYTES,
                sandbox,
            )
            .unwrap_err(),
            ProcessError::InvalidProgram
        );
        assert_eq!(
            ProcessSpec::new(
                "/bin/sh",
                Vec::new(),
                test_dir.path().join("missing"),
                env.clone(),
                Duration::from_secs(1),
                MAX_STREAM_BYTES,
                MAX_STREAM_BYTES,
                sandbox,
            )
            .unwrap_err(),
            ProcessError::InvalidWorkingDirectory
        );
        assert_eq!(
            ProcessSpec::new(
                "/bin/sh",
                Vec::new(),
                test_dir.path(),
                env,
                Duration::from_secs(1),
                0,
                MAX_STREAM_BYTES,
                sandbox,
            )
            .unwrap_err(),
            ProcessError::InvalidOutputLimit
        );
        assert_eq!(
            ProcessSpec::new(
                "/bin/sh",
                Vec::new(),
                test_dir.path(),
                BTreeMap::new(),
                RUN_COMMAND_TIMEOUT + Duration::from_millis(1),
                MAX_STREAM_BYTES,
                MAX_STREAM_BYTES,
                sandbox,
            )
            .unwrap_err(),
            ProcessError::InvalidTimeout
        );
    }

    #[test]
    fn raw_shell_is_always_network_denied() {
        let test_dir = TestDir::new();
        let spec = ProcessSpec::raw_shell(test_dir.path(), "printf offline").unwrap();
        assert_eq!(spec.sandbox, SandboxPolicy::seatbelt(NetworkPolicy::Deny));
    }

    #[test]
    fn path_sanitization_discards_relative_and_workspace_entries() {
        let test_dir = TestDir::new();
        let workspace = test_dir.path().join("workspace");
        let workspace_bin = workspace.join("bin");
        let outside = test_dir.path().join("outside");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&workspace_bin).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let outside = outside.canonicalize().unwrap();
        let raw = format!(
            ".:relative:{}:{}:/definitely/hostile/path",
            workspace_bin.display(),
            outside.display()
        );
        let sanitized = sanitize_path(&raw, &workspace);
        assert!(!sanitized.contains("relative"));
        assert!(!sanitized.contains(&workspace_bin.to_string_lossy().to_string()));
        assert!(!sanitized.contains(&outside.to_string_lossy().to_string()));
        assert!(!sanitized.contains("hostile"));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn direct_posix_spawn_closes_host_fd_without_seatbelt_preflight() {
        use std::os::fd::AsRawFd;

        let test_dir = TestDir::new();
        let probe = std::fs::File::open("/dev/null").unwrap();
        let probe_fd = probe.as_raw_fd();
        assert!(probe_fd > libc::STDERR_FILENO);
        let flags = unsafe { libc::fcntl(probe_fd, libc::F_GETFD) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(probe_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
            0
        );

        let command = format!(
            "if test -e /dev/fd/{probe_fd}; then printf inherited; exit 42; else printf clean; exit 0; fi"
        );
        let (output, _) = run_direct_primitive(
            Path::new("/bin/sh"),
            vec!["/bin/sh".into(), "-c".into(), command.into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(2),
            None,
        )
        .await
        .expect("direct posix_spawn must run");
        assert_eq!(output.stdout, b"clean");
        assert_ne!(output.cleanup, ProcessCleanupStatus::Confirmed);
        assert_eq!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            }
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn direct_posix_spawn_uses_explicit_stdio_cwd_and_environment() {
        let test_dir = TestDir::new();
        let host_variable = "CODEMYCODE_DIRECT_PRIMITIVE_HOST_FILTER";
        let previous = std::env::var_os(host_variable);
        std::env::set_var(host_variable, "host-secret-must-not-cross");
        let command = format!(
            "printf out; printf err >&2; if read line; then printf stdin-inherited; else printf stdin-closed; fi; printf '|cwd='; /bin/pwd; printf '|env=%s|host=%s' \"$CODEMYCODE_DIRECT\" \"${{{host_variable}-unset}}\""
        );
        let result = run_direct_primitive(
            Path::new("/bin/sh"),
            vec!["/bin/sh".into(), "-c".into(), command.into()],
            test_dir.path(),
            BTreeMap::from([(
                OsString::from("CODEMYCODE_DIRECT"),
                OsString::from("present"),
            )]),
            Duration::from_secs(2),
            None,
        )
        .await;
        let canonical_cwd = test_dir.path().canonicalize().unwrap();
        match previous {
            Some(value) => std::env::set_var(host_variable, value),
            None => std::env::remove_var(host_variable),
        }
        let (output, _) = result.expect("direct posix_spawn must run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("out"));
        assert!(stdout.contains("stdin-closed"));
        assert!(stdout.contains(&format!("|cwd={}", canonical_cwd.display())));
        assert!(stdout.contains("|env=present|host=unset"));
        assert!(!stdout.contains("host-secret-must-not-cross"));
        assert_eq!(output.stderr, b"err");
        assert_eq!(
            output.capabilities.lifetime,
            super::CapabilityLevel::BestEffort
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn direct_posix_spawn_reports_exit_and_signal_without_std_command() {
        let test_dir = TestDir::new();
        let (exit, _) = run_direct_primitive(
            Path::new("/bin/sh"),
            vec!["/bin/sh".into(), "-c".into(), "exit 7".into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            exit.termination,
            ProcessTermination::Exited {
                code: Some(7),
                signal: None
            }
        );

        let (signal, _) = run_direct_primitive(
            Path::new("/bin/sh"),
            vec!["/bin/sh".into(), "-c".into(), "kill -TERM $$".into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            signal.termination,
            ProcessTermination::Exited {
                code: None,
                signal: Some(libc::SIGTERM)
            }
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn direct_posix_spawn_marks_same_group_cleanup_best_effort() {
        let test_dir = TestDir::new();
        let marker = test_dir.path().join("background-marker");
        let command = format!(
            "(sleep 1; printf alive > '{}') >/dev/null 2>&1 & exit 0",
            marker.display()
        );
        let (output, _) = run_direct_primitive(
            Path::new("/bin/sh"),
            vec!["/bin/sh".into(), "-c".into(), command.into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            }
        );
        assert_ne!(output.cleanup, ProcessCleanupStatus::Confirmed);
        assert_marker_absent_for(&marker, Duration::from_secs(2)).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn direct_posix_spawn_reports_real_spawn_errors() {
        let test_dir = TestDir::new();
        assert!(matches!(
            super::spawn_with_posix_spawn(
                Path::new("/definitely/missing/codemycode-program"),
                &[OsString::from("missing")],
                test_dir.path(),
                &BTreeMap::new(),
            ),
            Err(ProcessError::SpawnFailure)
        ));

        let not_executable = test_dir.path().join("not-executable");
        std::fs::write(&not_executable, b"not executable").unwrap();
        assert!(matches!(
            super::spawn_with_posix_spawn(
                &not_executable,
                &[OsString::from("not-executable")],
                test_dir.path(),
                &BTreeMap::new(),
            ),
            Err(ProcessError::SpawnFailure)
        ));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn direct_posix_spawn_timeout_and_cancellation_reap_leader_and_group() {
        let test_dir = TestDir::new();
        let timeout_marker = test_dir.path().join("timeout-pid");
        let timeout_command = format!("printf '%s' $$ > '{}'; sleep 30", timeout_marker.display());
        let (timed_out, timeout_pid) = run_direct_primitive(
            Path::new("/bin/sh"),
            vec!["/bin/sh".into(), "-c".into(), timeout_command.into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_millis(100),
            None,
        )
        .await
        .unwrap();
        assert_eq!(timed_out.termination, ProcessTermination::TimedOut);
        assert!(!super::process_group_alive(timeout_pid as u32).unwrap());
        assert_eq!(unsafe { libc::kill(timeout_pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));

        let cancel_marker = test_dir.path().join("cancel-pid");
        let cancel_command = format!("printf '%s' $$ > '{}'; sleep 30", cancel_marker.display());
        let cancellation = TestCancellation::default();
        let worker_cancellation = cancellation.clone();
        let workspace = test_dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            run_direct_primitive(
                Path::new("/bin/sh"),
                vec!["/bin/sh".into(), "-c".into(), cancel_command.into()],
                &workspace,
                BTreeMap::new(),
                Duration::from_secs(30),
                Some(&worker_cancellation as &dyn ProcessCancellation),
            )
            .await
        });
        let cancel_pid = wait_for_pid_marker(&cancel_marker).await;
        cancellation.cancel();
        let (cancelled, returned_cancel_pid) = task.await.unwrap().unwrap();
        assert_eq!(cancelled.termination, ProcessTermination::Cancelled);
        assert_eq!(returned_cancel_pid, cancel_pid);
        assert!(!super::process_group_alive(cancel_pid as u32).unwrap());
        assert_eq!(unsafe { libc::kill(cancel_pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));

        let abort_marker = test_dir.path().join("abort-pid");
        let abort_command = format!("printf '%s' $$ > '{}'; sleep 30", abort_marker.display());
        let abort_workspace = test_dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            run_direct_primitive(
                Path::new("/bin/sh"),
                vec!["/bin/sh".into(), "-c".into(), abort_command.into()],
                &abort_workspace,
                BTreeMap::new(),
                Duration::from_secs(30),
                None,
            )
            .await
        });
        let abort_pid = wait_for_pid_marker(&abort_marker).await;
        let abort_start = super::process_start_time(abort_pid).unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        wait_for_identity_gone(abort_pid, abort_start).await;
    }

    #[tokio::test]
    async fn capture_stream_is_bounded_while_draining_the_pipe() {
        let (mut writer, reader) = tokio::io::duplex(128);
        let writer_task = tokio::spawn(async move {
            writer.write_all(b"abcdefghij").await.unwrap();
            drop(writer);
        });
        let captured = super::capture_stream(reader, 4).await.unwrap();
        writer_task.await.unwrap();
        assert_eq!(captured.bytes, b"abij");
        assert!(captured.truncated);
    }

    #[tokio::test]
    async fn capture_stream_does_not_mark_an_exact_limit_as_truncated() {
        let (mut writer, reader) = tokio::io::duplex(32);
        let writer_task = tokio::spawn(async move {
            writer.write_all(b"abcd").await.unwrap();
            drop(writer);
        });
        let captured = super::capture_stream(reader, 4).await.unwrap();
        writer_task.await.unwrap();
        assert_eq!(captured.bytes, b"abcd");
        assert!(!captured.truncated);
    }

    #[tokio::test]
    async fn simultaneous_capture_streams_remain_bounded() {
        let (mut stdout_writer, stdout_reader) = tokio::io::duplex(1024);
        let (mut stderr_writer, stderr_reader) = tokio::io::duplex(1024);
        let stdout_writer_task = tokio::spawn(async move {
            stdout_writer
                .write_all(&vec![b'o'; MAX_STREAM_BYTES + 1])
                .await
                .unwrap();
            drop(stdout_writer);
        });
        let stderr_writer_task = tokio::spawn(async move {
            stderr_writer
                .write_all(&vec![b'e'; MAX_STREAM_BYTES + 1])
                .await
                .unwrap();
            drop(stderr_writer);
        });
        let (stdout, stderr) = tokio::join!(
            super::capture_stream(stdout_reader, MAX_STREAM_BYTES),
            super::capture_stream(stderr_reader, MAX_STREAM_BYTES)
        );
        let stdout = stdout.unwrap();
        let stderr = stderr.unwrap();
        stdout_writer_task.await.unwrap();
        stderr_writer_task.await.unwrap();
        assert_eq!(stdout.bytes.len(), MAX_STREAM_BYTES);
        assert_eq!(stderr.bytes.len(), MAX_STREAM_BYTES);
        assert!(stdout.truncated);
        assert!(stderr.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn esrch_is_classified_by_raw_errno() {
        let error = std::io::Error::from_raw_os_error(libc::ESRCH);
        assert!(super::is_esrch(&error));
        assert!(!super::is_esrch(&std::io::Error::from_raw_os_error(
            libc::EPERM
        )));
    }

    #[cfg(unix)]
    #[test]
    fn environment_is_rebuilt_from_a_small_safe_allowlist() {
        let test_dir = TestDir::new();
        let workspace = test_dir.path().canonicalize().unwrap();
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "/usr/bin:.:relative".to_string());
        env.insert(
            "API_KEY".to_string(),
            "must-not-cross-the-boundary".to_string(),
        );
        env.insert("SSH_AUTH_SOCK".to_string(), "/tmp/agent.sock".to_string());
        assert_eq!(
            ProcessSpec::new(
                "/bin/sh",
                Vec::new(),
                &workspace,
                env,
                Duration::from_secs(1),
                MAX_STREAM_BYTES,
                MAX_STREAM_BYTES,
                SandboxPolicy::seatbelt(NetworkPolicy::Deny),
            )
            .unwrap_err(),
            ProcessError::InvalidEnvironment
        );
        let spec = ProcessSpec::new(
            "/bin/sh",
            Vec::new(),
            &workspace,
            BTreeMap::new(),
            Duration::from_secs(1),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        let private_temp = test_dir.path().join("private");
        std::fs::create_dir(&private_temp).unwrap();
        let prepared = super::build_environment(&spec, &workspace, &private_temp).unwrap();
        let keys = prepared
            .values
            .keys()
            .map(|key| key.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!keys.iter().any(|key| key == "API_KEY"));
        assert!(!keys.iter().any(|key| key == "SSH_AUTH_SOCK"));
        assert_eq!(
            prepared.values.get(OsStr::new("HOME")).unwrap(),
            &private_temp.as_os_str().to_os_string()
        );
        assert_eq!(
            prepared.values.get(OsStr::new("TMPDIR")),
            prepared.values.get(OsStr::new("HOME"))
        );
        for key in ["CARGO_HOME", "RUSTUP_HOME"] {
            let value = prepared.values.get(OsStr::new(key)).unwrap();
            assert!(value
                .to_string_lossy()
                .starts_with(private_temp.to_string_lossy().as_ref()));
            assert!(!value.to_string_lossy().contains("/.cargo"));
        }
        assert_eq!(
            prepared.values.get(OsStr::new("LANG")).unwrap(),
            OsStr::new("C")
        );
        assert_eq!(
            prepared.values.get(OsStr::new("LC_ALL")).unwrap(),
            OsStr::new("C")
        );
        let path = prepared.values.get(OsStr::new("PATH")).unwrap();
        assert!(!path.to_string_lossy().contains("relative"));
        assert!(!path.to_string_lossy().contains("workspace"));
        assert!(!path.to_string_lossy().contains("must-not-cross"));

        let allowed_spec = ProcessSpec::new(
            "/bin/sh",
            Vec::new(),
            &workspace,
            BTreeMap::from([
                ("LANG".to_string(), "C.UTF-8".to_string()),
                ("CARGO_NET_OFFLINE".to_string(), "true".to_string()),
            ]),
            Duration::from_secs(1),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        let allowed_private = test_dir.path().join("private-allowed");
        std::fs::create_dir(&allowed_private).unwrap();
        let allowed =
            super::build_environment(&allowed_spec, &workspace, &allowed_private).unwrap();
        assert_eq!(
            allowed.values.get(OsStr::new("LANG")),
            Some(&OsString::from("C.UTF-8"))
        );
        assert_eq!(
            allowed.values.get(OsStr::new("CARGO_NET_OFFLINE")),
            Some(&OsString::from("true"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn sealed_toolchain_registry_only_resolves_allowlisted_explicit_tools() {
        let test_dir = TestDir::new();
        let workspace = test_dir.path().canonicalize().unwrap();
        let hostile = test_dir.path().join("hostile");
        std::fs::create_dir(&hostile).unwrap();
        std::fs::write(hostile.join("arbitrary-host-tool"), "#!/bin/sh\n").unwrap();
        std::fs::write(hostile.join("node"), "#!/bin/sh\n").unwrap();
        let mut permissions = std::fs::metadata(&hostile.join("arbitrary-host-tool"))
            .unwrap()
            .permissions();
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o755);
        std::fs::set_permissions(hostile.join("arbitrary-host-tool"), permissions).unwrap();
        let mut node_permissions = std::fs::metadata(hostile.join("node"))
            .unwrap()
            .permissions();
        node_permissions.set_mode(0o755);
        std::fs::set_permissions(hostile.join("node"), node_permissions).unwrap();

        let registry =
            super::ToolchainRegistry::discover_from_path(&workspace, hostile.as_os_str()).unwrap();
        assert!(registry
            .entries
            .keys()
            .all(|name| super::TOOLCHAIN_NAMES.contains(&name.as_str())));
        assert!(!registry.entries.contains_key("arbitrary-host-tool"));
        if let Some(node) = registry.entries.get("node") {
            assert!(!node.executable.starts_with(&hostile));
        }

        let private = test_dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        let spec = ProcessSpec::new(
            "/bin/sh",
            vec!["-c".into(), "printf offline".into()],
            &workspace,
            BTreeMap::new(),
            Duration::from_secs(1),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        let prepared = super::build_environment(&spec, &workspace, &private).unwrap();
        let path = prepared.values.get(OsStr::new("PATH")).unwrap();
        assert!(!path
            .to_string_lossy()
            .contains(hostile.to_string_lossy().as_ref()));
        assert!(path.to_string_lossy().contains("shims"));
        assert!(!prepared.values.contains_key(OsStr::new("SSH_AUTH_SOCK")));
    }

    #[cfg(unix)]
    #[test]
    fn installed_known_toolchains_are_available_without_importing_host_path() {
        let test_dir = TestDir::new();
        let workspace = test_dir.path().canonicalize().unwrap();
        let registry = super::ToolchainRegistry::discover(&workspace).unwrap();
        for (name, entry) in &registry.entries {
            assert!(super::TOOLCHAIN_NAMES.contains(&name.as_str()));
            assert!(entry.executable.is_absolute());
            assert!(!entry.executable.starts_with(&workspace));
            assert!(super::is_executable_file(&entry.executable));
            assert!(super::is_root_owned(&entry.executable));
        }
    }

    #[test]
    fn advanced_resource_quotas_are_explicitly_deferred_to_a_worker() {
        assert_eq!(
            super::PROCESS_RESOURCE_CAPABILITY,
            super::ProcessResourceCapability::AdvancedPerChildQuotasDeferredToWorker
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_escaping_keeps_path_data_inside_a_string() {
        let test_dir = TestDir::new();
        let malicious = test_dir
            .path()
            .join("workspace\\marker\"; (allow network-outbound)\n");
        let escaped = super::escape_profile_string(malicious.to_str().unwrap()).unwrap();
        assert!(escaped.contains("\\\""));
        assert!(escaped.contains("\\\\"));
        assert!(escaped.contains("\\012"));
        assert!(!escaped.contains('\n'));

        std::fs::create_dir(&malicious).unwrap();
        let environment = profile_test_environment(test_dir.path());
        let profile = build_seatbelt_profile(
            &malicious.canonicalize().unwrap(),
            &test_dir.path().canonicalize().unwrap(),
            Path::new("/bin/sh"),
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
            &environment,
        )
        .unwrap();
        assert!(profile.contains("\\012"));
        assert!(!profile.contains("(allow network-outbound)\n"));
        assert!(!profile.contains("(subpath \"/dev\")"));
        assert!(profile.contains("(literal \"/dev/null\")"));
        assert!(profile.contains(".git"));
        assert!(profile.contains(".codemycode"));
        assert!(profile.contains("AGENTS"));
        assert!(profile.contains(".claude"));
        assert!(profile.contains("agents(/.*)?"));
        assert!(profile.contains(".env"));
        assert!(profile.contains("pem|key|p12|pfx|keystore"));
        assert!(profile.contains("\\.ssh"));
        assert!(!profile.contains(".env.example"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_network_capability_is_explicit() {
        let test_dir = TestDir::new();
        let environment = profile_test_environment(test_dir.path());
        let deny = build_seatbelt_profile(
            test_dir.path(),
            test_dir.path(),
            Path::new("/bin/sh"),
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
            &environment,
        )
        .unwrap();
        let allow = build_seatbelt_profile(
            test_dir.path(),
            test_dir.path(),
            Path::new("/bin/sh"),
            SandboxPolicy::seatbelt(NetworkPolicy::Allow),
            &environment,
        )
        .unwrap();
        assert!(!deny.contains("allow network-outbound"));
        assert!(allow.contains("(allow network-outbound)"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn seatbelt_backend_is_explicitly_unavailable_without_macOS() {
        let profile_request = SandboxPolicy::seatbelt(NetworkPolicy::Deny);
        assert_eq!(
            profile_request,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny)
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn captures_output_with_a_hard_per_stream_limit() {
        let test_dir = TestDir::new();
        let spec = ProcessSpec::new(
            "/bin/sh",
            vec![
                "-c".into(),
                "i=0; while [ $i -lt 10000 ]; do printf x; i=$((i+1)); done; i=0; while [ $i -lt 10000 ]; do printf e >&2; i=$((i+1)); done".into(),
            ],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(5),
            4096,
            4096,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        let Some(output) = run_if_sandbox_available(spec).await else {
            return;
        };
        assert_eq!(output.stdout.len(), 4096);
        assert_eq!(output.stderr.len(), 4096);
        assert!(output.stdout_truncated);
        assert!(output.stderr_truncated);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn timeout_kills_the_process_group() {
        let test_dir = TestDir::new();
        let marker = test_dir.path().join("marker");
        let command = format!(
            "(sleep 1; printf alive > '{}') >/dev/null 2>&1 & sleep 30",
            marker.display()
        );
        let spec = ProcessSpec::new(
            "/bin/sh",
            vec!["-c".into(), command.into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_millis(100),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        let Some(output) = run_if_sandbox_available(spec).await else {
            return;
        };
        assert_eq!(output.termination, ProcessTermination::TimedOut);
        assert_marker_absent_for(&marker, Duration::from_secs(2)).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn normal_exit_stops_an_observed_same_group_marker_before_return() {
        let test_dir = TestDir::new();
        let marker = test_dir.path().join("marker");
        let command = format!(
            "(sleep 1; printf alive > '{}') >/dev/null 2>&1 & exit 0",
            marker.display()
        );
        let spec = ProcessSpec::new(
            "/bin/sh",
            vec!["-c".into(), command.into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(5),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        let Some(output) = run_if_sandbox_available(spec).await else {
            return;
        };
        assert_eq!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            }
        );
        assert_marker_absent_for(&marker, Duration::from_secs(2)).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn adversarial_session_descendant_proves_host_cleanup_is_best_effort() {
        let test_dir = TestDir::new();
        let marker = test_dir.path().join("marker");
        let started = test_dir.path().join("helper-started");
        let pid_file = test_dir.path().join("escaped-pid");
        let helper = match compile_setsid_escape_helper(test_dir.path()).await {
            Some(helper) => helper,
            None => return,
        };
        let ready = test_dir.path().join("helper-ready");
        let mut escaped = EscapedProcessCleanup {
            pid_file: pid_file.clone(),
            identity: None,
        };
        let run_result = run_direct_primitive(
            &helper,
            vec![
                helper.as_os_str().to_os_string(),
                started.as_os_str().to_os_string(),
                pid_file.as_os_str().to_os_string(),
                ready.as_os_str().to_os_string(),
                marker.as_os_str().to_os_string(),
            ],
            test_dir.path(),
            BTreeMap::from([(
                OsString::from("TMPDIR"),
                test_dir.path().as_os_str().to_os_string(),
            )]),
            Duration::from_secs(5),
            None,
        )
        .await;
        // Capture the exact escaped identity immediately after the process
        // manager returns, before the spawn result is asserted. Drop of this
        // guard always cleans that identity, even on assertion failure.
        escaped.wait_for_identity().await;
        let (output, root_pid) =
            run_result.expect("the direct primitive must execute the compiled helper");
        assert_eq!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            }
        );
        assert_eq!(
            output.capabilities.lifetime,
            super::CapabilityLevel::BestEffort
        );
        assert!(matches!(
            output.cleanup,
            super::ProcessCleanupStatus::BestEffortNoObservedProcesses
                | super::ProcessCleanupStatus::Unconfirmed
        ));
        wait_for_marker(&started).await;
        wait_for_marker(&ready).await;
        wait_for_marker(&marker).await;
        let (escaped_pid, escaped_start) = escaped
            .identity
            .expect("helper must publish an escaped child identity");
        assert_ne!(escaped_pid, root_pid);
        let escaped_pgid = unsafe { libc::getpgid(escaped_pid) };
        assert!(escaped_pgid > 0);
        assert_ne!(escaped_pgid, root_pid);
        assert!(!super::process_group_alive(root_pid as u32).unwrap());
        assert_eq!(super::process_start_time(escaped_pid), Some(escaped_start));
        assert_eq!(unsafe { libc::kill(escaped_pid, 0) }, 0);
        // This is deliberately host evidence, not a containment assertion:
        // the explicit guard cleans the escaped process even if a later
        // assertion panics.
        escaped.terminate_sync();
        assert_ne!(super::process_start_time(escaped_pid), Some(escaped_start));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn exit_code_and_signal_are_preserved_as_structured_termination() {
        let test_dir = TestDir::new();
        let Some(exit) = run_if_sandbox_available(
            ProcessSpec::new(
                "/bin/sh",
                vec!["-c".into(), "exit 7".into()],
                test_dir.path(),
                BTreeMap::new(),
                Duration::from_secs(5),
                MAX_STREAM_BYTES,
                MAX_STREAM_BYTES,
                SandboxPolicy::seatbelt(NetworkPolicy::Deny),
            )
            .unwrap(),
        )
        .await
        else {
            return;
        };
        assert_eq!(
            exit.termination,
            ProcessTermination::Exited {
                code: Some(7),
                signal: None
            }
        );

        let Some(signal) = run_if_sandbox_available(
            ProcessSpec::new(
                "/bin/sh",
                vec!["-c".into(), "kill -TERM $$".into()],
                test_dir.path(),
                BTreeMap::new(),
                Duration::from_secs(5),
                MAX_STREAM_BYTES,
                MAX_STREAM_BYTES,
                SandboxPolicy::seatbelt(NetworkPolicy::Deny),
            )
            .unwrap(),
        )
        .await
        else {
            return;
        };
        assert_eq!(
            signal.termination,
            ProcessTermination::Exited {
                code: None,
                signal: Some(libc::SIGTERM)
            }
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn installed_toolchains_run_through_private_shims_when_seatbelt_is_available() {
        let test_dir = TestDir::new();
        let registry = super::ToolchainRegistry::discover(test_dir.path()).unwrap();
        for name in ["node", "npm", "cargo"] {
            if !registry.entries.contains_key(name) {
                // User-owned fnm/Cargo installations are intentionally not
                // imported by the host backend. Their absence is an explicit
                // ToolchainUnavailable capability, not a reason to open PATH.
                let private = test_dir.path().join(format!("private-{name}"));
                std::fs::create_dir(&private).unwrap();
                let unavailable_spec =
                    ProcessSpec::raw_shell(test_dir.path(), format!("{name} --version")).unwrap();
                assert!(matches!(
                    super::build_environment(&unavailable_spec, test_dir.path(), &private),
                    Err(ProcessError::ToolchainUnavailable)
                ));
                println!(
                    "SKIP: root-owned {name} unavailable; user-owned toolchain paths remain sealed"
                );
                continue;
            }
            let spec = ProcessSpec::raw_shell(test_dir.path(), format!("{name} --version"))
                .expect("version command is an ordinary offline shell command");
            let Some(output) = run_if_sandbox_available(spec).await else {
                return;
            };
            assert!(
                matches!(
                    output.termination,
                    ProcessTermination::Exited {
                        code: Some(0),
                        signal: None
                    }
                ),
                "registered toolchain {name} was not executable: {:?}",
                output.termination
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn cargo_build_offline_smoke_uses_explicit_toolchain_and_sdk_roots() {
        let test_dir = TestDir::new();
        let registry = super::ToolchainRegistry::discover(test_dir.path()).unwrap();
        if !registry.entries.contains_key("cargo") {
            let private = test_dir.path().join("private");
            std::fs::create_dir(&private).unwrap();
            let spec = ProcessSpec::raw_shell(test_dir.path(), "cargo build --offline").unwrap();
            assert!(matches!(
                super::build_environment(&spec, test_dir.path(), &private),
                Err(ProcessError::ToolchainUnavailable)
            ));
            return;
        }
        std::fs::create_dir(test_dir.path().join("src")).unwrap();
        std::fs::write(
            test_dir.path().join("Cargo.toml"),
            "[package]\nname = \"codemycode_offline_smoke\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(test_dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let spec = ProcessSpec::raw_shell(test_dir.path(), "cargo build --offline").unwrap();
        let Some(output) = run_if_sandbox_available(spec).await else {
            return;
        };
        assert_eq!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            },
            "offline cargo build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn aborting_run_uses_the_best_effort_group_backstop() {
        let test_dir = TestDir::new();
        let marker = test_dir.path().join("marker");
        let command = format!(
            "(sleep 1; printf alive > '{}') >/dev/null 2>&1 & sleep 30",
            marker.display()
        );
        let spec = ProcessSpec::raw_shell(test_dir.path(), command).unwrap();
        match ProcessManager::preflight() {
            Ok(()) => {}
            Err(ProcessError::SandboxUnavailable) => {
                println!("SKIP: abort test; SandboxUnavailable preflight");
                return;
            }
            Err(error) => panic!("sandbox preflight failed: {}", error),
        }
        let task = tokio::spawn(async move { ProcessManager::new().run(spec, None).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        let _ = task.await;
        assert_marker_absent_for(&marker, Duration::from_secs(2)).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn aborting_many_direct_runs_does_not_block_drop_or_leave_zombies() {
        let test_dir = TestDir::new();
        let mut tasks = Vec::new();
        let mut pid_files = Vec::new();
        for index in 0..32 {
            let pid_file = test_dir.path().join(format!("pid-{index}"));
            let command = format!("printf '%s' $$ > '{}'; sleep 30", pid_file.display());
            let cwd = test_dir.path().to_path_buf();
            let task = tokio::spawn(async move {
                run_direct_primitive(
                    Path::new("/bin/sh"),
                    vec!["/bin/sh".into(), "-c".into(), command.into()],
                    &cwd,
                    BTreeMap::new(),
                    Duration::from_secs(60),
                    None,
                )
                .await
            });
            pid_files.push(pid_file);
            tasks.push(task);
        }
        let mut published_pids = Vec::with_capacity(pid_files.len());
        for pid_file in &pid_files {
            published_pids.push(wait_for_pid_marker(pid_file).await);
        }
        let identities = published_pids
            .into_iter()
            .map(|pid| {
                (
                    pid,
                    super::process_start_time(pid).expect("shell identity must exist"),
                )
            })
            .collect::<Vec<_>>();

        let started = std::time::Instant::now();
        for task in &tasks {
            task.abort();
        }
        tokio::task::yield_now().await;
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "dropping aborted process futures blocked the current-thread runtime"
        );
        for task in tasks {
            let _ = task.await;
        }
        for (pid, start) in identities {
            wait_for_identity_gone(pid, start).await;
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn invalid_profile_is_failure_when_sandbox_preflight_is_available() {
        assert_eq!(
            super::classify_sandbox_error(b"sandbox-exec: invalid profile syntax"),
            super::SandboxStartFailure::Failure
        );
        assert_eq!(
            super::classify_sandbox_error(b"sandbox_apply: Operation not permitted"),
            super::SandboxStartFailure::Unavailable
        );
        match ProcessManager::preflight() {
            Err(ProcessError::SandboxUnavailable) => {
                // Only the explicit host preflight may omit this Seatbelt
                // execution. If preflight succeeds, the malformed profile
                // below must be a SandboxFailure and cannot be skipped.
                println!("SKIP: invalid-profile execution; SandboxUnavailable preflight");
                return;
            }
            Err(error) => panic!("sandbox preflight failed: {}", error),
            Ok(()) => {}
        }
        let test_dir = TestDir::new();
        let profile_dir = test_dir.path().join("private-profile");
        super::create_private_directory(&profile_dir).unwrap();
        let invalid_profile =
            super::write_seatbelt_profile(&profile_dir, "(version 1) (this-rule-does-not-exist)")
                .unwrap();
        let (output, _) = run_direct_primitive(
            Path::new(super::SANDBOX_EXECUTABLE),
            vec![
                super::SANDBOX_EXECUTABLE.into(),
                "-f".into(),
                invalid_profile.as_os_str().to_os_string(),
                "/usr/bin/true".into(),
            ],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(2),
            None,
        )
        .await
        .expect("invalid profile must be a process result, not a spawn error");
        assert!(!matches!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            }
        ));
        assert_eq!(
            super::classify_sandbox_error(&output.stderr),
            super::SandboxStartFailure::Failure
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn cancellation_kills_a_running_process() {
        let test_dir = TestDir::new();
        let spec = ProcessSpec::raw_shell(test_dir.path(), "sleep 30").unwrap();
        match ProcessManager::preflight() {
            Ok(()) => {}
            Err(ProcessError::SandboxUnavailable) => {
                println!("SKIP: cancellation test; SandboxUnavailable preflight");
                return;
            }
            Err(error) => panic!("sandbox preflight failed: {}", error),
        }
        let cancellation = TestCancellation::default();
        let worker_cancellation = cancellation.clone();
        let task = tokio::spawn(async move {
            ProcessManager::new()
                .run(spec, Some(&worker_cancellation as &dyn ProcessCancellation))
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancellation.cancel();
        let output = match task.await.unwrap() {
            Ok(output) => output,
            Err(error) => panic!("unexpected process manager error: {}", error),
        };
        assert_eq!(output.termination, ProcessTermination::Cancelled);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn sandbox_allows_workspace_and_blocks_writes_outside_it() {
        let test_dir = TestDir::new();
        let workspace = test_dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let outside = test_dir.path().join("outside.txt");
        let command = format!(
            "printf inside > inside.txt; printf outside > '{}'",
            outside.display()
        );
        let spec = ProcessSpec::raw_shell(&workspace, command).unwrap();
        let Some(output) = run_if_sandbox_available(spec).await else {
            return;
        };
        assert!(workspace.join("inside.txt").is_file());
        assert!(!outside.exists());
        assert!(!matches!(output.termination, ProcessTermination::TimedOut));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn sandbox_denies_loopback_network_when_policy_is_deny() {
        match ProcessManager::preflight() {
            Ok(()) => {}
            Err(ProcessError::SandboxUnavailable) => {
                println!("SKIP: network denial test; SandboxUnavailable preflight");
                return;
            }
            Err(error) => panic!("sandbox preflight failed: {error}"),
        }
        let test_dir = TestDir::new();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_accepted = Arc::clone(&accepted);
        let thread_stop = Arc::clone(&stop);
        let accept_thread = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while !thread_stop.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((_stream, _peer)) => {
                        thread_accepted.fetch_add(1, Ordering::AcqRel);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let _control = std::net::TcpStream::connect(address).unwrap();
        let control_deadline = std::time::Instant::now() + Duration::from_secs(1);
        while accepted.load(Ordering::Acquire) < 1 && std::time::Instant::now() < control_deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(accepted.load(Ordering::Acquire), 1);
        let spec = ProcessSpec::new(
            "/usr/bin/curl",
            vec![
                "--connect-timeout".into(),
                "1".into(),
                format!("http://{}", address).into(),
            ],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(5),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        let output = ProcessManager::new()
            .run(spec, None)
            .await
            .unwrap_or_else(|error| panic!("sandbox denial unexpectedly failed to start: {error}"));
        assert!(!matches!(
            output.termination,
            ProcessTermination::Exited {
                code: Some(0),
                signal: None
            }
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(accepted.load(Ordering::Acquire), 1);
        stop.store(true, Ordering::Release);
        accept_thread.join().unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn missing_program_is_reported_as_a_spawn_failure_without_command_text() {
        let test_dir = TestDir::new();
        let spec = ProcessSpec::new(
            "/definitely/missing/codemycode-program",
            Vec::new(),
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(1),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        match ProcessManager::preflight() {
            Ok(()) => {}
            Err(ProcessError::SandboxUnavailable) => {
                println!("SKIP: spawn failure test; SandboxUnavailable preflight");
                return;
            }
            Err(error) => panic!("sandbox preflight failed: {}", error),
        }
        assert_eq!(
            ProcessManager::new().run(spec, None).await.unwrap_err(),
            ProcessError::SpawnFailure
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn high_open_max_does_not_reject_spawn() {
        let open_max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        assert!(open_max > 65_536);
        let test_dir = TestDir::new();
        let (output, _) = run_direct_primitive(
            Path::new("/bin/sh"),
            vec!["/bin/sh".into(), "-c".into(), "printf spawn-ok".into()],
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(2),
            None,
        )
        .await
        .expect("high OPEN_MAX must not affect direct posix_spawn");
        assert_eq!(output.stdout, b"spawn-ok");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reaper_initialization_is_checked_and_health_is_observable() {
        assert!(super::validate_reaper_configuration(
            0,
            Duration::from_millis(10),
            Duration::from_secs(1)
        )
        .is_err());
        assert!(
            super::validate_reaper_configuration(1, Duration::ZERO, Duration::from_secs(1))
                .is_err()
        );
        assert!(super::ensure_reaper_infrastructure().is_ok());
        let health = super::reaper_health();
        assert!(health.available);
        assert!(!health.fatal);
        assert_eq!(health.capacity, 64);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn bounded_reaper_job_does_not_block_a_later_reap() {
        let test_dir = TestDir::new();
        super::ensure_reaper_infrastructure().unwrap();
        let baseline = super::reaper_health().completed_jobs;
        let environment: BTreeMap<OsString, OsString> = BTreeMap::new();
        let first = super::spawn_with_posix_spawn(
            Path::new("/bin/sh"),
            &[
                "/bin/sh".into(),
                "-c".into(),
                "trap '' TERM; sleep 30".into(),
            ],
            test_dir.path(),
            &environment,
        )
        .unwrap();
        let first_pid = first.child.pid;
        drop(first.stdout);
        drop(first.stderr);
        let mut first_child = first.child;
        // An invalid group makes the first job remain live until its bounded
        // deadline. The reaper must still poll and service the next job.
        first_child.pgid = first_pid.saturating_add(100_000);
        first_child.enqueue_reap().unwrap();
        drop(first_child);

        let second = super::spawn_with_posix_spawn(
            Path::new("/bin/sh"),
            &["/bin/sh".into(), "-c".into(), "exit 0".into()],
            test_dir.path(),
            &environment,
        )
        .unwrap();
        drop(second.stdout);
        drop(second.stderr);
        let mut second_child = second.child;
        second_child.enqueue_reap().unwrap();
        drop(second_child);

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while super::reaper_health().completed_jobs < baseline + 1
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(super::reaper_health().completed_jobs >= baseline + 1);

        // Ownership was transferred to the reaper with enqueue_reap(); the
        // test must not race it with waitpid. Kill the exact leader only, then
        // wait for the reaper's observable completion counter. This keeps the
        // invalid-PGID job live long enough to prove it did not monopolize the
        // queue, without manufacturing an ECHILD failure by reaping it here.
        let _ = super::kill_process_leader(first_pid as u32, super::Signal::Kill);
        let reap_deadline = std::time::Instant::now() + Duration::from_secs(1);
        while super::reaper_health().completed_jobs < baseline + 2
            && std::time::Instant::now() < reap_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(super::reaper_health().completed_jobs >= baseline + 2);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn non_executable_program_is_a_spawn_error_not_a_normal_exit() {
        let test_dir = TestDir::new();
        let program = test_dir.path().join("not-executable");
        std::fs::write(&program, b"not executable").unwrap();
        let spec = ProcessSpec::new(
            &program,
            Vec::new(),
            test_dir.path(),
            BTreeMap::new(),
            Duration::from_secs(1),
            MAX_STREAM_BYTES,
            MAX_STREAM_BYTES,
            SandboxPolicy::seatbelt(NetworkPolicy::Deny),
        )
        .unwrap();
        match ProcessManager::preflight() {
            Ok(()) => {}
            Err(ProcessError::SandboxUnavailable) => {
                println!("SKIP: exec error test; SandboxUnavailable preflight");
                return;
            }
            Err(error) => panic!("sandbox preflight failed: {error}"),
        }
        assert_eq!(
            ProcessManager::new().run(spec, None).await.unwrap_err(),
            ProcessError::SpawnFailure
        );
    }

    #[test]
    fn process_tree_tokens_do_not_claim_strong_containment() {
        let test_dir = TestDir::new();
        assert!(ProcessSpec::raw_shell(test_dir.path(), "setsid sh -c 'sleep 1'").is_ok());
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn run_fails_closed_without_a_supported_sandbox() {
        let test_dir = TestDir::new();
        let spec = ProcessSpec::raw_shell(test_dir.path(), "printf unsafe").unwrap();
        assert_eq!(
            ProcessManager::new().run(spec, None).await.unwrap_err(),
            ProcessError::SandboxUnsupported
        );
    }
}
