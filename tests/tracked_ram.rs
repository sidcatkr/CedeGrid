//! RAM at the Tracked control level (003 FR-052, research R9, T048): no cap and no
//! address-space limit; OOM marks only in Yield First and Neutral, on the tasks above own
//! memory's fair share; hints one hint deadline earlier than at Full in Yield First and Neutral;
//! a drain that checkpoints and resumes once memory frees; and floors by mode in Performance and
//! Aggressive. Builders mirror tests/contention.rs.
#[allow(dead_code)]
mod snapshot {
    include!("support/snapshot.rs");
}
use cedegrid::{
    config::Config,
    contention::{ContentionMode, ResourceKey, ResourceKind, YieldCause, YieldStep},
    execution_model::AllocationClass,
    model::*,
};
use snapshot::PolicyEngine;
use std::collections::{BTreeMap, BTreeSet};

/// A 32 000 MiB host with a 1 000 MiB RAM floor.
const TOTAL: u64 = 32_000;
const FLOOR: u64 = 1000;

const MODES: [ContentionMode; 4] = [
    ContentionMode::YieldFirst,
    ContentionMode::Neutral,
    ContentionMode::Performance,
    ContentionMode::Aggressive,
];

fn config(mode: ContentionMode) -> Config {
    let mut cfg = Config::default();
    cfg.ram.reserve_mib = FLOOR;
    cfg.ram.reserve_percent = 0;
    // A 1000 MiB floor is near the 512 MiB minimum; the tests confirm it.
    cfg.contention
        .acknowledge_caution
        .insert("small_floor".into());
    cfg.contention.default_mode = mode;
    if mode == ContentionMode::Aggressive {
        // Aggressive runs only under its acknowledgement and an explicit cap.
        cfg.contention.max_mode = Some(ContentionMode::Aggressive);
        cfg.contention
            .acknowledge_caution
            .insert("aggressive_mode".into());
    }
    cfg
}

/// RAM's hint deadline for opportunistic work, as configured.
fn hint_deadline_ms(cfg: &Config) -> u64 {
    cfg.contention.thresholds(ResourceKind::Ram).hint_deadline_s * 1000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Tracked,
    /// A delegated leaf without `memory.high`.
    Full,
    /// A delegated leaf with `memory.high`.
    FullCapped,
}

/// A worker that takes hints and observes the drain file, at `level`.
fn facts(level: Level) -> AllocationFacts {
    AllocationFacts {
        hint_ready: true,
        observes_drain: true,
        tracked: level == Level::Tracked,
        ram_cap: level == Level::FullCapped,
        ..AllocationFacts::default()
    }
}

/// An own task: what it holds, whether its reading reaches the policy, and its phase.
#[derive(Clone)]
struct Task {
    id: &'static str,
    class: AllocationClass,
    phase: AllocationPhase,
    mib: u64,
    reported: bool,
    facts: AllocationFacts,
}

impl Task {
    fn new(id: &'static str, level: Level, mib: u64) -> Self {
        Self {
            id,
            class: AllocationClass::Opportunistic,
            phase: AllocationPhase::Running,
            mib,
            reported: true,
            facts: facts(level),
        }
    }

    fn allocation(&self) -> Allocation {
        let ram = |mib| Resources {
            ram_mib: mib,
            ..Resources::default()
        };
        Allocation {
            id: self.id.into(),
            class: self.class,
            phase: self.phase,
            requested: ram(1000),
            observed: self.reported.then(|| ram(self.mib)),
            observed_upper: None,
            observed_window_cpu: None,
            usage_unknown: None,
            modes: Default::default(),
        }
    }
}

