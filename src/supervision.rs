//! Local process supervision with a fail-closed, persisted launch barrier.
//!
//! The supervisor owns and reaps its direct child on one thread. Callers must not
//! install another child reaper or change SIGCHLD while it runs. That thread also spawns
//! the gate and SDK children, whose parent-death signal fires when it exits, so neither
//! spawn may move to another thread. A leader handle
//! is not descendant containment. Rootless execution currently requires the
//! explicit single-process contract; a delegated backend may contain descendants.
//! Loss of this supervisor is NOT self-healing: persisted capacity stays charged
//! until a separate reconciler proves release. No numeric PID is reattached here.
use crate::{execution_model::*, model::Resources};
#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Gate-only diagnostic: with `CEDEGRID_DIAGNOSTIC_LAUNCH_TRACE=1` the agent, the supervisor and
/// the gate each write one line per launch stage to stderr with its wall-clock time, so a gate
/// can see where a launch spends its time (006 SC-001). Not an operator setting; no effect
/// unless set.
pub fn launch_trace(stage: &str, assignment_id: &str) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| {
        std::env::var_os("CEDEGRID_DIAGNOSTIC_LAUNCH_TRACE").is_some_and(|value| value == "1")
    }) {
        return;
    }
    let at_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let line = serde_json::json!({
        "event": "launch_trace",
        "stage": stage,
        "assignment_id": assignment_id,
        "at_unix_ms": at_unix_ms,
    });
    use std::io::Write;
    // A diagnostic line that cannot be written changes nothing.
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// How long a placed task runs on its one CPU before the supervisor puts it back on the whole
/// scope (006 FR-007b). Measured by hand, 0.5 s matched plain Linux's placement on both sides.
pub const PLACEMENT_RELEASE_MS: u64 = 500;

#[derive(Debug, Clone)]
pub struct SupervisorOptions {
    pub nice: i32,
    pub drain_timeout_ms: u64,
    pub term_grace_ms: u64,
    pub lease_ms: u64,
    pub prepare_timeout_ms: u64,
    pub release_confirm_timeout_ms: u64,
    /// Duty-cycle period of a rootless CPU cap: the monitor interval.
    pub duty_period_ms: u64,
    /// How long a worker has to comply with a resource target (FR-037).
    pub hint_deadline_ms: u64,
    /// Every own process a preferred OOM victim from launch (FR-023).
    pub prefer_own_oom_victim: bool,
    /// RAM cap: the noise tolerance and the ineffective-cap calm window.
    pub ram_noise_tolerance_mib: u64,
    pub ram_calm_window_ms: u64,
    /// The soft descriptor limit the user's command gets back (FR-077).
    pub nofile_soft: Option<u64>,
    /// The scope CPU the task starts on before it goes back on the whole scope (006 FR-007b).
    pub cpu_placement: Option<u32>,
    /// The run starts in the idle scheduling class and keeps it until a restart (003 FR-046).
    pub sched_idle: bool,
    /// The run gets a pseudo-terminal for its standard streams (003 FR-016, `run --tty`).
    pub tty: bool,
    /// When each captured stream rotates and how many files it keeps (003 FR-016).
    pub logs: crate::config::LogsConfig,
}
impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            nice: 10,
            drain_timeout_ms: 3_000,
            term_grace_ms: 2_000,
            lease_ms: 10_000,
            prepare_timeout_ms: 10_000,
            release_confirm_timeout_ms: 10_000,
            prefer_own_oom_victim: false,
            duty_period_ms: 500,
            hint_deadline_ms: 5_000,
            ram_noise_tolerance_mib: 256,
            ram_calm_window_ms: 1_500,
            nofile_soft: None,
            cpu_placement: None,
            sched_idle: false,
            tty: false,
            logs: crate::config::LogsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionOutcome {
    pub record: ExecutionRecord,
    pub exit_code: Option<i32>,
    pub termination_signal: Option<i32>,
    pub yielded: bool,
    pub process_handle: String,
    /// From launch authorization; these are observations, not release guarantees.
    pub drain_started_ms: Option<u64>,
    /// When the first SIGTERM was actually sent.
    pub termination_started_ms: Option<u64>,
    /// The deadline that SIGTERM was due at: drain request plus drain timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_deadline_ms: Option<u64>,
    pub process_exit_ms: u64,
    pub release_confirmed_ms: Option<u64>,
    /// The leaf's `memory.events` `oom_kill` count at release, in Full (FR-076).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_oom_kills: Option<u64>,
    /// Output bytes never written to the log: past a stalled disk's buffer or after a capture
    /// error. Bytes a rotation removed later are not counted.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub log_bytes_dropped: u64,
    /// Why output capture stopped keeping bytes, if it did; the run's result is unaffected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_capture_error: Option<String>,
    /// The most processes found outside the verified family at once, none acted on (FR-082).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub single_process_violated: u64,
    /// Members still alive when the run ended, ended by SIGTERM or SIGKILL (FR-087).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub members_ended: u64,
}

/// The largest outcome file read; a supervisor's is a few kilobytes.
const OUTCOME_MAX_BYTES: u64 = 1024 * 1024;

impl ExecutionOutcome {
    /// Read an attempt's outcome file. A missing or unparsable file is no outcome, and so is a
    /// name held by a link, a FIFO, a directory or a file larger than an outcome: a run's code
    /// can put those there, and the read neither follows nor waits on them. Any other read
    /// failure is an error: it decides nothing, and the caller reads the file again.
    pub fn read(path: &Path) -> std::io::Result<Option<Self>> {
        use std::io::Read;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            // The name is a symbolic link.
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.take(OUTCOME_MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > OUTCOME_MAX_BYTES {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&bytes).ok())
    }
}

