//! The local agent (003 research R1, contracts/local-agent.md): one agent per user and host that
//! keeps its own coordinator in the process. `run`, `ps`, `logs`, `stop` and `top` reach it over
//! a socket only the user can open, and its runs take the same launch path as cluster work, so
//! they need no network, no certificates and no second service (FR-003).

use crate::coordinator::{Coordinator, wait_for_work};
use crate::execution_model::{AllocationClass, LaunchRequest};
use crate::protocol::{CoordinatorConfig, JobSpec, PoolSpec, Principal, Request, Response};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

/// The node ID a local agent takes when its configuration names none.
pub const LOCAL_NODE: &str = "local";

/// The pools its runs go to, one per allocation class.
pub fn local_pool(class: AllocationClass) -> &'static str {
    match class {
        AllocationClass::Guaranteed => "local-guaranteed",
        AllocationClass::Opportunistic => "local-opportunistic",
    }
}

/// The coordinator inside a local agent. Its state lives in the agent's state directory, and it
/// answers only this process: the node's requests and those the user's socket carries.
pub struct LocalCoordinator {
    node_id: String,
    /// The agent's attempts directory, where each run's captured output lands.
    attempts: PathBuf,
    coordinator: Mutex<Coordinator>,
    /// Each run's environment values by task ID. They reach the launch from here and are
    /// never written to the coordinator's state (FR-009).
    env: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
    work: tokio::sync::watch::Receiver<u64>,
    waiting: AtomicUsize,
    /// Runs the user asked to stop since this agent started, shown as draining until they end.
    stopping: Mutex<std::collections::BTreeSet<String>>,
    /// Runs whose stop the user forced, not yet passed to their supervisors.
    forced: Mutex<std::collections::BTreeSet<String>>,
    /// Runs that asked for a pseudo-terminal, not yet launched (`run --tty`).
    ttys: Mutex<std::collections::BTreeSet<String>>,
    /// What the agent last saw and decided, for `ps` and `top`.
    seen: Mutex<Seen>,
    /// The last bottleneck flag of each run that had one, by assignment ID, kept after the run
    /// ends for its end-of-run summary (FR-060).
    bottlenecks: Mutex<BTreeMap<String, serde_json::Value>>,
    /// The control level, detected once: detection asks the user's service manager.
    level: std::sync::OnceLock<crate::control_level::Detected>,
    /// The agent's monitor interval, which `top --follow` asks again at.
    pub interval_ms: u64,
}

/// The agent's last interval as `ps` and `top` show it (contracts/local-agent.md).
#[derive(Default)]
struct Seen {
    observed_at_unix_ms: Option<u64>,
    host: serde_json::Value,
    /// Each allocation's modes, usage, steps and granted cores, by assignment ID.
    runs: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    reasons: Vec<crate::model::ReasonCode>,
    /// What the agent can admit now, after one charge per allocation.
    headroom: serde_json::Value,
}

/// A whole run ID's length: `run-` and 32 hex digits.
const RUN_ID_LEN: usize = 36;

/// How a run looks to its user (003 data model): its state and, once it ended, how.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RunView {
    pub run_id: String,
    /// `starting`, `running`, `draining`, `stopped`, `failed`, or `needs_reconciliation` when
    /// the agent cannot confirm that the run's processes are gone.
    pub state: &'static str,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// The attempt the run's latest state belongs to.
    #[serde(skip)]
    pub assignment_id: Option<String>,
}

impl RunView {
    /// Whether the run is over: nothing of it runs, or the agent cannot confirm that.
    pub fn ended(&self) -> bool {
        matches!(self.state, "stopped" | "failed" | "needs_reconciliation")
    }
}

impl LocalCoordinator {
    /// Opens the coordinator in `<state_dir>-coordinator`, beside the agent's own state, which
    /// must stay a dedicated directory, and makes the local pools,
    /// each holding the node `node_id` alone with room for `max_workers` tasks.
    pub fn open(
        state_dir: &Path,
        storage_profile: crate::state::StorageProfile,
        node_id: &str,
        max_workers: u32,
    ) -> Result<Self> {
        // Defaults come from the configuration's own serde defaults. The listen address and the
        // TLS files are never used: nothing is served.
        let config: CoordinatorConfig = serde_json::from_value(serde_json::json!({
            "state_dir": coordinator_dir(state_dir)?,
            "storage_profile": storage_profile,
            "listen": "127.0.0.1:0",
            "tls": {"ca_cert": "", "certificate": "", "private_key": ""},
            "clients": {},
        }))
        .context("the local coordinator's configuration")?;
        super::private_dir(&config.state_dir)?;
        let mut coordinator = Coordinator::open(config)?;
        for class in [AllocationClass::Guaranteed, AllocationClass::Opportunistic] {
            let pool = PoolSpec {
                pool_id: local_pool(class).to_owned(),
                class,
                node_ids: vec![node_id.to_owned()],
                min_workers: 0,
                max_workers,
            };
            if let Response::Error { message, .. } =
                coordinator.handle(&Principal::Operator, Request::PutPool { pool })?
            {
                bail!("the local pool was refused: {message}");
            }
        }
        let work = coordinator.subscribe_work();
        Ok(Self {
            node_id: node_id.to_owned(),
            attempts: state_dir.join("attempts"),
            coordinator: Mutex::new(coordinator),
            env: Mutex::new(BTreeMap::new()),
            work,
            waiting: AtomicUsize::new(0),
            stopping: Mutex::default(),
            forced: Mutex::default(),
            ttys: Mutex::default(),
            seen: Mutex::default(),
            bottlenecks: Mutex::default(),
            level: std::sync::OnceLock::new(),
            interval_ms: crate::config::MonitorConfig::default().interval_ms,
        })
    }

    /// One request from this agent's node side. A wait for work is held here, as the server
    /// holds it for a remote node (006 SC-001).
    pub(super) async fn node_request(&self, request: &Request) -> Result<Response> {
        if let Request::AwaitWork { seen, wait_ms } = request {
            wait_for_work(
                self.work.clone(),
                *seen,
                Duration::from_millis(*wait_ms),
                &self.waiting,
            )
            .await;
        }
        self.handle(
            &Principal::Node {
                node_id: self.node_id.clone(),
            },
            request.clone(),
        )
    }

    /// One request on the user's behalf, as an operator would send it.
    pub fn operator_request(&self, request: Request) -> Result<Response> {
        self.handle(&Principal::Operator, request)
    }

    /// A run's environment values for its launch, taken once.
    /// Whether the run asked for a pseudo-terminal; asked once, at its launch.
    pub(super) fn take_tty(&self, task_id: &str) -> bool {
        self.ttys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(task_id)
    }

    pub(super) fn take_env(&self, task_id: &str) -> Option<BTreeMap<String, String>> {
        self.env
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(task_id)
    }

    /// Submits one run: its task goes to the local pool of its class, with the environment's
    /// names only; the values wait here for the launch.
    pub fn submit_run(
        &self,
        mut task: LaunchRequest,
        env: BTreeMap<String, String>,
        tty: bool,
    ) -> Result<String> {
        let run_id = format!("run-{}", uuid::Uuid::new_v4().simple());
        task.task_id = run_id.clone();
        task.assignment_id = String::new();
        task.env = env
            .keys()
            .map(|name| (name.clone(), String::new()))
            .collect();
        let job = JobSpec {
            job_id: run_id.clone(),
            pool_id: local_pool(task.class).to_owned(),
            priority: 0,
            tasks: vec![task],
        };
        self.env
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(run_id.clone(), env);
        if tty {
            self.ttys
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(run_id.clone());
        }
        match self.operator_request(Request::Submit { job }) {
            Ok(Response::Error { message }) => {
                self.take_env(&run_id);
                self.take_tty(&run_id);
                bail!("the run was refused: {message}")
            }
            Ok(_) => Ok(run_id),
            Err(error) => {
                self.take_env(&run_id);
                self.take_tty(&run_id);
                Err(error)
            }
        }
    }

