//! The node service loop: each interval samples, evaluates policy, drains,
//! reports and launches.
use super::*;
use crate::broker::request::RaiseLevel;

/// What the agent's launch slots depend on in one heartbeat.
#[derive(Debug, Clone, Copy)]
pub struct LaunchPacing {
    pub max_workers: usize,
    pub active: usize,
    /// Workers admitted so far; parallelism grows from here.
    pub admitted: usize,
    /// The CPU and RAM cooldown since the last growth has passed.
    pub may_grow: bool,
    /// CPU runs in Performance.
    pub fill: bool,
}

/// New assignments one heartbeat may take in any mode. Each needs a launch and an initial
/// authorization; 32 still fills a 16-task scope in one Performance heartbeat (research R19).
pub const LAUNCHES_PER_HEARTBEAT: usize = 32;

/// Launch preparations that run at once on the blocking pool; each makes synced writes.
const LAUNCH_CONCURRENCY: usize = 4;
/// The first retry of a missed re-adoption, doubled after each miss up to the maximum.
const READOPT_FIRST: Duration = Duration::from_secs(1);
const READOPT_MAX: Duration = Duration::from_secs(30);
/// Iterations between prunes of `observations` and settled attempt directories (FR-081).
const OBSERVATIONS_PER_PRUNE: u32 = 600;

/// How many new assignments one heartbeat may take. Parallelism grows by one
/// worker per CPU and RAM cooldown, except in Performance, where one heartbeat may
/// fill free worker slots so the coordinator admits what fits within the
/// allowance (FR-034), up to [`LAUNCHES_PER_HEARTBEAT`].
pub fn launch_slots(pacing: LaunchPacing) -> usize {
    let free = pacing
        .max_workers
        .saturating_sub(pacing.active)
        .min(LAUNCHES_PER_HEARTBEAT);
    if pacing.fill && pacing.may_grow {
        free
    } else {
        free.min(pacing.admitted.saturating_sub(pacing.active) + usize::from(pacing.may_grow))
    }
}

/// Workers holding a place: preparations, and slots whose supervisor still runs and whose
/// release is not yet reported. A slot whose supervisor exited runs nothing, so its place is
/// free at once; the coordinator still counts its reservation until the release is reported.
pub(super) fn active_worker_count(
    slots: impl IntoIterator<Item = (bool, bool)>,
    preparations: usize,
) -> usize {
    slots
        .into_iter()
        .filter(|(reported, exited)| !reported && !exited)
        .count()
        + preparations
}

/// Whether the journal records a release it did not at the last look: the coordinator then
/// needs a heartbeat to free the reservation and place the next task (006 SC-004).
pub(super) fn released_since(seen: &BTreeSet<String>, now: &BTreeSet<String>) -> bool {
    now.difference(seen).next().is_some()
}

/// When the interval after a task's end or new work's arrival runs: at once, but no sooner than
/// half an interval after the last sample, so the CPU reading still spans a usable window, and
/// never after the regular wake (006 SC-001, SC-004).
pub(super) fn early_wake(
    sampled_at: Instant,
    interval: Duration,
    now: Instant,
    regular: Instant,
) -> Instant {
    (sampled_at + interval / 2).max(now).min(regular)
}

/// How long arrivals must pause before the interval they woke runs, so a burst of submissions
/// lands in one heartbeat and launch pacing does not hold its tail for a cooldown (006 SC-001).
pub(super) const ARRIVAL_SETTLE: Duration = Duration::from_millis(50);

/// When the interval after new work's arrival runs: as `early_wake`, and `ARRIVAL_SETTLE` after
/// the latest arrival, so each arrival of a burst moves it; never after the regular wake.
pub(super) fn arrival_wake(
    early: Option<Instant>,
    sampled_at: Instant,
    interval: Duration,
    now: Instant,
    regular: Instant,
) -> Instant {
    let floor = early.unwrap_or_else(|| early_wake(sampled_at, interval, now, regular));
    floor.max(now + ARRIVAL_SETTLE).min(regular)
}

/// Waiting lease requests, longest waiting first.
pub(super) fn lease_order(waiting: &mut [(Instant, String)]) {
    waiting.sort();
}

/// One iteration's lease batches: renewals first, earliest deadline first, then initial
/// authorizations, longest waiting first, each batch at most `MAX_LEASE_BATCH_ITEMS` items and
/// `MAX_LEASE_BATCH_BYTES` (FR-074). A renewal's instant is its last renewal, so its deadline.
pub(super) fn lease_batches(
    mut renewals: Vec<(Instant, LeaseItem)>,
    mut initial: Vec<(Instant, LeaseItem)>,
) -> Vec<Vec<LeaseItem>> {
    renewals.sort_by_key(|(at, _)| *at);
    initial.sort_by_key(|(at, _)| *at);
    let mut batches: Vec<Vec<LeaseItem>> = Vec::new();
    let mut bytes = 0usize;
    for (_, item) in renewals.into_iter().chain(initial) {
        let size = serde_json::to_vec(&item).map_or(MAX_LEASE_BATCH_BYTES, |json| json.len());
        let full = batches.last().is_none_or(|batch| {
            batch.len() >= MAX_LEASE_BATCH_ITEMS || bytes + size > MAX_LEASE_BATCH_BYTES
        });
        if full {
            batches.push(Vec::new());
            bytes = 0;
        }
        bytes += size;
        if let Some(batch) = batches.last_mut() {
            batch.push(item);
        }
    }
    batches
}

/// A batch item's result as the single request's, so its events keep their bytes.
pub(super) fn item_result(result: LeaseResult) -> Result<Response> {
    match result {
        LeaseResult::Lease { lease } => Ok(Response::Lease { lease }),
        LeaseResult::Error { message } => {
            Err(anyhow::anyhow!("coordinator rejected request: {message}"))
        }
    }
}

/// Records an unprotected run's grant once its launch is authorized, so later attempts of the
/// run keep the allowance it started under (004 data model). A launch refused before that
/// records nothing, and an allowance turned off since the launch check records nothing: later
/// attempts then read the host's allowance again, which is the safe side.
fn record_started_grant(state_dir: &Path, slot: &ChildSlot) -> Result<()> {
    let request = &slot.assignment.request;
    let Some(grant) = request
        .contention
        .as_ref()
        .and_then(|contention| contention.unprotected)
    else {
        return Ok(());
    };
    let crate::state::Allowance::On { set_at_unix_ms } =
        crate::state::allowance_for_run(state_dir, &request.task_id, grant.requested_unix_ms)
    else {
        return Ok(());
    };
    if let Err(error) = crate::state::record_grant(
        state_dir,
        &request.task_id,
        grant.requested_unix_ms,
        set_at_unix_ms,
        super::reconcile::now_unix_ms(),
    ) {
        emit(&serde_json::json!({
            "event": "unprotected_grant_unrecorded",
            "assignment_id": request.assignment_id,
            "detail": format!("later attempts will read the allowance again: {error:#}"),
        }))?;
    }
    Ok(())
}

/// An initial authorization's reply: the lease goes to the supervisor, anything else is
/// reported.
fn authorization_reply(
    state_dir: &Path,
    slot: &mut ChildSlot,
    requested: Instant,
    result: Result<Response>,
) -> Result<()> {
    match result {
        Ok(Response::Lease { lease }) => {
            let remaining_ms = lease
                .valid_for_ms
                .saturating_sub(requested.elapsed().as_millis() as u64);
            if remaining_ms > 0 {
                let seq = lease.sequence;
                // A drain lease authorizes nothing: the supervisor refuses it and the run
                // never starts, so no grant started either.
                let granted = !lease.drain && seq > 0;
                let _ = send(
                    slot,
                    &Control::Authorize {
                        lease,
                        expires_monotonic_ms: local_clock_ms()?.saturating_add(remaining_ms),
                    },
                );
                slot.sequence = seq;
                slot.last_renew = Instant::now();
                if granted {
                    record_started_grant(state_dir, slot)?;
                }
            }
        }
        result => {
            emit(
                &serde_json::json!({"event":"authorization_unavailable","assignment_id":slot.assignment.request.assignment_id,"detail":format!("{result:?}")}),
            )?;
        }
    }
    Ok(())
}

/// A renewal's reply: the lease goes to the supervisor, anything else is reported.
pub(super) fn renewal_reply(
    slot: &mut ChildSlot,
    requested: Instant,
    result: Result<Response>,
) -> Result<()> {
    match result {
        Ok(Response::Lease { lease }) => {
            let remaining_ms = lease
                .valid_for_ms
                .saturating_sub(requested.elapsed().as_millis() as u64);
            if lease.drain {
                // Taking authority away needs no live lease: the drain goes as a drain line,
                // with or without time left (FR-079, R85).
                slot.sequence = lease.sequence;
                let delivered =
                    super::drain(slot, Some(crate::contention::YieldCause::CoordinatorDrain));
                let closed = !delivered && !slot.drain_unsent;
                if closed && !slot.drain_undelivered {
                    // Reported once for the slot; a failed report must not stop the loop.
                    let _ = emit(&serde_json::json!({
                        "event": "drain_undelivered",
                        "assignment_id": slot.assignment.request.assignment_id,
                        "source": "renewal_reply",
                        "lease_sequence": lease.sequence,
                        "remaining_ms": remaining_ms,
                        "detail": "the supervisor's control pipe is closed, so the coordinator's drain did not reach it",
                    }));
                }
                slot.drain_undelivered = closed;
            } else if remaining_ms > 0 {
                let seq = lease.sequence;
                let _ = send(
                    slot,
                    &Control::Renewal {
                        lease,
                        expires_monotonic_ms: local_clock_ms()?.saturating_add(remaining_ms),
                    },
                );
                slot.sequence = seq;
            }
        }
        result => {
            emit(
                &serde_json::json!({"event":"lease_unavailable","assignment_id":slot.assignment.request.assignment_id,"detail":format!("{result:?}")}),
            )?;
        }
    }
    Ok(())
}

/// Whether a slot's initial authorization is requested: prepared, not yet authorized, its
/// supervisor alive, and not cancelled by a drain (FR-012).
pub(super) fn wants_authorization(slot: &ChildSlot) -> bool {
    slot.prepared.is_some() && slot.sequence == 0 && !slot.exited && slot.drain_sent_at.is_none()
}

/// Whether a lever run starts on the agent's whole mask instead of its grant (003 research R5,
/// G6 contended): another account in a CPU cgroup of its own already uses CPU at the contention
/// floor, and the grant's CPUs are contended or unknown. There a pool sized to the whole mask
/// keeps own work at plain Linux's pace and the other account's cgroup keeps its share. Beside
/// this account's own processes, or where it is unknown whether contenders share the run's CPU
/// cgroup, the extra threads would take CPU from them, so the run starts on its grant.
pub(super) fn starts_wide(
    snapshot: &crate::model::Snapshot,
    config: &Config,
    grant: &[u32],
    sharing: crate::control_level::Sharing,
) -> bool {
    if sharing != crate::control_level::Sharing::No {
        return false;
    }
    let floor = (snapshot.cpu_capacity_millicores.saturating_mul(u64::from(
        config
            .contention
            .thresholds(crate::contention::ResourceKind::Cpu)
            .principal_min_percent,
    )) / 100)
        .max(1);
    let other_busy = snapshot
        .principals
        .iter()
        .flatten()
        .any(|p| !p.is_owner && p.uid.is_some() && p.cpu_millicores >= floor);
    // Unknown per-CPU use counts as contended (Principle III).
    let grant_contended = snapshot
        .contended_cpus
        .as_ref()
        .is_none_or(|cpus| grant.iter().any(|cpu| cpus.contains(cpu)));
    other_busy && grant_contended
}

/// The last interval's policy input, as the policy saw it, and the time it was evaluated at.
pub(super) struct LastPolicy {
    snapshot: crate::model::Snapshot,
    input: PolicyInput,
    now_ms: u64,
}

/// The cores a prepared lever run would get now: the last interval's input with the run added
/// as pending, evaluated on a copy of the policy, so the agent's own policy state does not move
/// and nothing waits for the next interval (003 research R5, G6: a pool sized once at start
/// loses when it starts on every CPU and is moved). None when there is no last input, or the
/// policy grants the run nothing yet; the run then starts on the agent's whole mask, as before.
fn expected_start_grant(
    policy: &PolicyEngine,
    config: &Config,
    last: Option<&LastPolicy>,
    slot: &ChildSlot,
) -> Option<Vec<u32>> {
    let last = last?;
    let record = slot.prepared.as_ref()?;
    slot.core_lever.as_ref()?;
    let id = record.assignment_id.clone();
    let mut input = last.input.clone();
    input.allocations.retain(|allocation| allocation.id != id);
    input.allocations.push(crate::model::Allocation {
        id: id.clone(),
        class: record.class,
        phase: crate::model::AllocationPhase::Pending,
        requested: record.resources.clone(),
        observed: None,
        observed_upper: None,
        observed_window_cpu: None,
        usage_unknown: None,
        modes: record.modes.clone(),
    });
    input.facts.insert(id.clone(), slot.facts());
    let decision = policy
        .clone()
        .evaluate(config, &last.snapshot, &input, last.now_ms)
        .ok()?;
    decision
        .granted_cores
        .get(&id)
        .filter(|cpus| !cpus.is_empty())
        .cloned()
}

/// An allocation whose journal still reads Prepared after its authorization went out is no
/// longer the pending pass's to cancel.
pub(super) fn withhold_authorized_pending(
    facts: &mut BTreeMap<String, crate::model::AllocationFacts>,
    allocations: &[crate::model::Allocation],
    authorized: impl Fn(&str) -> bool,
) {
    for allocation in allocations {
        if allocation.phase == crate::model::AllocationPhase::Pending
            && authorized(&allocation.id)
            && let Some(facts) = facts.get_mut(&allocation.id)
        {
            facts.uncontrollable = true;
        }
    }
}

/// Whether one more lease request goes out this iteration: the longest-waiting one always
/// does, the rest while the budget lasts.
/// Record a published checkpoint's time and hash for a later agent that re-adopts the run.
/// The temporary file is made new, so a link a run's code left at its name is never followed.
fn record_checkpoint(output: &Path, hash: &str) -> Result<()> {
    let path = output.join(super::reconcile::CHECKPOINT_PUBLISHED);
    let temporary = output.join(".checkpoint-published.json.tmp");
    if regular_file_or_clear(&temporary)? {
        fs::remove_file(&temporary)?;
    }
    write_json_new(
        &temporary,
        &serde_json::json!({"unix_ms": super::reconcile::now_unix_ms(), "hash": hash}),
    )?;
    fs::rename(&temporary, &path)?;
    Ok(())
}

/// The longest refusal detail kept; an error chain is far shorter.
const REFUSAL_DETAIL_MAX: usize = 4096;

/// The largest refusal record read. 0.2 wrote the whole assignment into the record.
const REFUSAL_RECORD_MAX: usize = 2 * 1024 * 1024;

/// A launch refused before any user code ran, kept until the coordinator takes its failure.
/// The record holds what the failure report needs and nothing else of the offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Refusal {
    assignment_id: String,
    generation: u64,
    detail: String,
}

impl Refusal {
    fn new(assignment_id: &str, generation: u64, detail: &str) -> Self {
        let mut end = detail.len().min(REFUSAL_DETAIL_MAX);
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        Refusal {
            assignment_id: assignment_id.to_owned(),
            generation,
            detail: detail[..end].to_owned(),
        }
    }

    /// Reads a record: this release's object, or 0.2's `[assignment, detail]` pair. An ID that
    /// is not one safe path component is refused, because the ID names files later.
    fn parse(bytes: &[u8]) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        let refusal = match &value {
            serde_json::Value::Array(pair) => {
                let assignment = pair.first().context("refusal record has no assignment")?;
                Refusal::new(
                    assignment["request"]["assignment_id"]
                        .as_str()
                        .context("refusal record has no assignment ID")?,
                    assignment["generation"]
                        .as_u64()
                        .context("refusal record has no generation")?,
                    pair.get(1)
                        .and_then(serde_json::Value::as_str)
                        .context("refusal record has no detail")?,
                )
            }
            _ => serde_json::from_value(value)?,
        };
        ensure!(
            crate::protocol::safe_assignment_id(&refusal.assignment_id),
            "refusal record names an unsafe assignment ID"
        );
        Ok(refusal)
    }
}

fn refusal_path(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join("refusals").join(format!("{id}.json"))
}

/// Keeps a refusal for the next heartbeats and, on disk, for the next agent. A record that
/// cannot be written is reported and the refusal is still sent from memory.
fn keep_refusal(
    state_dir: &Path,
    refusals: &mut BTreeMap<String, Refusal>,
    refusal: Refusal,
) -> Result<()> {
    if let Err(error) = write_json_once(&refusal_path(state_dir, &refusal.assignment_id), &refusal)
    {
        emit(&serde_json::json!({
            "event": "refusal_unrecorded",
            "assignment_id": refusal.assignment_id,
            "detail": format!("{error:#}"),
        }))?;
    }
    refusals.insert(refusal.assignment_id.clone(), refusal);
    Ok(())
}

