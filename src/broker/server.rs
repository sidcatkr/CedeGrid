//! The broker's listener (FR-002, FR-008, FR-011, T020, T032, T034).
//!
//! One request per connection, bounded in size, time and rate, answered by a fixed set of
//! workers. A synchronous server with no async runtime, so it can be reviewed line by line.

use super::admin_policy::AdminPolicy;
use super::moves::{CgroupFs, move_job};
use super::oom::ProcessAccess;
use super::peer::{Accounts, PeerCredentials, authorize, peer_credentials};
use super::request::{
    MAX_REQUEST_BYTES, RaiseLevel, Refusal, RefusalCode, Reply, Request, parse_frame,
};
use super::systemd::{Systemd, caller_units, start_units, status_units, stop_units};
use super::units::Placement;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long a caller has, from accept, to send its request (*provisional*).
pub const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the broker waits to hand a reply over.
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// Workers answering requests.
pub const WORKERS: usize = 4;

/// Accepted connections waiting for a worker; past this the broker answers `rate_limited`.
pub const QUEUE: usize = 16;

/// Requests one user may send in a burst, and per second after it (*provisional*).
pub const RATE_BURST: u32 = 8;
pub const RATE_PER_SECOND: u32 = 2;

/// How long a caller's request waits for an earlier one of the same caller before it is refused.
pub const CALLER_WAIT: Duration = Duration::from_millis(400);

/// A token bucket per user ID (FR-008).
#[derive(Debug)]
pub struct RateLimiter {
    burst: f64,
    per_second: f64,
    buckets: HashMap<u32, (f64, Instant)>,
}

impl RateLimiter {
    pub fn new(burst: u32, per_second: u32) -> Self {
        Self {
            burst: f64::from(burst.max(1)),
            per_second: f64::from(per_second),
            buckets: HashMap::new(),
        }
    }

    /// Takes one token for `uid` at `now`, if one is left.
    pub fn allow(&mut self, uid: u32, now: Instant) -> bool {
        if self.buckets.len() > 4096 {
            let (burst, per_second) = (self.burst, self.per_second);
            self.buckets.retain(|_, (tokens, at)| {
                *tokens + per_second * now.saturating_duration_since(*at).as_secs_f64() < burst
            });
        }
        let (tokens, at) = self.buckets.entry(uid).or_insert((self.burst, now));
        let refill = self.per_second * now.saturating_duration_since(*at).as_secs_f64();
        *tokens = (*tokens + refill).min(self.burst);
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Everything the workers share.
pub struct BrokerState {
    pub systemd: Box<dyn Systemd + Send + Sync>,
    pub accounts: Box<dyn Accounts + Send + Sync>,
    /// Loads the administrator policy; called at each request (FR-010).
    pub load_policy: Box<dyn Fn() -> anyhow::Result<AdminPolicy> + Send + Sync>,
    pub host_uid_min: u32,
    /// Whether `user.slice` splits CPU between accounts, for `units.ordinary_slice = "auto"`.
    pub user_slice_splits_cpu: Box<dyn Fn() -> bool + Send + Sync>,
    /// The cgroup files moves read and write.
    pub cgroups: Box<dyn CgroupFs + Send + Sync>,
    /// How moves hold processes.
    pub processes: Box<dyn ProcessAccess + Send + Sync>,
    pub rate: Mutex<RateLimiter>,
    /// One lock per caller, so a caller's requests run one at a time.
    pub callers: Mutex<HashMap<u32, Arc<Mutex<()>>>>,
    /// When each raised account slice's lease ends, its level and the weight it set, by caller
    /// (006 FR-018).
    pub raises: Mutex<HashMap<u32, (Instant, RaiseLevel, u64)>>,
    /// Where each raise is also recorded, one file per caller, so a broker that starts or
    /// stops later finds a raise left at a weight the policy no longer lists; none in tests
    /// that do not look at it.
    pub raise_records: Option<std::path::PathBuf>,
}

/// The broker's own runtime directory (`RuntimeDirectory=` of its unit), kept across restarts.
pub const RAISE_RECORDS_DIR: &str = "/run/cedegrid-broker";

/// Records that the account slice of `uid` may carry `weight` from this broker. A record that
/// cannot be written costs only the later lookup, which the policy's weights still cover.
fn record_raise(state: &BrokerState, uid: u32, weight: u64) {
    if let Some(dir) = &state.raise_records
        && let Err(error) = std::fs::write(dir.join(uid.to_string()), weight.to_string())
    {
        journal(&format!("raise of uid={uid} not recorded: {error}"));
    }
}

fn forget_raise(state: &BrokerState, uid: u32) {
    if let Some(dir) = &state.raise_records {
        // Already gone is the same as removed.
        let _ = std::fs::remove_file(dir.join(uid.to_string()));
    }
}

/// The raises recorded in `dir`: each caller and the weight its slice was given.
pub fn recorded_raises(dir: &std::path::Path) -> Vec<(u32, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut raises: Vec<(u32, u64)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let uid: u32 = name.parse().ok()?;
            // Only the canonical spelling is the broker's own file.
            (uid.to_string() == name).then_some(())?;
            let weight = std::fs::read_to_string(entry.path())
                .ok()?
                .trim()
                .parse()
                .ok()?;
            Some((uid, weight))
        })
        .collect();
    raises.sort_unstable();
    raises
}