/// One interval on the host: `external` MiB used by others beside the own tasks, whose memory
/// the host counts whether or not their readings reach the policy; `ram_known` false when the
/// host cannot read its available RAM.
fn evaluate(
    engine: &mut PolicyEngine,
    cfg: &Config,
    now: u64,
    external: u64,
    tasks: &[Task],
    ram_known: bool,
) -> Decision {
    let own: u64 = tasks.iter().map(|t| t.mib).sum();
    let snapshot = Snapshot {
        schema_version: SCHEMA_VERSION,
        node_id: "local".into(),
        observed_at_unix_ms: 100,
        cpu_capacity_millicores: 8000,
        physical_cores: Some(4),
        cpu_busy_millicores: Some(1000),
        cpu_busy_lower_millicores: None,
        managed_cpu_lower_millicores: None,
        managed_cpu_window_lower_millicores: None,
        cedegrid_cpu_lower_millicores: None,
        cedegrid_cpu_window_lower_millicores: None,
        total_ram_mib: TOTAL,
        available_ram_mib: ram_known.then(|| TOTAL.saturating_sub(external + own)),
        gpu_inventory: CapabilityStatus::Unsupported,
        gpus: vec![],
        capabilities: BTreeMap::new(),
        kernel: None,
        principals: None,
        contended_cpus: None,
        external_processes: None,
    };
    let input = PolicyInput {
        allocations: tasks.iter().map(Task::allocation).collect(),
        facts: tasks
            .iter()
            .map(|t| (t.id.to_string(), t.facts.clone()))
            .collect(),
        ..PolicyInput::default()
    };
    engine.evaluate(cfg, &snapshot, &input, now).unwrap()
}

/// A task's RAM action in a decision: step, target and cause.
fn ram_action(decision: &Decision, id: &str) -> Option<(YieldStep, Option<u64>, YieldCause)> {
    decision
        .actions
        .iter()
        .find(|a| a.allocation_id == id && a.resource == ResourceKey::Ram)
        .map(|a| (a.step, a.target, a.cause))
}

fn ram_codes(decision: &Decision) -> Vec<String> {
    decision.resources[&ResourceKey::Ram]
        .reasons
        .iter()
        .map(|r| r.code.clone())
        .collect()
}

/// Each interval's time, the worker's usage and the decision.
type Run = Vec<(u64, u64, Decision)>;

/// The growing worker's RAM at the start, and its growth in each interval: slow enough that the
/// floor's critical level is more than one hint deadline past the floor.
const START: u64 = 10_000;
const GROWTH: u64 = 40;

/// A worker at `level` that grows by `GROWTH` MiB each interval from `START` beside 6 000 MiB of
/// external use, for up to four minutes; the run ends at its drain. A compliant worker stays at
/// its hint or cap target.
fn growing(cfg: &Config, level: Level, compliant: bool) -> Run {
    let mut engine = PolicyEngine::new();
    let interval = cfg.monitor.interval_ms;
    let (mut task, mut wants) = (Task::new("worker", level, START), START);
    let mut run = Vec::new();
    for now in (0..=240_000).step_by(interval as usize) {
        let decision = evaluate(&mut engine, cfg, now, 6000, &[task.clone()], true);
        let action = ram_action(&decision, "worker");
        run.push((now, task.mib, decision));
        if action.is_some_and(|a| a.0 >= YieldStep::Drain) {
            break;
        }
        wants += GROWTH;
        task.mib = match action {
            Some((YieldStep::Cap | YieldStep::Hint, Some(target), _)) if compliant => {
                wants.min(target)
            }
            _ => wants,
        };
    }
    run
}

/// When the worker first got `step` on RAM.
fn first(run: &Run, step: YieldStep) -> Option<u64> {
    run.iter()
        .find(|(_, _, d)| ram_action(d, "worker").is_some_and(|a| a.0 == step))
        .map(|(now, _, _)| *now)
}

/// The worker's first RAM step and when.
fn first_step(run: &Run) -> Option<(u64, YieldStep)> {
    run.iter()
        .find_map(|(now, _, d)| ram_action(d, "worker").map(|a| (*now, a.0)))
}

