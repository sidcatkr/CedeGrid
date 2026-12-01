//! What `observe` and `doctor` show (US8): one sample as JSON, and the doctor
//! text, both rendered from a decision.
use crate::config::Config;
use crate::contention::{ContentionMode, ResourceKind, YieldStep};
use crate::execution_model::{Actuator, ActuatorSettings, AllocationClass};
use crate::model::{Decision, Resources, Snapshot};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// A mode as people read it; Aggressive carries its caution label (004 FR-007).
fn shown(mode: ContentionMode) -> String {
    match mode {
        ContentionMode::Aggressive => "[Aggressive]".to_owned(),
        mode => mode.label().to_owned(),
    }
}

/// The mode whose rules a resource follows: memory follows Performance under Aggressive (004
/// FR-006).
pub fn behaves_as(kind: ResourceKind, mode: ContentionMode) -> ContentionMode {
    if kind.is_memory() && mode == ContentionMode::Aggressive {
        ContentionMode::Performance
    } else {
        mode
    }
}

/// A resource's mode as doctor heads its block: memory under Aggressive shows the mode it
/// follows, and the effective mode only when it differs.
fn mode_text(kind: ResourceKind, status: &crate::model::ResourceStatus) -> String {
    let follows = |mode: Option<ContentionMode>| mode.map(|mode| behaves_as(kind, mode));
    let (mode, effective) = (follows(status.mode), follows(status.effective_mode));
    let mut text = mode.map_or("unknown".to_owned(), shown);
    if status.mode == Some(ContentionMode::Aggressive) && mode != status.mode {
        text.push_str(" (Aggressive covers compute only)");
    }
    if effective != mode {
        let _ = write!(
            text,
            " (effective {})",
            effective.map_or("unknown".to_owned(), shown)
        );
    }
    text
}

/// One line per resource: mode, admission and the amounts that decide it.
fn overview(decision: &Decision) -> Vec<String> {
    let mut rows = vec![
        [
            "RESOURCE",
            "MODE",
            "ADMISSION",
            "OWN",
            "EXTERNAL",
            "TARGET SHARE",
        ]
        .map(str::to_owned)
        .to_vec(),
    ];
    for (key, status) in &decision.resources {
        let kind = key.kind();
        let value = |value: Option<u64>| value.map_or("-".to_owned(), |value| amount(kind, value));
        let mode = status.mode.map(|mode| behaves_as(kind, mode));
        rows.push(vec![
            key.to_string(),
            mode.map_or("unknown".to_owned(), shown),
            match &status.admission {
                Some(crate::contention::Admission::Open) => "open".to_owned(),
                Some(crate::contention::Admission::Held { .. }) => "held".to_owned(),
                Some(_) => "blocked".to_owned(),
                None => "-".to_owned(),
            },
            value(status.own.map(|(own, _)| own)),
            value(status.external),
            value(status.target_share),
        ]);
    }
    table(&rows, 2)
}

/// How long before `now_ms` a time in milliseconds since the epoch was, in plain units.
pub fn ago(at_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(at_ms) / 1000;
    match seconds {
        0..120 => format!("{seconds} s ago"),
        120..7200 => format!("{} min ago", seconds / 60),
        _ => format!("{} h ago", seconds / 3600),
    }
}