/// Why a process is outside a run's verified family (FR-082).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutsideReason {
    IdsDiffer,
    ChainUnconfirmed,
    OverBound,
    /// Reserved: no platform emits it while non-Linux launches refuse multi-process work.
    UntrackedPlatform,
}

impl OutsideReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::IdsDiffer => "ids_differ",
            Self::ChainUnconfirmed => "chain_unconfirmed",
            Self::OverBound => "over_bound",
            Self::UntrackedPlatform => "untracked_platform",
        }
    }
}

/// A verified descendant as the supervisor reports it (FR-083).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FamilyMember {
    pub pid: u32,
    pub start_time: u64,
}

/// A run's family: its counts and its verified descendants (FR-082, FR-083).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyReport {
    pub leader: u64,
    pub sdk_children: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub descendants: Vec<FamilyMember>,
    /// The run's user and group IDs, which recovery requires of every member (FR-088).
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
}

/// The PIDs a `/proc/<pid>/task/<tid>/children` list names.
pub fn parse_children(text: &str) -> std::collections::BTreeSet<u32> {
    text.split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect()
}

#[cfg(unix)]
mod family;

/// How many of the processes found are outside the verified family (FR-082).
pub fn outside_family(
    found: &std::collections::BTreeSet<u32>,
    family: &std::collections::BTreeSet<u32>,
) -> u64 {
    found.difference(family).count() as u64
}

/// The most frequent reason among processes outside the family; the first in order on a tie.
pub fn dominant(reasons: &[OutsideReason]) -> Option<OutsideReason> {
    let mut counts = std::collections::BTreeMap::new();
    for reason in reasons {
        *counts.entry(*reason).or_insert(0u64) += 1;
    }
    let most = *counts.values().max()?;
    counts.into_iter().find(|(_, n)| *n == most).map(|(r, _)| r)
}

/// Whether this host can discover a run's descendants from `children` lists; `None` where
/// descendants are not tracked (FR-083, FR-084).
pub fn descendant_lists() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        Some(family::children_lists())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecyclePhase {
    Running,
    Draining,
    Terminating,
    KillRequested,
    NeedsReconciliation,
    Released,
}

/// Transport-independent monotonic deadline reducer. Renewals must already have
/// been authenticated as coordinator grants by the caller; agent heartbeats do
/// not renew authority. This local milestone provides no remote renewal channel.
#[derive(Debug, Clone)]
pub struct Lifecycle {
    class: AllocationClass,
    assignment_id: String,
    generation: u64,
    last_sequence: u64,
    last_grant_ms: u64,
    lease_deadline_ms: u64,
    lease_ms: u64,
    drain_ms: u64,
    term_ms: u64,
    drain_at_ms: Option<u64>,
    /// TERM without the drain-file wait, on the critical floor path (FR-063).
    terminate: bool,
    pub phase: LifecyclePhase,
}
impl Lifecycle {
    pub fn new(
        class: AllocationClass,
        assignment_id: String,
        generation: u64,
        now_ms: u64,
        options: &SupervisorOptions,
    ) -> Self {
        Self {
            class,
            assignment_id,
            generation,
            last_sequence: 0,
            last_grant_ms: now_ms,
            lease_deadline_ms: now_ms.saturating_add(options.lease_ms),
            lease_ms: options.lease_ms,
            drain_ms: options.drain_timeout_ms,
            term_ms: options.term_grace_ms,
            drain_at_ms: None,
            terminate: false,
            phase: LifecyclePhase::Running,
        }
    }
    pub fn coordinator_renewal(
        &mut self,
        assignment: &str,
        generation: u64,
        sequence: u64,
        now_ms: u64,
    ) -> Result<()> {
        self.tick(now_ms);
        ensure!(
            self.phase == LifecyclePhase::Running,
            "allocation no longer accepts grants"
        );
        ensure!(
            assignment == self.assignment_id && generation == self.generation,
            "stale assignment or generation"
        );
        ensure!(
            sequence > self.last_sequence && now_ms >= self.last_grant_ms,
            "replayed grant or non-monotonic time"
        );
        self.last_sequence = sequence;
        self.last_grant_ms = now_ms;
        self.lease_deadline_ms = now_ms.saturating_add(self.lease_ms);
        Ok(())
    }
    pub fn cap_lease_remaining(&mut self, now_ms: u64, remaining_ms: u64) {
        self.lease_deadline_ms = self
            .lease_deadline_ms
            .min(now_ms.saturating_add(remaining_ms));
    }
    pub fn coordinator_disconnected(&mut self) { /* existing grant keeps its original expiry */
    }
    pub fn agent_heartbeat(&mut self) { /* deliberately does not extend a coordinator lease */
    }
    /// Agent loss holds the applied steps; the existing lease rules then apply
    /// (FR-015, supervisor-control contract).
    pub fn agent_failed(&mut self, _now_ms: u64) {}
    pub fn lease_sequence(&self) -> u64 {
        self.last_sequence
    }
    /// A separate observer may record this. A dead supervisor cannot run tick().
    pub fn supervisor_failed(&mut self) {
        self.phase = LifecyclePhase::NeedsReconciliation;
    }
    pub fn request_drain(&mut self, now_ms: u64) {
        if self.phase == LifecyclePhase::Running {
            self.drain_at_ms = Some(now_ms);
            self.phase = LifecyclePhase::Draining;
        }
    }
    /// Skip the drain-file wait and send TERM now, then KILL after the grace.
    pub fn request_terminate(&mut self, now_ms: u64) {
        if self.phase == LifecyclePhase::Running {
            self.terminate = true;
            self.request_drain(now_ms);
            self.tick(now_ms);
        }
    }
    /// The user's forced stop: as `request_terminate`, and also for a run already draining,
    /// whose remaining drain wait it ends. The deadlines then count from now, so TERM still
    /// comes before KILL by the grace.
    pub fn force_terminate(&mut self, now_ms: u64) {
        match self.phase {
            LifecyclePhase::Running => self.request_terminate(now_ms),
            LifecyclePhase::Draining => {
                self.terminate = true;
                self.drain_at_ms = Some(now_ms);
                self.tick(now_ms);
            }
            _ => {}
        }
    }
    fn drain_wait_ms(&self) -> u64 {
        if self.terminate { 0 } else { self.drain_ms }
    }
    pub fn tick(&mut self, now_ms: u64) -> LifecyclePhase {
        if matches!(
            self.phase,
            LifecyclePhase::NeedsReconciliation | LifecyclePhase::Released
        ) {
            return self.phase;
        }
        if self.phase == LifecyclePhase::Running
            && self.class == AllocationClass::Opportunistic
            && now_ms >= self.lease_deadline_ms
        {
            // Expiry is a deadline, not the (potentially late) observation time.
            self.request_drain(self.lease_deadline_ms);
        }
        if let Some(start) = self.drain_at_ms {
            let elapsed = now_ms.saturating_sub(start);
            if elapsed >= self.drain_wait_ms().saturating_add(self.term_ms) {
                self.phase = LifecyclePhase::KillRequested;
            } else if elapsed >= self.drain_wait_ms() {
                self.phase = LifecyclePhase::Terminating;
            }
        }
        self.phase
    }
    pub fn confirm_release(&mut self) {
        self.phase = LifecyclePhase::Released;
    }
    /// When drain was requested, as the deadline anchor.
    pub fn drain_requested_ms(&self) -> Option<u64> {
        self.drain_at_ms
    }
    /// The next deadline at which `tick` changes the phase: the lease expiry while
    /// opportunistic work runs, then TERM and KILL after a drain.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        match (self.phase, self.drain_at_ms) {
            (LifecyclePhase::Running, None) => {
                (self.class == AllocationClass::Opportunistic).then_some(self.lease_deadline_ms)
            }
            (LifecyclePhase::Running | LifecyclePhase::Draining, Some(start)) => {
                Some(start.saturating_add(self.drain_wait_ms()))
            }
            (LifecyclePhase::Terminating, Some(start)) => Some(
                start
                    .saturating_add(self.drain_wait_ms())
                    .saturating_add(self.term_ms),
            ),
            _ => None,
        }
    }
    /// When SIGTERM is due: the drain request plus the drain timeout.
    pub fn termination_deadline_ms(&self) -> Option<u64> {
        self.drain_at_ms
            .map(|start| start.saturating_add(self.drain_wait_ms()))
    }
}

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateRequest {
    request: LaunchRequest,
    generation: u64,
    setup: GateSetup,
    drain_file: std::path::PathBuf,
    /// Exposed as CEDEGRID_RESOURCE_TARGET_FILE, next to the drain file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource_target_file: Option<std::path::PathBuf>,
}