/// At the Tracked level RAM has no cap, in any mode (FR-052): a backend that reports one does
/// not get it, through own growth and a floor breach others cause, critical included. At Full
/// the same run takes the cap.
#[test]
fn tracked_ram_takes_no_cap_in_any_mode() {
    for mode in MODES {
        let cfg = config(mode);
        for level in [Level::Tracked, Level::FullCapped] {
            let mut engine = PolicyEngine::new();
            let mut task = Task::new("worker", level, 20_000);
            task.facts.ram_cap = true;
            let mut capped = false;
            for step in 0..80u64 {
                let now = step * cfg.monitor.interval_ms;
                task.mib = (20_000 + 100 * step).min(24_500);
                // Others take the floor from 30 s on: 500 MiB free is below the critical level.
                let external = if now < 30_000 { 6000 } else { 7000 };
                let decision = evaluate(&mut engine, &cfg, now, external, &[task.clone()], true);
                let caps = decision
                    .actions
                    .iter()
                    .any(|a| a.resource == ResourceKey::Ram && a.step == YieldStep::Cap);
                if level == Level::Tracked {
                    assert!(!caps, "{mode:?} at {now}: {:?}", decision.actions);
                }
                capped |= caps;
            }
            if level == Level::FullCapped && mode == ContentionMode::Neutral {
                assert!(capped, "the scenario reaches the cap at Full");
            }
        }
    }
}

/// No per-process address-space or data limit is set anywhere: they break the address-space
/// reservations of GPU frameworks (FR-052, research R9).
#[test]
fn nothing_sets_an_address_space_limit() {
    fn sources(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
    }
    let mut files = Vec::new();
    sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 10, "{files:?}");
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        for limit in ["RLIMIT_AS", "RLIMIT_DATA"] {
            assert!(!source.contains(limit), "{}: {limit}", file.display());
        }
    }
}

/// OOM order by fault at the Tracked level (FR-052, Principle II): within own memory's fair
/// share no task is marked, so each keeps the score it launched with; above it, in Yield First
/// and Neutral only, exactly the tasks that make up the excess are marked, in victim order; in
/// Performance and Aggressive none is.
#[test]
fn oom_marks_only_the_tasks_above_the_fair_share_in_yield_first_and_neutral() {
    for mode in MODES {
        let cfg = config(mode);
        let mut engine = PolicyEngine::new();
        let tasks = [
            Task::new("a", Level::Tracked, 10_000),
            Task::new("b", Level::Tracked, 6_000),
        ];
        // 6 000 MiB external: own work's fair share is all but that, 25 000 MiB.
        let calm = evaluate(&mut engine, &cfg, 0, 6000, &tasks, true);
        assert!(calm.oom_preferred.is_empty(), "{mode:?}");
        // 16 000 MiB external: the max-min share is 15 500 MiB, so 500 MiB is own excess and the
        // best fit for it, the 6 000 MiB task, is marked.
        let over = evaluate(&mut engine, &cfg, 500, 16_000, &tasks, true);
        assert_eq!(over.ram_fair_share_mib, Some(15_500), "{mode:?}");
        let marked = if mode < ContentionMode::Performance {
            BTreeSet::from(["b".to_string()])
        } else {
            BTreeSet::new()
        };
        assert_eq!(over.oom_preferred, marked, "{mode:?}");
        let back = evaluate(&mut engine, &cfg, 1000, 6000, &tasks, true);
        assert!(back.oom_preferred.is_empty(), "{mode:?}");
    }
}

/// In Yield First and Neutral a Tracked task's hint starts one hint deadline before Full's: it
/// comes when the task's growth over the last hint deadline would take own RAM over its target
/// within one more, where Full's first step, a hint or a `memory.high` cap, comes when own RAM
/// is over it. A worker that ignores it is drained when the excess appears, not before; at Full
/// that is one hint deadline after the hint (FR-052, FR-037, research R9).
#[test]
fn tracked_hints_start_one_hint_deadline_before_full() {
    for mode in [ContentionMode::YieldFirst, ContentionMode::Neutral] {
        let cfg = config(mode);
        let deadline = hint_deadline_ms(&cfg);
        let tracked = growing(&cfg, Level::Tracked, false);
        let full = growing(&cfg, Level::Full, false);
        let capped = growing(&cfg, Level::FullCapped, false);
        let at_full = first(&full, YieldStep::Hint).expect("Full hints");
        assert!(
            at_full >= 2 * deadline,
            "{mode:?}: a full window of growth first"
        );
        assert_eq!(
            first(&tracked, YieldStep::Hint),
            Some(at_full - deadline),
            "{mode:?}"
        );
        assert_eq!(
            first_step(&capped),
            Some((at_full, YieldStep::Cap)),
            "{mode:?}"
        );
        // The early hint never drains by itself: the drain waits for the excess.
        assert_eq!(first(&tracked, YieldStep::Drain), Some(at_full), "{mode:?}");
        assert_eq!(
            first(&full, YieldStep::Drain),
            Some(at_full + deadline),
            "{mode:?}"
        );
        for (now, _, decision) in &tracked {
            assert!(
                ram_action(decision, "worker").is_none_or(|a| a.0 != YieldStep::Terminate),
                "{mode:?} at {now}"
            );
        }
    }
}