/// Own work's arrival on a compute resource and a row for each other account there: plain or
/// CedeGrid, its arrival, whether it came first, and whether admission holds for it in
/// Performance and Aggressive (006 FR-021). Empty where there is neither. Arrivals are shown
/// relative to `now_ms` where given, else in milliseconds since the epoch.
pub fn principals_text(status: &crate::model::ResourceStatus, now_ms: Option<u64>) -> Vec<String> {
    let mut lines = Vec::new();
    let arrival = |at: u64| now_ms.map_or(at.to_string(), |now| ago(at, now));
    if let Some(at) = status.own_arrival_unix_ms {
        lines.push(match now_ms {
            Some(now) => format!("  own work arrived {}", ago(at, now)),
            None => format!("  own arrival: {at} ms since the epoch"),
        });
    }
    if status.principals.is_empty() {
        return lines;
    }
    let yes = |on: bool| if on { "yes" } else { "no" }.to_owned();
    let mut rows = vec![
        ["UID", "KIND", "ARRIVAL", "FIRST", "PROTECTED", "HELD FOR"]
            .map(str::to_owned)
            .to_vec(),
    ];
    for principal in &status.principals {
        rows.push(vec![
            principal.uid.to_string(),
            if principal.cedegrid {
                "cedegrid"
            } else {
                "plain"
            }
            .to_owned(),
            match (principal.cedegrid, principal.arrival_unix_ms) {
                (false, _) => "-".to_owned(),
                (true, Some(at)) => arrival(at),
                (true, None) => "unknown".to_owned(),
            },
            yes(principal.first_comer),
            yes(principal.protected),
            yes(principal.held_for),
        ]);
    }
    lines.push("  other accounts:".to_owned());
    lines.extend(table(&rows, 4));
    lines
}

/// Rows in aligned columns, indented; trailing blank cells add no spaces.
pub fn table(rows: &[Vec<String>], indent: usize) -> Vec<String> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let mut line = " ".repeat(indent);
            for (column, cell) in row.iter().enumerate() {
                if column + 1 < row.len() {
                    let _ = write!(line, "{cell:<width$}   ", width = widths[column]);
                } else {
                    line.push_str(cell);
                }
            }
            line.trim_end().to_owned()
        })
        .collect()
}

/// Whether unprotected may start on this host, for `doctor`: what is missing and
/// how to fix each (004 FR-014, FR-015, FR-015a).
pub fn unprotected_text(
    gaps: &[crate::system_mode::Gap],
    runs: &[crate::execution_model::UnprotectedRun],
    unreadable: Option<&str>,
) -> String {
    let mut out = String::from("\nUnprotected\n");
    if gaps.is_empty() {
        out.push_str("  available: a run that sends both SDK fields may start unprotected\n");
    } else {
        out.push_str("  not available on this host\n");
        for gap in gaps {
            let _ = writeln!(out, "  - {}", gap.what);
            if !gap.fix.is_empty() {
                let _ = writeln!(out, "    fix: {}", gap.fix);
            }
        }
    }
    // Runs that started unprotected keep their grant until they end (004 FR-016).
    if let Some(reason) = unreadable {
        let _ = writeln!(out, "  running unprotected: unknown, {reason}");
    }
    let rows: Vec<Vec<String>> = runs
        .iter()
        .map(|run| {
            vec![
                "UNPROTECTED".to_owned(),
                run.task_id.clone(),
                run.started_unix_ms
                    .map_or("since an earlier start".to_owned(), |at| {
                        format!("since {}", crate::setup::utc_minute(at))
                    }),
            ]
        })
        .collect();
    for line in table(&rows, 2) {
        let _ = writeln!(out, "{line}");
    }
    out
}