    /// A run's state and the output it wrote past each stream's position: the supervisor
    /// captures each stream into the attempt's directory, where it stays after the run ends,
    /// and rotates it (003 FR-016).
    pub fn logs(
        &self,
        run_id: &str,
        stdout: LogPosition,
        stderr: LogPosition,
    ) -> Result<serde_json::Value> {
        let record = match self.operator_request(Request::Status {
            job_id: Some(run_id.to_owned()),
        })? {
            Response::Status { tasks, .. } => tasks
                .into_iter()
                .find(|task| task.task_id == run_id)
                .with_context(|| format!("no run {run_id}"))?,
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        };
        let read = |name: &str, at: LogPosition| -> Result<StreamRead> {
            match &record.assignment_id {
                Some(assignment) => read_stream(&self.attempts.join(assignment), name, at),
                None => Ok(StreamRead::unchanged(at)),
            }
        };
        let out = read("stdout.log", stdout)?;
        let err = read("stderr.log", stderr)?;
        let view = self.view(&record);
        Ok(serde_json::json!({
            "run_id": run_id,
            "log": self.log_dir(record.assignment_id.as_deref()),
            "bottleneck": self.bottleneck(record.assignment_id.as_deref()),
            "state": view.state,
            "exit_code": view.exit_code,
            "signal": view.signal,
            "ended": view.ended(),
            "stdout": out.text,
            "stderr": err.text,
            "stdout_offset": out.next.offset,
            "stderr_offset": err.next.offset,
            "stdout_file": out.next.file,
            "stderr_file": err.next.file,
            "stdout_lost": out.lost,
            "stderr_lost": err.lost,
        }))
    }

    /// Records the interval the agent just decided, for `ps` and `top`.
    pub(super) fn record_interval(
        &self,
        snapshot: &crate::model::Snapshot,
        allocations: &[crate::model::Allocation],
        decision: &crate::model::Decision,
        flags: &BTreeMap<String, Vec<serde_json::Value>>,
    ) {
        use serde_json::json;
        let host = json!({
            "cpu_capacity_millicores": snapshot.cpu_capacity_millicores,
            "cpu_busy_millicores": snapshot.cpu_busy_millicores,
            "ram_total_mib": snapshot.total_ram_mib,
            "ram_available_mib": snapshot.available_ram_mib,
            "gpus": snapshot.gpus.iter().map(|gpu| json!({
                "uuid": gpu.uuid,
                "memory_total_mib": gpu.total_memory_mib,
                "memory_used_mib": gpu.used_memory_mib,
                "utilization_percent": gpu.utilization_percent,
            })).collect::<Vec<_>>(),
        });
        let runs = allocations
            .iter()
            .map(|allocation| {
                let steps: Vec<serde_json::Value> = decision
                    .actions
                    .iter()
                    .filter(|action| action.allocation_id == allocation.id)
                    .map(|action| {
                        json!({
                            "resource": action.resource,
                            "step": action.step,
                            "code": action.code,
                            "target": action.target,
                        })
                    })
                    .collect();
                let detail = json!({
                    "modes": decision
                        .allocation_modes
                        .get(&allocation.id)
                        .unwrap_or(&allocation.modes),
                    "usage": allocation.observed.as_ref().map(|usage| json!({
                        "cpu_millicores": usage.cpu_millicores,
                        "ram_mib": usage.ram_mib,
                        "gpu_memory_mib": usage.gpu_memory_mib,
                    })),
                    "usage_unknown": allocation.usage_unknown,
                    "steps": steps,
                    "granted_cores": decision.granted_cores.get(&allocation.id),
                    "flags": flags.get(&allocation.id).cloned().unwrap_or_default(),
                });
                if let Some(flag) = flags
                    .get(&allocation.id)
                    .and_then(|flags| flags.iter().find(|flag| flag["kind"] == "bottleneck"))
                {
                    self.bottlenecks
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(allocation.id.clone(), flag.clone());
                }
                let serde_json::Value::Object(detail) = detail else {
                    unreachable!("json! of an object")
                };
                (allocation.id.clone(), detail)
            })
            .collect();
        // The catalog's coded reasons, else the decision's plain ones, such as an admission
        // hold, which may carry no code.
        let mut reasons = if decision.reason_codes.is_empty() {
            decision
                .reasons
                .iter()
                .map(|text| crate::model::ReasonCode::new("", text.clone()))
                .collect()
        } else {
            decision.reason_codes.clone()
        };
        reasons.extend(admission_holds(decision));
        *self
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Seen {
            headroom: json!({
                "cpu_millicores": decision.admission_headroom.cpu_millicores,
                "ram_mib": decision.admission_headroom.ram_mib,
                "gpu_memory_mib": decision.admission_headroom.gpu_memory_mib,
            }),
            observed_at_unix_ms: Some(snapshot.observed_at_unix_ms),
            host,
            runs,
            reasons,
        };
    }

    /// The control level of this agent's runs.
    pub fn level(&self) -> &crate::control_level::Detected {
        self.level.get_or_init(crate::control_level::agent_level)
    }

    /// This user's runs as `ps --json` and `top` show them: each run's state, and while it is
    /// not over, its modes, usage, steps, granted cores and flags from the last interval.
    pub fn detailed_runs(&self) -> Result<Vec<serde_json::Value>> {
        let runs = self.runs()?;
        // Every run of this agent gets the agent's level (data-model Run, T011).
        let level = self.level().clone();
        let seen = self
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runs.into_iter()
            .map(|run| {
                let mut value = serde_json::to_value(&run)?;
                value["log"] = serde_json::to_value(self.log_dir(run.assignment_id.as_deref()))?;
                // How thread-ID calls fix a thread here; the supervisors read the same switch.
                value["thread_identity"] = crate::supervision::thread_identity().into();
                value["control_level"] = serde_json::to_value(level.level)?;
                value["control_reason"] = level.reason.clone().into();
                if let (false, Some(detail), serde_json::Value::Object(fields)) = (
                    run.ended(),
                    run.assignment_id.as_ref().and_then(|id| seen.runs.get(id)),
                    &mut value,
                ) {
                    fields.extend(detail.clone());
                }
                // An ended run keeps the bottleneck it had (FR-060).
                if run.ended()
                    && let Some(flag) = self.bottleneck(run.assignment_id.as_deref())
                {
                    value["flags"] = serde_json::json!([flag]);
                }
                Ok(value)
            })
            .collect()
    }

    /// The last bottleneck flag the run had, if any.
    fn bottleneck(&self, assignment: Option<&str>) -> Option<serde_json::Value> {
        self.bottlenecks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(assignment?)
            .cloned()
    }

    /// The directory holding a run's latest attempt's `stdout.log` and `stderr.log` and their
    /// rotated files (R10), or None before its first attempt.
    fn log_dir(&self, assignment: Option<&str>) -> Option<PathBuf> {
        assignment.map(|assignment| self.attempts.join(assignment))
    }