/// The early hint asks the task for what keeps own RAM within its target: its target is own
/// work's RAM target share, with the hint deadline the policy enforces (FR-037).
#[test]
fn an_early_hint_targets_own_work_s_ram_target() {
    for mode in [ContentionMode::YieldFirst, ContentionMode::Neutral] {
        let cfg = config(mode);
        let tracked = growing(&cfg, Level::Tracked, false);
        let (now, usage, decision) = tracked
            .iter()
            .find(|(_, _, d)| ram_action(d, "worker").is_some())
            .unwrap();
        let share = decision.resources[&ResourceKey::Ram].target_share.unwrap();
        assert!(*usage < share, "{mode:?} at {now}: within its target");
        assert_eq!(
            ram_action(decision, "worker"),
            Some((YieldStep::Hint, Some(share), YieldCause::ExternalGrowth)),
            "{mode:?} at {now}"
        );
        let hint = decision
            .actions
            .iter()
            .find(|a| a.allocation_id == "worker")
            .unwrap();
        assert_eq!(hint.deadline_ms, Some(hint_deadline_ms(&cfg)), "{mode:?}");
    }
}

/// A compliant Tracked worker stops at its early hint's target and is never over own RAM's
/// target or drained; at Full the same worker goes over it before its hint (FR-052).
#[test]
fn a_compliant_tracked_worker_stays_within_its_target() {
    for mode in [ContentionMode::YieldFirst, ContentionMode::Neutral] {
        let cfg = config(mode);
        let over = |run: &Run| {
            run.iter().any(|(_, usage, d)| {
                *usage > d.resources[&ResourceKey::Ram].target_share.unwrap_or(0)
            })
        };
        let tracked = growing(&cfg, Level::Tracked, true);
        assert!(!over(&tracked), "{mode:?}");
        assert_eq!(first(&tracked, YieldStep::Drain), None, "{mode:?}");
        assert!(first(&tracked, YieldStep::Hint).is_some(), "{mode:?}");
        assert!(over(&growing(&cfg, Level::Full, true)), "{mode:?}");
    }
}

/// Performance and Aggressive take no earlier hint at the Tracked level: their steps come as at
/// Full, and none comes by the time the same growth hints a Tracked task in Neutral (FR-052,
/// floors by mode).
#[test]
fn performance_and_aggressive_hint_no_earlier_at_tracked() {
    let early = first(
        &growing(&config(ContentionMode::Neutral), Level::Tracked, false),
        YieldStep::Hint,
    )
    .unwrap();
    for mode in [ContentionMode::Performance, ContentionMode::Aggressive] {
        let cfg = config(mode);
        let tracked = growing(&cfg, Level::Tracked, false);
        let full = growing(&cfg, Level::Full, false);
        assert_eq!(first_step(&tracked), first_step(&full), "{mode:?}");
        assert!(
            first_step(&tracked).is_none_or(|(now, _)| now > early),
            "{mode:?}"
        );
        assert!(tracked.last().is_some_and(|(now, _, _)| *now > early));
    }
}