/// Large numbers with a space between thousands.
pub fn group(value: u64) -> String {
    let digits = value.to_string();
    if value < 10_000 {
        return digits;
    }
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// An amount in the resource's units.
pub fn amount(kind: ResourceKind, value: u64) -> String {
    match kind {
        ResourceKind::Cpu => format!("{} m", group(value)),
        ResourceKind::Ram | ResourceKind::GpuMemory => format!("{} MiB", group(value)),
        ResourceKind::GpuCompute => format!("{value}/1000"),
    }
}

/// One `observe` sample, with `actions` and `exceptions` always present.
pub fn observation(snapshot: &Snapshot, decision: &Decision, id: Option<i64>) -> serde_json::Value {
    let mut decision = serde_json::to_value(decision).unwrap_or_default();
    if let Some(object) = decision.as_object_mut() {
        for key in ["actions", "exceptions"] {
            object.entry(key).or_insert_with(|| serde_json::json!([]));
        }
    }
    serde_json::json!({"observation_id": id, "snapshot": snapshot, "decision": decision})
}

/// The steps open to opportunistic work per resource with the configured
/// backend. Hints need a worker that reads resource targets, and only memory takes one; CPU and
/// GPU compute take no rate cap; a RAM cap needs a delegated leaf with `memory.high`; memory is
/// the only resource drained on its own.
pub fn available_steps(config: &Config) -> BTreeMap<&'static str, Vec<&'static str>> {
    let actuator = crate::actuation::RootlessActuator::new(&ActuatorSettings {
        class: AllocationClass::Opportunistic,
        requested: Resources::default(),
        period: std::time::Duration::from_millis(config.monitor.interval_ms),
        ram_noise_tolerance_mib: config.ram_cap_check().0,
        ram_calm_window: std::time::Duration::from_millis(config.ram_cap_check().1),
    });
    let authorized = |control: &str| {
        config.cgroup.enabled
            && config
                .cgroup
                .authorized_controls
                .iter()
                .any(|c| c == control)
    };
    ResourceKind::ALL
        .into_iter()
        .map(|kind| {
            let unavailable = actuator.unavailable(kind);
            let mut steps = Vec::new();
            if kind == ResourceKind::Cpu && authorized("cpu.weight") {
                steps.push("lower_share");
            }
            for (step, name) in [(YieldStep::Cap, "cap"), (YieldStep::Pause, "pause")] {
                if !unavailable.contains(&step) {
                    steps.push(name);
                }
            }
            if kind == ResourceKind::Ram && authorized("memory.high") {
                steps.push("cap");
            }
            // CPU and GPU compute are held back by whole tasks, which take no hint (FR-089).
            if kind.is_memory() {
                steps.extend(["hint", "drain"]);
            }
            (kind.name(), steps)
        })
        .collect()
}

/// The CPU pressure line (FR-072): external pressure, the only saturation
/// evidence, beside own and system-wide pressure, which are shown only.
fn psi_line(config: &Config, snapshot: &Snapshot) -> Option<String> {
    use crate::kernel::CpuPressureStatus;
    let pressure = snapshot.kernel.as_ref()?.cpu_pressure.as_ref()?;
    let percent = |value: Option<f64>| value.map_or("n/a".to_string(), |v| format!("{v:.1}%"));
    let shown = format!(
        "own {}, system {}",
        percent(pressure.own_some_avg10),
        percent(pressure.system_some_avg10)
    );
    Some(match pressure.status {
        CpuPressureStatus::Available => format!(
            "psi: external {} over {} cgroups (saturates above {}%), {shown}; a cgroup shared with own work never counts",
            percent(pressure.external_some_avg10),
            pressure.external_cgroups,
            config
                .contention
                .thresholds(ResourceKind::Cpu)
                .psi_some_percent
        ),
        CpuPressureStatus::SystemOnly => {
            format!("psi: system-wide only, no external evidence; {shown}")
        }
        CpuPressureStatus::Unknown => format!("psi: unknown, no evidence; {shown}"),
    })
}

/// Settings derived from others because they were not set, for `doctor` (FR-070); empty when
/// every one is set.
pub fn derived_text(config: &Config) -> String {
    let derived = config.derived_settings();
    if derived.is_empty() {
        return String::new();
    }
    let mut out = String::from("\nDerived settings\n");
    for (key, setting) in derived {
        let _ = writeln!(
            out,
            "  {key} = {} (derived: {})",
            setting.value, setting.rule
        );
    }
    out
}

/// How this host finds a run's descendants, for `doctor` (FR-083, FR-084): `lists` is
/// whether the kernel keeps `children` lists, `None` where descendants are not tracked.
pub fn descendants_text(lists: Option<bool>) -> String {
    let line = match lists {
        Some(true) => "tracked from /proc children lists",
        Some(false) => {
            "tracked by a scan of /proc each interval: this kernel keeps no children lists (CONFIG_PROC_CHILDREN)"
        }
        None => "not tracked on this platform: rootless runs need the single-process contract",
    };
    format!("\nDescendants\n  {line}\n")
}

/// A catalog sentence as the tail of a labeled line: first letter in lower case unless it
/// starts an acronym, and no closing period.
fn clause(text: &str) -> String {
    let text = text.trim().trim_end_matches('.');
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(first), Some(second)) if first.is_uppercase() && !second.is_uppercase() => {
            first.to_lowercase().chain(text.chars().skip(1)).collect()
        }
        _ => text.to_owned(),
    }
}