/// Turn SIGTERM, SIGINT and SIGHUP to this supervisor process into a release of its run's
/// steps and a drain (FR-078). Only the supervisor's own process installs it.
pub fn install_stop_handlers() -> Result<()> {
    #[cfg(unix)]
    {
        unix::install_stop_handlers()
    }
    #[cfg(not(unix))]
    {
        Ok(())
    }
}

/// How the thread-ID call fixes a thread's identity on this host, as a run's `thread_identity`
/// shows it (003 data-model, FR-043): `thread_pidfd` where the kernel opens thread pidfds and
/// the test switch is off, else `proc_start_time`; None where no such call is made.
pub fn thread_identity() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        Some(unix::thread_identity())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Entry point for the exact hidden `__worker-gate` command, before Tokio or
/// other threads initialize. The protocol is private; user stdout is /dev/null,
/// stderr is inherited, and user stdin is /dev/null. EOF before EXEC exits.
pub fn worker_gate() -> Result<()> {
    #[cfg(unix)]
    {
        unix::worker_gate()
    }
    #[cfg(not(unix))]
    {
        bail!("verified launch gate is unsupported on this platform")
    }
}

/// A supervisor-owned control source. Implementations must authenticate grants and
/// conservatively account for transport elapsed time before returning Renew.
pub trait SupervisorControl {
    fn prepared(&mut self, _record: &ExecutionRecord) -> Result<()> {
        Ok(())
    }
    fn initial_remaining_ms(&self) -> Option<u64> {
        None
    }
    /// The CPUs the run's family starts on, when the agent sent its grant before authorization
    /// (003 research R5); None starts it on the supervisor's own mask.
    fn start_cores(&self) -> Option<Vec<u32>> {
        None
    }
    /// Recheck each new mediated child before reservation and immediately before
    /// EXEC, and return queued authenticated commands without sampling telemetry
    /// after the final launch check. Local controls have no live GPU admission
    /// authority; GPU children require independent current-telemetry validation.
    fn authorize_managed_child(
        &mut self,
        request: &LaunchRequest,
    ) -> Result<Vec<SupervisorCommand>> {
        ensure!(
            request.resources.gpu_memory_mib.is_empty(),
            "managed GPU child requires a live GPU launch authorization check"
        );
        self.poll()
    }
    fn poll(&mut self) -> Result<Vec<SupervisorCommand>> {
        Ok(Vec::new())
    }
    /// Deliver an `adjusted` or `state` report to the policy authority.
    fn report(&mut self, _report: SupervisorReport) -> Result<()> {
        Ok(())
    }
    /// Environment values the gate's request gets in memory only, never from a file: a local
    /// run's own (003 FR-009).
    fn launch_env(&self) -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::new()
    }
    /// A descriptor that turns readable when a control line arrives, so the supervisor
    /// can wait for its next deadline; without one it polls every pass.
    #[cfg(unix)]
    fn wake(&self) -> Option<&Wake> {
        None
    }
}