/// Ends the raises recorded in `dir`: each account slice that still carries its recorded weight
/// is reset, and the record removed. Returns the user IDs whose record was cleared.
pub fn end_recorded_raises(systemd: &dyn Systemd, dir: &std::path::Path) -> Vec<u32> {
    let mut ended = Vec::new();
    for (uid, weight) in recorded_raises(dir) {
        let slice = super::systemd::account_slice(uid);
        match super::systemd::reset_account_slice(systemd, &slice, &[weight]) {
            Ok(()) => {
                let _ = std::fs::remove_file(dir.join(uid.to_string()));
                journal(&format!(
                    "raise ended: uid={uid} recorded by a stopped broker"
                ));
                ended.push(uid);
            }
            Err(refusal) => journal(&format!(
                "raise of uid={uid} not reset: {}",
                refusal.message
            )),
        }
    }
    ended
}

/// How long a raise lasts without the caller renewing it (006 FR-018).
pub const RAISE_LEASE: Duration = Duration::from_secs(30);

/// Resets every account slice whose raise lease ended before `now`, and every one at once while
/// the policy does not permit its level, its caller is no longer a member, or no job runs in
/// the caller's ordinary unit (006 FR-018).
pub fn expire_raises(state: &BrokerState, now: Instant) {
    let leases: Vec<(u32, Instant, RaiseLevel, u64)> = state
        .raises
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .map(|(uid, (until, level, weight))| (*uid, *until, *level, *weight))
        .collect();
    if leases.is_empty() {
        return;
    }
    // An unreadable policy or group database ends the raise: it fails closed.
    let policy = (state.load_policy)().ok();
    for (uid, until, level, set) in leases {
        let permitted = policy.as_ref().is_some_and(|policy| match level {
            RaiseLevel::Unprotected => policy.unprotected.value,
            RaiseLevel::Plain => policy.plain_priority.value,
        });
        let reason = if !permitted {
            "its level not permitted"
        } else if !state.accounts.is_member(uid).unwrap_or(false) {
            "not a member"
        } else if until <= now {
            "lease expired"
        } else if !raise_has_work(state, uid) {
            "no job runs in its unit"
        } else {
            continue;
        };
        let slice = super::systemd::account_slice(uid);
        // The weight this lease set, and the policy's two where it can be read.
        let mut weights = vec![set];
        if let Some(policy) = &policy {
            weights.extend([
                policy.unprotected_cpu_weight.value,
                policy.plain_priority_cpu_weight.value,
            ]);
        }
        match super::systemd::reset_account_slice(state.systemd.as_ref(), &slice, &weights) {
            Ok(()) => {
                // A lease the caller renewed meanwhile is a new raise and stays.
                let mut raises = state
                    .raises
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if raises.get(&uid) == Some(&(until, level, set)) {
                    raises.remove(&uid);
                    forget_raise(state, uid);
                }
                journal(&format!("raise ended: uid={uid} {reason}"));
            }
            Err(refusal) => journal(&format!(
                "raise of uid={uid} not reset: {}",
                refusal.message
            )),
        }
    }
}

/// Whether a job runs in the ordinary unit of `uid`, where that unit is in its account slice.
/// A unit that cannot be read has none.
fn raise_has_work(state: &BrokerState, uid: u32) -> bool {
    let Ok(primary_gid) = state.accounts.primary_gid(uid) else {
        return false;
    };
    let caller = super::units::Caller { uid, primary_gid };
    status_units(state.systemd.as_ref(), caller).is_ok_and(|units| {
        super::systemd::raisable_unit(&units, uid)
            .is_some_and(|unit| super::systemd::job_runs(state.cgroups.as_ref(), unit))
    })
}