/// Floors by mode (Principle II, FR-023, FR-063): in Performance and Aggressive own memory takes
/// no hint, drain or TERM for a floor breach others cause, at either level and on the critical
/// path, while a Tracked task grows; it gets the save-progress signal instead.
#[test]
fn performance_and_aggressive_take_no_step_for_a_floor_breach_at_either_level() {
    for mode in [ContentionMode::Performance, ContentionMode::Aggressive] {
        let cfg = config(mode);
        for level in [Level::Tracked, Level::Full] {
            let mut engine = PolicyEngine::new();
            let mut task = Task::new("worker", level, 8000);
            let mut saved = false;
            for step in 0..60u64 {
                let now = step * cfg.monitor.interval_ms;
                task.mib = 8000 + 50 * step;
                // From 10 s on others leave 600 MiB free, then 300 MiB, below the critical level.
                let free = match now {
                    0..10_000 => 20_000,
                    10_000..20_000 => 600,
                    _ => 300,
                };
                let external = TOTAL - task.mib - free;
                let decision = evaluate(&mut engine, &cfg, now, external, &[task.clone()], true);
                if now >= 10_000 {
                    assert!(
                        ram_codes(&decision).contains(&"floor_breach".to_string()),
                        "{mode:?} {level:?} at {now}"
                    );
                    assert_eq!(
                        ram_action(&decision, "worker"),
                        None,
                        "{mode:?} {level:?} at {now}"
                    );
                    assert!(decision.would_drain.is_empty(), "{mode:?} {level:?}");
                    assert!(decision.oom_preferred.is_empty(), "{mode:?} {level:?}");
                }
                saved |= decision.save_progress.contains("worker");
            }
            assert!(saved, "{mode:?} {level:?}: save-progress signal");
        }
    }
}

/// US6 scenario 6: a Tracked worker that takes the floor gets the hint first, then a drain it
/// checkpoints through the drain file, not TERM. Its run, requeued, is admitted again only once
/// available memory has cleared the floor for RAM's calm window, its cooldown plus the episode's
/// reclaim backoff (FR-034, FR-061), and never while available memory is unknown (FR-052).
#[test]
fn a_drained_tracked_run_resumes_after_the_calm_window_above_the_floor() {
    for mode in [ContentionMode::YieldFirst, ContentionMode::Neutral] {
        let cfg = config(mode);
        let interval = cfg.monitor.interval_ms;
        let thresholds = cfg.contention.thresholds(ResourceKind::Ram);
        let calm = thresholds.cooldown_ms(mode, interval) + thresholds.reclaim_backoff_ms;
        let request = Resources {
            ram_mib: 4000,
            ..Resources::default()
        };
        let admitted =
            |decision: &Decision| cedegrid::policy::request_admission(decision, &request).is_ok();
        for unknown_at in [None, Some(10_000)] {
            let mut engine = PolicyEngine::new();
            let mut task = Task::new("worker", Level::Tracked, 10_000);
            let (mut hinted, mut drained, mut cleared, mut resumed) = (None, None, None, None);
            let mut unknown_until = None;
            for now in (0..=120_000).step_by(interval as usize) {
                // At 1 s it takes 30 300 MiB beside 1 000 MiB of others: 700 MiB free, below
                // the floor and above the critical level. It ignores its hint.
                if now == 1000 {
                    task.mib = 30_300;
                }
                let tasks: Vec<Task> = match drained {
                    Some(at) if now > at + interval => vec![],
                    Some(_) => {
                        task.phase = AllocationPhase::Draining;
                        vec![task.clone()]
                    }
                    None => vec![task.clone()],
                };
                if tasks.is_empty() {
                    cleared.get_or_insert(now);
                }
                // Once cleared, the host cannot read available RAM for two seconds.
                let ram_known = !cleared
                    .zip(unknown_at)
                    .is_some_and(|(at, after)| (at + after..at + after + 2000).contains(&now));
                if !ram_known {
                    unknown_until = Some(now + interval);
                }
                let decision = evaluate(&mut engine, &cfg, now, 1000, &tasks, ram_known);
                match ram_action(&decision, "worker") {
                    Some((YieldStep::Hint, _, cause)) if hinted.is_none() => {
                        assert_eq!(cause, YieldCause::FloorBreach, "{mode:?}");
                        hinted = Some(now);
                    }
                    Some((step, _, _)) if step >= YieldStep::Drain && drained.is_none() => {
                        assert_eq!(step, YieldStep::Drain, "{mode:?}: drained, not TERM");
                        drained = Some(now);
                    }
                    _ => {}
                }
                if admitted(&decision) {
                    assert!(ram_known, "{mode:?}: admitted at {now} with RAM unknown");
                    resumed.get_or_insert(now);
                    if unknown_at.is_none_or(|_| unknown_until.is_some()) {
                        break;
                    }
                }
            }
            assert_eq!(hinted, Some(1000), "{mode:?}");
            assert_eq!(drained, Some(1000 + hint_deadline_ms(&cfg)), "{mode:?}");
            let cleared = cleared.expect("the drained task left");
            // Stability restarts after the unknown interval, so the calm window counts again.
            let from = unknown_until.unwrap_or(cleared);
            assert_eq!(
                resumed,
                Some(from + calm),
                "{mode:?} unknown {unknown_at:?}"
            );
        }
    }
}