    /// The run a user names by its ID or a unique prefix of it, with or without `run-`.
    pub fn resolve_run(&self, given: &str) -> Result<String> {
        // A whole ID, as the viewer sends many times a second, needs no lookup.
        if given.len() == RUN_ID_LEN && given.starts_with("run-") {
            return Ok(given.to_owned());
        }
        let wanted = if given.starts_with("run-") {
            given.to_owned()
        } else {
            format!("run-{given}")
        };
        let matches: Vec<String> = self
            .runs()?
            .into_iter()
            .map(|run| run.run_id)
            .filter(|id| id.starts_with(&wanted))
            .collect();
        match matches.as_slice() {
            [one] => Ok(one.clone()),
            [] => bail!("no run {given}"),
            _ => bail!("{given} names {} runs; give more of the ID", matches.len()),
        }
    }

    /// The `top` reply (contracts/local-agent.md).
    pub fn top(&self) -> Result<serde_json::Value> {
        let runs = self.detailed_runs()?;
        let level = self.level();
        let seen = self
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(serde_json::json!({
            "interval_ms": self.interval_ms,
            "observed_at_unix_ms": seen.observed_at_unix_ms,
            "control_level": level.level,
            "control_reason": level.reason,
            "host": seen.host,
            "runs": runs,
            "reasons": seen.reasons,
            "headroom": seen.headroom,
        }))
    }

    /// This user's runs, oldest first.
    pub fn runs(&self) -> Result<Vec<RunView>> {
        match self.operator_request(Request::Status { job_id: None })? {
            Response::Status { tasks, .. } => {
                Ok(tasks.iter().map(|task| self.view(task)).collect())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        }
    }

    /// Asks the coordinator to stop a run: it drains, then ends after the drain timeout.
    /// With `force`, the run's supervisor also ends it at once, without the drain wait.
    pub fn stop(&self, run_id: &str, force: bool) -> Result<()> {
        match self.operator_request(Request::Cancel {
            job_id: run_id.to_owned(),
        })? {
            Response::Error { message } => bail!("{message}"),
            _ => {
                self.stopping
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(run_id.to_owned());
                if force {
                    self.forced
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(run_id.to_owned());
                }
                Ok(())
            }
        }
    }

    /// The runs whose stop the user forced since the last call.
    pub(super) fn take_forced(&self) -> std::collections::BTreeSet<String> {
        std::mem::take(
            &mut *self
                .forced
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// The run's state from the coordinator's record and the supervisor's outcome. A run counts
    /// as stopped only once its outcome confirms release; a run that is not replay safe stays
    /// `needs_reconciliation` in the coordinator after any stop, which here is the user's
    /// own stop or exit and not a reason to hold the run as unknown.
    fn view(&self, record: &crate::state::TaskRecord) -> RunView {
        use crate::state::TaskStatus;
        let outcome = record.assignment_id.as_ref().and_then(|assignment| {
            crate::supervision::ExecutionOutcome::read(
                &self
                    .attempts
                    .join(assignment)
                    .join("execution-outcome.json"),
            )
            .ok()
            .flatten()
            .filter(|outcome| {
                outcome.record.phase == crate::execution_model::ExecutionPhase::Released
            })
        });
        let ended = |outcome: &crate::supervision::ExecutionOutcome| RunView {
            run_id: record.task_id.clone(),
            assignment_id: record.assignment_id.clone(),
            // A run whose process never started was refused.
            state: if outcome.record.identity.is_some() {
                "stopped"
            } else {
                "failed"
            },
            exit_code: outcome.exit_code,
            signal: outcome.termination_signal,
        };
        let plain = |state| RunView {
            run_id: record.task_id.clone(),
            assignment_id: record.assignment_id.clone(),
            state,
            exit_code: None,
            signal: None,
        };
        match (record.status, &outcome) {
            (TaskStatus::Queued, _) => plain("starting"),
            (_, Some(outcome)) => ended(outcome),
            (TaskStatus::Assigned, None) => {
                let stopping = self
                    .stopping
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains(&record.task_id);
                plain(if stopping { "draining" } else { "running" })
            }
            (TaskStatus::Completed, None) => RunView {
                exit_code: Some(0),
                ..plain("stopped")
            },
            // Stopped before it was launched.
            (TaskStatus::Cancelled, None) if record.assignment_id.is_none() => plain("stopped"),
            (TaskStatus::Cancelled | TaskStatus::NeedsReconciliation, None) => {
                plain("needs_reconciliation")
            }
        }
    }

    fn handle(&self, principal: &Principal, request: Request) -> Result<Response> {
        self.coordinator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .handle(principal, request)
    }
}

/// Where a local agent's coordinator keeps its state: beside the agent's own state directory.
pub fn coordinator_dir(state_dir: &Path) -> Result<PathBuf> {
    let name = state_dir
        .file_name()
        .context("the state directory has no name")?
        .to_string_lossy()
        .into_owned();
    Ok(state_dir.with_file_name(format!("{name}-coordinator")))
}

/// Runs this user's local agent: its own coordinator, the user's socket and the usual agent
/// loop, with the whole host as its capacity, which the policy then shares out (003 R1).
#[cfg(unix)]
pub async fn run_local(
    config: &crate::config::Config,
    config_path: Option<&Path>,
    executable: &Path,
    listen_fd: Option<i32>,
) -> Result<()> {
    let host = crate::telemetry::Collector::for_config(config)?.sample()?;
    let max_workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 256);
    let agent = super::AgentConfig {
        coordinator_url: "local".to_owned(),
        tls: crate::protocol::TlsIdentity {
            ca_cert: PathBuf::new(),
            certificate: PathBuf::new(),
            private_key: PathBuf::new(),
        },
        cpu_affinity: None,
        max_transfer_bytes_per_second: 10 * 1024 * 1024,
        capacity: crate::model::Resources {
            cpu_millicores: host.cpu_capacity_millicores,
            ram_mib: host.total_ram_mib,
            gpu_memory_mib: host
                .gpus
                .iter()
                .map(|gpu| (gpu.uuid.clone(), gpu.total_memory_mib))
                .collect(),
        },
        max_workers,
        max_spool_bytes: 2 * 1024 * 1024 * 1024,
        max_runtime_seconds: 0,
    };
    // The socket's directory first: where the state shares it, it must be made private, not
    // left at the default mode by the state directory's creation.
    let socket = socket_path()?;
    private_socket_dir(
        socket
            .parent()
            .context("the socket path has no directory")?,
    )?;
    super::private_dir(&config.state_dir)?;
    let mut local = LocalCoordinator::open(
        &config.state_dir,
        config.storage_profile,
        &config.node_id,
        u32::try_from(max_workers)?,
    )?;
    local.interval_ms = config.monitor.interval_ms;
    let local = std::sync::Arc::new(local);
    let listener = match listen_fd {
        // A System mode unit bound the socket and keeps its file (003 Q1).
        Some(fd) => inherited_listener(fd)?,
        None => {
            // A socket left by an agent that ended answers no connection; a live one means
            // another agent of this user already serves, and the state lock below would refuse
            // this one.
            if socket.exists() && std::os::unix::net::UnixStream::connect(&socket).is_err() {
                std::fs::remove_file(&socket).with_context(|| {
                    format!("the stale socket {} could not be removed", socket.display())
                })?;
            }
            tokio::net::UnixListener::bind(&socket)
                .with_context(|| format!("{} could not be bound", socket.display()))?
        }
    };
    let server = tokio::spawn(serve(listener, std::sync::Arc::clone(&local)));
    let result = super::run(config, config_path, &agent, executable, Some(local)).await;
    server.abort();
    if listen_fd.is_none() {
        // The socket is ours; an error removing it leaves only a stale file the next agent
        // clears.
        let _ = std::fs::remove_file(&socket);
    }
    result
}

/// The listening socket handed down as descriptor `fd`, refused unless it is a socket.
#[cfg(unix)]
fn inherited_listener(fd: i32) -> Result<tokio::net::UnixListener> {
    use std::os::fd::FromRawFd;
    // SAFETY: fstat only writes into the zeroed buffer it is given.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat reads a descriptor number and writes the buffer above.
    ensure!(
        unsafe { libc::fstat(fd, &mut stat) } == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFSOCK,
        "descriptor {fd} is not the unit's listening socket"
    );
    // SAFETY: the descriptor is an open socket this process now owns alone.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
    listener.set_nonblocking(true)?;
    Ok(tokio::net::UnixListener::from_std(listener)?)
}

/// Each admission hold of the decision as one reason, with the resources it holds, so a run that
/// waits to start can say why (`ps`, `top`); node-wide reasons do not carry them.
fn admission_holds(decision: &crate::model::Decision) -> Vec<crate::model::ReasonCode> {
    let mut holds: BTreeMap<&str, (Vec<String>, &str)> = BTreeMap::new();
    for (key, status) in &decision.resources {
        if let Some(admission) = &status.admission
            && let Some(code) = admission.code()
        {
            holds
                .entry(code)
                .or_insert_with(|| (Vec::new(), admission.reason().unwrap_or_default()))
                .0
                .push(key.to_string());
        }
    }
    holds
        .into_iter()
        .filter(|(code, _)| {
            !decision
                .reason_codes
                .iter()
                .any(|reason| reason.code == *code)
        })
        .map(|(code, (resources, text))| {
            crate::model::ReasonCode::new(code, format!("{}: {text}", resources.join(", ")))
        })
        .collect()
}

/// The configuration a local agent runs with when the user has none: every default, with its
/// state under `~/.local/state/cedegrid/state`, or on the mergerfs branch that holds it (see
/// `union_branch`). A run needs no setup first (003 US1).
pub fn default_config() -> Result<crate::config::Config> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let state_dir = home
        .join(".local")
        .join("state")
        .join("cedegrid")
        .join("state");
    let state_dir =
        union_branch(&state_dir, &crate::state::preflight, &read_xattr).unwrap_or(state_dir);
    let mut config = crate::config::Config {
        state_dir,
        ..crate::config::Config::default()
    };
    // A local agent exists to run the user's own runs, which keep their reservations unless a
    // run asks to be opportunistic.
    config.execution.enabled = true;
    config.node_mode = crate::config::NodeMode::Guaranteed;
    config.validate()?;
    Ok(config)
}

/// The same directory on the one mergerfs branch that holds it, where `path` is on FUSE. SQLite
/// state is refused on FUSE, and mergerfs is a union of local disks, so the agent keeps its
/// state on the branch, which shows at `path` in the union. The nearest existing directory
/// must be on exactly one branch (`user.mergerfs.allpaths`), and the branch must pass the
/// same storage check; otherwise this gives `None` and the state stays at `path`, where
/// opening it is refused with the file system's type.
pub fn union_branch(
    path: &Path,
    preflight: &dyn Fn(&Path) -> Result<crate::state::StoragePreflight>,
    xattr: &dyn Fn(&Path, &str) -> Option<Vec<u8>>,
) -> Option<PathBuf> {
    if preflight(path).ok()?.filesystem != "fuse" {
        return None;
    }
    let existing = path.ancestors().find(|ancestor| ancestor.is_dir())?;
    let missing = path.strip_prefix(existing).ok()?;
    let listed = xattr(existing, "user.mergerfs.allpaths")?;
    let mut branches = listed
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty());
    let (Some(branch), None) = (branches.next(), branches.next()) else {
        return None;
    };
    let branch = PathBuf::from(std::str::from_utf8(branch).ok()?);
    let resolved = branch.join(missing);
    (branch.is_absolute() && preflight(&resolved).ok()?.supported).then_some(resolved)
}