/// What a `held_back` cause keeps back, in plain words.
fn held_back_phrase(cause: &str) -> &'static str {
    match cause {
        "floor" => "kept free as the floor",
        "reserve" => "kept as the CPU reserve",
        "margin" => "kept as the idle margin",
        "contention" => "left to other users' demand",
        "contention_psi" => "left to other users' demand, from CPU pressure",
        "unknown" => "while use is unknown",
        "peak" => "for other users' recent peak",
        "noise_tolerance" => "for GPU memory noise",
        "cooldown" => "until the cooldown ends",
        "backoff" => "for the backoff after a reclaim",
        "charge_shortfall" => "charged to runs beyond their use",
        _ => "held back",
    }
}

/// The doctor text with catalog codes and the developer sections (legacy GPU keys, available
/// steps, node reasons, CPU pressure), as `doctor --text --verbose` prints it.
pub fn doctor_text(
    config: &Config,
    snapshot: &Snapshot,
    decision: &Decision,
    warnings: &[String],
) -> String {
    render(config, snapshot, decision, warnings, true)
}

/// The doctor text in plain words, as `doctor --text` prints it: per resource its mode, usage,
/// target share, admission and what is held back, then floors and caution options.
pub fn doctor_plain_text(
    config: &Config,
    snapshot: &Snapshot,
    decision: &Decision,
    warnings: &[String],
) -> String {
    render(config, snapshot, decision, warnings, false)
}