/// An early hint is never lifted while its task's reading, or the host's available RAM, is
/// unknown: an unknown reading does not end the growth it answered (FR-008, FR-052). It holds,
/// and an unknown host may escalate it after the unknown window, as at Full.
#[test]
fn an_early_hint_is_not_lifted_while_memory_is_unknown() {
    let cfg = config(ContentionMode::Neutral);
    let interval = cfg.monitor.interval_ms;
    let at = first(&growing(&cfg, Level::Tracked, false), YieldStep::Hint).unwrap();
    for host_unknown in [false, true] {
        let mut engine = PolicyEngine::new();
        let mut task = Task::new("worker", Level::Tracked, START);
        for now in (0..=at + 20 * interval).step_by(interval as usize) {
            task.mib = START + GROWTH * (now / interval);
            let unknown = now > at;
            task.reported = host_unknown || !unknown;
            let decision = evaluate(
                &mut engine,
                &cfg,
                now,
                6000,
                &[task.clone()],
                !(host_unknown && unknown),
            );
            let step = ram_action(&decision, "worker").map(|a| a.0);
            if now == at {
                assert_eq!(step, Some(YieldStep::Hint));
            } else if unknown {
                assert!(
                    step.is_some_and(|step| step >= YieldStep::Hint),
                    "host unknown {host_unknown} at {now}: {step:?}"
                );
            }
        }
    }
}

/// This file's runs in the decision snapshot.
const SNAPSHOT: &[(&str, fn())] = &[
    (
        "tracked_ram_takes_no_cap_in_any_mode",
        tracked_ram_takes_no_cap_in_any_mode,
    ),
    (
        "oom_marks_only_the_tasks_above_the_fair_share_in_yield_first_and_neutral",
        oom_marks_only_the_tasks_above_the_fair_share_in_yield_first_and_neutral,
    ),
    (
        "tracked_hints_start_one_hint_deadline_before_full",
        tracked_hints_start_one_hint_deadline_before_full,
    ),
    (
        "an_early_hint_targets_own_work_s_ram_target",
        an_early_hint_targets_own_work_s_ram_target,
    ),
    (
        "a_compliant_tracked_worker_stays_within_its_target",
        a_compliant_tracked_worker_stays_within_its_target,
    ),
    (
        "performance_and_aggressive_hint_no_earlier_at_tracked",
        performance_and_aggressive_hint_no_earlier_at_tracked,
    ),
    (
        "performance_and_aggressive_take_no_step_for_a_floor_breach_at_either_level",
        performance_and_aggressive_take_no_step_for_a_floor_breach_at_either_level,
    ),
    (
        "a_drained_tracked_run_resumes_after_the_calm_window_above_the_floor",
        a_drained_tracked_run_resumes_after_the_calm_window_above_the_floor,
    ),
    (
        "an_early_hint_is_not_lifted_while_memory_is_unknown",
        an_early_hint_is_not_lifted_while_memory_is_unknown,
    ),
];

#[test]
#[ignore = "decision snapshot: needs CEDEGRID_DECISION_SNAPSHOT"]
fn decision_snapshot() {
    snapshot::check("tracked_ram", snapshot::scripted("tracked_ram", SNAPSHOT));
}