/// The home directory a state directory is checked against: `home` itself, or for state that
/// `union_branch` keeps on a mergerfs branch, that branch's copy of `home`. The branch copy is
/// used only when it is canonical and the state's path in the union, under `home`, resolves back
/// to the same state directory through `union_branch`; otherwise this gives `home`, and a state
/// directory outside it is refused as before.
pub fn state_home(
    state_dir: &Path,
    home: &Path,
    preflight: &dyn Fn(&Path) -> Result<crate::state::StoragePreflight>,
    xattr: &dyn Fn(&Path, &str) -> Option<Vec<u8>>,
) -> PathBuf {
    if state_dir.starts_with(home) {
        return home.to_path_buf();
    }
    let Some(listed) = xattr(home, "user.mergerfs.allpaths") else {
        return home.to_path_buf();
    };
    listed
        .split(|byte| *byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok().map(PathBuf::from))
        .find(|branch_home| {
            branch_home.is_absolute()
                && branch_home
                    .canonicalize()
                    .is_ok_and(|canonical| canonical == *branch_home)
                && state_dir.strip_prefix(branch_home).is_ok_and(|inside| {
                    union_branch(&home.join(inside), preflight, xattr).as_deref() == Some(state_dir)
                })
        })
        .unwrap_or_else(|| home.to_path_buf())
}

/// `state_home` with this host's storage check and extended attributes.
pub fn runtime_state_home(state_dir: &Path, home: &Path) -> PathBuf {
    state_home(state_dir, home, &crate::state::preflight, &read_xattr)
}

/// An extended attribute's value, or `None` where the file system has none by that name.
#[cfg(target_os = "linux")]
fn read_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: both strings are NUL-terminated; a null buffer of size 0 asks only for the size.
    let size = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    let mut value = vec![0u8; usize::try_from(size).ok()?];
    // SAFETY: the buffer is writable for its whole length, which is passed as the size.
    let read = unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    value.truncate(usize::try_from(read).ok()?);
    Some(value)
}

/// mergerfs runs on Linux only.
#[cfg(not(target_os = "linux"))]
fn read_xattr(_path: &Path, _name: &str) -> Option<Vec<u8>> {
    None
}

/// A local agent's configuration file over the local defaults: a file that names no state
/// directory or node mode keeps `default_config`'s, so a file holding only `[local]` changes
/// nothing else.
pub fn local_table(table: &mut toml::Table) -> Result<()> {
    let defaults = default_config()?;
    if !table.contains_key("state_dir") {
        let state = defaults
            .state_dir
            .to_str()
            .context("the default state directory is not UTF-8")?;
        table.insert("state_dir".into(), toml::Value::String(state.into()));
    }
    if !table.contains_key("node_mode") {
        table.insert("node_mode".into(), toml::Value::String("guaranteed".into()));
    }
    Ok(())
}

/// The user's socket: `$XDG_RUNTIME_DIR/cedegrid/agent.sock`, else
/// `~/.local/state/cedegrid/agent.sock` (contracts/local-agent.md).
pub fn socket_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join(".local")
            .join("state"),
    };
    Ok(base.join("cedegrid").join("agent.sock"))
}

/// Where `run` looks for this user's agent: the socket this process would bind first, then the
/// home state one, which an agent without a runtime directory binds, as the System mode unit's
/// agent does (003 Q1).
pub fn socket_candidates() -> Result<Vec<PathBuf>> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
        .join(".local")
        .join("state")
        .join("cedegrid")
        .join("agent.sock");
    let first = socket_path()?;
    Ok(if first == home {
        vec![first]
    } else {
        vec![first, home]
    })
}