/// Resets the account slices a stopped broker left raised: those `raised_slices` finds in `dir`
/// at `weight` (006 FR-018). Returns the user IDs reset.
pub fn end_left_raises(systemd: &dyn Systemd, weight: u64, dir: &std::path::Path) -> Vec<u32> {
    let mut ended = Vec::new();
    for uid in super::systemd::raised_slices(dir, weight) {
        match systemd.set_slice_weight(&super::systemd::account_slice(uid), None) {
            Ok(()) => {
                journal(&format!("raise ended: uid={uid} left by a stopped broker"));
                ended.push(uid);
            }
            Err(refusal) => journal(&format!(
                "raise of uid={uid} not reset: {}",
                refusal.message
            )),
        }
    }
    ended
}

/// The second argument with which the broker's unit runs it after it stops (`ExecStopPost`).
pub const END_RAISES_ARGUMENT: &str = "end-raises";

/// The weights a left raise can carry: both levels' from the policy, or their defaults when
/// the policy is unreadable.
#[cfg(target_os = "linux")]
fn left_raise_weights() -> Vec<u64> {
    let mut weights = super::admin_policy::load().map_or(
        vec![
            super::admin_policy::DEFAULT_UNPROTECTED_CPU_WEIGHT,
            super::admin_policy::DEFAULT_PLAIN_PRIORITY_CPU_WEIGHT,
        ],
        |policy| {
            vec![
                policy.unprotected_cpu_weight.value,
                policy.plain_priority_cpu_weight.value,
            ]
        },
    );
    weights.sort_unstable();
    weights.dedup();
    weights
}

/// One journal line (FR-011). Losing a log line never stops the broker. Names a member chose,
/// such as a cgroup's, can be part of a line, so control characters are replaced.
pub fn journal(line: &str) {
    let line: String = line
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "cedegrid-broker: {line}");
}

/// Reads one request's bytes: up to the newline, at most `MAX_REQUEST_BYTES + 1`, before
/// `deadline`.
pub fn read_frame(stream: &UnixStream, deadline: Instant) -> Result<Vec<u8>, Refusal> {
    let timeout = || {
        Refusal::new(
            RefusalCode::RequestTimeout,
            "request not received within 2 s of connecting",
        )
    };
    let mut frame = Vec::new();
    let mut chunk = [0u8; 4096];
    while frame.len() <= MAX_REQUEST_BYTES {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout());
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|_| timeout())?;
        let read = match (&*stream).read(&mut chunk) {
            Ok(read) => read,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(timeout());
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(timeout()),
        };
        if read == 0 {
            break;
        }
        frame.extend_from_slice(&chunk[..read]);
        if chunk[..read].contains(&b'\n') {
            break;
        }
    }
    frame.truncate(MAX_REQUEST_BYTES + 1);
    Ok(frame)
}

/// The outcome of one request, for the reply and the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handled {
    pub reply: Reply,
    pub kind: &'static str,
}