/// Wakes a supervisor that waits for its next deadline when a control line arrives.
#[cfg(unix)]
#[derive(Clone)]
pub struct Wake(
    std::sync::Arc<(
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    )>,
);

#[cfg(unix)]
impl Wake {
    pub fn new() -> Result<Self> {
        let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        Ok(Self(std::sync::Arc::new((reader, writer))))
    }
    /// A full socket buffer already wakes the reader, so a refused write loses nothing.
    pub fn notify(&self) {
        use std::io::Write;
        let _ = (&self.0.1).write(&[1]);
    }
    pub fn fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.0.0.as_raw_fd()
    }
    pub fn drain(&self) {
        use std::io::Read;
        let mut buffer = [0u8; 64];
        while matches!((&self.0.0).read(&mut buffer), Ok(read) if read > 0) {}
    }
}
/// Reports from a supervisor about the steps it applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "report", rename_all = "snake_case")]
pub enum SupervisorReport {
    Adjusted {
        sequence: u64,
        applied: std::collections::BTreeMap<
            crate::contention::ResourceKey,
            crate::contention::YieldStep,
        >,
        unavailable: std::collections::BTreeMap<
            crate::contention::ResourceKey,
            Vec<crate::contention::YieldStep>,
        >,
        detail: String,
        /// Readiness as of this report (FR-062).
        #[serde(default)]
        hint_ready: bool,
        #[serde(default)]
        observes_drain: bool,
        /// The cap or hint target applied per resource, so the policy credits
        /// own work at what runs, not at what it asked for.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        applied_targets: std::collections::BTreeMap<crate::contention::ResourceKey, u64>,
        /// Catalog codes for steps that hold above their target or became
        /// unavailable, such as a RAM cap that only stops growth.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        step_codes: std::collections::BTreeMap<crate::contention::ResourceKey, String>,
    },
    State {
        applied: std::collections::BTreeMap<
            crate::contention::ResourceKey,
            crate::contention::YieldStep,
        >,
        targets: std::collections::BTreeMap<crate::contention::ResourceKey, u64>,
        lease_sequence: u64,
        /// The last applied `adjust` sequence.
        sequence: u64,
        #[serde(default)]
        hint_ready: bool,
        #[serde(default)]
        observes_drain: bool,
        /// Each applied step's cause, so a reattached agent reseeds it unchanged.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        causes: std::collections::BTreeMap<
            crate::contention::ResourceKey,
            crate::contention::YieldCause,
        >,
        /// The most processes found outside the verified family so far (FR-082).
        #[serde(default, skip_serializing_if = "is_zero")]
        outside_family: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outside_reason: Option<OutsideReason>,
        /// The family, for an agent that re-adopts this supervisor (FR-083).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        family: Option<FamilyReport>,
    },
    /// More processes than before were found outside the verified family: descendants that
    /// failed verification or are past the bound, and leaf members in Full. None of them is
    /// acted on (FR-082).
    OutsideFamily {
        count: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<OutsideReason>,
    },
    /// The family changed (FR-083).
    Family { family: FamilyReport },
    /// Readiness changed: the worker acked its target file or used the
    /// supervisor socket (FR-062).
    Readiness {
        hint_ready: bool,
        observes_drain: bool,
    },
    /// The family's OOM preference changed (FR-023): each member's value before and
    /// after, and why a member was skipped.
    Oom {
        preferred: bool,
        changes: Vec<OomChange>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
    /// Threads the affinity lever newly found on a mask the run set itself, and threads whose
    /// identity failed a check around the call: possibly misdirected (003 FR-043).
    Cores {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        own: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        misdirected: Vec<u32>,
    },
}

/// One family member's `oom_score_adj` change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OomChange {
    pub pid: u32,
    pub from: i32,
    pub to: i32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum SupervisorCommand {
    Renew {
        assignment_id: String,
        generation: u64,
        sequence: u64,
        remaining_ms: u64,
    },
    Drain,
    /// The user's forced stop: TERM now and KILL after the grace, without the drain wait.
    Terminate,
    AgentLost,
    /// Apply one step per resource; older sequences are ignored.
    Adjust {
        sequence: u64,
        resources: std::collections::BTreeMap<
            crate::contention::ResourceKey,
            crate::contention::StepRequest,
        >,
    },
    /// Report the currently applied steps.
    Query,
    /// Publish what own work may grow to now (FR-071).
    Allowance {
        allowance: crate::model::ResourceAmounts,
    },
    /// Make the family's processes preferred OOM victims, or return them to their launch
    /// baseline (FR-023).
    Oom {
        preferred: bool,
    },
    /// Ask the worker to save its progress now (FR-075).
    SaveProgress,
    /// Run the family's threads at this nice value for an unprotected run, or return them to
    /// the launch value (006 FR-016, FR-018).
    Nice {
        value: Option<i32>,
    },
    /// Hold every thread of the family on these CPUs (003 FR-043, research R4): checked each
    /// time, with threads that set their own mask reported and left alone.
    Cores {
        cpus: Vec<u32>,
    },
}
#[cfg(unix)]
struct LocalControl;
#[cfg(unix)]
impl SupervisorControl for LocalControl {}

pub fn supervise(
    request: &LaunchRequest,
    capacity: &Resources,
    options: &SupervisorOptions,
    journal: &dyn ExecutionJournal,
    backend: &mut dyn LaunchBackend,
    executable: &Path,
) -> Result<ExecutionOutcome> {
    #[cfg(unix)]
    {
        unix::supervise(
            request,
            capacity,
            options,
            journal,
            backend,
            executable,
            &mut LocalControl,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (request, capacity, options, journal, backend, executable);
        bail!("local supervision is unavailable on this platform; observation remains supported")
    }
}

/// Independent services use this entry point; existing local callers retain their API.
#[allow(clippy::too_many_arguments)]
pub fn supervise_controlled(
    request: &LaunchRequest,
    capacity: &Resources,
    options: &SupervisorOptions,
    journal: &dyn ExecutionJournal,
    backend: &mut dyn LaunchBackend,
    executable: &Path,
    control: &mut dyn SupervisorControl,
) -> Result<ExecutionOutcome> {
    #[cfg(unix)]
    {
        unix::supervise(
            request, capacity, options, journal, backend, executable, control,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (
            request, capacity, options, journal, backend, executable, control,
        );
        bail!("supervision unsupported")
    }
}
/// Read-only identity reconciliation. Never authorizes numeric-PID signaling.
/// The OOM preference own processes take: the most likely victim.
pub(crate) const OOM_PREFERRED: i32 = 1000;

/// Read back an owned gate's OOM preference and record it as evidence.
#[cfg(unix)]
pub(crate) fn verify_oom_score_adj(
    pid: u32,
    requested: i32,
    scope: &str,
) -> Result<ControlEvidence> {
    let actual: i32 = std::fs::read_to_string(format!("/proc/{pid}/oom_score_adj"))
        .context("cannot read the gate oom_score_adj")?
        .trim()
        .parse()?;
    ensure!(
        actual == requested,
        "gate oom_score_adj setting was not verified"
    );
    Ok(ControlEvidence {
        control: "memory.oom_score_adj".into(),
        available: Some(true),
        permitted: Some(true),
        configured: true,
        applied: true,
        fallback: false,
        scope: scope.into(),
        requested: Some(requested.to_string()),
        effective: Some(actual.to_string()),
        detail:
            "Verified own OOM preference; own processes are the preferred out-of-memory victims"
                .into(),
    })
}

pub fn process_identity(pid: u32, assignment: &str, generation: u64) -> Result<ProcessIdentity> {
    #[cfg(unix)]
    {
        unix::identity(pid, assignment, generation)
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, assignment, generation);
        bail!("native process identity unavailable")
    }
}

/// Apply only the calling process/thread's placement. No host cpuset hierarchy
/// or other process is modified. A requested unsupported control is an error.
pub fn apply_current_cpu_affinity(cpus: &[u32]) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let allowed = read_cpu_affinity(0)?;
        ensure!(
            !cpus.is_empty() && cpus.iter().all(|id| allowed.contains(id)),
            "CPU affinity is empty or outside the caller's permitted set"
        );
        ensure!(
            cpus.iter().collect::<std::collections::BTreeSet<_>>().len() == cpus.len(),
            "CPU affinity contains duplicate IDs"
        );
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        for id in cpus {
            ensure!(
                (*id as usize) < libc::CPU_SETSIZE as usize,
                "CPU affinity exceeds supported native mask"
            );
            unsafe { libc::CPU_SET(*id as usize, &mut set) };
        }
        ensure!(
            unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) } == 0,
            "CPU affinity application failed: {}",
            std::io::Error::last_os_error()
        );
        let mut expected = cpus.to_vec();
        expected.sort_unstable();
        ensure!(
            read_cpu_affinity(0)? == expected,
            "CPU affinity exact readback failed"
        );
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cpus;
        bail!("exact CPU affinity control is unsupported on this platform")
    }
}
#[cfg(target_os = "linux")]
fn read_cpu_affinity(pid: u32) -> Result<Vec<u32>> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe {
            libc::sched_getaffinity(pid as libc::pid_t, std::mem::size_of_val(&set), &mut set)
        } == 0,
        "CPU affinity read failed: {}",
        std::io::Error::last_os_error()
    );
    Ok((0..libc::CPU_SETSIZE)
        .filter(|id| unsafe { libc::CPU_ISSET(*id as usize, &set) })
        .map(|id| id as u32)
        .collect())
}