/// The control level of the agent on `socket`, asked before a run starts (FR-040). An agent
/// that does not say counts as Tracked, so a run is never presented as contained by default.
#[cfg(unix)]
pub fn level(socket: &Path) -> crate::control_level::Detected {
    use crate::control_level::{ControlLevel, Detected, Sharing};
    let reply = crate::run::ask(socket, &serde_json::json!({"op": "level"}));
    let detected = reply.ok().and_then(|reply| {
        Some(Detected {
            level: serde_json::from_value(reply.get("control_level")?.clone()).ok()?,
            reason: reply.get("control_reason")?.as_str()?.to_owned(),
            contenders_share_cgroup: reply
                .get("contenders_share_cgroup")
                .and_then(|sharing| serde_json::from_value(sharing.clone()).ok())
                .unwrap_or(Sharing::Unknown),
        })
    });
    detected.unwrap_or_else(|| Detected {
        level: ControlLevel::Tracked,
        reason: "the local agent did not report its control level".to_owned(),
        contenders_share_cgroup: Sharing::Unknown,
    })
}

/// Makes the socket's directory, mode 0700 and owned by this user, or refuses: the directory
/// keeps other users out, beside the peer check on each connection.
#[cfg(unix)]
pub fn private_socket_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("{} could not be made", dir.display()))?;
    }
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("{} could not be read", dir.display()))?;
    ensure!(
        meta.file_type().is_dir(),
        "{} is not a plain directory",
        dir.display()
    );
    // SAFETY: getuid has no preconditions and cannot fail.
    let me = unsafe { libc::getuid() };
    ensure!(
        meta.uid() == me,
        "{} is not owned by this user",
        dir.display()
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "{} is open to other users (mode {:o})",
        dir.display(),
        meta.mode() & 0o777
    );
    Ok(())
}

/// One request on the user's socket: one JSON object per line (contracts/local-agent.md).
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalRequest {
    Run {
        task: Box<LaunchRequest>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        /// Give the run a pseudo-terminal (`run --tty`).
        #[serde(default)]
        tty: bool,
    },
    Ps,
    Top,
    Stop {
        run_id: String,
        /// Skip the drain (`stop --force`).
        #[serde(default)]
        force: bool,
    },
    /// The control level this agent's launches get (FR-040).
    Level,
    /// A run's captured output from the given positions, and whether it has ended. A
    /// `*_file` is sent back only as an earlier reply gave it, so older agents never see one.
    Logs {
        run_id: String,
        #[serde(default)]
        stdout_offset: u64,
        #[serde(default)]
        stderr_offset: u64,
        #[serde(default)]
        stdout_file: Option<u64>,
        #[serde(default)]
        stderr_file: Option<u64>,
    },
}

/// Where a reader is in one captured stream: the kept file it read last, by inode, and the
/// offset in it. Without a file, the offset is in the current file, as older agents gave it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogPosition {
    pub file: Option<u64>,
    pub offset: u64,
}

/// What one `logs` request read from a stream, and where to read from next.
#[derive(Debug, PartialEq, Eq)]
pub struct StreamRead {
    pub text: String,
    pub next: LogPosition,
    /// A rotation removed output past the reader's position before it was read.
    pub lost: bool,
}

impl StreamRead {
    fn unchanged(at: LogPosition) -> Self {
        Self {
            text: String::new(),
            next: at,
            lost: false,
        }
    }
}

/// One kept file of a stream, held open so that its inode is not reused while it is read.
struct KeptFile {
    file: std::fs::File,
    inode: u64,
    len: u64,
}

fn inode(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.ino()
}

/// The kept file at `path` and its inode, or `None` where nothing is there.
fn open_kept(path: &Path) -> Result<Option<KeptFile>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot open {}", path.display())),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "{} is not a regular file",
        path.display()
    );
    Ok(Some(KeptFile {
        inode: inode(&metadata),
        len: metadata.len(),
        file,
    }))
}

/// The inode at `path` now, or `None` where nothing is there.
fn inode_at(path: &Path) -> Result<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(inode(&metadata))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// A stream's kept files, oldest first: `<name>.N` down to `<name>.1`, then `<name>`. The
/// listing is taken again until every name still names the file opened under it, so it
/// shows the files between two rotations; `None` if rotations kept it from settling.
fn kept_files(directory: &Path, name: &str) -> Result<Option<Vec<KeptFile>>> {
    // `logs.keep` is at most 100 files.
    const LAST: usize = 101;
    let path = |index: usize| match index {
        0 => directory.join(name),
        _ => directory.join(format!("{name}.{index}")),
    };
    for _ in 0..8 {
        let mut found: Vec<(usize, KeptFile)> = Vec::new();
        let (mut index, mut missing) = (0, 0);
        // A rotation in progress leaves at most one name free, so two in a row end the list.
        while missing < 2 && index <= LAST {
            match open_kept(&path(index))? {
                Some(kept) => {
                    found.push((index, kept));
                    missing = 0;
                }
                None => missing += 1,
            }
            index += 1;
        }
        let mut settled = true;
        for probed in 0..index {
            let opened = found
                .iter()
                .find(|(at, _)| *at == probed)
                .map(|(_, kept)| kept.inode);
            settled &= inode_at(&path(probed))? == opened;
        }
        if settled {
            return Ok(Some(
                found.into_iter().rev().map(|(_, kept)| kept).collect(),
            ));
        }
    }
    Ok(None)
}

/// Reads at most [`MAX_LOG_CHUNK`] of a stream from `at`, through its rotated files in order.
/// The reader's file is found by its inode; one that is gone was removed by rotation, and
/// the read starts at the oldest kept file. Without a file, an offset past the current file's
/// end is one rotation old: the rest of `.1` comes first.
fn read_stream(directory: &Path, name: &str, at: LogPosition) -> Result<StreamRead> {
    use std::io::{Read, Seek, SeekFrom};
    let Some(mut files) = kept_files(directory, name)? else {
        return Ok(StreamRead::unchanged(at));
    };
    let Some(newest) = files.len().checked_sub(1) else {
        return Ok(StreamRead::unchanged(at));
    };
    let (mut index, mut offset, lost) = match at.file {
        Some(inode) => match files.iter().position(|kept| kept.inode == inode) {
            Some(index) if at.offset <= files[index].len => (index, at.offset, false),
            // Removed, or a newer file reuses its inode: the reader cannot be placed.
            _ => (0, 0, true),
        },
        None if at.offset == 0 => (0, 0, false),
        None if files[newest].len >= at.offset => (newest, at.offset, false),
        None if newest > 0 && files[newest - 1].len >= at.offset => (newest - 1, at.offset, false),
        None => (0, 0, true),
    };
    let mut bytes = Vec::new();
    loop {
        let budget = MAX_LOG_CHUNK - u64::try_from(bytes.len())?;
        let file = &mut files[index].file;
        file.seek(SeekFrom::Start(offset))?;
        let read = file.take(budget).read_to_end(&mut bytes)?;
        offset += u64::try_from(read)?;
        if index == newest || u64::try_from(bytes.len())? >= MAX_LOG_CHUNK {
            break;
        }
        // Every file but the newest is complete: go on to the next newer one.
        index += 1;
        offset = 0;
    }
    Ok(StreamRead {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        next: LogPosition {
            file: Some(files[index].inode),
            offset,
        },
        lost,
    })
}

/// The most of each stream one `logs` reply carries.
const MAX_LOG_CHUNK: u64 = 64 * 1024;

/// The most one request line may hold.
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;

/// Serves the user's socket until the listener fails. Each connection carries one request and
/// gets one reply line; a peer of another user is refused before anything is read.
#[cfg(unix)]
pub async fn serve(
    listener: tokio::net::UnixListener,
    local: std::sync::Arc<LocalCoordinator>,
) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let local = std::sync::Arc::clone(&local);
        tokio::spawn(async move {
            // SAFETY: getuid has no preconditions and cannot fail.
            let me = unsafe { libc::getuid() };
            // A connection that fails affects only its own caller.
            let _ = serve_connection(stream, &local, me).await;
        });
    }
}