/// Answers one request from `peer`. The caller is checked before the request is read.
pub fn handle(state: &BrokerState, peer: PeerCredentials, frame: &[u8]) -> Handled {
    let refused = |refusal: Refusal, kind| Handled {
        reply: Reply::refused(&refusal),
        kind,
    };
    let caller = match authorize(peer, state.accounts.as_ref(), state.host_uid_min) {
        Ok(caller) => caller,
        Err(refusal) => return refused(refusal, "-"),
    };
    let request = match parse_frame(frame) {
        Ok(request) => request,
        Err(refusal) => return refused(refusal, "-"),
    };
    // Two requests from one caller at once would race on the same unit names.
    let caller_lock = Arc::clone(
        state
            .callers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(caller.uid)
            .or_default(),
    );
    let kind = request.kind();
    // A second request waits for the caller's first only this long. Waiting holds a worker, so
    // with the rate limit this bounds how many workers one caller's slow requests can hold.
    let waited = Instant::now();
    let _serialized = loop {
        match caller_lock.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) if waited.elapsed() < CALLER_WAIT => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                return refused(
                    Refusal::new(
                        RefusalCode::RateLimited,
                        "another request of yours is still running; retry when it has finished",
                    ),
                    kind,
                );
            }
        }
    };
    let policy = match (state.load_policy)() {
        Ok(policy) => policy,
        Err(error) => {
            journal(&format!("the administrator policy was refused: {error:#}"));
            return refused(
                Refusal::new(
                    RefusalCode::PolicyRefused,
                    "/etc/cedegrid/policy.toml rejected; ask an administrator to check the broker journal",
                ),
                kind,
            );
        }
    };
    // System accounts above UID_MIN, as the policy lists them, are refused too (FR-004).
    if policy.system_accounts.value.contains(caller.uid) {
        return refused(
            Refusal::new(
                RefusalCode::RefusedAccount,
                "system accounts (principals.system_accounts.uid_ranges) cannot use System mode; connect as a regular user",
            ),
            kind,
        );
    }
    if let Some(mode) = request.mode()
        && !policy.allows(mode)
    {
        let allowed: Vec<&str> = policy
            .allowed_modes
            .value
            .iter()
            .map(|mode| mode.name())
            .collect();
        return refused(
            Refusal::new(
                RefusalCode::ModeNotAllowed,
                format!(
                    "mode {} not allowed by policy modes.allowed (allowed: {})",
                    mode.name(),
                    allowed.join(", ")
                ),
            ),
            kind,
        );
    }
    let systemd = state.systemd.as_ref();
    let result = match request {
        Request::Start { .. } => {
            let placement = Placement {
                ordinary_slice: policy
                    .ordinary_slice
                    .value
                    .resolve((state.user_slice_splits_cpu)()),
                pam: policy.pam_session.value,
            };
            start_units(systemd, caller, &policy, placement).and_then(|units| {
                if let Err(refusal) = ensure_idle_slice(state.cgroups.as_ref()) {
                    // Without cpu.idle, Yield First work would compete at a normal weight.
                    let _stopped = systemd.stop(&super::units::unit_name(
                        super::units::UnitKind::Idle,
                        caller.uid,
                    ));
                    return Err(refusal);
                }
                // The unit's user owns the tree below it; these limits, which it cannot lift,
                // keep that tree within what the OOM pass reads.
                for unit in units.iter().filter(|unit| unit.cgroup.starts_with('/')) {
                    if let Err(error) =
                        super::oom::limit_unit_tree(state.cgroups.as_ref(), &unit.cgroup)
                    {
                        journal(&format!(
                            "the cgroup tree of {} is not limited: {error:#}",
                            unit.cgroup
                        ));
                        return Err(Refusal::new(
                            RefusalCode::SystemdFailed,
                            "cannot limit your unit's cgroup tree; ask an administrator to check the broker journal",
                        ));
                    }
                }
                Ok(units)
            })
        }
        Request::Stop => stop_units(systemd, caller).and_then(|units| {
            // A stopped unit's raise ends with it (006 FR-018). The lease goes only once the
            // reset went through; until then the expiry check tries again.
            let lease = state
                .raises
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&caller.uid)
                .copied();
            if let Some((_, _, set)) = lease {
                super::systemd::reset_account_slice(
                    systemd,
                    &super::systemd::account_slice(caller.uid),
                    &[
                        set,
                        policy.unprotected_cpu_weight.value,
                        policy.plain_priority_cpu_weight.value,
                    ],
                )?;
                state
                    .raises
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&caller.uid);
                forget_raise(state, caller.uid);
            }
            Ok(units)
        }),
        Request::Raise { on: true, level } => {
            let weight = match level {
                RaiseLevel::Unprotected => policy.unprotected_cpu_weight.value,
                RaiseLevel::Plain => policy.plain_priority_cpu_weight.value,
            };
            // The lease and its record are there before the weight is written, so a raise whose
            // write went through but whose answer was lost still ends.
            let earlier = state
                .raises
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(caller.uid, (Instant::now() + RAISE_LEASE, level, weight));
            record_raise(state, caller.uid, weight);
            super::systemd::raise_account_slice(
                systemd,
                state.cgroups.as_ref(),
                caller,
                &policy,
                true,
                level,
            )
            .inspect_err(|refusal| {
                // Refused before any write: the caller's earlier lease, if any, stands as it was.
                if refusal.code == RefusalCode::RaiseRefused {
                    let mut raises = state
                        .raises
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match earlier {
                        Some(lease) => {
                            raises.insert(caller.uid, lease);
                            record_raise(state, caller.uid, lease.2);
                        }
                        None => {
                            raises.remove(&caller.uid);
                            forget_raise(state, caller.uid);
                        }
                    }
                }
            })
        }
        Request::Raise { on: false, level } => {
            // A withdrawal also resets the weight this caller's lease set, where the policy's
            // weight changed since. The lease goes only once the reset went through.
            let set = state
                .raises
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&caller.uid)
                .map(|(_, _, set)| *set);
            super::systemd::raise_account_slice(
                systemd,
                state.cgroups.as_ref(),
                caller,
                &policy,
                false,
                level,
            )
            .and_then(|units| {
                if let Some(set) = set {
                    super::systemd::reset_account_slice(
                        systemd,
                        &super::systemd::account_slice(caller.uid),
                        &[set],
                    )?;
                }
                Ok(units)
            })
            .inspect(|_| {
                state
                    .raises
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&caller.uid);
                forget_raise(state, caller.uid);
            })
        }
        Request::Status => status_units(systemd, caller),
        Request::Move { job, mode } => caller_units(systemd, caller).and_then(|units| {
            let moved = move_job(
                state.cgroups.as_ref(),
                state.processes.as_ref(),
                caller,
                &units,
                &job,
                mode,
            )
            .inspect_err(|refusal| {
                journal(&format!(
                    "move refused: uid={} job={} {}",
                    caller.uid,
                    job.as_str(),
                    refusal.message
                ));
            })?;
            journal(&format!(
                "move uid={} job={} from={} to={} pids={}",
                caller.uid,
                job.as_str(),
                moved.from,
                moved.to,
                moved.pids.len()
            ));
            status_units(systemd, caller)
        }),
    };
    match result {
        Ok(units) => Handled {
            reply: Reply::units(units),
            kind,
        },
        Err(refusal) => refused(refusal, kind),
    }
}