#[cfg(unix)]
mod unix;

#[cfg(test)]
mod tests {
    use super::*;

    /// A missing or unparsable outcome file is no outcome; a read that fails for another reason
    /// decides nothing, so the caller reads it again instead of reporting a failure.
    #[test]
    fn an_unreadable_outcome_file_is_not_an_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("execution-outcome.json");
        assert!(ExecutionOutcome::read(&path).unwrap().is_none());
        std::fs::write(&path, b"{not json").unwrap();
        assert!(ExecutionOutcome::read(&path).unwrap().is_none());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(ExecutionOutcome::read(&path).unwrap().is_none());
        std::fs::remove_dir(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A file that cannot be opened decides nothing. Root opens any file.
            std::fs::write(&path, b"{}").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            // SAFETY: geteuid has no preconditions and cannot fail.
            if unsafe { libc::geteuid() } != 0 {
                assert!(ExecutionOutcome::read(&path).is_err());
            }
            std::fs::remove_file(&path).unwrap();
        }
    }

    /// A run's code can put a link, a FIFO or a huge file at the outcome's name. None is an
    /// outcome, and the read neither follows the link nor waits for the FIFO's writer.
    #[cfg(unix)]
    #[test]
    fn a_planted_outcome_name_is_not_followed_or_waited_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("execution-outcome.json");
        let real = dir.path().join("elsewhere.json");
        std::fs::write(
            &real,
            r#"{"record":{"task_id":"run-1","assignment_id":"a","generation":1,"class":"guaranteed","phase":"released","resources":{"cpu_millicores":1000,"ram_mib":512,"gpu_memory_mib":{}},"identity":{"pid":1234,"boot_id":"00000000-0000-0000-0000-000000000000","start_time":1,"assignment_id":"a","generation":1},"backend":"rootless","evidence":[],"detail":""},"exit_code":0,"termination_signal":null,"yielded":false,"process_handle":"","drain_started_ms":null,"termination_started_ms":null,"process_exit_ms":1,"release_confirmed_ms":2}"#,
        )
        .unwrap();
        assert!(ExecutionOutcome::read(&real).unwrap().is_some());
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(ExecutionOutcome::read(&path).unwrap().is_none());
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path and a plain mode.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // No writer ever opens the FIFO: a blocking open would hang this test.
        assert!(ExecutionOutcome::read(&path).unwrap().is_none());
        std::fs::remove_file(&path).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(OUTCOME_MAX_BYTES + 1).unwrap();
        assert!(ExecutionOutcome::read(&path).unwrap().is_none());
    }

    /// Setting affinity acts on the calling thread only: another thread's mask is
    /// unchanged (constitution I, calls that take only a thread ID).
    #[cfg(target_os = "linux")]
    #[test]
    fn current_cpu_affinity_leaves_other_threads_unchanged() {
        let allowed = read_cpu_affinity(0).unwrap();
        if allowed.len() < 2 {
            return;
        }
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            tid_tx
                .send(unsafe { libc::syscall(libc::SYS_gettid) } as u32)
                .unwrap();
            done_rx.recv().unwrap();
        });
        let tid = tid_rx.recv().unwrap();
        let before = read_cpu_affinity(tid).unwrap();
        let caller = std::thread::spawn(move || {
            apply_current_cpu_affinity(&allowed[..1]).unwrap();
            read_cpu_affinity(0).unwrap()
        })
        .join()
        .unwrap();
        assert_eq!(caller.len(), 1);
        assert_eq!(read_cpu_affinity(tid).unwrap(), before);
        done_tx.send(()).unwrap();
        other.join().unwrap();
    }

    fn lifecycle(class: AllocationClass) -> Lifecycle {
        Lifecycle::new(
            class,
            "a".into(),
            3,
            0,
            &SupervisorOptions {
                lease_ms: 100,
                drain_timeout_ms: 30,
                term_grace_ms: 20,
                ..Default::default()
            },
        )
    }
    #[test]
    fn deadlines_are_distinct_and_agent_heartbeat_is_not_authority() {
        let mut state = lifecycle(AllocationClass::Opportunistic);
        state.coordinator_disconnected();
        for _ in 0..10 {
            state.agent_heartbeat();
        }
        assert_eq!(state.tick(99), LifecyclePhase::Running);
        assert_eq!(state.tick(100), LifecyclePhase::Draining);
        assert_eq!(state.tick(129), LifecyclePhase::Draining);
        assert_eq!(state.tick(130), LifecyclePhase::Terminating);
        assert_eq!(state.tick(150), LifecyclePhase::KillRequested);
        assert_ne!(state.tick(100_000), LifecyclePhase::Released);
    }
    /// The critical floor path skips the drain-file wait (FR-063).
    #[test]
    fn terminate_sends_term_at_once_and_kill_after_the_grace() {
        let mut state = lifecycle(AllocationClass::Guaranteed);
        state.request_terminate(10);
        assert_eq!(state.phase, LifecyclePhase::Terminating);
        assert_eq!(state.termination_deadline_ms(), Some(10));
        assert_eq!(state.tick(29), LifecyclePhase::Terminating);
        assert_eq!(state.tick(30), LifecyclePhase::KillRequested);
    }
    /// `stop --force` on a draining run sends TERM at once and KILL after the grace.
    #[test]
    fn a_forced_stop_ends_the_drain_wait() {
        let mut state = lifecycle(AllocationClass::Guaranteed);
        state.request_drain(10);
        assert_eq!(state.tick(25), LifecyclePhase::Draining);
        state.force_terminate(25);
        assert_eq!(state.phase, LifecyclePhase::Terminating);
        assert_eq!(state.termination_deadline_ms(), Some(25));
        assert_eq!(state.tick(44), LifecyclePhase::Terminating);
        assert_eq!(state.tick(45), LifecyclePhase::KillRequested);
        // On a running run it is the critical path's terminate.
        let mut running = lifecycle(AllocationClass::Guaranteed);
        running.force_terminate(10);
        assert_eq!(running.phase, LifecyclePhase::Terminating);
    }
    #[test]
    fn loss_modes_have_different_guarantees() {
        let mut guaranteed = lifecycle(AllocationClass::Guaranteed);
        guaranteed.coordinator_disconnected();
        guaranteed.agent_failed(0);
        assert_eq!(guaranteed.tick(100_000), LifecyclePhase::Running);
        guaranteed.supervisor_failed();
        assert_eq!(
            guaranteed.tick(200_000),
            LifecyclePhase::NeedsReconciliation
        );
        let mut opportunistic = lifecycle(AllocationClass::Opportunistic);
        // Agent loss holds; the lease expiry (100 ms here) then drains.
        opportunistic.agent_failed(5);
        assert_eq!(opportunistic.tick(5), LifecyclePhase::Running);
        assert_eq!(opportunistic.tick(100), LifecyclePhase::Draining);
        opportunistic.supervisor_failed();
        assert_eq!(
            opportunistic.tick(100_000),
            LifecyclePhase::NeedsReconciliation
        );
    }
    /// The supervisor waits until the next lifecycle deadline: the lease expiry while it
    /// runs, then TERM and KILL after a drain.
    #[test]
    fn the_next_deadline_is_the_lease_then_term_then_kill() {
        let mut state = lifecycle(AllocationClass::Opportunistic);
        assert_eq!(state.next_deadline_ms(), Some(100));
        state.request_drain(40);
        assert_eq!(state.next_deadline_ms(), Some(70));
        assert_eq!(state.tick(70), LifecyclePhase::Terminating);
        assert_eq!(state.next_deadline_ms(), Some(90));
        assert_eq!(state.tick(90), LifecyclePhase::KillRequested);
        assert_eq!(state.next_deadline_ms(), None);
        // Guaranteed work has no lease expiry.
        assert_eq!(
            lifecycle(AllocationClass::Guaranteed).next_deadline_ms(),
            None
        );
    }
    /// A control line wakes a supervisor that waits on the wake socket.
    #[cfg(unix)]
    #[test]
    fn a_wake_makes_its_descriptor_readable_once_drained() {
        let wake = Wake::new().unwrap();
        let readable = |fd| {
            let mut item = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(&mut item, 1, 0) == 1 }
        };
        assert!(!readable(wake.fd()));
        wake.clone().notify();
        wake.notify();
        assert!(readable(wake.fd()));
        wake.drain();
        assert!(!readable(wake.fd()));
    }
    #[test]
    fn grants_are_fenced_and_cannot_resurrect_expired_allocation() {
        let mut state = lifecycle(AllocationClass::Opportunistic);
        assert!(state.coordinator_renewal("other", 3, 1, 10).is_err());
        assert!(state.coordinator_renewal("a", 2, 1, 10).is_err());
        state.coordinator_renewal("a", 3, 1, 10).unwrap();
        assert!(state.coordinator_renewal("a", 3, 1, 50).is_err());
        assert_eq!(state.tick(109), LifecyclePhase::Running);
        assert!(state.coordinator_renewal("a", 3, 2, 110).is_err());
        assert_eq!(state.phase, LifecyclePhase::Draining);
    }
}