/// One connection, served for the user `me`: the agent's own user, which tests replace to see
/// a peer of another user refused.
#[cfg(unix)]
async fn serve_connection(
    stream: tokio::net::UnixStream,
    local: &LocalCoordinator,
    me: libc::uid_t,
) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let peer = stream.peer_cred()?;
    let (read, mut write) = stream.into_split();
    let reply = if peer.uid() != me {
        refusal(
            "ERR_CEDEGRID_LOCAL_PEER",
            "this agent serves only its own user".to_owned(),
        )
    } else {
        let mut line = Vec::new();
        BufReader::new(read.take(MAX_REQUEST_BYTES))
            .read_until(b'\n', &mut line)
            .await?;
        match serde_json::from_slice::<LocalRequest>(&line) {
            Ok(request) => answer(local, request),
            Err(error) => refusal(
                "ERR_CEDEGRID_LOCAL_REQUEST",
                format!("the request could not be read: {error}"),
            ),
        }
    };
    let mut text = serde_json::to_vec(&reply)?;
    text.push(b'\n');
    write.write_all(&text).await?;
    Ok(())
}

fn refusal(code: &str, message: String) -> serde_json::Value {
    serde_json::json!({"error": {"code": code, "message": message}})
}

/// The reply to one request, as JSON.
pub fn answer(local: &LocalCoordinator, request: LocalRequest) -> serde_json::Value {
    match request {
        LocalRequest::Run { task, env, tty } => match local.submit_run(*task, env, tty) {
            Ok(run_id) => {
                let level = local.level();
                serde_json::json!({
                    "run_id": run_id,
                    "control_level": level.level,
                    "control_reason": level.reason,
                })
            }
            Err(error) => refusal("ERR_CEDEGRID_RUN_REFUSED", format!("{error:#}")),
        },
        LocalRequest::Level => {
            let level = crate::control_level::agent_level();
            serde_json::json!({
                "control_level": level.level,
                "control_reason": level.reason,
                "contenders_share_cgroup": level.contenders_share_cgroup,
            })
        }
        LocalRequest::Ps => match local.detailed_runs() {
            Ok(runs) => serde_json::json!({ "runs": runs }),
            Err(error) => refusal("ERR_CEDEGRID_LOCAL", format!("{error:#}")),
        },
        LocalRequest::Top => match local.top() {
            Ok(reply) => reply,
            Err(error) => refusal("ERR_CEDEGRID_LOCAL", format!("{error:#}")),
        },
        LocalRequest::Logs {
            run_id,
            stdout_offset,
            stderr_offset,
            stdout_file,
            stderr_file,
        } => match local.resolve_run(&run_id).and_then(|run_id| {
            local.logs(
                &run_id,
                LogPosition {
                    file: stdout_file,
                    offset: stdout_offset,
                },
                LogPosition {
                    file: stderr_file,
                    offset: stderr_offset,
                },
            )
        }) {
            Ok(reply) => reply,
            Err(error) => refusal("ERR_CEDEGRID_LOGS", format!("{error:#}")),
        },
        LocalRequest::Stop { run_id, force } => match local
            .resolve_run(&run_id)
            .and_then(|run_id| local.stop(&run_id, force).map(|()| run_id))
        {
            Ok(run_id) => serde_json::json!({ "run_id": run_id, "state": "draining" }),
            Err(error) => refusal("ERR_CEDEGRID_STOP_REFUSED", format!("{error:#}")),
        },
    }
}