/// Sets `cpu.idle` on the Yield First slice where systemd could not (research R1) and reads it
/// back (Principle V).
pub fn ensure_idle_slice(cgroups: &dyn CgroupFs) -> Result<(), Refusal> {
    let slice = format!("/{}", super::units::IDLE_SLICE);
    let is_idle = |cgroups: &dyn CgroupFs| {
        cgroups
            .read(&slice, "cpu.idle")
            .is_ok_and(|value| value.trim() == "1")
    };
    if is_idle(cgroups) {
        return Ok(());
    }
    if cgroups.write(&slice, "cpu.idle", "1").is_ok() && is_idle(cgroups) {
        journal(&format!("cpu.idle set on {}", super::units::IDLE_SLICE));
        return Ok(());
    }
    Err(Refusal::new(
        RefusalCode::SystemdFailed,
        "cannot set cpu.idle on cedegrid_idle.slice; ask an administrator to check the broker journal",
    ))
}

fn result_name(reply: &Reply) -> String {
    match reply.code {
        Some(code) => serde_json::to_value(code)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "refused".to_owned()),
        None => "ok".to_owned(),
    }
}

fn send(stream: &UnixStream, reply: &Reply) {
    // A caller that stopped reading loses its own reply; the broker carries on.
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let _ = (&*stream).write_all(reply.to_line().as_bytes());
}

fn log_request(peer: PeerCredentials, kind: &str, reply: &Reply, started: Instant) {
    let pid = peer
        .pid
        .map(|pid| pid.to_string())
        .unwrap_or_else(|| "-".to_owned());
    journal(&format!(
        "uid={} pid={pid} kind={kind} result={} duration_ms={}",
        peer.uid,
        result_name(reply),
        started.elapsed().as_millis()
    ));
}

/// Answers one accepted connection.
pub fn serve_connection(
    state: &BrokerState,
    stream: &UnixStream,
    peer: PeerCredentials,
    accepted: Instant,
) {
    let handled = match read_frame(stream, accepted + READ_TIMEOUT) {
        Ok(frame) => handle(state, peer, &frame),
        Err(refusal) => Handled {
            reply: Reply::refused(&refusal),
            kind: "-",
        },
    };
    send(stream, &handled.reply);
    log_request(peer, handled.kind, &handled.reply, accepted);
}

/// Serves `listener` until it fails for good. Single accept errors never stop the broker.
pub fn serve(listener: UnixListener, state: Arc<BrokerState>) -> anyhow::Result<()> {
    let (sender, receiver) = mpsc::sync_channel::<(UnixStream, PeerCredentials, Instant)>(QUEUE);
    let receiver = Arc::new(Mutex::new(receiver));
    for index in 0..WORKERS {
        let receiver = Arc::clone(&receiver);
        let state = Arc::clone(&state);
        std::thread::Builder::new()
            .name(format!("broker-worker-{index}"))
            .spawn(move || {
                loop {
                    let next = receiver
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .recv();
                    match next {
                        Ok((stream, peer, accepted)) => {
                            serve_connection(&state, &stream, peer, accepted);
                        }
                        Err(_) => break,
                    }
                }
            })?;
    }
    let busy = || {
        Reply::refused(&Refusal::new(
            RefusalCode::RateLimited,
            "too many requests or broker busy; retry later",
        ))
    };
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                journal(&format!("accept failed: {error}"));
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        let accepted = Instant::now();
        let peer = match peer_credentials(&stream) {
            Ok(peer) => peer,
            Err(error) => {
                journal(&format!("peer credentials could not be read: {error}"));
                continue;
            }
        };
        let allowed = state
            .rate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .allow(peer.uid, accepted);
        if !allowed {
            let reply = busy();
            send(&stream, &reply);
            log_request(peer, "-", &reply, accepted);
            continue;
        }
        match sender.try_send((stream, peer, accepted)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full((stream, peer, accepted))) => {
                let reply = busy();
                send(&stream, &reply);
                log_request(peer, "-", &reply, accepted);
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                anyhow::bail!("every broker worker stopped");
            }
        }
    }
    anyhow::bail!("the broker's socket stopped accepting connections")
}