fn render(
    config: &Config,
    snapshot: &Snapshot,
    decision: &Decision,
    warnings: &[String],
    verbose: bool,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "CedeGrid doctor");
    let _ = writeln!(out);
    let mut host = format!(
        "{} CPU, {} RAM",
        amount(ResourceKind::Cpu, snapshot.cpu_capacity_millicores),
        amount(ResourceKind::Ram, snapshot.total_ram_mib)
    );
    for gpu in &snapshot.gpus {
        let _ = write!(
            host,
            ", {} {}",
            gpu.uuid,
            amount(ResourceKind::GpuMemory, gpu.total_memory_mib)
        );
    }
    let header = [
        ("Host", host),
        ("Default mode", shown(config.contention.default_mode)),
        (
            "Node cap",
            decision.max_mode.map_or("none".to_owned(), shown),
        ),
    ];
    for line in table(&header.map(|(key, value)| vec![key.to_owned(), value]), 2) {
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(out);
    for line in overview(decision) {
        let _ = writeln!(out, "{line}");
    }
    // Doctor evaluates one sample with no history, so a cooldown it shows is its own start.
    if !verbose
        && decision.resources.values().any(|status| {
            status
                .admission
                .as_ref()
                .and_then(|admission| admission.code())
                == Some("admission_cooling_down")
        })
    {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "  Doctor looks once, so each resource starts in its cooldown; cedegrid top shows the agent's view."
        );
    }
    for (key, status) in &decision.resources {
        let kind = key.kind();
        let _ = writeln!(out);
        let _ = writeln!(out, "{key}: {}", mode_text(kind, status));
        let mut usage = Vec::new();
        if let Some((own, upper)) = status.own {
            usage.push(if upper > own {
                format!("own {} to {}", amount(kind, own), amount(kind, upper))
            } else {
                format!("own {}", amount(kind, own))
            });
        }
        if let Some(external) = status.external {
            usage.push(format!("external {}", amount(kind, external)));
        }
        if let Some(unattributed) = status.unattributed {
            usage.push(format!("unattributed {}", amount(kind, unattributed)));
        }
        if let Some(cedegrid) = status.cedegrid {
            usage.push(format!("in use (CedeGrid) {}", amount(kind, cedegrid)));
        }
        if let Some(target) = status.target_share {
            usage.push(format!("target share {}", amount(kind, target)));
        }
        if !usage.is_empty() {
            let _ = writeln!(out, "  {}", usage.join(", "));
        }
        if verbose
            && *key == crate::contention::ResourceKey::Cpu
            && let Some(line) = psi_line(config, snapshot)
        {
            let _ = writeln!(out, "  {line}");
        }
        if let Some(admission) = &status.admission {
            match admission.code() {
                Some(code) => {
                    let state = if matches!(admission, crate::contention::Admission::Held { .. }) {
                        "held"
                    } else {
                        "blocked"
                    };
                    let reason = admission.reason().unwrap_or_default();
                    let _ = if verbose {
                        writeln!(out, "  admission {state}: {code}: {reason}")
                    } else {
                        writeln!(out, "  admission {state}: {}", clause(reason))
                    };
                }
                None => {
                    let _ = writeln!(out, "  admission open");
                }
            }
        }
        for action in decision
            .actions
            .iter()
            .filter(|action| &action.resource == key)
        {
            let target = action.target.map_or(String::new(), |target| {
                format!(" to {}", amount(kind, target))
            });
            let cause = serde_json::to_value(action.cause)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default();
            let _ = if verbose {
                writeln!(
                    out,
                    "  step {}{target} on {}: {cause}",
                    action.code, action.allocation_id
                )
            } else {
                writeln!(
                    out,
                    "  step on {}: {}{target} ({})",
                    action.allocation_id,
                    action
                        .code
                        .strip_prefix("yield_step_")
                        .unwrap_or(&action.code)
                        .replace('_', " "),
                    cause.replace('_', " ")
                )
            };
        }
        for reason in &status.reasons {
            let _ = if verbose {
                writeln!(out, "  reason {}: {}", reason.code, reason.text)
            } else {
                writeln!(out, "  note: {}", clause(&reason.text))
            };
        }
        let now = (!verbose).then_some(snapshot.observed_at_unix_ms);
        for line in principals_text(status, now) {
            let _ = writeln!(out, "{line}");
        }
        if let Some(held) = &status.held_back {
            let share = |cause: &str| {
                held.percent
                    .get(cause)
                    .map_or(String::new(), |percent| format!(" ({:.1}%)", percent.0))
            };
            // An ancestor ceiling limits the scope itself, so it gets its own line.
            if held.ceiling > 0 {
                let _ = writeln!(
                    out,
                    "  ceiling: {}{}",
                    amount(kind, held.ceiling),
                    share("ceiling")
                );
            }
            let causes: Vec<String> = held
                .causes()
                .into_iter()
                .filter(|(cause, _)| *cause != "ceiling")
                .map(|(cause, value)| {
                    if verbose {
                        format!("{cause} {}{}", amount(kind, value), share(cause))
                    } else {
                        format!(
                            "{}{} {}",
                            amount(kind, value),
                            share(cause),
                            held_back_phrase(cause)
                        )
                    }
                })
                .collect();
            let _ = writeln!(
                out,
                "  held back: {}",
                if causes.is_empty() {
                    "nothing".into()
                } else {
                    causes.join(", ")
                }
            );
            match &held.compute_path {
                Some(path) if verbose => {
                    let _ = writeln!(out, "  compute path: {}", path.code());
                }
                Some(crate::model::ComputePath::Unknown { reason, .. }) => {
                    let _ = writeln!(out, "  other users' GPU use: unknown, {}", clause(reason));
                }
                _ => {}
            }
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Floors");
    let floors = config.floors(snapshot);
    let floor = |name: String, status: &crate::config::FloorStatus| {
        vec![
            name,
            format!("{} MiB", group(status.configured_mib)),
            format!("{} MiB", group(status.minimum_mib)),
            format!("{} MiB", group(status.effective_mib)),
            if status.raised {
                "raised to twice the minimum".to_owned()
            } else {
                String::new()
            },
        ]
    };
    let mut rows = vec![
        ["", "CONFIGURED", "MINIMUM", "EFFECTIVE", ""]
            .map(str::to_owned)
            .to_vec(),
        floor("RAM floor".into(), &floors.ram),
    ];
    for (uuid, status) in &floors.gpus {
        rows.push(floor(format!("{uuid} floor"), status));
    }
    for line in table(&rows, 2) {
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Caution options");
    let details = config.caution_details(snapshot);
    if details.is_empty() {
        let _ = writeln!(out, "  none");
    }
    for detail in details {
        let settings: Vec<String> = detail
            .settings
            .iter()
            .map(|setting| format!("{} = {}", setting.key, setting.value))
            .collect();
        let _ = writeln!(out, "  [caution] {}: {}", detail.name, settings.join(", "));
    }
    if verbose {
        verbose_sections(&mut out, config, decision);
    }
    if !warnings.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Config warnings");
        for warning in warnings {
            let _ = writeln!(out, "  {warning}");
        }
    }
    out
}

/// Legacy GPU keys, the steps the backend offers and the node's reasons with their codes.
fn verbose_sections(out: &mut String, config: &Config, decision: &Decision) {
    let _ = writeln!(out);
    let _ = writeln!(out, "Legacy GPU keys");
    let legacy = config.legacy_gpu();
    let _ = writeln!(
        out,
        "  gpu.execution_mode = {}: {}",
        serde_json::to_value(legacy.execution_mode)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default(),
        legacy.interpretation
    );
    for warning in &legacy.warnings {
        let _ = writeln!(out, "  {warning}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Available steps");
    for (resource, steps) in available_steps(config) {
        let _ = writeln!(out, "  {resource}: {}", steps.join(", "));
    }
    if !decision.reason_codes.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Node reasons");
        for reason in &decision.reason_codes {
            let _ = writeln!(out, "  {}: {}", reason.code, reason.text);
        }
    }
}

/// One `doctor` check (003 FR-071): passed or failed, what was found, and for a failure a
/// one-line fix. A check this platform cannot provide is not passed and is marked as a
/// platform limit, with no fix.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Check {
    pub name: String,
    pub passed: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub platform_limit: bool,
}