/// The supervisor's re-attachable control socket (research R2): an owner-only
/// directory and socket, a 32-byte token, a same-UID peer check, and one active
/// controller at a time. Socket paths are short-lived files under /tmp because a
/// Unix socket path must stay within about 100 bytes.
#[cfg(unix)]
pub mod control_socket {
    use anyhow::{Context, Result, bail, ensure};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const VERSION: u64 = 1;
    const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

    /// What the active controller sent, in order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Line {
        Attached,
        Text(String),
        Detached,
    }

    /// 32 random bytes as hex, for the supervisor spec (mode 0600).
    pub fn token() -> Result<String> {
        let mut bytes = [0u8; 32];
        std::fs::File::open("/dev/urandom")
            .context("random source unavailable")?
            .read_exact(&mut bytes)?;
        Ok(hex::encode(bytes))
    }

    fn same(a: &str, b: &str) -> bool {
        a.len() == b.len()
            && a.bytes()
                .zip(b.bytes())
                .fold(0u8, |acc, (x, y)| acc | (x ^ y))
                == 0
    }

    fn peer_is_owner(stream: &UnixStream) -> bool {
        peer_is(stream, None)
    }

    /// Whether the socket's other end is this account's and, where `pid` is given and the
    /// platform reports one, that process. For a client this is the process that listened.
    fn peer_is(stream: &UnixStream, pid: Option<u32>) -> bool {
        #[cfg(target_os = "linux")]
        {
            let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
            let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            // SAFETY: a correctly sized credential query on a connected socket.
            let rc = unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut credentials as *mut libc::ucred).cast(),
                    &mut size,
                )
            };
            rc == 0
                && credentials.uid == unsafe { libc::geteuid() }
                && pid.is_none_or(|pid| u32::try_from(credentials.pid) == Ok(pid))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            let (mut uid, mut gid) = (0, 0);
            // SAFETY: a read-only credential query on a connected socket.
            let queried = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0;
            queried && uid == unsafe { libc::geteuid() }
        }
    }

    pub struct Listener {
        listener: UnixListener,
        files: Arc<Files>,
        token: String,
    }

    struct Files {
        directory: PathBuf,
        path: PathBuf,
    }
    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_dir(&self.directory);
        }
    }

    type Active = Arc<Mutex<Option<(u64, UnixStream)>>>;

    /// Writes to the active controller. Removes the socket files once dropped.
    #[derive(Clone)]
    pub struct Sink {
        active: Active,
        _files: Arc<Files>,
    }
    impl Sink {
        /// Returns false when no controller is attached or the write failed.
        pub fn write_line(&self, line: &str) -> bool {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let Some((_, stream)) = active.as_mut() else {
                return false;
            };
            if writeln!(stream, "{line}")
                .and_then(|()| stream.flush())
                .is_ok()
            {
                return true;
            }
            *active = None;
            false
        }
    }

    impl Listener {
        pub fn bind(token: String) -> Result<Self> {
            ensure!(token.len() == 64, "control token must be 32 bytes of hex");
            let nonce = &self::token()?[..16];
            let directory = Path::new("/tmp")
                .canonicalize()?
                .join(format!("cedegrid-ctl-{nonce}"));
            std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
            let path = directory.join("c");
            let files = Arc::new(Files {
                directory,
                path: path.clone(),
            });
            let listener = UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self {
                listener,
                files,
                token,
            })
        }

        pub fn path(&self) -> &Path {
            &self.files.path
        }

        /// Accept controllers on background threads and deliver their lines.
        pub fn serve(self, deliver: impl Fn(Line) + Send + Sync + 'static) -> Sink {
            let active: Active = Arc::new(Mutex::new(None));
            let deliver = Arc::new(deliver);
            let accept_active = active.clone();
            let token = self.token;
            let listener = self.listener;
            std::thread::spawn(move || {
                let mut next_id = 0u64;
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    next_id += 1;
                    let (id, active, deliver, token) = (
                        next_id,
                        accept_active.clone(),
                        deliver.clone(),
                        token.clone(),
                    );
                    std::thread::spawn(move || controller(id, stream, &token, &active, &*deliver));
                }
            });
            Sink {
                active,
                _files: self.files,
            }
        }
    }

    fn controller(
        id: u64,
        stream: UnixStream,
        token: &str,
        active: &Active,
        deliver: &dyn Fn(Line),
    ) {
        let authenticated = (|| -> Result<BufReader<UnixStream>> {
            ensure!(
                peer_is_owner(&stream),
                "control peer is not the runtime user"
            );
            stream.set_read_timeout(Some(HELLO_TIMEOUT))?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut line = String::new();
            reader.by_ref().take(4096).read_line(&mut line)?;
            let hello: serde_json::Value = serde_json::from_str(&line)?;
            ensure!(
                hello["kind"] == "hello"
                    && hello["version"] == VERSION
                    && hello["token"].as_str().is_some_and(|t| same(t, token)),
                "control hello refused"
            );
            stream.set_read_timeout(None)?;
            Ok(reader)
        })();
        let Ok(reader) = authenticated else {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        };
        {
            let mut current = active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, old)) = current.take() {
                let _ = old.shutdown(std::net::Shutdown::Both);
            }
            let Ok(mut writer) = stream.try_clone() else {
                return;
            };
            if writeln!(
                writer,
                "{}",
                serde_json::json!({"ok":true,"version":VERSION})
            )
            .is_err()
            {
                return;
            }
            *current = Some((id, writer));
        }
        deliver(Line::Attached);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let still_active = active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|(current, _)| *current == id);
            if !still_active {
                return;
            }
            deliver(Line::Text(line));
        }
        let mut current = active.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_ref().is_some_and(|(current, _)| *current == id) {
            *current = None;
            drop(current);
            deliver(Line::Detached);
        }
    }

    /// Connects without waiting. A listener whose queue is full is not accepting, and the
    /// caller is the agent's loop: it gets an error at once and tries again later.
    fn connect_now(path: &Path) -> std::io::Result<UnixStream> {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: an all-zero sockaddr_un is a valid value to fill in.
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        // One byte stays zero as the path's end.
        if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "control socket path does not fit a socket address",
            ));
        }
        for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
            *slot = *byte as libc::c_char;
        }
        #[cfg(target_os = "linux")]
        let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let kind = libc::SOCK_STREAM;
        // SAFETY: plain arguments; the result is checked.
        let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a successful socket returns a new descriptor the stream now owns.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        #[cfg(not(target_os = "linux"))]
        // SAFETY: a valid descriptor and a plain flag.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stream.set_nonblocking(true)?;
        // SAFETY: a valid descriptor and an initialized address of the given size.
        let connected = unsafe {
            libc::connect(
                fd,
                (&address as *const libc::sockaddr_un).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if connected != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stream.set_nonblocking(false)?;
        Ok(stream)
    }

    /// The longest hello reply read; the supervisor's is a few bytes.
    const HELLO_REPLY_MAX: usize = 4096;

    /// Connect as the controller and authenticate with the token.
    pub fn connect(path: &Path, token: &str) -> Result<UnixStream> {
        connect_to(path, token, None)
    }

    /// Connect as the controller to the supervisor with process ID `supervisor`, where given.
    /// The socket's directory is in shared temporary space, so the other end is checked before
    /// the token goes to it: this account's, and on Linux the supervisor's own process. The
    /// reply is read up to its line end, within one bounded wait.
    pub fn connect_to(path: &Path, token: &str, supervisor: Option<u32>) -> Result<UnixStream> {
        let mut stream = connect_now(path)?;
        ensure!(
            peer_is(&stream, supervisor),
            "the control socket's other end is not the supervisor"
        );
        writeln!(
            stream,
            "{}",
            serde_json::json!({"kind":"hello","token":token,"version":VERSION})
        )?;
        let deadline = std::time::Instant::now() + HELLO_TIMEOUT;
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            ensure!(
                !remaining.is_zero() && reply.len() < HELLO_REPLY_MAX,
                "supervisor did not answer the control connection"
            );
            stream.set_read_timeout(Some(remaining))?;
            match stream.read(&mut byte) {
                Ok(0) => bail!("supervisor refused the control connection"),
                Ok(_) if byte[0] == b'\n' => break,
                Ok(_) => reply.push(byte[0]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        let reply: serde_json::Value = match serde_json::from_slice(&reply) {
            Ok(reply) => reply,
            Err(_) => bail!("supervisor refused the control connection"),
        };
        ensure!(
            reply["ok"] == true,
            "supervisor refused the control connection"
        );
        stream.set_read_timeout(None)?;
        Ok(stream)
    }
}