/// The broker's entry point, started by `cedegrid-broker.service` through its socket.
#[cfg(target_os = "linux")]
pub fn run() -> anyhow::Result<()> {
    use super::admin_policy;
    use super::peer::HostAccounts;
    use super::systemd::SystemctlRunner;
    use anyhow::{Context, ensure};
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    // SAFETY: geteuid has no preconditions and cannot fail.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "the broker runs as root from cedegrid-broker.service only"
    );
    let control = std::path::Path::new(super::systemd::RUNTIME_CONTROL_DIR);
    // After the broker stopped, however it stopped, its raises end with it.
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new(END_RAISES_ARGUMENT)) {
        for weight in left_raise_weights() {
            end_left_raises(&SystemctlRunner::default(), weight, control);
        }
        end_recorded_raises(
            &SystemctlRunner::default(),
            std::path::Path::new(RAISE_RECORDS_DIR),
        );
        return Ok(());
    }
    // Socket activation passes the listener as descriptor 3 (sd_listen_fds).
    let pid_matches = std::env::var("LISTEN_PID")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        == Some(std::process::id());
    let one_socket = std::env::var("LISTEN_FDS").ok().as_deref() == Some("1");
    ensure!(
        pid_matches && one_socket,
        "no socket from cedegrid-broker.socket; start the broker through its socket unit"
    );
    let gid = cedegrid_gid()?;
    let meta = std::fs::symlink_metadata(super::SOCKET_PATH)
        .with_context(|| format!("cannot read {}", super::SOCKET_PATH))?;
    ensure!(
        meta.file_type().is_socket()
            && meta.uid() == 0
            && meta.gid() == gid
            && meta.mode() & 0o7777 == 0o660,
        "{} must be a socket owned by root, group {}, mode 0660",
        super::SOCKET_PATH,
        super::GROUP
    );
    // SAFETY: descriptor 3 is the listening socket systemd passed, owned from here on.
    let listener = unsafe { UnixListener::from_raw_fd(3) };
    // SAFETY: fcntl on the descriptor just taken; FD_CLOEXEC keeps it from systemd-run children.
    ensure!(
        unsafe { libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
        "cannot set close-on-exec on the broker socket"
    );
    let state = Arc::new(BrokerState {
        systemd: Box::new(SystemctlRunner::default()),
        accounts: Box::new(HostAccounts),
        load_policy: Box::new(admin_policy::load),
        host_uid_min: admin_policy::host_uid_min(),
        user_slice_splits_cpu: Box::new(super::units::user_slice_splits_cpu),
        cgroups: Box::new(super::moves::HostCgroupFs {
            root: std::path::PathBuf::from("/sys/fs/cgroup"),
        }),
        processes: Box::new(super::oom::PidfdAccess),
        rate: Mutex::new(RateLimiter::new(RATE_BURST, RATE_PER_SECOND)),
        callers: Mutex::new(HashMap::new()),
        raises: Mutex::new(HashMap::new()),
        raise_records: Some(std::path::PathBuf::from(RAISE_RECORDS_DIR)),
    });
    // No lease is held yet, so any raise found is one an earlier broker left.
    for weight in left_raise_weights() {
        end_left_raises(state.systemd.as_ref(), weight, control);
    }
    end_recorded_raises(
        state.systemd.as_ref(),
        std::path::Path::new(RAISE_RECORDS_DIR),
    );
    let expiring = Arc::clone(&state);
    std::thread::Builder::new()
        .name("broker-raise".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                expire_raises(&expiring, Instant::now());
            }
        })?;
    std::thread::Builder::new()
        .name("broker-oom".to_owned())
        .spawn(oom_loop)?;
    journal("started");
    serve(listener, state)
}

/// How often the OOM pass runs while memory is short or a score is held (research R10).
#[cfg(target_os = "linux")]
const OOM_INTERVAL: Duration = Duration::from_secs(1);