// The local agent protects its state with namespace locks, which exist only on Unix.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::protocol::Response;

    /// Each resource's admission hold reaches `ps` and `top` as one reason naming its resources,
    /// so a run waiting to start can say why; a code the node reasons already carry is not
    /// repeated.
    #[test]
    fn admission_holds_name_their_resources() {
        use crate::contention::{Admission, ResourceKey};
        let mut decision: crate::model::Decision = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "node_id": "node", "observe_only": false,
            "managed_budget": {}, "admission_headroom": {}, "expansion_allowed": false,
            "would_drain": [], "reasons": [],
            "reason_codes": [{"code": "admission_floor_breached", "text": "node-wide"}],
        }))
        .unwrap();
        for (key, admission) in [
            (ResourceKey::Cpu, Admission::held("admission_cooling_down")),
            (ResourceKey::Ram, Admission::held("admission_cooling_down")),
            (
                ResourceKey::GpuMemory("GPU-0".into()),
                Admission::blocked("admission_floor_breached"),
            ),
            (ResourceKey::GpuCompute("GPU-0".into()), Admission::Open),
        ] {
            decision.resources.insert(
                key,
                crate::model::ResourceStatus {
                    admission: Some(admission),
                    ..Default::default()
                },
            );
        }
        let holds = admission_holds(&decision);
        assert_eq!(holds.len(), 1, "{holds:?}");
        assert_eq!(holds[0].code, "admission_cooling_down");
        assert!(holds[0].text.starts_with("cpu, ram: "), "{}", holds[0].text);
    }

    /// The agent checks state on a mergerfs branch against that branch's copy of the home, but
    /// only where the home path in the union resolves back to the same state: state on another
    /// branch, outside the home's copies, or without mergerfs's xattr is checked against the
    /// home itself, so the agent still refuses it.
    #[test]
    fn state_on_a_mergerfs_branch_is_checked_against_the_branch_home() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("union/home/user");
        std::fs::create_dir_all(home.join(".local/state")).unwrap();
        let first = root.join("disk1/home/user");
        let second = root.join("disk2/home/user");
        for branch in [&first, &second] {
            std::fs::create_dir_all(branch.join(".local/state")).unwrap();
        }
        let union = root.join("union");
        let filesystem = move |path: &Path| -> Result<crate::state::StoragePreflight> {
            let fuse = path.starts_with(&union);
            Ok(crate::state::StoragePreflight {
                requested_path: path.into(),
                inspected_path: path.into(),
                filesystem: if fuse { "fuse" } else { "ext" }.into(),
                supported: !fuse,
                detail: String::new(),
                mount_type: None,
            })
        };
        // The home is on both branches; its state directory's parent only on the first.
        let listed = |paths: &[&Path]| {
            paths
                .iter()
                .flat_map(|path| {
                    let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
                    bytes.push(0);
                    bytes
                })
                .collect::<Vec<u8>>()
        };
        let xattr = |path: &Path, name: &str| {
            if name != "user.mergerfs.allpaths" {
                None
            } else if path == home {
                Some(listed(&[&first, &second]))
            } else if path == home.join(".local/state") {
                Some(listed(&[&first.join(".local/state")]))
            } else {
                None
            }
        };
        let state = first.join(".local/state/cedegrid/state");
        // What the agent's default configuration resolves to, and the home it is checked in.
        assert_eq!(
            union_branch(
                &home.join(".local/state/cedegrid/state"),
                &filesystem,
                &xattr
            ),
            Some(state.clone())
        );
        assert_eq!(state_home(&state, &home, &filesystem, &xattr), first);
        // State under the home itself needs no mapping.
        let plain = home.join(".local/state/cedegrid/state");
        assert_eq!(state_home(&plain, &home, &filesystem, &xattr), home);
        // The second branch holds the home but not this state: refused as before.
        let other = second.join(".local/state/cedegrid/state");
        assert_eq!(state_home(&other, &home, &filesystem, &xattr), home);
        // Outside every copy of the home, or with no xattr, the home stays the home.
        let outside = root.join("disk1/elsewhere/state");
        assert_eq!(state_home(&outside, &home, &filesystem, &xattr), home);
        assert_eq!(
            state_home(&state, &home, &filesystem, &|_: &Path, _: &str| None),
            home
        );
    }

    /// A home on mergerfs: the local state follows the one branch that holds the nearest
    /// existing directory, and stays where it is when the directory is on two branches, when
    /// mergerfs gives no xattr, when the branch is not a local disk, or off FUSE.
    #[test]
    fn local_state_follows_a_mergerfs_home_to_its_one_branch() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let union = dir.path().join("union");
        let existing = union.join("user/.local/state");
        std::fs::create_dir_all(&existing).unwrap();
        let state = existing.join("cedegrid/state");
        let branch = dir.path().join("disk1/user/.local/state");
        let other = dir.path().join("disk2/user/.local/state");
        // FUSE under the union, and the branches a local disk unless `local` is false.
        let filesystem = |local: bool| {
            let union = union.clone();
            move |path: &Path| -> Result<crate::state::StoragePreflight> {
                let fuse = path.starts_with(&union);
                Ok(crate::state::StoragePreflight {
                    requested_path: path.into(),
                    inspected_path: path.into(),
                    filesystem: if fuse { "fuse" } else { "ext" }.into(),
                    supported: !fuse && local,
                    detail: String::new(),
                    mount_type: None,
                })
            }
        };
        let listing = |paths: Vec<PathBuf>| {
            let existing = existing.clone();
            move |path: &Path, name: &str| {
                (path == existing && name == "user.mergerfs.allpaths").then(|| {
                    paths
                        .iter()
                        .flat_map(|path| {
                            let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
                            bytes.push(0);
                            bytes
                        })
                        .collect()
                })
            }
        };
        assert_eq!(
            union_branch(&state, &filesystem(true), &listing(vec![branch.clone()])),
            Some(branch.join("cedegrid/state"))
        );
        assert_eq!(
            union_branch(
                &state,
                &filesystem(true),
                &listing(vec![branch.clone(), other])
            ),
            None
        );
        assert_eq!(
            union_branch(&state, &filesystem(true), &|_: &Path, _: &str| None),
            None
        );
        assert_eq!(
            union_branch(&state, &filesystem(false), &listing(vec![branch.clone()])),
            None
        );
        // Off FUSE, the state stays where it is without asking mergerfs.
        let local = dir.path().join("disk1/user/.local/state/cedegrid/state");
        assert_eq!(
            union_branch(&local, &filesystem(true), &listing(vec![branch])),
            None
        );
    }

    /// The local coordinator answers in process: the pools exist, an operator's status request
    /// is served, and a node request is answered as the node.
    #[test]
    fn the_local_coordinator_answers_without_a_network() {
        let dir = crate::namespace::TestStateDir(
            tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap(),
        );
        let local = LocalCoordinator::open(
            dir.path(),
            crate::state::StorageProfile::default(),
            LOCAL_NODE,
            4,
        )
        .unwrap();
        match local
            .operator_request(Request::Status { job_id: None })
            .unwrap()
        {
            Response::Status { pools, .. } => {
                let ids: Vec<&str> = pools.iter().map(|pool| pool.pool_id.as_str()).collect();
                assert!(ids.contains(&"local-guaranteed") && ids.contains(&"local-opportunistic"));
            }
            other => panic!("{other:?}"),
        }
        // Reopening keeps the same pools.
        drop(local);
        LocalCoordinator::open(
            dir.path(),
            crate::state::StorageProfile::default(),
            LOCAL_NODE,
            4,
        )
        .unwrap();
    }

    /// T008: a peer of another user is refused with its request unread, and the agent's own
    /// user is served. A test cannot connect as another user, so the served user is the one
    /// replaced.
    #[test]
    fn a_peer_of_another_user_is_refused() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = crate::namespace::TestStateDir(
            tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap(),
        );
        let local = LocalCoordinator::open(
            dir.path(),
            crate::state::StorageProfile::default(),
            LOCAL_NODE,
            4,
        )
        .unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let me = unsafe { libc::getuid() };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for (served, refused) in [(me.wrapping_add(1), true), (me, false)] {
                let (client, server) = tokio::net::UnixStream::pair().unwrap();
                let (read, mut write) = client.into_split();
                write.write_all(b"{\"op\":\"ps\"}\n").await.unwrap();
                serve_connection(server, &local, served).await.unwrap();
                let mut line = String::new();
                BufReader::new(read).read_line(&mut line).await.unwrap();
                let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
                if refused {
                    assert_eq!(reply["error"]["code"], "ERR_CEDEGRID_LOCAL_PEER", "{reply}");
                    assert!(reply.get("runs").is_none(), "{reply}");
                } else {
                    assert_eq!(reply["runs"], serde_json::json!([]), "{reply}");
                }
            }
        });
    }

    /// The agent says its level on request, and an agent that does not say counts as Tracked,
    /// so `--require-containment` refuses and no run is presented as contained (FR-040).
    #[test]
    fn an_agent_that_does_not_say_its_level_counts_as_tracked() {
        use crate::control_level::{ControlLevel, require_containment};
        use std::io::{BufRead, BufReader, Write};
        let dir = crate::namespace::TestStateDir(
            tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap(),
        );
        let local = LocalCoordinator::open(
            dir.path(),
            crate::state::StorageProfile::default(),
            LOCAL_NODE,
            4,
        )
        .unwrap();
        let reply = answer(&local, LocalRequest::Level);
        assert!(
            reply["control_level"].is_string() && reply["control_reason"].is_string(),
            "{reply}"
        );
        let sockets = tempfile::tempdir().unwrap();
        let socket = sockets.path().join("a.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for reply in [
                r#"{"error":{"code":"ERR_CEDEGRID_LOCAL_REQUEST","message":"unknown variant level"}}"#,
                r#"{"control_level":"full","control_reason":"the configured delegated cgroup subtree holds this agent's runs"}"#,
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), r#"{"op":"level"}"#);
                writeln!(stream, "{reply}").unwrap();
            }
        });
        let unsaid = level(&socket);
        assert_eq!(unsaid.level, ControlLevel::Tracked);
        assert!(require_containment(&unsaid).is_err());
        let full = level(&socket);
        assert_eq!(full.level, ControlLevel::Full, "{}", full.reason);
        require_containment(&full).unwrap();
        server.join().unwrap();
    }

    /// A local agent's file goes over the local defaults, and `local.idle_exit_s` is at least 1.
    #[test]
    fn a_local_file_keeps_the_local_defaults_it_does_not_name() {
        let mut table: toml::Table =
            toml::from_str("config_version = 1\n[local]\nidle_exit_s = 3\n").unwrap();
        local_table(&mut table).unwrap();
        assert_eq!(table["node_mode"].as_str(), Some("guaranteed"));
        assert_eq!(
            table["state_dir"].as_str().map(PathBuf::from),
            Some(default_config().unwrap().state_dir)
        );
        let mut named: toml::Table =
            toml::from_str("state_dir = \"elsewhere\"\nnode_mode = \"opportunistic\"\n").unwrap();
        local_table(&mut named).unwrap();
        assert_eq!(named["state_dir"].as_str(), Some("elsewhere"));
        assert_eq!(named["node_mode"].as_str(), Some("opportunistic"));
        let mut config = default_config().unwrap();
        config.local.idle_exit_s = 0;
        assert!(config.validate().is_err());
    }

    /// `logs` follows a stream across rotations (003 FR-016): a reader in a rotated file reads
    /// its rest and then each newer file, a reader whose file was removed is told output was
    /// lost and starts at the oldest kept file, and an offset without a file is read as one in
    /// the current file, as older agents gave it.
    #[test]
    fn logs_follows_a_stream_across_rotations() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = |index: usize| match index {
            0 => dir.path().join("stdout.log"),
            _ => dir.path().join(format!("stdout.log.{index}")),
        };
        // The capture's rotation with `keep` files: shift up, the oldest past `keep` goes.
        let rotate = |keep: usize, next: &[u8]| {
            for index in (0..keep).rev() {
                if path(index).exists() {
                    if index + 1 >= keep {
                        std::fs::remove_file(path(index)).unwrap();
                    } else {
                        std::fs::rename(path(index), path(index + 1)).unwrap();
                    }
                }
            }
            std::fs::write(path(0), next).unwrap();
        };
        let append = |bytes: &[u8]| {
            std::fs::OpenOptions::new()
                .append(true)
                .open(path(0))
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };
        let read = |at: LogPosition| read_stream(dir.path(), "stdout.log", at).unwrap();
        let inode = |index: usize| super::inode(&std::fs::metadata(path(index)).unwrap());

        // Nothing captured yet: nothing to read, and the position stays.
        assert_eq!(
            read(LogPosition::default()),
            StreamRead::unchanged(LogPosition::default())
        );
        std::fs::write(path(0), b"aaaa").unwrap();
        let first = read(LogPosition::default());
        assert_eq!((first.text.as_str(), first.lost), ("aaaa", false));
        assert_eq!(
            first.next,
            LogPosition {
                file: Some(inode(0)),
                offset: 4
            }
        );
        append(b"bb");
        // Held open, so that no newer file takes its inode once rotation removes it.
        let (a, _a) = (inode(0), std::fs::File::open(path(0)).unwrap());
        let more = read(first.next);
        assert_eq!(more.text, "bb");
        // One rotation: the rest of `.1`, then the new file.
        rotate(3, b"cc");
        let rotated = read(more.next);
        assert_eq!((rotated.text.as_str(), rotated.lost), ("cc", false));
        assert_eq!(
            rotated.next,
            LogPosition {
                file: Some(inode(0)),
                offset: 2
            }
        );
        // Without a file, the same offset is past the shorter current file, so `.1` holds it.
        let legacy = read(LogPosition {
            file: None,
            offset: 6,
        });
        assert_eq!((legacy.text.as_str(), legacy.lost), ("cc", false));
        // Two rotations between reads: the reader's file is now `.2`.
        append(b"dd");
        rotate(3, b"ee");
        rotate(3, b"ff");
        assert_eq!(read(rotated.next).text, "ddeeff");
        // A fresh reader starts at the oldest kept file.
        assert_eq!(read(LogPosition::default()).text, "ccddeeff");
        // The reader's file is removed.
        let behind = LogPosition {
            file: Some(inode(2)),
            offset: 1,
        };
        let _behind = std::fs::File::open(path(2)).unwrap();
        rotate(3, b"gg");
        let lost = read(behind);
        assert_eq!((lost.text.as_str(), lost.lost), ("eeffgg", true));
        let gone = read(LogPosition {
            file: Some(a),
            offset: 2,
        });
        assert!(gone.lost);
        // One file kept: without a file, a shorter current file and no `.1` mean lost output.
        let single = tempfile::tempdir().unwrap();
        std::fs::write(single.path().join("stdout.log"), b"zz").unwrap();
        let alone = read_stream(
            single.path(),
            "stdout.log",
            LogPosition {
                file: None,
                offset: 9,
            },
        )
        .unwrap();
        assert_eq!((alone.text.as_str(), alone.lost), ("zz", true));
        // A rotation in progress leaves `.1` free while `.2` exists; the listing reaches it.
        std::fs::rename(path(2), path(3)).unwrap();
        std::fs::rename(path(1), path(2)).unwrap();
        assert!(!path(1).exists());
        assert_eq!(read(LogPosition::default()).text, "eeffgg");
        // Replies are bounded: a large rotated file is read in parts that keep their place.
        let large = tempfile::tempdir().unwrap();
        let big = vec![b'x'; MAX_LOG_CHUNK as usize + 10];
        std::fs::write(large.path().join("stdout.log.1"), &big).unwrap();
        std::fs::write(large.path().join("stdout.log"), b"yy").unwrap();
        let part = read_stream(large.path(), "stdout.log", LogPosition::default()).unwrap();
        assert_eq!(part.text.len() as u64, MAX_LOG_CHUNK);
        let rest = read_stream(large.path(), "stdout.log", part.next).unwrap();
        assert_eq!(rest.text, format!("{}yy", "x".repeat(10)));
        assert!(!rest.lost);
    }

    /// A run counts as stopped only once its outcome confirms release; a non-replay-safe run's
    /// coordinator flag alone does not make it unknown, and a missing outcome does.
    #[test]
    fn a_run_is_stopped_only_once_its_release_is_confirmed() {
        use crate::state::{TaskRecord, TaskStatus};
        let dir = crate::namespace::TestStateDir(
            tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap(),
        );
        let local = LocalCoordinator::open(
            dir.path(),
            crate::state::StorageProfile::default(),
            LOCAL_NODE,
            4,
        )
        .unwrap();
        let record = |status, assignment: Option<&str>| TaskRecord {
            task_id: "run-1".to_owned(),
            replay_safe: false,
            status,
            generation: 1,
            assignment_id: assignment.map(str::to_owned),
            receipt_hash: None,
        };
        let outcome = |assignment: &str, phase: &str, exit: &str, signal: &str| {
            let attempt = dir.path().join("attempts").join(assignment);
            std::fs::create_dir_all(&attempt).unwrap();
            std::fs::write(
                attempt.join("execution-outcome.json"),
                format!(
                    r#"{{"record":{{"task_id":"run-1","assignment_id":"{assignment}","generation":1,"class":"guaranteed","phase":"{phase}","resources":{{"cpu_millicores":1000,"ram_mib":512,"gpu_memory_mib":{{}}}},"identity":{{"pid":1234,"boot_id":"00000000-0000-0000-0000-000000000000","start_time":1,"assignment_id":"{assignment}","generation":1}},"backend":"rootless","evidence":[],"detail":""}},"exit_code":{exit},"termination_signal":{signal},"yielded":false,"process_handle":"","drain_started_ms":null,"termination_started_ms":null,"process_exit_ms":1,"release_confirmed_ms":2}}"#
                ),
            )
            .unwrap();
        };
        let state = |record: &TaskRecord| local.view(record).state;
        assert_eq!(state(&record(TaskStatus::Queued, None)), "starting");
        assert_eq!(state(&record(TaskStatus::Assigned, Some("a"))), "running");
        local.stopping.lock().unwrap().insert("run-1".to_owned());
        assert_eq!(state(&record(TaskStatus::Assigned, Some("a"))), "draining");
        // The coordinator's flag without an outcome is unknown, never stopped.
        assert_eq!(
            state(&record(TaskStatus::NeedsReconciliation, Some("a"))),
            "needs_reconciliation"
        );
        // An outcome that does not confirm release does not end the run either.
        outcome("a", "running", "null", "null");
        assert_eq!(
            state(&record(TaskStatus::NeedsReconciliation, Some("a"))),
            "needs_reconciliation"
        );
        outcome("b", "released", "null", "15");
        let view = local.view(&record(TaskStatus::NeedsReconciliation, Some("b")));
        assert_eq!(
            (view.state, view.exit_code, view.signal),
            ("stopped", None, Some(15))
        );
        assert!(view.ended());
        outcome("c", "released", "7", "null");
        let view = local.view(&record(TaskStatus::NeedsReconciliation, Some("c")));
        assert_eq!((view.state, view.exit_code), ("stopped", Some(7)));
        assert_eq!(state(&record(TaskStatus::Cancelled, None)), "stopped");
    }
}