/// Removes a refusal record whose failure the coordinator took. A record that stays is
/// removed at the next start, when its receipt is found.
fn drop_refusal_record(state_dir: &Path, id: &str) -> Result<()> {
    match fs::remove_file(refusal_path(state_dir, id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => emit(&serde_json::json!({
            "event": "refusal_record_kept",
            "assignment_id": id,
            "detail": error.to_string(),
        })),
    }
}

/// The refusals an earlier agent left, without those the coordinator already took. A record
/// that cannot be read is reported and skipped: one bad file never stops the agent.
fn load_refusals(state_dir: &Path) -> Result<BTreeMap<String, Refusal>> {
    let mut refusals = BTreeMap::new();
    for item in fs::read_dir(state_dir.join("refusals"))? {
        let path = item?.path();
        let read = fs::symlink_metadata(&path)
            .map_err(anyhow::Error::from)
            .and_then(|metadata| {
                ensure!(metadata.file_type().is_file(), "not a regular file");
                ensure!(
                    metadata.len() <= REFUSAL_RECORD_MAX as u64,
                    "larger than a refusal record"
                );
                Refusal::parse(&crate::publication::read_bounded(
                    &path,
                    REFUSAL_RECORD_MAX,
                )?)
            });
        match read {
            Ok(refusal) => {
                let receipt = state_dir
                    .join("failure-receipts")
                    .join(format!("{}.json", refusal.assignment_id));
                if receipt.is_file() {
                    drop_refusal_record(state_dir, &refusal.assignment_id)?;
                } else {
                    refusals.insert(refusal.assignment_id.clone(), refusal);
                }
            }
            Err(error) => emit(&serde_json::json!({
                "event": "refusal_record_unreadable",
                "path": path.file_name().map(|name| name.to_string_lossy()),
                "detail": format!("{error:#}"),
            }))?,
        }
    }
    Ok(refusals)
}

/// How much of a refused ID an event shows.
const SHOWN_ID_CHARS: usize = 64;

/// Drops every offer and drain whose ID is not one safe path component, and returns how many
/// were dropped with the first one's ID cut short for an event. Nothing after this sees them.
fn drop_unsafe_ids(reply: &mut crate::protocol::HeartbeatReply) -> Option<(usize, String)> {
    let mut dropped = 0usize;
    let mut first = None;
    let mut note = |id: &str| {
        dropped += 1;
        first.get_or_insert_with(|| {
            id.chars()
                .take(SHOWN_ID_CHARS)
                .map(|c| if c.is_control() { '?' } else { c })
                .collect::<String>()
        });
    };
    reply.assignments.retain(|assignment| {
        let safe = crate::protocol::safe_assignment_id(&assignment.request.assignment_id);
        if !safe {
            note(&assignment.request.assignment_id);
        }
        safe
    });
    for list in [&mut reply.drain, &mut reply.uncertain] {
        list.retain(|id| {
            let safe = crate::protocol::safe_assignment_id(id);
            if !safe {
                note(id);
            }
            safe
        });
    }
    first.map(|id| (dropped, id))
}

/// A coordinator request bounded by the loop's budget: a hung or slow coordinator never
/// holds sampling and local yielding, and a request cut short is sent again next iteration
/// (lease items, heartbeats and failures are all idempotent).
async fn bounded<T>(
    budget: Duration,
    request: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(budget, request)
        .await
        .context("coordinator request exceeded the loop's budget; retried next iteration")?
}

pub(super) fn lease_turn(sent: usize, elapsed: Duration, budget: Duration) -> bool {
    sent == 0 || elapsed < budget
}

/// The shortest gap between heartbeats brought forward because room opened.
pub(super) const PROMPT_HEARTBEAT_GAP: Duration = Duration::from_millis(250);

/// Whether a heartbeat is due: once per heartbeat interval, stopping or not, and as soon as
/// `PROMPT_HEARTBEAT_GAP` after the last when room opened (`prompt`), so the coordinator places
/// work in it without waiting out the interval (006 SC-001, SC-004).
pub(super) fn heartbeat_due(since_last: Duration, interval: Duration, prompt: bool) -> bool {
    since_last >= interval || (prompt && since_last >= PROMPT_HEARTBEAT_GAP)
}

/// Whether launch pacing may grow parallelism now: after the CPU and RAM cooldown since the
/// last growth, or at once where CPU admission is plain, as plain Linux starts work without
/// pacing it (006 SC-004).
pub(super) fn pacing_may_grow(cooled_down: bool, plain_cpu: bool) -> bool {
    cooled_down || plain_cpu
}

/// Whether admission reopened this interval after a hold (006 SC-004).
pub(super) fn admission_reopened(was_open: bool, open: bool) -> bool {
    open && !was_open
}

/// Whether this interval opened room for new work: a plain user started to compete for the
/// CPU, so Performance starts more (FR-007a), or the CPU headroom grew by half a core or more.
pub(super) fn room_opened(
    was_beside_plain: bool,
    beside_plain: bool,
    last_headroom_cpu: u64,
    headroom_cpu: u64,
) -> bool {
    (beside_plain && !was_beside_plain) || headroom_cpu >= last_headroom_cpu.saturating_add(500)
}

/// How long after a plain principal began to contend own CPU tasks held for capacity still
/// start placed (006 FR-007b): they arrive in the heartbeat that room brings forward.
pub(super) const PLACEMENT_WINDOW: Duration = Duration::from_secs(3);

/// Whether this interval opens the window in which own tasks start placed: a plain principal
/// began to contend while own CPU work left the scope no room, so tasks were waiting for it
/// that plain Linux would already be running (006 FR-007b).
pub(super) fn placement_window_opens(
    was_beside_plain: bool,
    beside_plain: bool,
    last_headroom_cpu: u64,
) -> bool {
    beside_plain && !was_beside_plain && last_headroom_cpu == 0
}

/// The scope CPU a placed task starts on: the one with the fewest own tasks, the first in the
/// scope's order on a tie (006 FR-007b).
pub(super) fn pick_placement(scope: &[u32], own_on: impl Fn(u32) -> usize) -> Option<u32> {
    scope
        .iter()
        .copied()
        .enumerate()
        .min_by_key(|(order, cpu)| (own_on(*cpu), *order))
        .map(|(_, cpu)| cpu)
}

/// Whether lease renewals are asked for: only while the newest sample the loop acted on is no
/// older than one lease, so work it no longer watches is not kept leased (FR-079).
pub(super) fn renewals_asked(sample_age: Duration, lease: Duration) -> bool {
    sample_age <= lease
}

/// The failure reports an iteration sends while the control lane is behind: 16 a second.
pub(super) fn failure_floor(monitor: Duration) -> usize {
    usize::try_from((u128::from(monitor.as_millis() as u64) * 16).div_ceil(1000))
        .unwrap_or(usize::MAX)
        .max(1)
}

/// Whether one more failure report goes this iteration: the loop's share allows it, and the
/// control lane has caught up or fewer than the floor went (FR-034).
pub(super) fn failure_turn(
    sent: usize,
    elapsed: Duration,
    budget: Duration,
    failures: usize,
    floor: usize,
    behind: Duration,
) -> bool {
    lease_turn(sent, elapsed, budget) && (failures < floor || behind.is_zero())
}

/// What a stop left when its deadline passed, in one sentence.
pub(super) fn stop_uncertain_detail(
    unreleased: usize,
    live: usize,
    unanswered: usize,
    in_flight: usize,
) -> String {
    let count = |n: usize, one: &str, many: &str, rest: &str| {
        (n > 0).then(|| format!("{n} {}{rest}", if n == 1 { one } else { many }))
    };
    let parts: Vec<String> = [
        count(
            unreleased,
            "allocation",
            "allocations",
            " not released, which stay charged until reconciliation",
        ),
        count(live, "supervisor", "supervisors", " still running"),
        count(
            unanswered,
            "failure report or result",
            "failure reports or results",
            " unanswered, which the next agent sends again",
        ),
        count(
            in_flight,
            "publication or preparation",
            "publications or preparations",
            " in flight",
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        "release deadline elapsed".into()
    } else {
        format!("release deadline elapsed with {}", parts.join("; "))
    }
}

/// Whether a released slot's result pass takes its attempt pin. `failure` is whether the
/// outcome ends in failure, `None` when it could not be read; `descriptor` whether a result
/// descriptor is committed, `None` when the head could not be read.
pub(super) fn pins_result(failure: Option<bool>, descriptor: Option<bool>, turn: bool) -> bool {
    turn || failure != Some(true) || descriptor != Some(false)
}

/// Takes a released run's out-of-memory verdict at the first read of its outcome: the host's
/// count is judged over its last samples, so a later read could miss the kill (FR-076).
fn take_oom_verdict(
    oom_kills: &std::collections::VecDeque<Option<u64>>,
    slot: &mut ChildSlot,
    outcome: &ExecutionOutcome,
) -> Result<()> {
    if slot.oom_verdict.is_some() {
        return Ok(());
    }
    let host: Vec<Option<u64>> = oom_kills.iter().copied().collect();
    let verdict = oom::classify(&oom::Ending {
        termination_signal: outcome.termination_signal,
        supervisor_terminated: outcome.termination_started_ms.is_some(),
        leaf_oom_kills: outcome.leaf_oom_kills,
        host_oom_kills: &host,
        view: slot.ram_view.as_ref(),
    });
    if let oom::OomVerdict::NotOwnFault(detail) | oom::OomVerdict::OwnFault(detail) = &verdict {
        emit(&serde_json::json!({
            "event": "oom_kill",
            "task_id": slot.assignment.request.task_id,
            "assignment_id": slot.assignment.request.assignment_id,
            "own_fault": matches!(verdict, oom::OomVerdict::OwnFault(_)),
            "detail": detail,
        }))?;
    }
    if matches!(verdict, oom::OomVerdict::NotOwnFault(_)) {
        slot.drain_cause = Some(crate::contention::YieldCause::OomNotOwnFault);
    }
    slot.oom_verdict = Some(verdict);
    Ok(())
}

/// Whether a slot's publication check takes an attempt pin, which costs a state connection
/// and two synced writes: for a released result, or for a checkpoint head that is unreadable
/// (the pinned path reports it) or not yet published. `head` is the head's hash, `None` when
/// it could not be read.
/// An iteration's attempt pins: after one finds the journal busy, no other is tried, so the
/// iteration waits at most one pin's bound and its reports go in the next one (FR-080).
#[derive(Default)]
pub(super) struct PinGate {
    busy: bool,
}

impl PinGate {
    /// The pin, or `None` when the journal is busy now or was earlier in this iteration.
    pub(super) fn take(
        &mut self,
        pin: impl FnOnce() -> Result<crate::publication_gc::AttemptPin>,
    ) -> Result<Option<crate::publication_gc::AttemptPin>> {
        if self.busy {
            return Ok(None);
        }
        match pin() {
            Ok(pin) => Ok(Some(pin)),
            Err(error) if super::journal_busy(&error) => {
                self.busy = true;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Whether a pin found the journal busy in this iteration.
    pub(super) fn found_busy(&self) -> bool {
        self.busy
    }
}

/// A condition that holds over consecutive intervals, named once when it starts.
#[derive(Default)]
pub(super) struct Stretch(bool);

impl Stretch {
    /// Records this interval; true when it starts a stretch.
    pub(super) fn starts(&mut self, now: bool) -> bool {
        !std::mem::replace(&mut self.0, now) && now
    }
}

pub(super) fn needs_pin(
    checkpoint: bool,
    released: bool,
    head: Option<Option<&str>>,
    published: Option<&str>,
) -> bool {
    if !checkpoint {
        return released;
    }
    match head {
        None => true,
        Some(None) => false,
        Some(Some(hash)) => published != Some(hash),
    }
}

/// A publication task with its assignment and kind, so one that panicked is retried.
type Publication = (
    String,
    bool,
    tokio::task::JoinHandle<(String, bool, String, Result<()>)>,
);

type Preparation = (Assignment, tokio::task::JoinHandle<Result<ChildSlot>>, bool);

/// How often the agent renews a raise; the broker's lease is three times as long.
const RAISE_RENEWAL: Duration = Duration::from_secs(10);

/// How often the agent checks whether a raise is wanted while none is in force.
const RAISE_CHECK: Duration = Duration::from_secs(5);

/// The raise as this agent last asked the System mode broker for it: unprotected (006 FR-016)
/// or priority over plain users (FR-026).
#[derive(Default)]
struct RaiseSteer {
    /// The level the broker last confirmed on, if any.
    level: Option<RaiseLevel>,
    last_check: Option<Instant>,
    last_ask: Option<Instant>,
    /// The last refusal or silence reported, so it is reported once.
    last_problem: Option<String>,
    pending: Option<(
        Option<RaiseLevel>,
        tokio::task::JoinHandle<crate::system_mode::Outcome>,
    )>,
    plain: crate::system_mode::PlainSteer,
    /// Whether any run's supervisor was last sent a nice raise (006 FR-016).
    nice: bool,
}

/// The nice value an unprotected run's family should run at: the host's nice raise while the
/// raise is wanted and the run is neither draining nor someone else's; the launch value
/// (`None`) otherwise (006 FR-016, FR-018).
pub(super) fn nice_target(
    host: crate::actuation::Raise,
    in_unit: bool,
    wanted: bool,
    unprotected: bool,
    draining: bool,
) -> Option<i32> {
    match host {
        crate::actuation::Raise::Nice(value) if !in_unit && wanted && unprotected && !draining => {
            Some(value)
        }
        _ => None,
    }
}

/// How long, in monitor intervals, a held priority over plain users stays raised after another
/// CedeGrid account falls below its weight, for that account to follow (006 FR-026).
const PLAIN_WINDOW_INTERVALS: u64 = 2;

/// State of one agent service loop. Each stage of an interval is a method.
struct AgentLoop<'a> {
    /// The running configuration; a SIGHUP reload replaces its `[contention]` (FR-080).
    config: std::sync::Arc<Config>,
    config_path: Option<std::path::PathBuf>,
    agent: &'a AgentConfig,
    executable: &'a Path,
    store: StateStore,
    /// This iteration's attempt pins.
    pins: PinGate,
    client: std::sync::Arc<NodeClient>,
    namespace_guard: NamespaceGuard,
    collector: ManagedCollector,
    /// The agent's and its supervisors' own CPU (FR-069).
    cedegrid_cpu: crate::telemetry::CedegridCpu,
    /// The loop's own CPU by stage (SC-014).
    cost: LoopCost,
    policy: PolicyEngine,
    last_policy: Option<LastPolicy>,
    slots: BTreeMap<String, ChildSlot>,
    /// Own RAM when the current floor breach began, for FR-076's rule in the modes that keep
    /// own memory at a breach.
    ram_breach_start: Option<u64>,
    refusals: BTreeMap<String, Refusal>,
    publications: Vec<Publication>,
    publishing: BTreeSet<(String, bool)>,
    preparations: BTreeMap<String, Preparation>,
    start: Instant,
    last_heartbeat: Instant,
    negotiated: NegotiatedFeatures,
    /// The host's `oom_kill` count at the last three samples, oldest first (FR-076).
    oom_kills: std::collections::VecDeque<Option<u64>>,
    stopping: Option<Instant>,
    /// Since when a local agent has had no run that is not over (003 `local.idle_exit_s`).
    idle_since: Option<Instant>,
    last_spool_check: Instant,
    spool_full: bool,
    /// The spool's size could not be read; named once per stretch.
    spool_unknown: Stretch,
    /// Released attempts whose files this agent could not use: reported once, then left.
    unusable_attempts: BTreeSet<String>,
    admitted_parallelism: usize,
    last_growth: Instant,
    /// Slots whose drain already reduced the admitted parallelism.
    counted_drains: BTreeSet<String>,
    /// Assignments already reported as held back by the descriptor limit (FR-077).
    descriptor_refused: BTreeSet<String>,
    /// Offers refused once under System mode's administrator policy (005 FR-010).
    policy_refused: BTreeSet<String>,
    /// The unprotected raise as last asked of the broker (006 FR-016, FR-018).
    raise: RaiseSteer,
    /// A GPU launch waits for a device reading taken after its gate was prepared.
    sample_soon: bool,
    /// Room opened since the last heartbeat: a task ended, the CPU room grew, or the last reply
    /// placed work and more may wait; the next heartbeat comes early.
    heartbeat_prompt: bool,
    /// Last interval's CPU headroom and whether a plain user competed, for `room_opened`.
    last_room: (u64, bool),
    /// Until when own CPU tasks start placed, and where those not yet running were placed
    /// (006 FR-007b).
    placement_until: Option<Instant>,
    placed: BTreeMap<String, u32>,
    /// Whether admission was open at the last interval, for `admission_reopened`.
    last_open: bool,
    /// Shared with the wait for work, which brings the next heartbeat forward (006 SC-001).
    work: std::sync::Arc<WorkWatch>,
    /// Signalled when a launch is spawned or reaches its barrier, so its authorization is asked
    /// at once, and when a task ends, so the next interval runs early (006 SC-004).
    wakes: super::launch::Wakes,
    /// Allocations the journal recorded as released at the last look.
    released: BTreeSet<String>,
    /// Whether the descriptor limit holds launch slots back, as last reported.
    descriptor_limited: bool,
    /// Host floor warnings already printed.
    floor_warnings: BTreeSet<String>,
    /// Whether the first sample passed the host-dependent configuration checks.
    host_checked: bool,
    /// Bounds the launch preparations that run at once.
    launch_gate: std::sync::Arc<tokio::sync::Semaphore>,
    /// Which journal records each iteration reads (FR-081).
    history: super::history::HistoryScope,
    /// Observations written since `observations` was last pruned.
    observations_since_prune: u32,
    /// When this iteration's sample was taken.
    sampled_at: Instant,
    /// When the newest sample whose steps reached the supervisors was taken; the loop's start
    /// until the first one.
    acted_sample_at: Instant,
    /// Names a stretch of withheld renewals once.
    withheld: Stretch,
    /// How long one coordinator request may hold the loop.
    rpc_budget: Duration,
    /// A signal stopped the agent: supervisors keep running for re-adoption (FR-080).
    leave_supervisors: bool,
    /// The wall time of the last observation write, the cost of one synced journal write,
    /// which sizes a draining stop's share of drains per iteration (FR-080).
    store_write: Duration,
    /// What is left of this iteration's share of new drains.
    drain_quota: usize,
    /// Live supervisors that did not answer re-adoption, with the next try and its backoff.
    readopt: Vec<(ExecutionRecord, Instant, Duration)>,
}

/// Below this much CPU a runnable idle-class run counts as starved (003 FR-046).
const STARVED_MILLICORES: u64 = 50;

impl AgentLoop<'_> {
    /// Where a task starts while the placement window is open: the CPU of the node's scope with
    /// the fewest own tasks, counting the leaders running now, by the CPU each last ran on, and
    /// the tasks placed but not yet running. Only single-process tasks beside a plain principal,
    /// on a node with a CPU scope (006 FR-007b).
    fn placement(&self, assignment: &Assignment, decision: &crate::model::Decision) -> Option<u32> {
        let until = self.placement_until?;
        if Instant::now() > until
            || !decision.cpu_beside_plain
            || assignment.request.managed_child_limit > 0
        {
            return None;
        }
        let scope = self.agent.cpu_affinity.as_ref()?;
        let running = self
            .slots
            .values()
            .filter(|slot| !slot.exited)
            .filter_map(|slot| {
                let pid = slot.prepared.as_ref()?.identity.as_ref()?.pid;
                crate::kernel::last_cpu(pid)
            });
        let pending = self.placed.iter().filter_map(|(id, cpu)| {
            let started = self
                .slots
                .get(id)
                .and_then(|slot| slot.prepared.as_ref())
                .is_some_and(|record| record.identity.is_some());
            (!started).then_some(*cpu)
        });
        let mut own: BTreeMap<u32, usize> = BTreeMap::new();
        for cpu in running.chain(pending) {
            *own.entry(cpu).or_default() += 1;
        }
        pick_placement(scope, |cpu| own.get(&cpu).copied().unwrap_or(0))
    }

    /// Finished preparations become slots; refused launches get a durable refusal.
    /// Between intervals, takes the launches that finished preparing and asks for their
    /// authorization at once, so a task does not wait for the next interval to start (006
    /// SC-004). Renewals keep their interval; the next interval repeats anything that failed.
    async fn launch_pass(&mut self) -> Result<()> {
        self.collect_preparations().await?;
        self.service_slots().await
    }

    async fn collect_preparations(&mut self) -> Result<()> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        let ready: Vec<_> = self
            .preparations
            .iter()
            .filter(|(_, (_, h, _))| h.is_finished())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ready {
            let (assignment, handle, revoked) =
                self.preparations.remove(&id).expect("listed preparation");
            // A preparation task that panicked refuses its launch, as a failed one does.
            let prepared = handle
                .await
                .unwrap_or_else(|join| Err(anyhow::anyhow!("preparation task failed: {join}")));
            match prepared {
                Ok(mut slot) => {
                    if revoked || self.stopping.is_some() {
                        drain(&mut slot, None);
                    } else if !slot.assignment.request.resources.gpu_memory_mib.is_empty() {
                        // Its gate waits for a device reading taken after it was prepared: the
                        // next interval comes early for it (006 SC-001).
                        self.sample_soon = true;
                    }
                    self.slots.insert(id, slot);
                }
                Err(error) => {
                    keep_refusal(
                        &config.state_dir,
                        &mut self.refusals,
                        Refusal::new(
                            &id,
                            assignment.generation,
                            &format!("launch refused before execution: {error:#}"),
                        ),
                    )?;
                    emit(
                        &serde_json::json!({"event":"launch_refused","assignment_id":id,"detail":format!("{error:#}")}),
                    )?;
                }
            }
        }
        Ok(())
    }

    async fn collect_publications(&mut self) -> Result<()> {
        for handle_index in (0..self.publications.len()).rev() {
            if self.publications[handle_index].2.is_finished() {
                let (id, checkpoint, handle) = self.publications.swap_remove(handle_index);
                let (id, checkpoint, hash, result) = handle.await.unwrap_or_else(|join| {
                    (
                        id,
                        checkpoint,
                        String::new(),
                        Err(anyhow::anyhow!("publication task failed: {join}")),
                    )
                });
                self.publishing.remove(&(id.clone(), checkpoint));
                match result {
                    Ok(()) => {
                        if let Some(slot) = self.slots.get_mut(&id) {
                            if checkpoint {
                                // Without the record a later agent publishes this checkpoint
                                // once more, which the coordinator takes as the same one.
                                if let Err(error) = record_checkpoint(&slot.output_dir, &hash) {
                                    emit(&serde_json::json!({
                                        "event": "checkpoint_unrecorded",
                                        "assignment_id": id,
                                        "detail": format!("{error:#}"),
                                    }))?;
                                }
                                slot.checkpoint_hash = Some(hash);
                                slot.last_checkpoint_at = Some(Instant::now());
                            } else {
                                slot.reported = true;
                                // The run ended with its result taken, and so does its grant.
                                let request = &slot.assignment.request;
                                if request
                                    .contention
                                    .as_ref()
                                    .is_some_and(|contention| contention.unprotected.is_some())
                                    && let Err(error) = crate::state::end_grant(
                                        &self.config.state_dir,
                                        &request.task_id,
                                    )
                                {
                                    emit(&serde_json::json!({
                                        "event": "unprotected_grant_kept",
                                        "assignment_id": id,
                                        "detail": format!("{error:#}"),
                                    }))?;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        emit(
                            &serde_json::json!({"event":"publication_retry","assignment_id":id,"checkpoint":checkpoint,"detail":format!("{error:#}")}),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Slot lifecycle: supervisor events, authorization, lease renewal, result
    /// publication and reaping, one pass over every owned slot.
    async fn service_slots(&mut self) -> Result<()> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        let interval = Duration::from_millis(config.lifecycle.heartbeat_interval_ms);
        let lease = Duration::from_millis(config.lifecycle.allocation_lease_ms);
        let sample_age = self.acted_sample_at.elapsed();
        // Past one lease without a sample acted on, no Opportunistic renewal is asked and those
        // leases run out; a Guaranteed lease bounds nothing and its reply carries drains (FR-079).
        let renew = renewals_asked(sample_age, lease);
        let mut withheld = 0usize;
        let mut records = BTreeMap::new();
        // Lease requests wait in one queue, longest waiting first: an authorization since
        // its launch, a renewal since it fell due.
        let mut waiting = Vec::new();
        let key = self.store.change_key()?;
        for (id, slot) in self.slots.iter_mut() {
            let supervisor_exited = slot.child.exited()?.is_some();
            // A slot with no new event and an unchanged journal needs no new read.
            let mut fresh = slot.exited != supervisor_exited;
            // A task that ended frees room for the next.
            self.heartbeat_prompt |= supervisor_exited && !slot.exited;
            slot.exited = supervisor_exited;
            while let Ok(event) = slot.events.try_recv() {
                fresh = true;
                match event {
                    // A record for another attempt is not this slot's: its ID would name
                    // another attempt's files.
                    Ok(Event::Prepared { record })
                        if record.assignment_id == slot.assignment.request.assignment_id
                            && record.generation == slot.assignment.generation =>
                    {
                        self.collector.prime(std::slice::from_ref(&record));
                        slot.prepared = Some(record);
                    }
                    Ok(Event::Prepared { record }) => {
                        emit(&serde_json::json!({
                            "event": "prepared_record_ignored",
                            "assignment_id": id,
                            "detail": format!(
                                "the supervisor reported a record for generation {} of another attempt",
                                record.generation
                            ),
                        }))?;
                    }
                    Ok(Event::Finished { .. }) => {}
                    Ok(Event::Adjusted {
                        sequence,
                        applied,
                        unavailable,
                        hint_ready,
                        observes_drain,
                        applied_targets,
                        step_codes,
                        ..
                    }) => {
                        for (key, steps) in unavailable {
                            slot.unavailable.entry(key).or_default().extend(steps);
                        }
                        slot.applied = applied;
                        slot.applied_targets = applied_targets;
                        slot.step_codes = step_codes;
                        slot.applied_sequence = slot.applied_sequence.max(sequence);
                        slot.note_readiness(hint_ready, observes_drain);
                    }
                    Ok(Event::State {
                        applied,
                        targets,
                        hint_ready,
                        observes_drain,
                        outside_family,
                        outside_reason,
                        family,
                        ..
                    }) => {
                        slot.applied = applied;
                        slot.applied_targets = targets;
                        slot.note_readiness(hint_ready, observes_drain);
                        slot.note_outside(outside_family, outside_reason);
                        if family.is_some() {
                            slot.family = family;
                            slot.keep_family(&self.config.state_dir);
                        }
                    }
                    Ok(Event::OutsideFamily { count, reason }) => slot.note_outside(count, reason),
                    Ok(Event::Family { family }) => {
                        let known = slot.descendants();
                        slot.family = Some(family);
                        slot.keep_family(&self.config.state_dir);
                        // New members get a baseline now, so their run's next interval is
                        // measured rather than unknown.
                        let joined: Vec<_> = slot
                            .descendants()
                            .into_iter()
                            .filter(|member| !known.contains(member))
                            .collect();
                        if let Some(record) = &slot.prepared {
                            self.collector
                                .prime_descendants(std::slice::from_ref(record), &joined);
                        }
                    }
                    Ok(Event::Readiness {
                        hint_ready,
                        observes_drain,
                    }) => slot.note_readiness(hint_ready, observes_drain),
                    // Each OOM preference change is evidence: task, from, to, cause, own
                    // RAM and its fair share (FR-023).
                    Ok(Event::Cores { own, misdirected }) => {
                        // Recorded once in the run log, and shown on the run (T082).
                        for (kind, threads, known) in [
                            ("own_affinity", &own, &mut slot.own_mask_threads),
                            (
                                "possibly_misdirected",
                                &misdirected,
                                &mut slot.misdirected_threads,
                            ),
                        ] {
                            let new: Vec<u32> = threads
                                .iter()
                                .copied()
                                .filter(|tid| known.insert(*tid))
                                .collect();
                            if !new.is_empty() {
                                emit(&serde_json::json!({
                                    "event": kind,
                                    "task_id": slot.assignment.request.task_id,
                                    "assignment_id": slot.assignment.request.assignment_id,
                                    "thread_ids": new,
                                }))?;
                            }
                        }
                    }
                    Ok(Event::Oom {
                        preferred,
                        changes,
                        detail,
                    }) => {
                        emit(&serde_json::json!({
                            "event": "oom_score_adj",
                            "task_id": slot.assignment.request.task_id,
                            "assignment_id": slot.assignment.request.assignment_id,
                            "preferred": preferred,
                            "changes": changes,
                            "context": slot.oom_context.take(),
                            "detail": detail,
                        }))?;
                    }
                    Ok(Event::Failed { detail }) | Err(detail) => {
                        emit(
                            &serde_json::json!({"event":"supervisor_error","assignment_id":slot.assignment.request.assignment_id,"detail":detail}),
                        )?;
                    }
                }
            }
            let record = match slot
                .journal_seen
                .as_ref()
                .filter(|seen| !fresh && seen.key == key)
            {
                Some(seen) => seen.record.clone(),
                None => {
                    let record = self
                        .store
                        .execution_record(&slot.assignment.request.assignment_id)?;
                    slot.journal_seen = Some(JournalSeen {
                        key,
                        record: record.clone(),
                        head: None,
                    });
                    record
                }
            };
            ensure!(
                !config.storage_profile.is_replayable()
                    || record.is_some()
                    || (!supervisor_exited && slot.prepared.is_none() && slot.sequence == 0),
                "replayable execution journal lost an owned attempt; reservation remains uncertain until authenticated recovery"
            );
            if supervisor_exited && record.is_none() {
                // The only route to EXEC first persists an execution row. An
                // exited owned supervisor with no row could not authorize code.
                keep_refusal(
                    &config.state_dir,
                    &mut self.refusals,
                    Refusal::new(
                        &slot.assignment.request.assignment_id,
                        slot.assignment.generation,
                        "owned supervisor exited before reservation/authorization",
                    ),
                )?;
                slot.reported = true;
                continue;
            }
            let running = record.as_ref().is_some_and(|r| {
                matches!(
                    r.phase,
                    ExecutionPhase::Authorized | ExecutionPhase::Running
                )
            });
            if wants_authorization(slot) {
                // A lever run's family starts on the grant it would get now, sent before its
                // authorization (003 research R5).
                if slot.assignment.request.core_lever && slot.start_cores.is_none() {
                    if !slot.lever_checked {
                        slot.lever_checked = true;
                        if matches!(self.client.transport, Transport::Local(_)) {
                            slot.core_lever = super::launch::core_lever(&slot.assignment.request);
                        }
                    }
                    let asked = Instant::now();
                    if let Some(cpus) =
                        expected_start_grant(&self.policy, config, self.last_policy.as_ref(), slot)
                    {
                        let wide = self.last_policy.as_ref().is_some_and(|last| {
                            starts_wide(
                                &last.snapshot,
                                config,
                                &cpus,
                                crate::control_level::agent_level().contenders_share_cgroup,
                            )
                        });
                        // A wide start sends nothing: the family starts on the whole mask, and
                        // the lever moves it to the grant at the next interval.
                        if wide || send(slot, &Control::Cores { cpus: cpus.clone() }).is_ok() {
                            // Its cost is the start latency the grant adds.
                            emit(&serde_json::json!({
                                "event": "start_cores",
                                "assignment_id": id,
                                "cpus": cpus,
                                "start": if wide { "wide" } else { "grant" },
                                "computed_us": asked.elapsed().as_micros() as u64,
                            }))?;
                            // The agent's own policy keeps it as the run's grant from here.
                            self.policy.seed_granted_cores(
                                id,
                                cpus.clone(),
                                self.start.elapsed().as_millis() as u64,
                            );
                            slot.start_cores = Some(cpus);
                        }
                    }
                }
                waiting.push((slot.started_at, id.clone()));
            } else if running
                && !slot.exited
                && slot.sequence > 0
                && slot.last_renew.elapsed() >= interval
            {
                // A supervisor that has exited is renewed no lease: nobody runs that work (R83).
                if renew
                    || slot.assignment.request.class
                        == crate::execution_model::AllocationClass::Guaranteed
                {
                    waiting.push((slot.last_renew + interval, id.clone()));
                } else {
                    withheld += 1;
                }
            }
            records.insert(id.clone(), record);
        }
        if self.withheld.starts(withheld > 0) {
            emit(&serde_json::json!({
                "event": "renewals_withheld",
                "code": "renewals_withheld",
                "allocations": withheld,
                "sample_age_ms": sample_age.as_millis() as u64,
                "limit_ms": lease.as_millis() as u64,
                "detail": "no sample has been acted on for one lease; Opportunistic renewals wait for the next one",
            }))?;
        }
        // Requests run one at a time and each costs a synced coordinator write, so they share
        // half the monitor interval; the rest wait for the next iteration (research R19).
        lease_order(&mut waiting);
        let started = Instant::now();
        let budget = Duration::from_millis(config.monitor.interval_ms / 2);
        let mut sent = 0;
        // Failure reports keep a floor against the control lane (FR-034).
        let mut failures = 0;
        let floor = failure_floor(Duration::from_millis(config.monitor.interval_ms));
        if self.negotiated.lease_batch {
            // One request per batch, served in one coordinator transaction (FR-074).
            let mut renewals = Vec::new();
            let mut initial = Vec::new();
            for (_, id) in &waiting {
                let Some(slot) = self.slots.get(id) else {
                    continue;
                };
                if slot.sequence == 0 {
                    let Some(record) = slot.prepared.clone() else {
                        continue;
                    };
                    crate::supervision::launch_trace("authorization_asked", id);
                    initial.push((
                        slot.started_at,
                        LeaseItem::Prepared {
                            assignment_id: record.assignment_id.clone(),
                            generation: record.generation,
                            coordinator_epoch: slot.assignment.coordinator_epoch,
                            record: Box::new(record),
                        },
                    ));
                } else {
                    renewals.push((
                        slot.last_renew,
                        LeaseItem::Renew {
                            assignment_id: slot.assignment.request.assignment_id.clone(),
                            generation: slot.assignment.generation,
                            coordinator_epoch: slot.assignment.coordinator_epoch,
                            previous_sequence: slot.sequence,
                        },
                    ));
                }
            }
            for batch in lease_batches(renewals, initial) {
                if !lease_turn(sent, started.elapsed(), budget) {
                    break;
                }
                sent += 1;
                let mut dues = BTreeMap::new();
                for item in &batch {
                    if let LeaseItem::Renew { assignment_id, .. } = item
                        && let Some(slot) = self.slots.get_mut(assignment_id)
                    {
                        dues.insert(
                            assignment_id.clone(),
                            next_control_due(&mut slot.last_renew, interval),
                        );
                    }
                }
                let requested = Instant::now();
                match bounded(
                    self.rpc_budget,
                    self.client.request_leases(&batch, &dues, interval),
                )
                .await
                {
                    Ok(Response::Leases { results }) if results.len() == batch.len() => {
                        for (item, result) in batch.iter().zip(results) {
                            let Some(slot) = self.slots.get_mut(item.assignment_id()) else {
                                continue;
                            };
                            match item {
                                LeaseItem::Prepared { assignment_id, .. } => {
                                    crate::supervision::launch_trace(
                                        "authorization_answered",
                                        assignment_id,
                                    );
                                    authorization_reply(
                                        &config.state_dir,
                                        slot,
                                        requested,
                                        item_result(result),
                                    )?
                                }
                                LeaseItem::Renew { .. } => {
                                    renewal_reply(slot, requested, item_result(result))?
                                }
                            }
                        }
                    }
                    other => {
                        // A refused batch may come from an older coordinator: single requests
                        // from the next iteration. Each item reads as a request that met it.
                        let refused = match &other {
                            Ok(_) => true,
                            Err(error) => {
                                format!("{error:#}").contains("coordinator rejected request")
                            }
                        };
                        if refused {
                            self.negotiated.forget_lease_batch();
                        }
                        let detail = format!("{other:?}");
                        for item in &batch {
                            let event = match item {
                                LeaseItem::Prepared { .. } => "authorization_unavailable",
                                LeaseItem::Renew { .. } => "lease_unavailable",
                            };
                            emit(
                                &serde_json::json!({"event":event,"assignment_id":item.assignment_id(),"detail":detail}),
                            )?;
                        }
                    }
                }
            }
        } else {
            for (_, id) in waiting {
                if !lease_turn(sent, started.elapsed(), budget) {
                    break;
                }
                sent += 1;
                let Some(slot) = self.slots.get_mut(&id) else {
                    continue;
                };
                if slot.sequence == 0 {
                    let Some(record) = slot.prepared.clone() else {
                        continue;
                    };
                    let requested = Instant::now();
                    let result = bounded(
                        self.rpc_budget,
                        self.client.request(&Request::Prepared {
                            assignment_id: record.assignment_id.clone(),
                            generation: record.generation,
                            coordinator_epoch: slot.assignment.coordinator_epoch,
                            record: record.clone(),
                        }),
                    )
                    .await;
                    authorization_reply(&config.state_dir, slot, requested, result)?;
                } else {
                    let requested = Instant::now();
                    let due = next_control_due(&mut slot.last_renew, interval);
                    let result = bounded(
                        self.rpc_budget,
                        self.client.request_control(
                            &Request::Renew {
                                assignment_id: slot.assignment.request.assignment_id.clone(),
                                generation: slot.assignment.generation,
                                coordinator_epoch: slot.assignment.coordinator_epoch,
                                previous_sequence: slot.sequence,
                            },
                            due,
                            interval,
                        ),
                    )
                    .await;
                    renewal_reply(slot, requested, result)?;
                }
            }
        }
        for (id, slot) in self.slots.iter_mut() {
            // A slot refused above has no record entry and needs nothing more this interval.
            let Some(record) = records.remove(id) else {
                continue;
            };
            let supervisor_exited = slot.exited;
            for checkpoint in [true, false] {
                let id = slot.assignment.request.assignment_id.clone();
                if self.publishing.contains(&(id.clone(), checkpoint))
                    || slot.reported
                    || (checkpoint && self.publishing.contains(&(id.clone(), false)))
                {
                    continue;
                }
                let released = record
                    .as_ref()
                    .is_some_and(|r| r.phase == ExecutionPhase::Released);
                // The checkpoint head's hash, `None` when it cannot be read.
                let head = if checkpoint {
                    let seen = slot
                        .journal_seen
                        .as_ref()
                        .filter(|seen| seen.key == key)
                        .and_then(|seen| seen.head.clone());
                    match seen {
                        Some(head) => head,
                        None => {
                            let head = crate::publication::read_head(
                                &self.store,
                                &slot.output_dir,
                                "checkpoint",
                            )
                            .ok()
                            .map(|bytes| {
                                bytes.map(|bytes| {
                                    use sha2::{Digest, Sha256};
                                    hex::encode(Sha256::digest(bytes))
                                })
                            });
                            if let Some(seen) = slot.journal_seen.as_mut() {
                                seen.head = Some(head.clone());
                            }
                            head
                        }
                    }
                } else {
                    Some(None)
                };
                if !needs_pin(
                    checkpoint,
                    released,
                    head.as_ref().map(|hash| hash.as_deref()),
                    slot.checkpoint_hash.as_deref(),
                ) {
                    continue;
                }
                // A failure with nothing to publish waits for its turn unpinned; its verdict is
                // taken at the first read all the same. Every read that can lead to a
                // publication is made again under the pin (FR-080).
                if !checkpoint
                    && !failure_turn(
                        sent,
                        started.elapsed(),
                        budget,
                        failures,
                        floor,
                        self.client
                            .lanes
                            .control
                            .behind_at(tokio::time::Instant::now()),
                    )
                {
                    let outcome =
                        ExecutionOutcome::read(&slot.output_dir.join("execution-outcome.json"))
                            .ok();
                    if let Some(Some(outcome)) = outcome.as_ref() {
                        take_oom_verdict(&self.oom_kills, slot, outcome)?;
                    }
                    let failure = match &outcome {
                        Some(Some(o)) => Some(o.exit_code != Some(0) || o.yielded),
                        Some(None) => Some(supervisor_exited),
                        None => None,
                    };
                    let descriptor =
                        crate::publication::read_head(&self.store, &slot.output_dir, "result")
                            .ok()
                            .map(|bytes| bytes.is_some());
                    if !pins_result(failure, descriptor, false) {
                        continue;
                    }
                }
                let Some(publication_pin) = self.pins.take(|| {
                    crate::publication_gc::pin_attempt_for_report(&self.store, &slot.output_dir)
                })?
                else {
                    continue;
                };
                let descriptor_bytes = match crate::publication::read_head(
                    &self.store,
                    &slot.output_dir,
                    if checkpoint { "checkpoint" } else { "result" },
                ) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        // A publisher reserves its candidate before durable insertion.
                        // Pending or damaged candidates must retain this attempt and
                        // must never turn into a plain-command success or stop leases
                        // for other workloads. A later poll can observe reconciliation.
                        if record
                            .as_ref()
                            .is_some_and(|r| r.phase == ExecutionPhase::Released)
                        {
                            emit(
                                &serde_json::json!({"event":"publication_retained","assignment_id":id,"detail":error.to_string()}),
                            )?;
                        }
                        continue;
                    }
                };
                let has_descriptor = descriptor_bytes.is_some();
                let hash = descriptor_bytes
                    .as_ref()
                    .map(|bytes| {
                        use sha2::{Digest, Sha256};
                        hex::encode(Sha256::digest(bytes))
                    })
                    .unwrap_or_default();
                if checkpoint && (hash.is_empty() || slot.checkpoint_hash.as_ref() == Some(&hash)) {
                    continue;
                }
                if !checkpoint {
                    // Checkpoint and final acceptance update the same attempt.
                    // Final acceptance fences later checkpoints, so do not race
                    // it against an outstanding checkpoint publication.
                    if self.publishing.contains(&(id.clone(), true)) {
                        continue;
                    }
                    if !record
                        .as_ref()
                        .is_some_and(|r| r.phase == ExecutionPhase::Released)
                    {
                        continue;
                    }
                    // A read that failed decides no outcome; it is read again.
                    let Ok(outcome) =
                        ExecutionOutcome::read(&slot.output_dir.join("execution-outcome.json"))
                    else {
                        continue;
                    };
                    if outcome.is_none() && !supervisor_exited {
                        continue;
                    }
                    if let Some(outcome) = outcome.as_ref() {
                        take_oom_verdict(&self.oom_kills, slot, outcome)?;
                    }
                    if outcome
                        .as_ref()
                        .is_none_or(|o| o.exit_code != Some(0) || o.yielded)
                    {
                        if self.publishing.contains(&(id.clone(), true)) {
                            continue;
                        }
                        if has_descriptor { /* Native immutable result committed before a racing drain. */
                        } else {
                            // A failure report is a synced coordinator write too; it waits
                            // for the next iteration once the budget is spent.
                            if !failure_turn(
                                sent,
                                started.elapsed(),
                                budget,
                                failures,
                                floor,
                                self.client
                                    .lanes
                                    .control
                                    .behind_at(tokio::time::Instant::now()),
                            ) {
                                continue;
                            }
                            sent += 1;
                            failures += 1;
                            let released = &record
                                .as_ref()
                                .expect("record was checked released above")
                                .detail;
                            let (not_own_fault, detail) = match &slot.oom_verdict {
                                Some(oom::OomVerdict::NotOwnFault(why)) => {
                                    (true, format!("{why}; {released}"))
                                }
                                Some(oom::OomVerdict::OwnFault(why)) => {
                                    (false, format!("{why}; {released}"))
                                }
                                _ => (false, released.clone()),
                            };
                            if matches!(
                                bounded(
                                    self.rpc_budget,
                                    self.client.request(&Request::Fail {
                                        assignment_id: id.clone(),
                                        generation: slot.assignment.generation,
                                        detail,
                                        failure_kind: if not_own_fault
                                            || outcome.as_ref().is_some_and(|o| o.yielded)
                                        {
                                            FailureKind::Yielded
                                        } else {
                                            FailureKind::ExecutionFailure
                                        },
                                        yield_cause: (not_own_fault && self.negotiated.contention)
                                            .then_some(
                                                crate::contention::YieldCause::OomNotOwnFault
                                            ),
                                    })
                                )
                                .await,
                                Ok(Response::Ok)
                            ) {
                                // The coordinator took the failure. Without the receipt a
                                // later agent sends it once more, which changes nothing there.
                                if let Err(error) = write_json_once(
                                    &slot.output_dir.join("failure.receipt.json"),
                                    &serde_json::json!({"assignment_id":id,"generation":slot.assignment.generation,"accepted_failure":true}),
                                ) {
                                    emit(&serde_json::json!({
                                        "event": "failure_receipt_unwritten",
                                        "assignment_id": id,
                                        "detail": format!("{error:#}"),
                                    }))?;
                                }
                                slot.reported = true;
                            }
                            continue;
                        }
                    }
                }
                let task_client = self.client.clone();
                let assignment = slot.assignment.clone();
                let output = slot.output_dir.clone();
                self.publishing.insert((id.clone(), checkpoint));
                let key = id.clone();
                self.publications.push((
                    key,
                    checkpoint,
                    tokio::spawn(async move {
                        let _pin = publication_pin;
                        let result = publish(
                            &task_client,
                            &assignment,
                            &output,
                            checkpoint,
                            descriptor_bytes,
                        )
                        .await;
                        (id, checkpoint, hash, result)
                    }),
                ));
            }
            if let Some(status) = slot.child.exited()?
                && let Some(mut record) = self
                    .store
                    .execution_record(&slot.assignment.request.assignment_id)?
                && record.phase != ExecutionPhase::Released
            {
                // Reaping synchronizes with the supervisor's last durable write.
                // The earlier loop snapshot may predate its Released commit. A Tracked run's
                // members are recovered by identity: Guaranteed continued, Opportunistic
                // ended (FR-088).
                let recovered =
                    super::recovery::recover(&self.config.state_dir, &self.store, &record)
                        .unwrap_or_else(|error| {
                            let _ = emit(&serde_json::json!({
                                "event": "family_recovery_failed",
                                "assignment_id": record.assignment_id,
                                "detail": format!("{error:#}"),
                            }));
                            None
                        });
                record.phase = ExecutionPhase::NeedsReconciliation;
                record.detail = format!(
                    "supervisor exited {status}; existing allocation remains charged{}",
                    recovered.map_or(String::new(), |r| format!("; members: {}", r.summary()))
                );
                self.store.transition(&record)?;
            }
        }
        Ok(())
    }

    fn retire_slots(&mut self, records: &[ExecutionRecord]) -> Result<()> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        let mut released_families = BTreeSet::new();
        for record in records.iter().filter(|r| {
            r.phase == ExecutionPhase::Released && self.slots.contains_key(&r.assignment_id)
        }) {
            if self
                .store
                .managed_children(&record.assignment_id)?
                .iter()
                .all(|c| c.phase == crate::managed_children::ManagedChildPhase::Released)
            {
                released_families.insert(record.assignment_id.clone());
            }
        }
        self.slots.retain(|id, slot| {
            !(slot.exited
                && slot.reported
                && !self.publishing.iter().any(|(published, _)| published == id)
                && (released_families.contains(id)
                    || self.refusals.contains_key(id)
                    || config
                        .state_dir
                        .join("failure-receipts")
                        .join(format!("{id}.json"))
                        .exists()))
        });
        Ok(())
    }

    /// Durable outbox recovery after agent loss or a lost final ACK.
    fn recover_outbox(&mut self, records: &[ExecutionRecord]) -> Result<()> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        // Durable outbox recovery after agent loss or a lost final ACK. Only
        // previously journaled attempts are considered, never directory names as IDs.
        for record in records.iter().filter(|r| {
            r.phase == ExecutionPhase::Released && !self.slots.contains_key(&r.assignment_id)
        }) {
            let output = config
                .state_dir
                .join("attempts")
                .join(&record.assignment_id);
            if output.join("result.receipt.json").exists()
                || config
                    .state_dir
                    .join("failure-receipts")
                    .join(format!("{}.json", record.assignment_id))
                    .exists()
                || output.join("failure.receipt.json").exists()
                || self.refusals.contains_key(&record.assignment_id)
                || self
                    .publishing
                    .contains(&(record.assignment_id.clone(), false))
            {
                continue;
            }
            if self
                .history
                .upgrade_held(&self.store, &record.assignment_id)?
            {
                continue;
            }
            if let Ok(bytes) = crate::publication::read_bounded(
                &output.join("supervisor-spec.json"),
                3 * 1024 * 1024,
            ) {
                // A launch record that does not parse or names another attempt cannot publish
                // a result. The attempt is reported failed from its journal row, and the loop
                // goes on: a run's code can write this file.
                let spec = serde_json::from_slice::<SupervisorSpec>(&bytes)
                    .ok()
                    .filter(|spec| {
                        spec.assignment.request.assignment_id == record.assignment_id
                            && spec.assignment.generation == record.generation
                    });
                let Some(spec) = spec else {
                    emit(&serde_json::json!({
                        "event": "outbox_unusable",
                        "assignment_id": record.assignment_id,
                        "detail": "the attempt's launch record does not match its journal row; the attempt is reported as failed",
                    }))?;
                    keep_refusal(
                        &config.state_dir,
                        &mut self.refusals,
                        Refusal::new(
                            &record.assignment_id,
                            record.generation,
                            "the attempt's launch record was unusable after release; its result was not published",
                        ),
                    )?;
                    continue;
                };
                let Ok(outcome) = ExecutionOutcome::read(&output.join("execution-outcome.json"))
                else {
                    continue;
                };
                let normal_exit = outcome.is_some_and(|o| o.exit_code == Some(0) && !o.yielded);
                let Some(publication_pin) = self
                    .pins
                    .take(|| crate::publication_gc::pin_attempt_for_report(&self.store, &output))?
                else {
                    continue;
                };
                let descriptor_bytes = match crate::publication::read_head(
                    &self.store,
                    &output,
                    "result",
                ) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        emit(
                            &serde_json::json!({"event":"publication_retained","assignment_id":record.assignment_id,"detail":error.to_string()}),
                        )?;
                        continue;
                    }
                };
                if descriptor_bytes.is_some()
                    || (normal_exit && !output.join("result.json").try_exists()?)
                {
                    let task_client = self.client.clone();
                    let id = record.assignment_id.clone();
                    self.publishing.insert((id.clone(), false));
                    let key = id.clone();
                    self.publications.push((
                        key,
                        false,
                        tokio::spawn(async move {
                            let _pin = publication_pin;
                            let result = publish(
                                &task_client,
                                &spec.assignment,
                                &output,
                                false,
                                descriptor_bytes,
                            )
                            .await;
                            (id, false, String::new(), result)
                        }),
                    ));
                } else {
                    // Confirmed released failure after an agent crash still needs
                    // its idempotent Fail acknowledgement, never result publication.
                    keep_refusal(
                        &config.state_dir,
                        &mut self.refusals,
                        Refusal::new(&record.assignment_id, record.generation, &record.detail),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// CedeGrid's own CPU this interval, from the agent's process clock and its live
    /// supervisors' (FR-069). Without the agent's clock it stays unknown.
    fn note_cedegrid_cpu(&mut self, snapshot: &mut crate::model::Snapshot) {
        #[cfg(target_os = "linux")]
        {
            let Some(agent_ns) = crate::telemetry::own_process_cpu_ns() else {
                return;
            };
            let mut supervisors = Vec::new();
            for (id, slot) in &mut self.slots {
                let ns = match &mut slot.child {
                    // Unreaped, so the PID is still this child's.
                    SupervisorProcess::Owned(child) => match child.try_wait() {
                        Ok(None) => crate::telemetry::supervisor_cpu_ns(child.id(), None),
                        _ => None,
                    },
                    SupervisorProcess::Attached(identity) => {
                        crate::telemetry::supervisor_cpu_ns(identity.pid, Some(identity))
                    }
                };
                if let Some(ns) = ns {
                    supervisors.push((id.clone(), ns));
                }
            }
            if let Some((interval, window)) =
                self.cedegrid_cpu
                    .sample(Instant::now(), agent_ns, &supervisors)
            {
                snapshot.cedegrid_cpu_lower_millicores = Some(interval);
                snapshot.cedegrid_cpu_window_lower_millicores = Some(window);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (snapshot, &self.cedegrid_cpu);
    }

    async fn observe(
        &mut self,
        records: &[ExecutionRecord],
    ) -> Result<(
        crate::model::Snapshot,
        Vec<crate::model::Allocation>,
        crate::model::Decision,
    )> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        let agent = self.agent;
        // Absolute monitor cadence can arrive just before the OS CPU sampling
        // interval. Wait for fresh evidence after pending control/reaping work;
        // do not substitute cached utilization or extend control deadlines.
        tokio::time::sleep_until(tokio::time::Instant::from_std(
            self.collector.next_cpu_sample_at(),
        ))
        .await;
        crate::supervision::launch_trace("sample_ready", "-");
        let mut mark = LoopCost::thread_ns();
        let descendants: Vec<_> = self
            .slots
            .values()
            .flat_map(ChildSlot::descendants)
            .collect();
        let (mut snapshot, allocations) = self.collector.sample_with_descendants(
            records,
            &self.store.all_unreleased_managed_children()?,
            &descendants,
        )?;
        self.sampled_at = Instant::now();
        crate::supervision::launch_trace("sampled", "-");
        mark = self.cost.charge("sample", mark);
        // Parts of `sample`, so CedeGrid's own cost shows where it goes (SC-014).
        for (part, ns) in self.collector.collector.last_sample_cost() {
            self.cost.record(
                match *part {
                    "host" => "sample_host",
                    "gpus" => "sample_gpus",
                    "processes" => "sample_processes",
                    _ => "sample_kernel",
                },
                *ns,
            );
        }
        self.oom_kills.push_back(crate::telemetry::host_oom_kills());
        if self.oom_kills.len() > 3 {
            self.oom_kills.pop_front();
        }
        self.note_cedegrid_cpu(&mut snapshot);
        mark = self.cost.charge("cedegrid_clocks", mark);
        restrict_gpu_scope(&mut snapshot, &agent.capacity);
        // Own work's per-CPU use takes its CPUs out of the contended set (003 FR-057).
        let own_per_cpu = self.sample_threads();
        self.collector
            .collector
            .fill_contended_cpus(&mut snapshot, own_per_cpu.as_ref());
        // Limits that depend on the host are checked once; the agent stops if they fail.
        if !self.host_checked {
            config
                .validate_host(&snapshot)
                .context("configuration does not fit this host")?;
            self.host_checked = true;
        }
        // Percentage floors are judged on the host, so their warning comes here.
        for warning in config.host_floor_warnings(&snapshot) {
            if self.floor_warnings.insert(warning.clone()) {
                eprintln!("cedegrid: warning: {warning}");
            }
        }
        if self.last_spool_check.elapsed() >= Duration::from_secs(5) {
            // A spool whose size cannot be read is not known to have room: nothing new is
            // admitted, and running work is still decided on.
            let size = spool_size(&config.state_dir.join("attempts"));
            self.spool_full = size
                .as_ref()
                .map_or(true, |size| *size > agent.max_spool_bytes);
            if let Err(error) = &size
                && self.spool_unknown.starts(true)
            {
                emit(&serde_json::json!({
                    "event": "spool_unreadable",
                    "detail": format!("no new work is admitted until this is fixed: {error:#}"),
                }))?;
            }
            if size.is_ok() {
                self.spool_unknown.starts(false);
            }
            self.last_spool_check = Instant::now();
        }
        for (id, slot) in self.slots.iter_mut() {
            for (key, step) in slot.seed.take().unwrap_or_default() {
                self.policy
                    .seed(id, key, step, self.start.elapsed().as_millis() as u64);
            }
        }
        let mut input = PolicyInput {
            allocations,
            // A signal stop leaves running work to the next agent (FR-080).
            explicit_drain: self.stopping.is_some() && !self.leave_supervisors,
            facts: BTreeMap::new(),
            envelope: Some(agent.capacity.clone()),
            spool_full: self.spool_full,
            // Unreadable arrivals leave own work's arrival unknown: later than any first-comer.
            arrivals: self.store.arrivals().unwrap_or_default(),
        };
        input.facts = self.allocation_facts(records, &input.allocations);
        let estimated = self.collector.ram_estimated().clone();
        let collector = &mut self.collector;
        let mut decision = crate::agent::confirm_memory_steps(
            &mut self.policy,
            config,
            &snapshot,
            &mut input,
            self.start.elapsed().as_millis() as u64,
            &estimated,
            |runs| collector.fresh_family_ram(runs),
        )?;
        // A launch between intervals asks a copy of the policy for its first grant from this.
        self.last_policy = Some(LastPolicy {
            snapshot: snapshot.clone(),
            input: input.clone(),
            now_ms: self.start.elapsed().as_millis() as u64,
        });
        let allocations = input.allocations;
        let mark = self.cost.charge("policy", mark);
        decision.observe_only = false;
        let charge = admission_charge(&allocations, decision.cpu_plain_admission);
        bound_by_envelope(&mut decision, &agent.capacity, agent.max_workers, &charge);
        self.cost.charge("decision", mark);
        self.note_ram_views(&snapshot, &allocations, &decision);
        Ok((snapshot, allocations, decision))
    }

    /// Reads each running run's threads and feeds its bottleneck detector (003 FR-062,
    /// research R13): the run's verified family only, read-only, against the cores it may use.
    /// Reads each running run's threads for this interval, before the policy: the per-CPU use
    /// of all own work, summed, for the contended set (003 FR-057), or None when any run's
    /// reading is unknown. Each run keeps its reading for the bottleneck watch.
    fn sample_threads(&mut self) -> Option<BTreeMap<u32, u64>> {
        let max_threads = self.config.evidence.max_threads_per_interval as usize;
        let now_ns = self.start.elapsed().as_nanos() as u64;
        let mut own = Some(BTreeMap::<u32, u64>::new());
        for slot in self.slots.values_mut() {
            slot.last_reading = None;
            let Some(leader) = slot.prepared.as_ref().and_then(|r| r.identity.clone()) else {
                continue;
            };
            if slot.exited {
                continue;
            }
            #[cfg(unix)]
            if slot.threads.is_none() {
                slot.threads = crate::telemetry::RunThreads::host().ok();
            }
            let mut processes = vec![(leader.pid, leader.start_time)];
            processes.extend(
                slot.descendants()
                    .into_iter()
                    .map(|(_, member)| (member.pid, member.start_time)),
            );
            slot.last_reading = slot
                .threads
                .as_mut()
                .and_then(|threads| threads.sample(&processes, leader.pid, max_threads, now_ns));
            own = match (own, &slot.last_reading) {
                (Some(mut sum), Some(reading)) => {
                    for (cpu, millicores) in &reading.per_cpu_millicores {
                        *sum.entry(*cpu).or_default() += millicores;
                    }
                    Some(sum)
                }
                _ => None,
            };
        }
        own
    }

    fn watch_bottlenecks(&mut self, decision: &crate::model::Decision) {
        let scope = self
            .agent
            .cpu_affinity
            .as_ref()
            .map(Vec::len)
            .filter(|count| *count > 0)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
        for (id, slot) in self.slots.iter_mut() {
            let Some(leader) = slot.prepared.as_ref().and_then(|r| r.identity.clone()) else {
                continue;
            };
            if slot.exited {
                continue;
            }
            let granted = decision.granted_cores.get(id).map_or(scope, Vec::len);
            let reading = slot.last_reading.clone();
            // An idle-class run that is runnable yet gets almost no CPU is starved: other work
            // in its CPU cgroup takes it all (003 FR-046). Unknown is never starved.
            let idle_class = slot.prepared.as_ref().is_some_and(|record| {
                record
                    .evidence
                    .iter()
                    .any(|evidence| evidence.control == "cpu.sched_idle" && evidence.applied)
            });
            let starved = idle_class
                && reading
                    .as_ref()
                    .is_some_and(|reading| reading.run_millicores < STARVED_MILLICORES)
                && crate::kernel::process_runnable(leader.pid) == Some((true, leader.start_time));
            slot.starved_since = match (starved, slot.starved_since) {
                (true, None) => Some(std::time::SystemTime::now()),
                (true, since) => since,
                (false, _) => None,
            };
            if let Some(detector) = slot.detector.as_mut() {
                slot.bottleneck = detector.observe(reading.map(|reading| {
                    reading.with_granted_cores(u32::try_from(granted).unwrap_or(u32::MAX))
                }));
            }
        }
    }

    /// Each run's flags for `ps` and `top`, by assignment ID: a bottleneck, and the threads the
    /// affinity lever left on the run's own mask and the possibly misdirected ones (T082).
    fn run_flags(&self) -> BTreeMap<String, Vec<serde_json::Value>> {
        self.slots
            .iter()
            .map(|(id, slot)| {
                let mut flags = Vec::new();
                if let Some(bottleneck) = &slot.bottleneck
                    && let Ok(flag) = serde_json::to_value(bottleneck)
                {
                    flags.push(flag);
                }
                if let Some(since) = slot.starved_since {
                    let since_unix_ms = since
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |at| at.as_millis() as u64);
                    flags.push(
                        serde_json::json!({"kind": "starved", "since_unix_ms": since_unix_ms}),
                    );
                }
                for (kind, threads) in [
                    ("own_affinity", &slot.own_mask_threads),
                    ("possibly_misdirected", &slot.misdirected_threads),
                ] {
                    if !threads.is_empty() {
                        flags.push(serde_json::json!({"kind": kind, "thread_ids": threads}));
                    }
                }
                (id.clone(), flags)
            })
            .collect()
    }

    /// Looks once for the core lever of each run that asked for one (003 FR-043). Only a local
    /// agent gives one: SDK and cluster tasks keep pauses.
    fn find_levers(&mut self) {
        let local = matches!(self.client.transport, Transport::Local(_));
        for slot in self.slots.values_mut().filter(|slot| !slot.lever_checked) {
            slot.lever_checked = true;
            if local && slot.assignment.request.core_lever {
                slot.core_lever = super::launch::core_lever(&slot.assignment.request);
            }
        }
    }

    /// Whether a local agent has had no run that is not over for `local.idle_exit_s`: then it
    /// exits, and `run` starts another when needed. A cluster agent never idles out, and a run
    /// whose state cannot be read counts as not over.
    fn idle_out(&mut self) -> bool {
        let Transport::Local(local) = &self.client.transport else {
            return false;
        };
        let quiet = self.slots.is_empty()
            && self.preparations.is_empty()
            && local
                .runs()
                .is_ok_and(|runs| runs.iter().all(|run| run.ended()));
        if !quiet {
            self.idle_since = None;
            return false;
        }
        let since = *self.idle_since.get_or_insert_with(Instant::now);
        since.elapsed() >= Duration::from_secs(self.config.local.idle_exit_s)
    }

    /// Ends at once each run whose stop the user forced (003 `stop --force`): its supervisor
    /// sends TERM now and KILL after the grace, through verified processes only.
    fn force_stops(&mut self) {
        let Transport::Local(local) = &self.client.transport else {
            return;
        };
        let forced = local.take_forced();
        if forced.is_empty() {
            return;
        }
        for slot in self.slots.values_mut() {
            if slot.exited || !forced.contains(&slot.assignment.request.task_id) {
                continue;
            }
            slot.drain_sent_at.get_or_insert_with(Instant::now);
            let sent = send(slot, &Control::Terminate);
            note_drain_send(slot, sent);
        }
    }

    /// Sends each lever run's granted CPUs to its supervisor every interval, which holds every
    /// thread of the family on them and checks them again each time (003 FR-043, research R4).
    fn steer_cores(&mut self, decision: &crate::model::Decision) {
        for (id, slot) in self.slots.iter_mut() {
            if slot.exited
                || slot.sequence == 0
                || slot.core_lever.is_none()
                || slot.drain_sent_at.is_some()
            {
                continue;
            }
            let Some(cpus) = decision
                .granted_cores
                .get(id)
                .filter(|cpus| !cpus.is_empty())
            else {
                continue;
            };
            // A closed pipe is the slot pass's to handle.
            let _ = send(slot, &Control::Cores { cpus: cpus.clone() });
        }
    }

    /// Asks the System mode broker to raise, renew or end the raise of this account's slice,
    /// off the loop's thread: for unprotected runs (006 FR-016, FR-018) or for priority over
    /// plain users (FR-026), the higher where both apply. Outside a unit, or where no raise
    /// reaches other accounts, nothing is asked.
    /// Where accounts share a CPU cgroup, each unprotected run's supervisor holds its family
    /// at the host's nice raise while no protected first-comer is on the CPU, and at its launch
    /// value otherwise, checked every interval so it ends within two (006 FR-016, FR-018).
    fn steer_nice(&mut self, snapshot: &crate::model::Snapshot) -> Result<()> {
        let host = crate::actuation::Raise::current();
        let in_unit = crate::system_mode::in_unit();
        let possible = matches!(host, crate::actuation::Raise::Nice(_)) && !in_unit;
        // Nothing raised and nothing that could be: no journal read.
        if !possible && self.slots.values().all(|slot| slot.sent_nice == Some(None)) {
            return Ok(());
        }
        // A journal that cannot be read raises nothing.
        let runs = self.store.unprotected_runs().unwrap_or_default();
        let unprotected: BTreeSet<&str> =
            runs.iter().map(|run| run.assignment_id.as_str()).collect();
        let wanted = crate::system_mode::raise_wanted(
            runs.len(),
            self.store
                .arrivals()
                .ok()
                .and_then(|arrivals| arrivals.into_values().min()),
            // Accounts that could not be read may hold a first-comer: no raise (FR-018).
            snapshot.principals.as_deref(),
        );
        let mut raised = false;
        for (id, slot) in self.slots.iter_mut() {
            if slot.exited || slot.sequence == 0 {
                continue;
            }
            let target = nice_target(
                host,
                in_unit,
                wanted,
                unprotected.contains(id.as_str()),
                slot.drain_sent_at.is_some(),
            );
            if slot.sent_nice != Some(target)
                && send(slot, &Control::Nice { value: target }).is_ok()
            {
                slot.sent_nice = Some(target);
            }
            // What the supervisor was last told, so a raise it never heard the end of is not
            // reported as ended.
            raised |= matches!(slot.sent_nice, Some(Some(_)));
        }
        if raised != self.raise.nice {
            self.raise.nice = raised;
            emit(&serde_json::json!({
                "event": if raised { "raise_on" } else { "raise_off" },
                "detail": match host {
                    crate::actuation::Raise::Nice(value) if raised => format!(
                        "warning: an UNPROTECTED run's processes run at nice {value}"
                    ),
                    _ => "UNPROTECTED runs' processes are back at their launch nice value".into(),
                },
            }))?;
        }
        Ok(())
    }

    async fn steer_raise(
        &mut self,
        snapshot: &crate::model::Snapshot,
        allocations: &[crate::model::Allocation],
    ) -> Result<()> {
        if let Some((asked, handle)) = self.raise.pending.take() {
            if !handle.is_finished() {
                self.raise.pending = Some((asked, handle));
                return Ok(());
            }
            // A finished task's result is ready; a panicked one is no answer.
            let outcome = handle.await.unwrap_or_else(|_| {
                crate::system_mode::Outcome::NoAnswer("request failed".to_owned())
            });
            let problem = match outcome {
                crate::system_mode::Outcome::Units(_) => {
                    if self.raise.level != asked {
                        emit(&serde_json::json!({
                            "event": if asked.is_some() { "raise_on" } else { "raise_off" },
                            "detail": match asked {
                                Some(RaiseLevel::Unprotected) => {
                                    "warning: this account's CPU weight is raised for an UNPROTECTED run"
                                }
                                Some(RaiseLevel::Plain) => {
                                    "this account's CPU weight is raised over users without CedeGrid work"
                                }
                                None => "this account's CPU weight is back at the default",
                            },
                        }))?;
                    }
                    self.raise.level = asked;
                    None
                }
                crate::system_mode::Outcome::Refused(refusal) => Some(refusal.message),
                crate::system_mode::Outcome::NoAnswer(reason) => Some(format!("broker {reason}")),
                crate::system_mode::Outcome::NotInstalled => {
                    Some("System mode is not installed".to_owned())
                }
            };
            if let Some(problem) = problem
                && self.raise.last_problem.as_deref() != Some(problem.as_str())
            {
                emit(&serde_json::json!({
                    "event": "raise_refused",
                    "detail": problem,
                }))?;
                self.raise.last_problem = Some(problem);
            }
        }
        let now = Instant::now();
        let due = |at: Option<Instant>, every: Duration| at.is_none_or(|at| now >= at + every);
        // With priority over plain users chosen, other accounts' weights are read each interval,
        // so a raise ends within two intervals of an account falling below.
        let chosen = self.config.contention.priority_over_plain;
        if self.raise.level.is_none() && !chosen && !due(self.raise.last_check, RAISE_CHECK) {
            return Ok(());
        }
        self.raise.last_check = Some(now);
        let account_slice = crate::system_mode::in_unit()
            && crate::actuation::Raise::current() == crate::actuation::Raise::AccountSlice;
        // Accounts that could not be read are unknown, never absent: neither raise goes on.
        let principals = snapshot.principals.as_deref();
        let unprotected = account_slice
            && crate::system_mode::raise_wanted(
                self.store
                    .unprotected_runs()
                    .map(|runs| runs.len())
                    .unwrap_or(0),
                self.store
                    .arrivals()
                    .ok()
                    .and_then(|arrivals| arrivals.into_values().min()),
                principals,
            );
        // The policy names both weights; one that cannot be read permits no plain raise.
        let policy = (account_slice && (chosen || unprotected))
            .then(crate::broker::admin_policy::load)
            .and_then(Result::ok);
        let cpu_mode = self
            .config
            .contention
            .mode(crate::contention::ResourceKind::Cpu);
        let own_protected_cpu = allocations.iter().any(|allocation| {
            allocation
                .modes
                .get(&crate::contention::ResourceKind::Cpu)
                .copied()
                .unwrap_or(cpu_mode)
                >= crate::contention::ContentionMode::Performance
        });
        let (unprotected_weight, plain_weight) = policy.as_ref().map_or(
            (
                crate::broker::admin_policy::DEFAULT_UNPROTECTED_CPU_WEIGHT,
                crate::broker::admin_policy::DEFAULT_PLAIN_PRIORITY_CPU_WEIGHT,
            ),
            |policy| {
                (
                    policy.unprotected_cpu_weight.value,
                    policy.plain_priority_cpu_weight.value,
                )
            },
        );
        let eligible = account_slice
            && chosen
            && own_protected_cpu
            && policy
                .as_ref()
                .is_some_and(|policy| policy.plain_priority.value);
        let below = if eligible {
            crate::system_mode::below_plain_weight(
                plain_weight,
                principals,
                crate::broker::units::account_slice_weight,
            )
        } else {
            BTreeSet::new()
        };
        let plain = self.raise.plain.wanted(
            eligible,
            &below,
            self.start.elapsed().as_millis() as u64,
            PLAIN_WINDOW_INTERVALS.saturating_mul(self.config.monitor.interval_ms),
        );
        let wanted =
            crate::system_mode::pick_raise(unprotected, plain, unprotected_weight, plain_weight);
        let ask = match wanted {
            Some(level) => (self.raise.level != Some(level)
                || due(self.raise.last_ask, RAISE_RENEWAL))
            .then_some(Some(level)),
            None => self.raise.level.is_some().then_some(None),
        };
        if let Some(asked) = ask {
            self.raise.last_ask = Some(now);
            let request = crate::broker::request::Request::Raise {
                on: asked.is_some(),
                level: asked
                    .or(self.raise.level)
                    .unwrap_or(RaiseLevel::Unprotected),
            };
            self.raise.pending = Some((
                asked,
                tokio::task::spawn_blocking(move || {
                    crate::system_mode::ask(
                        Path::new(crate::broker::SOCKET_PATH),
                        &request,
                        crate::system_mode::CLIENT_TIMEOUT,
                    )
                }),
            ));
        }
        Ok(())
    }

    /// Each running task's view of RAM, kept for judging an OOM kill after it (FR-076).
    fn note_ram_views(
        &mut self,
        snapshot: &crate::model::Snapshot,
        allocations: &[crate::model::Allocation],
        decision: &crate::model::Decision,
    ) {
        let own = decision
            .resources
            .get(&crate::contention::ResourceKey::Ram)
            .and_then(|status| status.own)
            .map(|(lower, _)| lower);
        let status = decision.resources.get(&crate::contention::ResourceKey::Ram);
        let breached = status.is_some_and(|status| {
            status
                .reasons
                .iter()
                .any(|reason| reason.code == "floor_breach")
        });
        // Own RAM when the current floor breach began, for FR-076's rule in the modes that
        // keep own memory at a breach.
        self.ram_breach_start = match (breached, own) {
            (true, Some(own)) => Some(self.ram_breach_start.unwrap_or(own)),
            (true, None) => self.ram_breach_start,
            (false, _) => None,
        };
        let breach_start = self.ram_breach_start;
        let tolerance_mib = self
            .config
            .contention
            .thresholds(crate::contention::ResourceKind::Ram)
            .noise_tolerance_mib;
        let view = own
            .zip(decision.ram_fair_share_mib)
            .map(|(own_mib, fair_share_mib)| oom::RamView {
                keeps_memory: Some(oom::Breach {
                    growth_mib: breach_start.map(|start| own_mib.saturating_sub(start)),
                    tolerance_mib,
                }),
                own_mib,
                fair_share_mib,
                above: snapshot
                    .principals
                    .iter()
                    .flatten()
                    .filter(|p| !p.is_owner && p.ram_mib > fair_share_mib)
                    .map(|p| (p.uid, p.ram_mib))
                    .collect(),
            });
        // Each task is judged by its own RAM mode (FR-030).
        for (id, slot) in self.slots.iter_mut() {
            if slot.exited {
                continue;
            }
            let Some(allocation) = allocations
                .iter()
                .find(|a| &a.id == id && a.observed.is_some())
            else {
                continue;
            };
            let mut slot_view = view.clone();
            if let Some(slot_view) = slot_view.as_mut()
                && !oom::keeps_memory(&self.config, &allocation.modes)
            {
                slot_view.keeps_memory = None;
            }
            slot.ram_view = slot_view;
        }
    }

    /// Supervisors run no collector; send the GPU part of this observation to
    /// those that can launch GPU work so their launch rechecks stay current.
    fn share_observation(&mut self, snapshot: &crate::model::Snapshot) {
        let mut shared = snapshot.clone();
        shared.capabilities.clear();
        shared.kernel = None;
        let message = Control::Observation {
            snapshot: Box::new(shared),
        };
        for slot in self.slots.values_mut().filter(|slot| {
            !slot.exited
                && (!slot.assignment.request.resources.gpu_memory_mib.is_empty()
                    || slot.assignment.request.managed_child_limit > 0)
        }) {
            // A closed pipe leaves that supervisor's observation stale, which fails its recheck closed.
            let _ = send(slot, &message);
        }
    }

    /// Actuation stage: the operator envelope check and drain delivery.
    fn actuate(
        &mut self,
        decision: &mut crate::model::Decision,
        allocations: &[crate::model::Allocation],
    ) -> Result<()> {
        let agent = self.agent;
        block_admission_beyond_envelope(
            decision,
            allocations,
            &envelope_for_check(
                &agent.capacity,
                self.config
                    .contention
                    .mode(crate::contention::ResourceKind::Cpu),
            ),
        )?;
        let draining_stop = self.stopping.is_some() && !self.leave_supervisors;
        self.drain_quota = stop_drain_quota(self.store_write);
        dispatch_drains(
            &mut self.slots,
            &decision.would_drain,
            &decision.actions,
            draining_stop,
            &mut self.drain_quota,
        );
        // Runtime steps go to the supervisors, which apply them to their own
        // family only; a resource whose step ended returns to none.
        let mut wanted: BTreeMap<
            &str,
            BTreeMap<crate::contention::ResourceKey, crate::contention::StepRequest>,
        > = BTreeMap::new();
        for action in decision
            .actions
            .iter()
            .filter(|a| a.step < crate::contention::YieldStep::Drain)
        {
            wanted
                .entry(action.allocation_id.as_str())
                .or_default()
                .insert(
                    action.resource.clone(),
                    crate::contention::StepRequest {
                        step: action.step,
                        // A GPU compute cap goes to its supervisor as the duty to apply.
                        target: action.duty.or(action.target),
                        cause: action.cause,
                        deadline_ms: action.deadline_ms,
                    },
                );
        }
        for (id, slot) in self.slots.iter_mut() {
            if slot.exited || slot.sequence == 0 || slot.drain_sent_at.is_some() {
                continue;
            }
            let steps = wanted.remove(id.as_str()).unwrap_or_default();
            if steps == slot.sent_steps {
                continue;
            }
            let mut resources = steps.clone();
            for (key, sent) in &slot.sent_steps {
                resources
                    .entry(key.clone())
                    .or_insert(crate::contention::StepRequest {
                        step: crate::contention::YieldStep::None,
                        target: None,
                        cause: sent.cause,
                        deadline_ms: None,
                    });
            }
            slot.adjust_sequence += 1;
            let message = Control::Adjust {
                sequence: slot.adjust_sequence,
                resources,
            };
            if send(slot, &message).is_ok() {
                slot.sent_steps = steps;
            }
        }
        // The allowance goes to each supervisor when the published value changes.
        for (id, slot) in self.slots.iter_mut() {
            if slot.exited || slot.sequence == 0 || slot.drain_sent_at.is_some() {
                continue;
            }
            let Some(allowance) = decision.allowances.get(id.as_str()) else {
                continue;
            };
            if slot.sent_allowance.as_ref() == Some(allowance) {
                continue;
            }
            let message = Control::Allowance {
                allowance: allowance.clone(),
            };
            if send(slot, &message).is_ok() {
                slot.sent_allowance = Some(allowance.clone());
            }
        }
        // OOM order by fault: a task's mark goes to its supervisor when it changes (FR-023).
        // In a System mode unit the broker writes every score instead (005 T049).
        let marks_here = !crate::system_mode::in_unit();
        let own_ram = decision
            .resources
            .get(&crate::contention::ResourceKey::Ram)
            .and_then(|status| status.own)
            .map(|(lower, _)| lower);
        for (id, slot) in self.slots.iter_mut() {
            if !marks_here || slot.exited || slot.sequence == 0 {
                continue;
            }
            let preferred = decision.oom_preferred.contains(id.as_str());
            if slot.sent_oom == Some(preferred) {
                continue;
            }
            let cause = match (preferred, self.config.ram.prefer_own_oom_victim) {
                (true, true) => "prefer_own_oom_victim",
                (true, false) => "own_memory_above_fair_share",
                (false, _) => "own_memory_within_fair_share",
            };
            if send(slot, &Control::Oom { preferred }).is_ok() {
                slot.sent_oom = Some(preferred);
                slot.oom_context = Some(serde_json::json!({
                    "cause": cause,
                    "own_ram_mib": own_ram,
                    "ram_fair_share_mib": decision.ram_fair_share_mib,
                }));
            }
        }
        // A save-progress request goes once, as the policy lists it once per episode (FR-075).
        for id in &decision.save_progress {
            let Some(slot) = self.slots.get_mut(id.as_str()) else {
                continue;
            };
            if slot.exited || slot.sequence == 0 || slot.drain_sent_at.is_some() {
                continue;
            }
            if send(slot, &Control::SaveProgress).is_ok() {
                emit(&serde_json::json!({
                    "event": "save_progress",
                    "task_id": slot.assignment.request.task_id,
                    "assignment_id": slot.assignment.request.assignment_id,
                }))?;
            }
        }
        Ok(())
    }

    /// What observation cannot show the policy: who can act, progress at risk
    /// and the steps each backend or supervisor cannot apply.
    fn allocation_facts(
        &self,
        records: &[ExecutionRecord],
        allocations: &[crate::model::Allocation],
    ) -> BTreeMap<String, crate::model::AllocationFacts> {
        use crate::contention::{ResourceKey, YieldStep};
        let mut facts = allocations
            .iter()
            .map(|allocation| {
                let mut facts = crate::model::AllocationFacts::default();
                match self.slots.get(&allocation.id) {
                    Some(slot) => facts = slot.facts(),
                    None => facts.uncontrollable = true,
                }
                let backend = records
                    .iter()
                    .find(|r| r.assignment_id == allocation.id)
                    .map(|r| r.backend.as_str());
                // A rootless backend has no runtime share control (research R4).
                if backend == Some("rootless") {
                    facts
                        .unavailable
                        .entry(ResourceKey::Cpu)
                        .or_default()
                        .insert(YieldStep::LowerShare);
                }
                facts.ram_cap = ram_cap_available(&self.config, backend);
                (allocation.id.clone(), facts)
            })
            .collect();
        withhold_authorized_pending(&mut facts, allocations, |id| {
            self.slots.get(id).is_some_and(|slot| slot.sequence > 0)
        });
        facts
    }

    /// Heartbeat and admission: report, apply coordinator drains, acknowledge
    /// refusals and start newly offered assignments.
    async fn heartbeat(
        &mut self,
        snapshot: &crate::model::Snapshot,
        allocations: &[crate::model::Allocation],
        decision: &crate::model::Decision,
    ) -> Result<()> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        let agent = self.agent;
        let executable = self.executable;
        // A stopping agent keeps the heartbeat interval too (FR-080).
        let room = (
            decision.admission_headroom.cpu_millicores,
            decision.cpu_beside_plain,
        );
        if room_opened(self.last_room.1, room.1, self.last_room.0, room.0) {
            self.heartbeat_prompt = true;
        }
        if placement_window_opens(self.last_room.1, room.1, self.last_room.0) {
            self.placement_until = Some(Instant::now() + PLACEMENT_WINDOW);
        }
        if !room.1
            || self
                .placement_until
                .is_some_and(|until| Instant::now() > until)
        {
            self.placement_until = None;
            self.placed.clear();
        }
        self.last_room = room;
        let open = decision.expansion_allowed || decision.cpu_ram_expansion_allowed;
        if admission_reopened(self.last_open, open) {
            self.heartbeat_prompt = true;
        }
        self.last_open = open;
        // Work queued at the coordinator while the node had room: take it now.
        let ordering = std::sync::atomic::Ordering::SeqCst;
        if self.work.arrived.swap(false, ordering) {
            self.heartbeat_prompt = true;
        }
        let active = active_worker_count(
            self.slots.values().map(|s| (s.reported, s.exited)),
            self.preparations.len(),
        );
        self.work.wanted.store(
            self.stopping.is_none()
                && active < agent.max_workers
                && decision.admission_headroom.cpu_millicores > 0,
            ordering,
        );
        let prompt = self.heartbeat_prompt && self.stopping.is_none();
        if !heartbeat_due(
            self.last_heartbeat.elapsed(),
            Duration::from_millis(self.config.lifecycle.heartbeat_interval_ms),
            prompt,
        ) {
            return Ok(());
        }
        let interval = Duration::from_millis(config.lifecycle.heartbeat_interval_ms);
        let _ = reconcile_agent_owned(
            config,
            self.slots
                .iter()
                .filter(|(_, slot)| !slot.exited)
                .map(|(id, _)| id),
            self.preparations.keys(),
            self.namespace_guard.clone(),
        )?;
        let boot_id = supervision::process_identity(std::process::id(), "agent", 0)?.boot_id;
        let reconciled_records = self.store.heartbeat_executions()?;
        let mut reports: Vec<AllocationReport> = reconciled_records
            .iter()
            .map(|r| AllocationReport {
                assignment_id: r.assignment_id.clone(),
                generation: r.generation,
                phase: phase(&r.phase),
                observed: allocations
                    .iter()
                    .find(|a| a.id == r.assignment_id)
                    .and_then(|a| a.observed.clone()),
                detail: r.detail.clone(),
                // Stripped again unless the coordinator negotiated contention/1.
                yield_cause: self
                    .slots
                    .get(&r.assignment_id)
                    .and_then(|slot| slot.drain_cause),
                hint_ready: self.slots.get(&r.assignment_id).map(|slot| slot.hint_ready),
                observes_drain: self
                    .slots
                    .get(&r.assignment_id)
                    .map(|slot| slot.observes_drain),
            })
            .collect();
        reports.extend(
            self.refusals
                .values()
                .filter(|refusal| {
                    !reconciled_records
                        .iter()
                        .any(|record| record.assignment_id == refusal.assignment_id)
                })
                .map(|refusal| AllocationReport {
                    assignment_id: refusal.assignment_id.clone(),
                    generation: refusal.generation,
                    phase: RemotePhase::Released,
                    observed: None,
                    detail: refusal.detail.clone(),
                    yield_cause: None,
                    hint_ready: None,
                    observes_drain: None,
                }),
        );
        let available_controls = advertised_controls(config, agent.cpu_affinity.is_some());
        let active_workers = active_worker_count(
            self.slots.values().map(|s| (s.reported, s.exited)),
            self.preparations.len(),
        );
        // Every drain sent since the last heartbeat backs off once, whether local
        // policy or the coordinator asked for it (audit M8).
        let draining_workers = self
            .slots
            .values()
            .filter(|s| s.drain_sent_at.is_some() && !s.reported)
            .count();
        let fresh_drains = new_drains(
            self.slots.iter().map(|(id, s)| (id, s.drain_sent_at)),
            &mut self.counted_drains,
        );
        self.counted_drains.retain(|id| self.slots.contains_key(id));
        if fresh_drains > 0 {
            self.admitted_parallelism = self
                .admitted_parallelism
                .min(active_workers.saturating_sub(draining_workers));
            self.last_growth = Instant::now();
        }
        // Parallelism grows at the CPU/RAM scale-up cooldown, never the GPU one
        // (audit M1); GPU admission keeps its own cooldown in the policy.
        let grow_after_ms = [
            (
                crate::contention::ResourceKind::Cpu,
                crate::contention::ResourceKey::Cpu,
            ),
            (
                crate::contention::ResourceKind::Ram,
                crate::contention::ResourceKey::Ram,
            ),
        ]
        .into_iter()
        .map(|(kind, key)| {
            let mode = decision
                .resources
                .get(&key)
                .and_then(|s| s.effective_mode)
                .unwrap_or_else(|| config.contention.mode(kind));
            config
                .contention
                .thresholds(kind)
                .cooldown_ms(mode, config.monitor.interval_ms)
        })
        .max()
        .unwrap_or(0);
        let may_grow = pacing_may_grow(
            self.last_growth.elapsed() >= Duration::from_millis(grow_after_ms),
            decision.cpu_plain_admission,
        );
        let admission_safe = decision.expansion_allowed || decision.cpu_ram_expansion_allowed;
        let fill = decision
            .resources
            .get(&crate::contention::ResourceKey::Cpu)
            .and_then(|s| s.effective_mode)
            >= Some(crate::contention::ContentionMode::Performance);
        // Launches still preparing are offers the coordinator has not seen start, and it takes
        // those off the reported slots itself; counting them here too held a task back until the
        // next interval's heartbeat (006 SC-004).
        let running_workers =
            active_worker_count(self.slots.values().map(|s| (s.reported, s.exited)), 0);
        let launch_slots = if admission_safe && self.stopping.is_none() && !self.spool_full {
            let paced = launch_slots(LaunchPacing {
                max_workers: agent.max_workers,
                active: running_workers,
                admitted: self.admitted_parallelism,
                may_grow,
                fill,
            });
            // Launches whose descriptors would not fit with headroom are refused (FR-077).
            let room = descriptor_room(self.preparations.len() as u64) as usize;
            if (paced > room) != self.descriptor_limited {
                self.descriptor_limited = paced > room;
                if self.descriptor_limited {
                    emit(&serde_json::json!({
                        "event": "launch_refused",
                        "code": "descriptor_limit",
                        "launch_slots": room,
                        "detail": "launches whose descriptors do not fit under the agent's limit with 64 kept free are refused",
                    }))?;
                }
            }
            paced.min(room) as u32
        } else {
            0
        };
        let mut report = NodeReport {
            node_id: config.node_id.clone(),
            launch_slots,
            boot_id,
            observed_at_unix_ms: snapshot.observed_at_unix_ms,
            managed_budget: schedulable_budget(decision),
            // No mode fully yields GPU work any more, so Guaranteed GPU work fits.
            gpu_guaranteed_allowed: true,
            expansion_allowed: admission_safe && self.stopping.is_none() && !self.spool_full,
            gpu_expansion_allowed: decision.expansion_allowed
                && self.stopping.is_none()
                && !self.spool_full,
            available_controls,
            allocations: reports,
            features: Vec::new(),
            contention: None,
            // The age of this iteration's sample on this host's monotonic clock (FR-079).
            sample_age_ms: self
                .negotiated
                .report_age
                .then(|| self.sampled_at.elapsed().as_millis().min(u64::MAX as u128) as u64),
        };
        self.negotiated.apply(&mut report, || {
            node_contention_report(config, decision, agent.max_workers)
        });
        // Report preparation can cross a scheduled slot. Advance at actual
        // enqueue so the next due time agrees with recorded lateness.
        let due = if prompt && self.last_heartbeat.elapsed() < interval {
            // Brought forward: the regular cadence restarts from here.
            self.last_heartbeat = Instant::now();
            self.last_heartbeat
        } else {
            next_control_due(&mut self.last_heartbeat, interval)
        };
        self.heartbeat_prompt = false;
        // Qualification runs trace what each heartbeat offered the coordinator (SC-004).
        let trace = (std::env::var_os("CEDEGRID_RPC_EVIDENCE").as_deref()
            == Some(std::ffi::OsStr::new("1")))
        .then(|| {
            serde_json::json!({
                "event": "heartbeat_trace",
                "observed_at_unix_ms": report.observed_at_unix_ms,
                "prompt": prompt,
                "launch_slots": report.launch_slots,
                "running": running_workers,
                "preparations": self.preparations.len(),
                "admitted": self.admitted_parallelism,
                "may_grow": may_grow,
                "cpu_headroom": decision.admission_headroom.cpu_millicores,
                "released": report.allocations.iter().filter(|a| a.phase == RemotePhase::Released).count(),
                "allocations": report.allocations.len(),
            })
        });
        crate::supervision::launch_trace("heartbeat_sent", "-");
        match bounded(
            self.rpc_budget,
            self.client
                .request_control(&Request::Heartbeat { report }, due, interval),
        )
        .await
        {
            Ok(Response::Heartbeat { mut reply }) => {
                crate::supervision::launch_trace("heartbeat_answered", "-");
                // An ID becomes a file name below and in every later stage: checked once, here.
                if let Some((count, first)) = drop_unsafe_ids(&mut reply) {
                    emit(&serde_json::json!({
                        "event": "offer_refused",
                        "code": "unsafe_assignment_id",
                        "count": count,
                        "assignment_id": first,
                        "detail": "the coordinator sent an assignment ID that is not one safe file name; it was dropped",
                    }))?;
                }
                if let Some(mut trace) = trace {
                    trace["offers"] = reply.assignments.len().into();
                    emit(&trace)?;
                }
                self.negotiated.learn(&reply);
                self.work.enabled.store(
                    self.negotiated.await_work,
                    std::sync::atomic::Ordering::SeqCst,
                );
                for slot in self.slots.values_mut() {
                    slot.assignment.coordinator_epoch = reply.coordinator_epoch;
                }
                let remote_drains: BTreeSet<_> = reply.drain.iter().cloned().collect();
                for id in &reply.drain {
                    if let Some((_, _, revoked)) = self.preparations.get_mut(id) {
                        *revoked = true;
                    }
                }
                apply_coordinator_drains(&mut self.slots, &reply.drain, &mut self.drain_quota);
                let mut acknowledged = vec![];
                // Refusal reports share half the monitor interval, like lease requests; the
                // rest are reported at the next heartbeat (research R19).
                let reports_started = Instant::now();
                let budget = Duration::from_millis(config.monitor.interval_ms / 2);
                let floor = failure_floor(Duration::from_millis(config.monitor.interval_ms));
                for (reported, (id, refusal)) in self.refusals.iter().enumerate() {
                    if !failure_turn(
                        reported,
                        reports_started.elapsed(),
                        budget,
                        reported,
                        floor,
                        self.client
                            .lanes
                            .control
                            .behind_at(tokio::time::Instant::now()),
                    ) {
                        break;
                    }
                    let Ok(outcome) = ExecutionOutcome::read(
                        &config
                            .state_dir
                            .join("attempts")
                            .join(id)
                            .join("execution-outcome.json"),
                    ) else {
                        continue;
                    };
                    let yielded = outcome.is_some_and(|o| o.yielded);
                    if matches!(
                        bounded(
                            self.rpc_budget,
                            self.client.request(&Request::Fail {
                                assignment_id: id.clone(),
                                generation: refusal.generation,
                                detail: refusal.detail.clone(),
                                // The coordinator classifies by its recorded cause;
                                // the node adds only its journal-backed outcome.
                                failure_kind: if yielded {
                                    FailureKind::Yielded
                                } else {
                                    FailureKind::ExecutionFailure
                                },
                                yield_cause: None,
                            })
                        )
                        .await,
                        Ok(Response::Ok)
                    ) {
                        let receipt = config
                            .state_dir
                            .join("failure-receipts")
                            .join(format!("{id}.json"));
                        // A receipt that cannot be written leaves the refusal queued: the
                        // failure is sent again, which changes nothing at the coordinator.
                        match write_json_once(
                            &receipt,
                            &serde_json::json!({"assignment_id":id,"generation":refusal.generation,"accepted_failure":true}),
                        ) {
                            Ok(()) => acknowledged.push(id.clone()),
                            Err(error) => emit(&serde_json::json!({
                                "event": "failure_receipt_unwritten",
                                "assignment_id": id,
                                "detail": format!("{error:#}"),
                            }))?,
                        }
                    }
                }
                for id in acknowledged {
                    self.refusals.remove(&id);
                    drop_refusal_record(&config.state_dir, &id)?;
                }
                // A reply that placed work may leave more queued: ask again soon.
                self.heartbeat_prompt |= !reply.assignments.is_empty();
                for assignment in reply.assignments {
                    let id = assignment.request.assignment_id.clone();
                    let journaled = self.store.execution_record(&id)?.is_some();
                    if remote_drains.contains(&id)
                        && !self.slots.contains_key(&id)
                        && !self.preparations.contains_key(&id)
                        && !journaled
                    {
                        ensure!(
                            !config.storage_profile.is_replayable(),
                            "revoked replayable offer without local identity requires authoritative recovery; absence is not release proof"
                        );
                        keep_refusal(
                            &config.state_dir,
                            &mut self.refusals,
                            Refusal::new(
                                &id,
                                assignment.generation,
                                "coordinator revoked never-launched offer; no local execution journal row",
                            ),
                        )?;
                        continue;
                    }
                    if self.slots.contains_key(&id)
                        || self.preparations.contains_key(&id)
                        || self.refusals.contains_key(&id)
                        || journaled
                    {
                        continue;
                    }
                    let active = active_worker_count(
                        self.slots.values().map(|s| (s.reported, s.exited)),
                        self.preparations.len(),
                    );
                    if active >= agent.max_workers || self.stopping.is_some() {
                        continue;
                    }
                    // In a System mode unit the administrator policy limits modes and tasks; an
                    // offer beyond it is refused once and left to the coordinator (005 FR-010).
                    if crate::system_mode::in_unit()
                        && let Some((code, detail)) =
                            crate::system_mode::launch_refusal(config, &assignment.request, active)
                    {
                        if self.policy_refused.insert(id.clone()) {
                            emit(&serde_json::json!({
                                "event": "launch_refused",
                                "code": code,
                                "assignment_id": id,
                                "detail": detail,
                            }))?;
                        }
                        continue;
                    }
                    // An unprotected grant starts only under the host's allowance and, in a
                    // unit, the administrator key (006 FR-015). A later attempt of a run that
                    // started unprotected here keeps the allowance it began under.
                    let grant = assignment
                        .request
                        .contention
                        .as_ref()
                        .and_then(|contention| contention.unprotected);
                    let allowance = grant.map(|grant| {
                        crate::state::allowance_for_run(
                            &config.state_dir,
                            &assignment.request.task_id,
                            grant.requested_unix_ms,
                        )
                    });
                    if let Some((code, detail)) = crate::system_mode::grant_refusal(
                        assignment.request.contention.as_ref(),
                        || {
                            allowance
                                .clone()
                                .unwrap_or(crate::state::Allowance::Off { reason: None })
                        },
                        || {
                            crate::system_mode::in_unit()
                                .then(|| {
                                    crate::system_mode::unprotected_refusal_with(
                                        crate::broker::admin_policy::load(),
                                    )
                                })
                                .flatten()
                        },
                    ) {
                        if self.policy_refused.insert(id.clone()) {
                            emit(&serde_json::json!({
                                "event": "launch_refused",
                                "code": code,
                                "assignment_id": id,
                                "detail": detail,
                            }))?;
                        }
                        continue;
                    }
                    // Admit-immediately needs its own confirmation, as the coordinator requires
                    // at submission (006 FR-012).
                    if assignment
                        .request
                        .contention
                        .as_ref()
                        .and_then(|contention| contention.admit_immediately)
                        .is_some_and(|grant| !grant.confirmed)
                    {
                        if self.policy_refused.insert(id.clone()) {
                            emit(&serde_json::json!({
                                "event": "launch_refused",
                                "code": "admit_immediately_refused",
                                "assignment_id": id,
                                "detail": "ERR_CEDEGRID_ADMIT_CONFIRMATION: confirm_admit_immediately is missing",
                            }))?;
                        }
                        continue;
                    }
                    // A launch whose descriptors do not fit with headroom is refused and the
                    // offer left to the coordinator (FR-077).
                    if descriptor_room(self.preparations.len() as u64) == 0 {
                        if self.descriptor_refused.insert(id.clone()) {
                            emit(&serde_json::json!({
                                "event": "launch_refused",
                                "code": "descriptor_limit",
                                "assignment_id": id,
                                "detail": "the launch's descriptors do not fit under the agent's limit with 64 kept free",
                            }))?;
                        }
                        continue;
                    }
                    if let (Some(_), Some(crate::state::Allowance::On { .. })) = (grant, &allowance)
                    {
                        // The grant is recorded once the launch is authorized.
                        emit(&serde_json::json!({
                            "event": "unprotected",
                            "assignment_id": id,
                            "detail": "warning: this run is UNPROTECTED: other users' compute may slow down until it ends",
                        }))?;
                    } else if assignment
                        .request
                        .contention
                        .as_ref()
                        .is_some_and(|contention| contention.admit_immediately.is_some())
                    {
                        emit(&serde_json::json!({
                            "event": "admit_immediately",
                            "assignment_id": id,
                            "detail": "caution: this run starts beside CedeGrid users that arrived first and yield",
                        }))?;
                    }
                    // The run's arrival goes on the supervisor's marker and into the journal, so
                    // other accounts' agents and this one read the same order (006 FR-005). An
                    // unrecorded arrival leaves own work later than any first-comer: the safe side.
                    let now = super::reconcile::now_unix_ms();
                    let devices = assignment
                        .request
                        .resources
                        .gpu_memory_mib
                        .keys()
                        .cloned()
                        .collect();
                    let arrival = match self.store.launch_arrival(&devices, now).and_then(
                        |arrival| self.store.record_arrival(&id, arrival).map(|()| arrival),
                    ) {
                        Ok(arrival) => arrival,
                        Err(error) => {
                            emit(&serde_json::json!({
                                "event": "arrival_unrecorded",
                                "assignment_id": id,
                                "detail": format!("own work counts as arriving later: {error:#}"),
                            }))?;
                            now
                        }
                    };
                    let task_config = config.clone();
                    let task_agent = agent.clone();
                    let task_assignment = assignment.clone();
                    // Admit immediately needs no allowance; unprotected, which implies it, has
                    // passed the allowance check above (006 FR-012, FR-015).
                    let admits = assignment.request.contention.as_ref().is_some_and(|c| {
                        c.admit_immediately.is_some()
                            || (c.unprotected.is_some()
                                && matches!(allowance, Some(crate::state::Allowance::On { .. })))
                    });
                    let task_capacity = launch_capacity(
                        schedulable_budget(decision),
                        decision.admit_immediately_budget.as_ref(),
                        admits,
                    );
                    crate::supervision::launch_trace("received", &id);
                    let placement = self.placement(&assignment, decision);
                    if let Some(cpu) = placement {
                        self.placed.insert(id.clone(), cpu);
                    }
                    let task_snapshot = snapshot.clone();
                    let task_executable = executable.to_path_buf();
                    let task_client = self.client.clone();
                    // A launch blocks on synced writes and the spawn; on the blocking pool it
                    // cannot hold up this current-thread loop, and the gate bounds how many
                    // write at once (research R19).
                    let runtime = tokio::runtime::Handle::current();
                    let gate = self.launch_gate.clone();
                    let wakes = self.wakes.clone();
                    let launched = std::sync::Arc::clone(&wakes.prepared);
                    let handle = tokio::task::spawn_blocking(move || {
                        let prepared = runtime.block_on(async move {
                            let _permit = gate.acquire().await?;
                            crate::supervision::launch_trace(
                                "permit",
                                &task_assignment.request.assignment_id,
                            );
                            validate_gpu_launch_contract(
                                &task_config,
                                &task_snapshot,
                                &task_assignment.request.resources,
                                task_assignment.request.class,
                            )?;
                            start_assignment(
                                &task_config,
                                &task_agent,
                                task_assignment,
                                &task_capacity,
                                &task_executable,
                                &task_client,
                                arrival,
                                wakes,
                                placement,
                            )
                            .await
                        });
                        launched.notify_one();
                        prepared
                    });
                    self.preparations.insert(id, (assignment, handle, false));
                    if active >= self.admitted_parallelism {
                        self.admitted_parallelism = active + 1;
                        self.last_growth = Instant::now();
                    }
                }
            }
            result => {
                self.negotiated.forget();
                self.work
                    .enabled
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                emit(
                    &serde_json::json!({"event":"coordinator_disconnected","detail":format!("{result:?}")}),
                )?;
            }
        }
        Ok(())
    }

    /// Try missed re-adoptions that are due again (FR-080).
    fn readopt_supervisors(&mut self) -> Result<()> {
        #[cfg(unix)]
        for (record, next, backoff) in std::mem::take(&mut self.readopt) {
            let id = record.assignment_id.clone();
            if self.slots.contains_key(&id) {
                continue;
            }
            if Instant::now() < next {
                self.readopt.push((record, next, backoff));
                continue;
            }
            match super::reconcile::reattach_again(self.config.as_ref(), &record) {
                Ok(Some(slot)) => {
                    self.slots.insert(id, slot);
                }
                Ok(None) => {
                    let backoff = (backoff * 2).min(READOPT_MAX);
                    self.readopt
                        .push((record, Instant::now() + backoff, backoff));
                }
                Err(error) => emit(
                    &serde_json::json!({"event":"supervisor_not_reattached","assignment_id":id,"detail":format!("{error:#}")}),
                )?,
            }
        }
        Ok(())
    }

    /// Reload the configuration file on SIGHUP: a change to `[contention]` applies from the
    /// next iteration; any other change is refused and the running settings stay (FR-080).
    fn reload_config(&mut self) -> Result<()> {
        let Some(path) = self.config_path.clone() else {
            return emit(
                &serde_json::json!({"event":"config_reload_refused","detail":"the agent runs without a configuration file"}),
            );
        };
        let next = crate::config::load_for_run(&path)
            .and_then(|(next, _)| crate::config::reloadable(&self.config, &next));
        match next {
            Ok(Ok(applied)) => {
                self.config = std::sync::Arc::new(applied);
                emit(
                    &serde_json::json!({"event":"config_reloaded","detail":"contention settings apply from the next iteration"}),
                )
            }
            Ok(Err(keys)) => emit(
                &serde_json::json!({"event":"config_reload_refused","keys":keys,"detail":"these settings need a restart; the running ones stay"}),
            ),
            Err(error) => emit(
                &serde_json::json!({"event":"config_reload_refused","detail":format!("{error:#}")}),
            ),
        }
    }

    /// Whether the stop sequence finished or its release deadline elapsed.
    fn stop_due(&mut self, records: &[ExecutionRecord]) -> Result<bool> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        let agent = self.agent;
        if agent.max_runtime_seconds > 0
            && self.start.elapsed() >= Duration::from_secs(agent.max_runtime_seconds)
            && self.stopping.is_none()
        {
            self.stopping = Some(Instant::now());
        }
        if let Some(stop) = self.stopping {
            if records.iter().all(|r| r.phase == ExecutionPhase::Released)
                && self.publications.is_empty()
                && self.preparations.is_empty()
                && self.slots.is_empty()
            {
                return Ok(true);
            }
            // A signal stop ends once finished runs are reported and only live supervisors,
            // left to the next agent, remain (FR-080).
            if self.leave_supervisors
                && self.publications.is_empty()
                && self.preparations.is_empty()
                && self.slots.values().all(|slot| !slot.exited)
            {
                return Ok(true);
            }
            let limit = config.lifecycle.drain_timeout_ms
                + config.lifecycle.term_grace_ms
                + config.execution.release_confirm_timeout_ms
                + config.execution.prepare_timeout_ms;
            // A spread stop counts its deadline from the last drain it sent.
            let last_drain = self
                .slots
                .values()
                .filter_map(|slot| slot.drain_sent_at)
                .fold(stop, Instant::max);
            if last_drain.elapsed() >= Duration::from_millis(limit) {
                let unreleased = records
                    .iter()
                    .filter(|r| r.phase != ExecutionPhase::Released)
                    .count();
                let live = self.slots.values().filter(|slot| !slot.exited).count();
                let unanswered = self
                    .slots
                    .values()
                    .filter(|slot| slot.exited && !slot.reported)
                    .count();
                let detail = stop_uncertain_detail(
                    unreleased,
                    live,
                    unanswered,
                    self.publications.len() + self.preparations.len(),
                );
                emit(&serde_json::json!({"event":"stop_uncertain","detail":detail}))?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn shutdown(mut self) -> Result<()> {
        let config = std::sync::Arc::clone(&self.config);
        let config = &*config;
        for (id, (assignment, handle, _)) in std::mem::take(&mut self.preparations) {
            handle.abort();
            match handle.await {
                Ok(Ok(mut slot)) => {
                    drain(&mut slot, None);
                    self.slots.insert(id, slot);
                }
                Ok(Err(_)) | Err(_) => {
                    // No await exists after supervisor spawn, so cancellation either
                    // returns the owned slot or proves the future stopped before spawn.
                    keep_refusal(
                        &config.state_dir,
                        &mut self.refusals,
                        Refusal::new(
                            &id,
                            assignment.generation,
                            "agent stopped during pre-execution checkpoint preparation",
                        ),
                    )?;
                }
            }
        }
        // Closing pipes is agent failure for any remaining opportunistic supervisor.
        // We deliberately never signal an uncertain supervisor/workload by PID. A signal
        // stop leaves supervisors to the next agent (FR-080); other stops drain.
        for slot in self.slots.values_mut() {
            if !self.leave_supervisors {
                drain(slot, None);
            }
            let _ = slot.child.exited()?;
        }
        let retained: Vec<_>=self.slots.iter().map(|(id,slot)|serde_json::json!({"assignment_id":id,"exited":slot.exited,"reported":slot.reported,"publishing":self.publishing.iter().filter(|(publishing_id,_)|publishing_id==id).collect::<Vec<_>>(),"result_receipt":slot.output_dir.join("result.receipt.json").is_file(),"failure_receipt":slot.output_dir.join("failure.receipt.json").is_file()})).collect();
        let status = serde_json::json!({"event":"agent_stopped","node_id":config.node_id,"elapsed_ms":self.start.elapsed().as_millis(),"retained_slots":self.slots.len(),"retained_slot_details":retained,"supervisors_left_running":self.leave_supervisors,"executions":self.store.heartbeat_executions()?});
        emit(&status)?;
        Ok(())
    }
}

/// Run a node service until shutdown or its configured finite envelope. Every
/// managed workload has a separate supervisor; disconnects do not stop its clock.
/// How often the agent reports its loop's own CPU by stage.
const LOOP_COST_PERIOD: Duration = Duration::from_secs(60);

pub async fn run(
    config: &Config,
    config_path: Option<&Path>,
    agent: &AgentConfig,
    executable: &Path,
    local: Option<std::sync::Arc<super::local::LocalCoordinator>>,
) -> Result<()> {
    ensure!(
        config.execution.enabled,
        "agent execution requires execution.enabled=true"
    );
    // Room for many tasks' descriptors; each task gets the starting limit back (FR-077).
    #[cfg(unix)]
    raise_descriptor_limit()?;
    ensure!(
        agent.max_workers > 0 && agent.max_workers <= 256,
        "invalid maximum worker count"
    );
    ensure!(
        agent.capacity.cpu_millicores > 0 && agent.capacity.ram_mib > 0,
        "explicit node CPU/RAM budget required"
    );
    ensure!(
        config.state_dir.is_absolute(),
        "state directory must be resolved before service startup"
    );
    ensure!(
        !config
            .state_dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir)),
        "parent traversal in state directory is refused"
    );
    let home =
        PathBuf::from(std::env::var_os("HOME").context("HOME unavailable")?).canonicalize()?;
    // State a local agent keeps on a mergerfs branch is checked against that branch's home.
    let home = super::local::runtime_state_home(&config.state_dir, &home);
    ensure!(
        config.state_dir.starts_with(&home),
        "agent-created state must be within runtime home"
    );
    let mut existing = config.state_dir.as_path();
    while !existing.exists() {
        existing = existing
            .parent()
            .context("state path has no existing ancestor")?;
    }
    ensure!(
        existing.canonicalize()?.starts_with(&home),
        "state ancestor resolves outside runtime home"
    );
    if let Some(cpus) = &agent.cpu_affinity {
        #[cfg(target_os = "linux")]
        ensure!(
            unsafe { libc::syscall(libc::SYS_gettid) } == i64::from(std::process::id()),
            "configured affinity requires agent main-thread service entrypoint"
        );
        supervision::apply_current_cpu_affinity(cpus)?;
    }
    ensure!(
        agent.max_transfer_bytes_per_second > 0,
        "transfer rate must be positive"
    );
    let replay = if config.storage_profile.is_replayable() {
        Some(start_replay_session(config, agent, &home).await?)
    } else {
        None
    };
    let namespace = Namespace::new(&config.state_dir)?;
    let _owner = if replay.is_none() {
        Some(namespace.owner(Duration::ZERO)?)
    } else {
        None
    };
    let namespace_guard = if let Some((_, guard, _)) = &replay {
        guard.clone()
    } else {
        namespace.acquire(None, Duration::from_secs(30))?
    };
    crate::backup::ensure_runnable_state(&config.state_dir)?;
    let store = StateStore::open_with_profile_guarded(
        &config.state_dir,
        config.storage_profile,
        namespace_guard.clone(),
    )?;
    if let Some((_, _, snapshot)) = &replay {
        emit(
            &serde_json::json!({"event":"replay_recovery_started", "session_id":snapshot.session_id,
            "coordinator_epoch":snapshot.coordinator_epoch, "retained_allocations":snapshot.allocations.len(),
            "storage_assurance":config.storage_profile.assurance(),
            "detail":"Authenticated recovery ready; uncertain allocations remain charged."}),
        )?;
    }
    let replay_journal = replay
        .as_ref()
        .map(|_| ReplayJournalGuard::capture(config))
        .transpose()?;
    ensure!(
        config.state_dir.canonicalize()?.starts_with(&home),
        "state path resolves outside runtime home"
    );
    for name in ["attempts", "tmp", "cache", "refusals", "failure-receipts"] {
        private_dir(&config.state_dir.join(name))?;
    }
    let lock = super::AgentLock::acquire(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(config.state_dir.join("agent.lock"))?,
        "another agent already owns this node state",
    )?;
    // Replay mode re-adopts too: re-adoption checks each supervisor's identity and token.
    #[cfg(unix)]
    let (attached, missed) = reattach_supervisors(config, &store)?;
    #[cfg(not(unix))]
    let (attached, missed): (Vec<ChildSlot>, Vec<ExecutionRecord>) = (Vec::new(), Vec::new());
    let attached_ids: BTreeSet<String> = attached
        .iter()
        .map(|slot| slot.assignment.request.assignment_id.clone())
        .collect();
    let _ = reconcile_guarded(config, &attached_ids, namespace_guard.clone(), false)?;
    let mut client = NodeClient::new(
        agent,
        &config.state_dir,
        config.storage_profile,
        namespace_guard.clone(),
        local,
    )?;
    // The control lane keeps at most one heartbeat interval owed.
    client.lanes.cap = Duration::from_millis(config.lifecycle.heartbeat_interval_ms)
        .max(Duration::from_millis(config.monitor.interval_ms));
    client.replay_session = replay
        .as_ref()
        .map(|(_, _, snapshot)| snapshot.session_id.clone());
    let client = std::sync::Arc::new(client);
    // A node with room waits for new work at the coordinator between heartbeats (006 SC-001).
    let work = std::sync::Arc::new(WorkWatch::default());
    let waiter = tokio::spawn(await_work(std::sync::Arc::clone(&work), {
        let client = std::sync::Arc::clone(&client);
        move |request| {
            let client = std::sync::Arc::clone(&client);
            async move { client.request(&request).await }
        }
    }));
    let mut collector = ManagedCollector::new(config)?;
    // A scope without GPUs drops every GPU reading, so none is taken (SC-014).
    collector
        .collector
        .read_gpus(!agent.capacity.gpu_memory_mib.is_empty());
    let policy = PolicyEngine::new();
    let refusals = load_refusals(&config.state_dir)?;
    let start = Instant::now();
    let observation_interval = Duration::from_millis(config.monitor.interval_ms);
    let mut next_observation = start;
    let mut stop_signal = Box::pin(shutdown_signal());
    // Installed before the loop: SIGHUP's default action would end the agent.
    let mut hangup = reload_signal_stream();
    let history = super::history::HistoryScope::new(&store, &config.state_dir)?;
    let mut state = AgentLoop {
        config: std::sync::Arc::new(config.clone()),
        config_path: config_path.map(Path::to_path_buf),
        agent,
        executable,
        store,
        pins: PinGate::default(),
        client,
        namespace_guard,
        collector,
        cedegrid_cpu: crate::telemetry::CedegridCpu::default(),
        cost: LoopCost::new(start, LOOP_COST_PERIOD),
        policy,
        last_policy: None,
        slots: BTreeMap::new(),
        ram_breach_start: None,
        refusals,
        publications: Vec::new(),
        publishing: BTreeSet::new(),
        preparations: BTreeMap::new(),
        start,
        last_heartbeat: start - Duration::from_millis(config.lifecycle.heartbeat_interval_ms),
        negotiated: NegotiatedFeatures::default(),
        oom_kills: std::collections::VecDeque::new(),
        stopping: None,
        idle_since: None,
        last_spool_check: Instant::now(),
        spool_full: false,
        spool_unknown: Stretch::default(),
        unusable_attempts: BTreeSet::new(),
        admitted_parallelism: 0,
        last_growth: start,
        counted_drains: BTreeSet::new(),
        descriptor_refused: BTreeSet::new(),
        policy_refused: BTreeSet::new(),
        raise: RaiseSteer::default(),
        sample_soon: false,
        heartbeat_prompt: false,
        last_room: (0, false),
        placement_until: None,
        placed: BTreeMap::new(),
        last_open: true,
        work: std::sync::Arc::clone(&work),
        wakes: super::launch::Wakes::default(),
        released: BTreeSet::new(),
        descriptor_limited: false,
        floor_warnings: BTreeSet::new(),
        host_checked: false,
        launch_gate: std::sync::Arc::new(tokio::sync::Semaphore::new(LAUNCH_CONCURRENCY)),
        history,
        // Prune on the first iteration, then every `OBSERVATIONS_PER_PRUNE`.
        observations_since_prune: OBSERVATIONS_PER_PRUNE - 1,
        sampled_at: start,
        acted_sample_at: start,
        withheld: Stretch::default(),
        rpc_budget: observation_interval.max(Duration::from_millis(250)),
        leave_supervisors: false,
        store_write: Duration::ZERO,
        drain_quota: 0,
        readopt: missed
            .into_iter()
            .map(|record| (record, Instant::now() + READOPT_FIRST, READOPT_FIRST))
            .collect(),
    };
    for slot in attached {
        state
            .slots
            .insert(slot.assignment.request.assignment_id.clone(), slot);
    }
    let (mut held_stretch, mut pin_stretch) = (Stretch::default(), Stretch::default());
    loop {
        // Anchor observations to their scheduled cadence. Processing and RPC
        // time consume this interval instead of extending it. After an overrun,
        // run once immediately and return to the original cadence.
        next_observation =
            next_periodic_wake(next_observation, observation_interval, Instant::now());
        let iteration: Result<bool> = async {
            crate::supervision::launch_trace("interval_start", "-");
            let mut mark = LoopCost::thread_ns();
            state.pins = PinGate::default();
            if let Some(guard) = &replay_journal {
                guard.verify(config)?;
            }
            state.collect_preparations().await?;
            state.collect_publications().await?;
            mark = state.cost.charge("collect", mark);
            state.readopt_supervisors()?;
            state.service_slots().await?;
            mark = state.cost.charge("slots", mark);
            let records = state.history.records(
                &state.store,
                state.slots.keys().chain(state.preparations.keys()),
            )?;
            collect_released_spool(
                config,
                &state.store,
                &state.history,
                &records,
                &state.publishing,
                &mut state.unusable_attempts,
            )?;
            // A release recorded after the last heartbeat brings the next one forward.
            let released: BTreeSet<String> = records
                .iter()
                .filter(|r| r.phase == ExecutionPhase::Released)
                .map(|r| r.assignment_id.clone())
                .collect();
            state.heartbeat_prompt |= released_since(&state.released, &released);
            state.released = released;
            state.retire_slots(&records)?;
            state.recover_outbox(&records)?;
            state.history.settle(&config.state_dir);
            state.cost.charge("records", mark);
            // Observation charges its own stages.
            state.find_levers();
            state.force_stops();
            let (snapshot, allocations, mut decision) = state.observe(&records).await?;
            crate::supervision::launch_trace("decided", "-");
            state.steer_nice(&snapshot)?;
            state.steer_cores(&decision);
            state.steer_raise(&snapshot, &allocations).await?;
            mark = LoopCost::thread_ns();
            state.share_observation(&snapshot);
            state.actuate(&mut decision, &allocations)?;
            state.watch_bottlenecks(&decision);
            if let Transport::Local(local) = &state.client.transport {
                local.record_interval(&snapshot, &allocations, &decision, &state.run_flags());
            }
            // This interval acted on its sample: renewals may go on (FR-079).
            state.acted_sample_at = state.sampled_at;
            mark = state.cost.charge("actuate", mark);
            let before = state.store.change_key()?;
            let written = Instant::now();
            state.store.append_observation(&snapshot, &decision)?;
            state.store_write = written.elapsed();
            crate::supervision::launch_trace("stored", "-");
            state.observations_since_prune += 1;
            if state.observations_since_prune >= OBSERVATIONS_PER_PRUNE {
                state.observations_since_prune = 0;
                state.store.prune_observations(
                    snapshot.observed_at_unix_ms,
                    crate::state::OBSERVATION_RETENTION_MS,
                    crate::state::OBSERVATION_ROWS,
                )?;
                super::history::prune_attempts(&state.store, &config.state_dir)?;
            }
            rekey_journal_cache(&mut state.slots, before, state.store.change_key()?);
            mark = state.cost.charge("store", mark);
            state.heartbeat(&snapshot, &allocations, &decision).await?;
            state.cost.charge("heartbeat", mark);
            state.cost.iteration();
            if let Some(mut report) = state.cost.take_report(Instant::now()) {
                // The journal's lock waits since the agent started, for the burst stop's record.
                let (waits, longest) = state.store.lock_waits();
                report["journal_waits"] = waits.into();
                report["journal_longest_wait_ms"] = (longest.as_millis() as u64).into();
                emit(&report)?;
            }
            state.stop_due(&records)
        }
        .await;
        let journal_held = matches!(&iteration, Err(error) if journal_busy(error));
        let name_held = held_stretch.starts(journal_held);
        if pin_stretch.starts(state.pins.found_busy()) {
            emit(&serde_json::json!({
                "event": "journal_busy",
                "code": "journal_busy",
                "stage": "pin",
                "detail": "an attempt pin found the journal busy; its report waits for the next interval",
            }))?;
        }
        match iteration {
            Ok(true) => break,
            Ok(false) => {}
            // A journal still locked after its wait is transient: the interval ends there,
            // what it sent stands, every step holds, and the next interval decides again
            // (FR-077).
            Err(error) if journal_held => {
                if name_held {
                    emit(&serde_json::json!({
                        "event": "journal_busy",
                        "code": "journal_busy",
                        "stage": "interval",
                        "detail": format!("{error:#}"),
                    }))?;
                }
            }
            // Running out of descriptors never ends the loop: the interval's readings are
            // unknown, so nothing new is decided and steps hold; the next one tries again
            // (FR-077).
            Err(error) if descriptor_exhausted(&error) => {
                emit(&serde_json::json!({
                    "event": "descriptors_exhausted",
                    "code": "descriptor_limit",
                    "detail": format!("{error:#}"),
                }))?;
            }
            // A full disk or quota is transient too: the interval is skipped.
            Err(error) if storage_exhausted(&error) => {
                emit(&serde_json::json!({
                    "event": "storage_exhausted",
                    "detail": format!("{error:#}"),
                }))?;
            }
            Err(error) => return Err(error),
        }
        if state.stopping.is_none() && state.idle_out() {
            emit(&serde_json::json!({
                "event": "idle_exit",
                "detail": format!("no runs for {} s", state.config.local.idle_exit_s),
            }))?;
            state.stopping = Some(Instant::now());
            break;
        }
        let launched = std::sync::Arc::clone(&state.wakes.prepared);
        let finished = std::sync::Arc::clone(&state.wakes.finished);
        let work = std::sync::Arc::clone(&state.work);
        // Set when a task ended, new work arrived or a GPU launch waits for a device reading:
        // the next interval runs then, before the regular wake.
        let mut early: Option<Instant> = None;
        if std::mem::take(&mut state.sample_soon) {
            early = Some(early_wake(
                state.sampled_at,
                observation_interval,
                Instant::now(),
                next_observation,
            ));
        }
        loop {
            let wake = early.unwrap_or(next_observation);
            tokio::select! {
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake)) => {
                    // An early interval restarts the cadence from itself, so the next one is a
                    // whole interval later and its CPU reading spans a usable window.
                    if early.is_some() {
                        next_observation = wake + observation_interval;
                    }
                    break;
                }
                _ = finished.notified(), if early.is_none() && state.stopping.is_none() => {
                    early = Some(early_wake(
                        state.sampled_at,
                        observation_interval,
                        Instant::now(),
                        next_observation,
                    ));
                }
                // A permit left from an arrival an interval already took wakes nothing.
                _ = work.arrival.notified(), if state.stopping.is_none() => {
                    if work.arrived.load(std::sync::atomic::Ordering::SeqCst) {
                        early = Some(arrival_wake(
                            early,
                            state.sampled_at,
                            observation_interval,
                            Instant::now(),
                            next_observation,
                        ));
                    }
                }
                _ = &mut stop_signal, if state.stopping.is_none() => {
                    state.stopping = Some(Instant::now());
                    state.leave_supervisors = true;
                    break;
                }
                _ = reload_signal(&mut hangup) => {
                    state.reload_config()?;
                    break;
                }
                _ = launched.notified(), if (!state.preparations.is_empty() || !state.slots.is_empty())
                    && state.stopping.is_none() => {
                    if let Err(error) = state.launch_pass().await {
                        // The next interval does the same work, with its own handling.
                        emit(&serde_json::json!({
                            "event": "launch_pass_deferred",
                            "detail": format!("{error:#}"),
                        }))?;
                    }
                    if std::mem::take(&mut state.sample_soon) && early.is_none() {
                        early = Some(early_wake(
                            state.sampled_at,
                            observation_interval,
                            Instant::now(),
                            next_observation,
                        ));
                    }
                }
            }
        }
    }
    waiter.abort();
    state.shutdown().await?;
    drop(lock);
    Ok(())
}

/// The agent loop's own CPU by stage, in this thread's CPU time, reported once a period so
/// CedeGrid's cost can be told apart by stage (SC-014).
pub(super) struct LoopCost {
    stages: BTreeMap<&'static str, u64>,
    iterations: u64,
    since: Instant,
    period: Duration,
}

impl LoopCost {
    pub(super) fn new(now: Instant, period: Duration) -> Self {
        Self {
            stages: BTreeMap::new(),
            iterations: 0,
            since: now,
            period,
        }
    }

    /// This thread's CPU time; zero where the clock is unavailable.
    fn thread_ns() -> u64 {
        #[cfg(unix)]
        {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: valid output pointer.
            if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) } == 0 {
                return u64::try_from(time.tv_sec)
                    .unwrap_or(0)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(u64::try_from(time.tv_nsec).unwrap_or(0));
            }
        }
        0
    }

    /// Charges the thread CPU used since `mark` to `stage` and returns the new mark.
    fn charge(&mut self, stage: &'static str, mark: u64) -> u64 {
        let now = Self::thread_ns();
        self.record(stage, now.saturating_sub(mark));
        now
    }

    pub(super) fn record(&mut self, stage: &'static str, ns: u64) {
        let total = self.stages.entry(stage).or_default();
        *total = total.saturating_add(ns);
    }

    pub(super) fn iteration(&mut self) {
        self.iterations += 1;
    }

    /// The report once the period has passed, after which counting starts again.
    pub(super) fn take_report(&mut self, now: Instant) -> Option<serde_json::Value> {
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed < self.period {
            return None;
        }
        let stages: BTreeMap<&str, u64> = self
            .stages
            .iter()
            .map(|(stage, ns)| (*stage, ns / 1000))
            .collect();
        let report = serde_json::json!({
            "event": "loop_cost",
            "period_ms": elapsed.as_millis() as u64,
            "iterations": self.iterations,
            "thread_cpu_us": stages,
        });
        *self = Self::new(now, self.period);
        Some(report)
    }
}

#[cfg(unix)]
type ReloadSignal = Option<tokio::signal::unix::Signal>;
#[cfg(not(unix))]
type ReloadSignal = Option<()>;

fn reload_signal_stream() -> ReloadSignal {
    #[cfg(unix)]
    {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Resolves at each SIGHUP; never without one.
async fn reload_signal(signal: &mut ReloadSignal) {
    #[cfg(unix)]
    if let Some(signal) = signal {
        signal.recv().await;
        return;
    }
    let _ = signal;
    std::future::pending::<()>().await
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {_=tokio::signal::ctrl_c()=>{},_=term.recv()=>{}}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Whether an error is the loop's own condition, which its interval handling names: a busy
/// journal, no descriptors or no disk space. Any other error on an attempt's files is that
/// attempt's.
fn loop_condition(error: &anyhow::Error) -> bool {
    journal_busy(error) || descriptor_exhausted(error) || storage_exhausted(error)
}

/// Reclaims the spool of released attempts whose result the coordinator took. An attempt whose
/// own files cannot be used keeps its spool and is named once; a run's code can write those
/// files, so they never stop the loop or the other attempts.
fn collect_released_spool(
    config: &Config,
    store: &StateStore,
    history: &super::history::HistoryScope,
    records: &[ExecutionRecord],
    publishing: &BTreeSet<(String, bool)>,
    unusable: &mut BTreeSet<String>,
) -> Result<()> {
    for record in records
        .iter()
        .filter(|r| r.phase == ExecutionPhase::Released)
    {
        if unusable.contains(&record.assignment_id)
            || history.upgrade_held(store, &record.assignment_id)?
            || publishing.iter().any(|(id, _)| id == &record.assignment_id)
        {
            continue;
        }
        let output = config
            .state_dir
            .join("attempts")
            .join(&record.assignment_id);
        if output.join("spool-reclaimed.json").exists() {
            continue;
        }
        let reclaimed = crate::publication_gc::reclaim_released(store, &output).and_then(
            |reclaimed| {
                let Some(reclaimed) = reclaimed else {
                    return Ok(());
                };
                write_json_once(
                    &output.join("spool-reclaimed.json"),
                    &serde_json::json!({"assignment_id":record.assignment_id,"generation":record.generation,"logical_unlinked_bytes":reclaimed,"basis":"confirmed Released, exact accepted final receipt/head, absent supervisor and publication pins; coordinator retains published content"}),
                )
            },
        );
        match reclaimed {
            Ok(()) => {}
            Err(error) if loop_condition(&error) => return Err(error),
            Err(error) => {
                unusable.insert(record.assignment_id.clone());
                emit(&serde_json::json!({
                    "event": "spool_kept",
                    "assignment_id": record.assignment_id,
                    "detail": format!("the attempt's files could not be used: {error:#}"),
                }))?;
            }
        }
    }
    Ok(())
}

/// Restrict admission telemetry to the explicit GPU UUID resource scope. An
/// empty scope permits CPU-only admission without asserting host GPU idleness.
pub fn restrict_gpu_scope(snapshot: &mut crate::model::Snapshot, capacity: &Resources) {
    snapshot
        .gpus
        .retain(|g| capacity.gpu_memory_mib.contains_key(&g.uuid));
    if capacity.gpu_memory_mib.is_empty() {
        // Known-empty operator-authorized GPU set, not a claim about host inventory.
        snapshot.gpu_inventory = crate::model::CapabilityStatus::Available;
    }
    snapshot.capabilities.insert("gpu_admission_scope".into(),crate::model::Capability{status:crate::model::CapabilityStatus::Available,enforced:false,detail:format!("Only explicitly authorized GPU UUIDs are eligible: {:?}; other device activity is not a placement signal for this node envelope",capacity.gpu_memory_mib.keys().collect::<Vec<_>>())});
}

/// Record the steps a supervisor could not apply; they are skipped from now on.
/// The agent's operator-envelope check: cumulative charges, max(request,
/// observed), against the explicit node envelope.
/// The policy restores the operator envelope per resource (FR-057); an exceeded
/// envelope only blocks admission here, every resource's included, never stops
/// everything.
pub(super) fn block_admission_beyond_envelope(
    decision: &mut crate::model::Decision,
    allocations: &[crate::model::Allocation],
    capacity: &Resources,
) -> Result<()> {
    if envelope_exceeded(
        allocations,
        capacity,
        decision.cpu_admission_credit_millicores,
    ) {
        decision.expansion_allowed = false;
        decision.cpu_ram_expansion_allowed = false;
        for status in decision.resources.values_mut() {
            status.admission = Some(crate::contention::Admission::blocked(
                "admission_envelope_exceeded",
            ));
        }
        let text = format!(
            "operator-approved node envelope exceeded: capacity={}; restoring it per resource",
            serde_json::to_string(capacity)?
        );
        decision.reasons.push(text.clone());
        decision
            .reason_codes
            .push(crate::model::ReasonCode::new("envelope_breach", text));
    }
    Ok(())
}

/// Bounds the decision's budget and headroom by the operator's envelope. While a plain user
/// competes for the CPU in Performance or Aggressive (`cpu_beside_plain`), the CPU part is the
/// envelope's CPU times the task limit instead, as plain Linux starts every task and the kernel
/// gives more threads more CPU (006 FR-007a).
pub(super) fn bound_by_envelope(
    decision: &mut crate::model::Decision,
    capacity: &Resources,
    max_workers: usize,
    charge: &Resources,
) {
    let mut envelope = capacity.clone();
    if decision.cpu_beside_plain {
        envelope.cpu_millicores = capacity
            .cpu_millicores
            .saturating_mul(u64::try_from(max_workers.max(1)).unwrap_or(u64::MAX));
    }
    decision.managed_budget = minimum(&decision.managed_budget, &envelope);
    if decision.cpu_beside_plain {
        decision.managed_budget.cpu_millicores = envelope.cpu_millicores;
        decision.admission_headroom.cpu_millicores = envelope
            .cpu_millicores
            .saturating_sub(charge.cpu_millicores);
    }
    decision.admission_headroom = minimum(
        &decision.admission_headroom,
        &remaining_capacity(&schedulable_budget(decision), charge),
    );
}

/// The envelope the admission block checks running work against. In Performance and
/// Aggressive, CPU started beside a plain user may exceed the envelope's CPU after that user
/// leaves: the CPU budget then waits for it, and it blocks no other resource (006 FR-007a).
pub(super) fn envelope_for_check(
    capacity: &Resources,
    cpu_mode: crate::contention::ContentionMode,
) -> Resources {
    let mut envelope = capacity.clone();
    if cpu_mode >= crate::contention::ContentionMode::Performance {
        envelope.cpu_millicores = u64::MAX;
    }
    envelope
}

/// CPU counts as admission charges it: `cpu_credit` is what running opportunistic
/// work is charged above its recent usage.
pub fn envelope_exceeded(
    allocations: &[crate::model::Allocation],
    capacity: &Resources,
    cpu_credit: i64,
) -> bool {
    let mut capacity = capacity.clone();
    capacity.cpu_millicores = (i128::from(capacity.cpu_millicores) + i128::from(cpu_credit))
        .clamp(0, i128::from(u64::MAX)) as u64;
    !allocations_fit(allocations, &capacity)
}

pub(super) fn allocations_fit(
    allocations: &[crate::model::Allocation],
    capacity: &Resources,
) -> bool {
    let used = allocation_charge(allocations);
    used.cpu_millicores <= capacity.cpu_millicores
        && used.ram_mib <= capacity.ram_mib
        && used
            .gpu_memory_mib
            .iter()
            .all(|(id, n)| *n <= capacity.gpu_memory_mib.get(id).copied().unwrap_or(0))
}

pub(super) fn remaining_capacity(capacity: &Resources, used: &Resources) -> Resources {
    let mut remaining = capacity.clone();
    remaining.subtract_saturating(used);
    remaining
}

/// The charge the agent bounds admission with: `allocation_charge`, with each allocation's CPU
/// at its request where the policy admits CPU as plain Linux does (006 SC-002), so usage above
/// the requests does not hold back work plain Linux would start.
pub(super) fn admission_charge(
    allocations: &[crate::model::Allocation],
    plain_cpu: bool,
) -> Resources {
    let mut used = allocation_charge(allocations);
    if plain_cpu {
        used.cpu_millicores = allocations.iter().fold(0u64, |sum, a| {
            sum.saturating_add(a.requested.cpu_millicores)
        });
    }
    used
}

pub(super) fn allocation_charge(allocations: &[crate::model::Allocation]) -> Resources {
    let mut used = Resources::default();
    for allocation in allocations {
        used.add_saturating(&Resources::charge(
            &allocation.requested,
            allocation.observed.as_ref(),
        ));
    }
    used
}

/// The capacity a launch reserves against: the schedulable budget, with CPU raised to the
/// unprotected budget for a grant that passed its check (004 R12). Without this the coordinator
/// places a granted task the agent then cannot reserve.
pub(crate) fn launch_capacity(
    mut budget: Resources,
    unprotected: Option<&Resources>,
    granted: bool,
) -> Resources {
    if granted && let Some(unprotected) = unprotected {
        budget.cpu_millicores = budget.cpu_millicores.max(unprotected.cpu_millicores);
    }
    budget
}

#[cfg(test)]
mod launch_capacity_tests {
    use super::launch_capacity;
    use crate::model::Resources;

    #[test]
    fn a_granted_launch_reserves_against_the_admit_immediately_budget_only() {
        let cpu = |millicores| Resources {
            cpu_millicores: millicores,
            ram_mib: 4096,
            ..Resources::default()
        };
        assert_eq!(launch_capacity(cpu(1000), None, true), cpu(1000));
        assert_eq!(
            launch_capacity(cpu(1000), Some(&cpu(3900)), false),
            cpu(1000)
        );
        assert_eq!(
            launch_capacity(cpu(1000), Some(&cpu(3900)), true),
            cpu(3900)
        );
        // The unprotected budget never lowers what a launch may reserve.
        assert_eq!(launch_capacity(cpu(1000), Some(&cpu(500)), true), cpu(1000));
    }
}

#[cfg(test)]
mod beside_plain_tests {
    use super::{bound_by_envelope, envelope_for_check};
    use crate::contention::ContentionMode;
    use crate::model::{Decision, Resources};

    fn resources(cpu: u64) -> Resources {
        Resources {
            cpu_millicores: cpu,
            ram_mib: 8192,
            gpu_memory_mib: Default::default(),
        }
    }

    /// 006 FR-007a: beside a competing plain user, the CPU budget and headroom reach the
    /// envelope's CPU times the task limit, as plain Linux starts every task; RAM keeps the
    /// envelope. Otherwise both stay within the envelope's CPU.
    #[test]
    fn beside_a_plain_user_cpu_admission_reaches_the_task_limit() {
        let capacity = resources(4000);
        let charge = resources(4000);
        let mut decision: Decision = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "node_id": "n", "observe_only": false,
            "managed_budget": resources(4000), "admission_headroom": resources(0),
            "cpu_beside_plain": true, "expansion_allowed": true, "would_drain": [], "reasons": [],
        }))
        .unwrap();
        bound_by_envelope(&mut decision, &capacity, 8, &charge);
        assert_eq!(decision.managed_budget.cpu_millicores, 32_000);
        assert_eq!(decision.admission_headroom.cpu_millicores, 28_000);
        assert_eq!(decision.managed_budget.ram_mib, 8192);
        decision.cpu_beside_plain = false;
        decision.managed_budget = resources(4000);
        decision.admission_headroom = resources(0);
        let over = resources(8000);
        bound_by_envelope(&mut decision, &capacity, 8, &over);
        assert_eq!(decision.managed_budget.cpu_millicores, 4000);
        assert_eq!(decision.admission_headroom.cpu_millicores, 0);
    }

    /// 006 SC-002: where the policy admits CPU as plain Linux does, own work is charged its CPU
    /// requests, not usage above them, as the policy charged it; elsewhere the larger of the two.
    #[test]
    fn plain_admission_charges_cpu_at_requests() {
        use super::admission_charge;
        use crate::model::{Allocation, AllocationPhase};
        let allocations: Vec<Allocation> = (0..5)
            .map(|i| Allocation {
                id: format!("a{i}"),
                class: crate::execution_model::AllocationClass::Opportunistic,
                phase: AllocationPhase::Running,
                requested: Resources {
                    cpu_millicores: 500,
                    ram_mib: 100,
                    gpu_memory_mib: Default::default(),
                },
                observed: Some(Resources {
                    cpu_millicores: 800,
                    ram_mib: 200,
                    gpu_memory_mib: Default::default(),
                }),
                observed_upper: None,
                observed_window_cpu: None,
                usage_unknown: None,
                modes: Default::default(),
            })
            .collect();
        let capacity = resources(4000);
        for (plain, headroom) in [(true, 1500), (false, 0)] {
            let mut decision: Decision = serde_json::from_value(serde_json::json!({
                "schema_version": 1, "node_id": "n", "observe_only": false,
                "managed_budget": resources(4000), "admission_headroom": resources(4000),
                "expansion_allowed": true, "would_drain": [], "reasons": [],
            }))
            .unwrap();
            let charge = admission_charge(&allocations, plain);
            // RAM keeps the larger of request and usage either way.
            assert_eq!(charge.ram_mib, 1000);
            bound_by_envelope(&mut decision, &capacity, 8, &charge);
            assert_eq!(
                decision.admission_headroom.cpu_millicores, headroom,
                "plain {plain}"
            );
        }
    }

    /// In Performance and Aggressive, CPU started beside a plain user that later left blocks no
    /// other resource's admission; Neutral and Yield First keep the whole envelope.
    #[test]
    fn cpu_overage_blocks_nothing_else_in_performance() {
        let capacity = resources(4000);
        for (mode, cpu) in [
            (ContentionMode::Performance, u64::MAX),
            (ContentionMode::Aggressive, u64::MAX),
            (ContentionMode::Neutral, 4000),
            (ContentionMode::YieldFirst, 4000),
        ] {
            let envelope = envelope_for_check(&capacity, mode);
            assert_eq!(envelope.cpu_millicores, cpu, "{mode:?}");
            assert_eq!(envelope.ram_mib, 8192);
        }
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use crate::control_level::Sharing;
    use crate::model::PrincipalUsage;

    fn snapshot(
        principals: Vec<PrincipalUsage>,
        contended: Option<Vec<u32>>,
    ) -> crate::model::Snapshot {
        crate::model::Snapshot {
            schema_version: crate::model::SCHEMA_VERSION,
            node_id: Config::default().node_id,
            observed_at_unix_ms: 1,
            cpu_capacity_millicores: 8000,
            physical_cores: Some(4),
            cpu_busy_millicores: Some(4000),
            cpu_busy_lower_millicores: None,
            managed_cpu_lower_millicores: None,
            managed_cpu_window_lower_millicores: None,
            cedegrid_cpu_lower_millicores: None,
            cedegrid_cpu_window_lower_millicores: None,
            contended_cpus: contended,
            total_ram_mib: 32_000,
            available_ram_mib: Some(28_000),
            gpu_inventory: crate::model::CapabilityStatus::Unsupported,
            gpus: vec![],
            capabilities: Default::default(),
            kernel: None,
            principals: Some(principals),
            external_processes: None,
        }
    }

    fn principal(uid: u32, is_owner: bool, cpu_millicores: u64) -> PrincipalUsage {
        PrincipalUsage {
            uid: Some(uid),
            is_owner,
            cpu_millicores,
            ..PrincipalUsage::default()
        }
    }

    /// 003 research R5, G6 contended: a run starts on the whole mask only beside another account
    /// in its own CPU cgroup that already uses CPU on the grant's CPUs, or where their use is
    /// unknown; beside this account's own processes, below the floor, off the grant, or where
    /// sharing is unknown, it starts on its grant.
    #[test]
    fn a_run_starts_wide_only_beside_another_cgroups_work_on_its_grant() {
        let config = Config::default();
        let grant = [0, 4];
        let other = || vec![principal(1000, true, 0), principal(2000, false, 4000)];
        let wide = |snapshot: &crate::model::Snapshot, sharing| {
            starts_wide(snapshot, &config, &grant, sharing)
        };
        // Another account, in its own cgroup, busy on the grant's CPUs or where they are unknown.
        assert!(wide(&snapshot(other(), Some(vec![0, 1])), Sharing::No));
        assert!(wide(&snapshot(other(), None), Sharing::No));
        // Its CPUs are known to be elsewhere.
        assert!(!wide(&snapshot(other(), Some(vec![2, 3])), Sharing::No));
        // It shares the run's CPU cgroup, or that is unknown: the extra threads would take
        // its CPU.
        assert!(!wide(&snapshot(other(), Some(vec![0])), Sharing::Yes));
        assert!(!wide(&snapshot(other(), Some(vec![0])), Sharing::Unknown));
        // Only this account's own processes, or another account below the contention floor.
        let own = vec![principal(1000, true, 6000)];
        assert!(!wide(&snapshot(own, Some(vec![0])), Sharing::No));
        let idle = vec![principal(1000, true, 0), principal(2000, false, 10)];
        assert!(!wide(&snapshot(idle, Some(vec![0])), Sharing::No));
        // Processes whose owner cannot be read are no account's.
        let unread = vec![PrincipalUsage {
            uid: None,
            cpu_millicores: 4000,
            ..PrincipalUsage::default()
        }];
        assert!(!wide(&snapshot(unread, Some(vec![0])), Sharing::No));
    }
}

#[cfg(test)]
mod coordinator_input_tests {
    use super::*;
    use crate::protocol::HeartbeatReply;

    fn assignment(id: &str) -> Assignment {
        Assignment {
            node_id: "node-1".into(),
            generation: 7,
            coordinator_epoch: 1,
            request: LaunchRequest {
                task_id: "task-1".into(),
                assignment_id: id.into(),
                argv: vec!["unused".into()],
                cwd: PathBuf::from("/"),
                env: BTreeMap::new(),
                resources: Resources::default(),
                replay_safe: true,
                class: AllocationClass::Opportunistic,
                no_escape: true,
                single_process: true,
                managed_child_limit: 0,
                max_attempts: None,
                input_artifacts: vec![],
                required_controls: vec![],
                allow_fallback: false,
                core_lever: false,
                threads: None,
                contention: None,
            },
            checkpoint: None,
        }
    }

    /// An assignment ID from a coordinator names files on the node. One that is not a single
    /// safe file name is dropped from the reply before anything reads it: a path with a
    /// separator, a parent directory, a NUL, or a name too long for a file.
    #[test]
    fn an_unsafe_id_never_leaves_the_heartbeat_reply() {
        let long = "a".repeat(crate::protocol::ASSIGNMENT_ID_MAX + 1);
        let mut reply = HeartbeatReply {
            coordinator_epoch: 1,
            assignments: vec![
                assignment("../../.ssh/authorized_keys"),
                assignment("0b5e0e9c-6d1f-4c1e-9d0a-1f2e3d4c5b6a"),
                assignment("/tmp/x"),
                assignment(&long),
                assignment("a\0b"),
            ],
            drain: vec!["..".into(), "run-1".into(), "x/y".into()],
            uncertain: vec![String::new(), "run-2".into()],
            features: Vec::new(),
        };
        let (count, first) = drop_unsafe_ids(&mut reply).unwrap();
        assert_eq!(count, 7);
        assert_eq!(first, "../../.ssh/authorized_keys");
        let kept: Vec<&str> = reply
            .assignments
            .iter()
            .map(|a| a.request.assignment_id.as_str())
            .collect();
        assert_eq!(kept, ["0b5e0e9c-6d1f-4c1e-9d0a-1f2e3d4c5b6a"]);
        assert_eq!(reply.drain, ["run-1"]);
        assert_eq!(reply.uncertain, ["run-2"]);
        // A reply with nothing to drop is left alone.
        assert_eq!(drop_unsafe_ids(&mut reply), None);
        // The ID shown in the event is cut short and has no control characters.
        let mut reply = HeartbeatReply {
            coordinator_epoch: 1,
            assignments: vec![assignment(&format!("\n{}", "x".repeat(500)))],
            drain: Vec::new(),
            uncertain: Vec::new(),
            features: Vec::new(),
        };
        let (_, shown) = drop_unsafe_ids(&mut reply).unwrap();
        assert_eq!(shown.chars().count(), SHOWN_ID_CHARS);
        assert!(shown.starts_with('?') && !shown.chars().any(char::is_control));
    }

    /// A refusal record holds the ID, the generation and a bounded detail, never the offer. A
    /// record 0.2 wrote, with the whole assignment, still reads.
    #[test]
    fn a_refusal_record_is_small_and_reads_both_layouts() {
        let refusal = Refusal::new("run-1", 7, &"é".repeat(REFUSAL_DETAIL_MAX));
        assert!(refusal.detail.len() <= REFUSAL_DETAIL_MAX);
        assert!(refusal.detail.chars().all(|c| c == 'é'));
        let bytes = serde_json::to_vec(&refusal).unwrap();
        assert_eq!(Refusal::parse(&bytes).unwrap(), refusal);
        let old = serde_json::to_vec(&(assignment("run-2"), "refused".to_string())).unwrap();
        assert_eq!(
            Refusal::parse(&old).unwrap(),
            Refusal::new("run-2", 7, "refused")
        );
        // A record that names an unsafe ID is not taken: the ID names files later.
        let unsafe_id = serde_json::to_vec(&(assignment("../x"), "refused".to_string())).unwrap();
        assert!(Refusal::parse(&unsafe_id).is_err());
        assert!(
            Refusal::parse(b"{\"assignment_id\":\"a/b\",\"generation\":1,\"detail\":\"\"}")
                .is_err()
        );
        assert!(Refusal::parse(b"{trunc").is_err());
    }

    /// One bad file among the refusal records never stops an agent start: it is skipped. A
    /// record whose failure the coordinator already took is removed.
    #[test]
    fn a_bad_refusal_record_is_skipped_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        for name in ["refusals", "failure-receipts"] {
            fs::create_dir(state.join(name)).unwrap();
        }
        let mut refusals = BTreeMap::new();
        keep_refusal(state, &mut refusals, Refusal::new("good", 1, "refused")).unwrap();
        keep_refusal(state, &mut refusals, Refusal::new("taken", 2, "refused")).unwrap();
        fs::write(state.join("failure-receipts/taken.json"), b"{}").unwrap();
        fs::write(state.join("refusals/garbage.json"), b"{trunc").unwrap();
        fs::write(state.join("refusals/empty.json"), b"").unwrap();
        fs::File::create(state.join("refusals/huge.json"))
            .unwrap()
            .set_len(REFUSAL_RECORD_MAX as u64 + 1)
            .unwrap();
        fs::create_dir(state.join("refusals/directory.json")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nonexistent/target", state.join("refusals/link.json"))
            .unwrap();
        let loaded = load_refusals(state).unwrap();
        assert_eq!(loaded.keys().collect::<Vec<_>>(), ["good"]);
        assert_eq!(loaded["good"], Refusal::new("good", 1, "refused"));
        assert!(!state.join("refusals/taken.json").exists());
        assert!(state.join("refusals/garbage.json").exists());
    }

    /// A refusal that cannot be written to disk is still kept for the next heartbeat.
    #[test]
    fn a_refusal_that_cannot_be_recorded_is_still_sent() {
        let dir = tempfile::tempdir().unwrap();
        // No `refusals` directory: the write fails.
        let mut refusals = BTreeMap::new();
        keep_refusal(
            dir.path(),
            &mut refusals,
            Refusal::new("run-1", 3, "refused"),
        )
        .unwrap();
        assert_eq!(refusals["run-1"].generation, 3);
    }

    /// A record is written once as a regular file. A dangling link or a FIFO a run's code left
    /// at its name is replaced, and the link's target is never created.
    #[cfg(unix)]
    #[test]
    fn a_record_replaces_a_planted_link_and_never_follows_it() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("failure.receipt.json");
        let target = dir.path().join("target");
        std::os::unix::fs::symlink(&target, &record).unwrap();
        write_json_once(&record, &serde_json::json!({"n": 1})).unwrap();
        assert!(fs::symlink_metadata(&record).unwrap().file_type().is_file());
        assert!(!target.exists());
        // An existing record stays as it is.
        write_json_once(&record, &serde_json::json!({"n": 2})).unwrap();
        assert_eq!(fs::read(&record).unwrap(), b"{\"n\":1}\n");
        let fifo = dir.path().join("spool-reclaimed.json");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path and a plain mode.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        write_json_once(&fifo, &serde_json::json!({"n": 3})).unwrap();
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_file());
        // The checkpoint record's temporary name is treated the same way.
        std::os::unix::fs::symlink(&target, dir.path().join(".checkpoint-published.json.tmp"))
            .unwrap();
        record_checkpoint(dir.path(), "abc").unwrap();
        assert!(!target.exists());
        assert!(
            dir.path()
                .join(super::super::reconcile::CHECKPOINT_PUBLISHED)
                .is_file()
        );
    }

    /// A supervisor's outcome replaces whatever a run's code put at its name first: a forged
    /// file, a link, a FIFO or an empty directory. The link's target is not written.
    #[cfg(unix)]
    #[test]
    fn an_outcome_replaces_what_the_run_put_at_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = dir.path().join("execution-outcome.json");
        let target = dir.path().join("target");
        let written = |path: &Path| fs::read(path).unwrap();
        fs::write(&outcome, b"{\"exit_code\":0}").unwrap();
        write_json_replacing(&outcome, &serde_json::json!({"n": 1})).unwrap();
        assert_eq!(written(&outcome), b"{\"n\":1}\n");
        fs::remove_file(&outcome).unwrap();
        fs::write(&target, b"kept").unwrap();
        std::os::unix::fs::symlink(&target, &outcome).unwrap();
        write_json_replacing(&outcome, &serde_json::json!({"n": 2})).unwrap();
        assert!(
            fs::symlink_metadata(&outcome)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(written(&target), b"kept");
        fs::remove_file(&outcome).unwrap();
        fs::create_dir(&outcome).unwrap();
        // A file left at the temporary name is replaced too.
        fs::write(dir.path().join("execution-outcome.json.new"), b"stale").unwrap();
        write_json_replacing(&outcome, &serde_json::json!({"n": 3})).unwrap();
        assert_eq!(written(&outcome), b"{\"n\":3}\n");
        assert!(!dir.path().join("execution-outcome.json.new").exists());
    }

    /// A directory in the spool that cannot be read makes the size unknown, an error the loop
    /// reads as no room. Removing an attempt's tree opens such a directory up first.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_spool_directory_is_unknown_and_still_removable() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions and cannot fail. Root reads any directory.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let attempt = dir.path().join("attempts/run-1");
        let closed = attempt.join("closed/inner");
        fs::create_dir_all(&closed).unwrap();
        fs::write(closed.join("file"), b"12345").unwrap();
        assert_eq!(spool_size(&dir.path().join("attempts")).unwrap(), 5);
        fs::set_permissions(attempt.join("closed"), fs::Permissions::from_mode(0o000)).unwrap();
        let error = spool_size(&dir.path().join("attempts")).unwrap_err();
        assert!(format!("{error:#}").contains("cannot be read"), "{error:#}");
        remove_attempt_tree(&attempt).unwrap();
        assert!(!attempt.exists());
        assert_eq!(spool_size(&dir.path().join("attempts")).unwrap(), 0);
    }
}