/// How often it runs while memory is plentiful and every score is 0 (SC-012).
#[cfg(target_os = "linux")]
const OOM_INTERVAL_AT_REST: Duration = Duration::from_secs(30);

/// The OOM loop: one pass per second over the broker's units (FR-022 to FR-026). The user's
/// decisions of 2026-11-17 fix lowering to N1 B and marking to D2 case A.
#[cfg(target_os = "linux")]
fn oom_loop() {
    use super::admin_policy;
    use super::oom::{
        OomLoop, PidfdAccess, ScoredUnit, find_units, limit_unit_tree, read_host, unit_pids,
        unit_tree_pids,
    };
    use super::score::{Lowering, OverShareMarking};
    use super::systemd::SystemctlRunner;
    use super::units::{removed_members_to_stop, unit_name};

    // SAFETY: sysconf has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_kb = u64::try_from(page_size).map_or(4, |bytes| (bytes / 1024).max(1));
    let cgroup_root = std::path::Path::new("/sys/fs/cgroup");
    let proc_root = std::path::Path::new("/proc");
    let systemd = SystemctlRunner::default();
    let mut oom = OomLoop::default();
    let mut subordinate = admin_policy::SubordinateFile::default();
    // A unit's marker and its user's name and group, by cgroup path, checked once per cgroup ID.
    let mut markers: HashMap<String, (u64, Option<(u32, std::ffi::CString)>)> = HashMap::new();
    // Whether each unit's cgroup tree carries the broker's limits, by cgroup path.
    let mut limited: HashMap<String, bool> = HashMap::new();
    let cgroups = super::moves::HostCgroupFs {
        root: cgroup_root.to_path_buf(),
    };
    let mut last_error: Option<Instant> = None;
    let mut report = |message: String| {
        if last_error.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
            journal(&message);
            last_error = Some(Instant::now());
        }
    };
    let mut last_pass: Option<Instant> = None;
    loop {
        let started = Instant::now();
        // At rest, one small read a second; the full scan waits for pressure or the rest interval.
        let plentiful = std::fs::read_to_string(proc_root.join("meminfo"))
            .is_ok_and(|meminfo| super::oom::memory_is_plentiful(&meminfo));
        if plentiful
            && oom.quiet()
            && last_pass.is_some_and(|at| at.elapsed() < OOM_INTERVAL_AT_REST)
        {
            std::thread::sleep(OOM_INTERVAL.saturating_sub(started.elapsed()));
            continue;
        }
        last_pass = Some(started);
        match (admin_policy::load(), read_host(proc_root, page_kb)) {
            (Ok(policy), Ok(host)) => {
                if let Err(error) = subordinate.refresh(&policy.system_accounts.value, 0) {
                    report(format!("subordinate user IDs are not mapped: {error:#}"));
                }
                let found = find_units(cgroup_root);
                markers.retain(|cgroup, _| found.iter().any(|unit| &unit.cgroup == cgroup));
                limited.retain(|cgroup, _| markers.contains_key(cgroup));
                let mut units = Vec::new();
                for unit in found {
                    let known = markers
                        .get(&unit.cgroup)
                        .is_some_and(|(id, _)| *id == unit.id && unit.id != 0);
                    if !known {
                        let ours =
                            systemd
                                .show(&unit_name(unit.kind, unit.uid))
                                .is_ok_and(|show| {
                                    show.is_ours(unit.kind, unit.uid)
                                        && show.control_group == unit.cgroup
                                });
                        let account = if ours {
                            super::peer::account(unit.uid)
                                .ok()
                                .map(|(name, gid)| (gid, name))
                        } else {
                            None
                        };
                        markers.insert(unit.cgroup.clone(), (unit.id, account));
                        limited.remove(&unit.cgroup);
                    }
                    // The limits that keep a unit's tree within what one pass reads; tried again
                    // each pass until they hold.
                    if markers
                        .get(&unit.cgroup)
                        .is_some_and(|(_, account)| account.is_some())
                        && limited.get(&unit.cgroup) != Some(&true)
                    {
                        let held = match limit_unit_tree(&cgroups, &unit.cgroup) {
                            Ok(()) => true,
                            Err(error) => {
                                report(format!(
                                    "the cgroup tree of {} is not limited: {error:#}",
                                    unit.cgroup
                                ));
                                false
                            }
                        };
                        limited.insert(unit.cgroup.clone(), held);
                    }
                    if let Some((_, Some((gid, _)))) = markers.get(&unit.cgroup) {
                        let gid = *gid;
                        units.push(ScoredUnit { unit, gid });
                    }
                }
                // N2 A: a removed member's units stop once no job runs in them. The group is read
                // once a pass; only a removed member's units have their jobs cgroup walked.
                let group = (!units.is_empty())
                    .then(super::peer::GroupSnapshot::read)
                    .and_then(Result::ok);
                let member = |uid: u32| -> Option<bool> {
                    let group = group.as_ref()?;
                    let scored = units.iter().find(|s| s.unit.uid == uid)?;
                    let (gid, name) = markers.get(&scored.unit.cgroup)?.1.as_ref()?;
                    Some(group.contains(name, *gid))
                };
                let busy: Vec<(u32, bool)> = units
                    .iter()
                    .filter(|scored| member(scored.unit.uid) == Some(false))
                    .map(|scored| {
                        let jobs = format!("{}/{}", scored.unit.cgroup, super::oom::JOBS_DIR);
                        (scored.unit.uid, !unit_pids(cgroup_root, &jobs).is_empty())
                    })
                    .collect();
                for uid in removed_members_to_stop(&busy, &member) {
                    let Some(gid) = units.iter().find(|s| s.unit.uid == uid).map(|s| s.gid) else {
                        continue;
                    };
                    let caller = super::units::Caller {
                        uid,
                        primary_gid: gid,
                    };
                    match super::systemd::stop_units(&systemd, caller) {
                        Ok(_) => journal(&format!(
                            "stopped units: uid={uid} is not in group {} and no job runs",
                            super::GROUP
                        )),
                        Err(refusal) => report(format!(
                            "units of uid={uid} not stopped: {}",
                            refusal.message
                        )),
                    }
                }
                oom.allow_modes(&policy.allowed_modes.value);
                // Each unit's processes, and the users whose tree is not limited or was not
                // read whole: nothing of theirs is lowered.
                let mut listed: HashMap<String, Vec<u32>> = HashMap::new();
                let mut unlisted = std::collections::BTreeSet::new();
                for scored in &units {
                    let (pids, complete) = unit_tree_pids(cgroup_root, &scored.unit.cgroup);
                    if !complete || limited.get(&scored.unit.cgroup) != Some(&true) {
                        unlisted.insert(scored.unit.uid);
                    }
                    listed.insert(scored.unit.cgroup.clone(), pids);
                }
                oom.distrust(unlisted);
                let mut writes = oom.pass(
                    Instant::now(),
                    &host,
                    &units,
                    &|scored: &ScoredUnit| {
                        listed.get(&scored.unit.cgroup).cloned().unwrap_or_default()
                    },
                    &PidfdAccess,
                    &|uid| policy.is_user_uid(uid),
                    &|uid| subordinate.owner(uid),
                    policy.principal_min_percent.value,
                    Lowering::WhileAnotherOverShare,
                    OverShareMarking::YieldFirstAndNeutral,
                );
                // A lowering that ended is closed with the user's units frozen, listed afresh.
                for uid in oom.ending() {
                    writes.extend(oom.close_lowering(
                        uid,
                        &units,
                        &cgroups,
                        &|scored: &ScoredUnit| unit_pids(cgroup_root, &scored.unit.cgroup),
                        &PidfdAccess,
                    ));
                }
                for write in writes {
                    let result = match &write.result {
                        Ok(()) => "ok".to_owned(),
                        Err(error) => format!("failed: {error:#}"),
                    };
                    journal(&format!(
                        "oom_score_adj uid={} pid={} start={} old={} new={} result={result}",
                        write.uid, write.key.pid, write.key.start_time, write.old, write.new
                    ));
                }
            }
            (Err(error), _) => report(format!("OOM pass skipped: policy refused: {error:#}")),
            (_, Err(error)) => report(format!("OOM pass skipped: {error:#}")),
        }
        std::thread::sleep(OOM_INTERVAL.saturating_sub(started.elapsed()));
    }
}

#[cfg(target_os = "linux")]
fn cedegrid_gid() -> anyhow::Result<u32> {
    let name = std::ffi::CString::new(super::GROUP)?;
    let mut buffer = vec![0 as libc::c_char; 64 * 1024];
    // SAFETY: zeroed group is a valid out-parameter for getgrnam_r.
    let mut entry: libc::group = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::group = std::ptr::null_mut();
    // SAFETY: valid out-pointers and a buffer of the length passed.
    let rc = unsafe {
        libc::getgrnam_r(
            name.as_ptr(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    anyhow::ensure!(
        rc == 0 && !result.is_null(),
        "group {} does not exist",
        super::GROUP
    );
    Ok(entry.gr_gid)
}