impl Check {
    fn new(name: &str, passed: bool, detail: impl Into<String>, fix: Option<&str>) -> Self {
        Self {
            name: name.to_owned(),
            passed,
            detail: detail.into(),
            fix: (!passed).then(|| fix.unwrap_or("see the line above").to_owned()),
            platform_limit: false,
        }
    }

    fn limit(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            passed: false,
            detail: detail.into(),
            fix: None,
            platform_limit: true,
        }
    }
}

/// What `doctor`'s checks read besides the sample: the effective user ID (None where the
/// platform has none), whether the state directory admits the storage profile and the file
/// system it is on, the control level with its reason once detected, and whether `/proc`
/// hides other users' processes.
#[derive(Debug, Clone, Default)]
pub struct CheckInputs {
    pub euid: Option<u32>,
    pub storage_admitted: bool,
    pub storage_filesystem: String,
    pub level: Option<(String, String)>,
    pub proc_hidden: Option<bool>,
}

/// `doctor`'s checklist (003 FR-071, SC-010): the user it runs as (FR-082), the control level and
/// why, the state storage, the contention evidence this host gives (FR-050) and GPU telemetry.
pub fn doctor_checks(config: &Config, snapshot: &Snapshot, inputs: &CheckInputs) -> Vec<Check> {
    let mut checks = vec![match inputs.euid {
        Some(0) => Check::new(
            "user",
            false,
            "root",
            Some("run the same command as your own user, without sudo"),
        ),
        Some(uid) => Check::new("user", true, format!("ID {uid}, not root"), None),
        None => Check::limit("user", "this platform has no root account"),
    }];
    if let Some((level, reason)) = &inputs.level {
        checks.push(Check::new(
            "control level",
            true,
            format!("{level} ({reason})"),
            None,
        ));
    }
    let on = match inputs.storage_filesystem.as_str() {
        "" => String::new(),
        filesystem => format!(" on {filesystem}"),
    };
    checks.push(Check::new(
        "state storage",
        inputs.storage_admitted,
        if inputs.storage_admitted {
            format!("{}{on}", config.state_dir.display())
        } else {
            format!(
                "{}{on}, which the {} storage profile does not accept",
                config.state_dir.display(),
                serde_json::to_value(config.storage_profile)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default()
            )
        },
        Some("set storage_profile to one this file system supports, or move state_dir to a local disk"),
    ));
    let pressure = snapshot
        .kernel
        .as_ref()
        .and_then(|kernel| kernel.cpu_pressure.as_ref())
        .is_some_and(|pressure| pressure.status == crate::kernel::CpuPressureStatus::Available);
    checks.push(match (cfg!(target_os = "linux"), inputs.proc_hidden) {
        (true, Some(false)) => Check::new(
            "contention evidence",
            true,
            "per user: each user's run-queue wait and CPU",
            None,
        ),
        (true, Some(true)) if pressure => Check::new(
            "contention evidence",
            true,
            "host level: /proc hides other users' processes, so CPU pressure stands in",
            None,
        ),
        (true, _) => Check::new(
            "contention evidence",
            false,
            "none: other users' processes cannot be read and CPU pressure is not available",
            Some("ask the administrator to mount /proc without hidepid, or use a kernel with PSI"),
        ),
        (false, _) => Check::limit(
            "contention evidence",
            "other users' CPU demand is read on Linux only",
        ),
    });
    checks.push(match snapshot.gpu_inventory {
        crate::model::CapabilityStatus::Available => Check::new(
            "GPU telemetry",
            true,
            format!("{} device(s) through NVML", snapshot.gpus.len()),
            None,
        ),
        crate::model::CapabilityStatus::Unsupported => {
            Check::new("GPU telemetry", true, "no NVIDIA GPU on this host", None)
        }
        _ => Check::new(
            "GPU telemetry",
            false,
            "NVML cannot be read",
            Some("install the NVIDIA driver, which provides the NVML library"),
        ),
    });
    checks
}

/// The checklist as text: ✓, ✗ or - (a platform limit) per check, or `[ok]`, `[fail]` and
/// `[n/a]` where `plain`, with each failure's fix on the next line.
pub fn checks_text(checks: &[Check], plain: bool) -> String {
    let mut out = String::from("\nChecks\n");
    for check in checks {
        let mark = match (check.platform_limit, check.passed, plain) {
            (true, _, false) => "-",
            (true, _, true) => "[n/a]",
            (false, true, false) => "\u{2713}",
            (false, false, false) => "\u{2717}",
            (false, true, true) => "[ok]",
            (false, false, true) => "[fail]",
        };
        let _ = writeln!(out, "  {mark} {}: {}", check.name, check.detail);
        if let Some(fix) = &check.fix {
            let _ = writeln!(out, "      fix: {fix}");
        }
    }
    out
}

/// Whether check marks fall back to `[ok]` and `[fail]`: under `NO_COLOR`, or where the locale
/// does not say UTF-8.
pub fn plain_marks() -> bool {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let utf8 = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        });
    no_color || !utf8
}
