//! `cedegrid top` (003 US2, FR-013, contracts/cli.md): host resources, this account's runs and
//! the reason for each step, as this account's local agent reports them each monitor interval.
//! It only reads: it never starts an agent and never acts on any process (FR-014).

use crate::tui_style::Palette;
use anyhow::Result;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::BTreeMap;

/// `cedegrid top [--json [--follow]]`.
#[derive(Debug, clap::Args)]
pub struct TopArgs {
    /// Print the agent's snapshot as one JSON object; with --follow, one per line.
    #[arg(long)]
    pub json: bool,
    /// Keep printing one snapshot per monitor interval until interrupted.
    #[arg(long)]
    pub follow: bool,
}

/// The code for a viewer that finds no agent answering.
pub const NO_AGENT: &str = "ERR_CEDEGRID_NO_AGENT";
/// The code for every other failure of the viewer itself.
pub const TOP_ERROR: &str = "ERR_CEDEGRID_TOP";

const UNKNOWN: &str = "unknown";

/// One snapshot from the agent. Every field is optional and a field of an unexpected type reads
/// as missing, so a change in the agent's shape shows as unknown instead of breaking the viewer.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    #[serde(deserialize_with = "lenient")]
    pub observed_at_unix_ms: Option<u64>,
    /// The agent's monitor interval, which sets how often `--follow` asks again.
    #[serde(deserialize_with = "lenient")]
    pub interval_ms: Option<u64>,
    /// The agent's level, which every one of its runs shares.
    #[serde(deserialize_with = "lenient")]
    pub control_level: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub control_reason: Option<String>,
    /// Missing until the agent's first interval.
    #[serde(deserialize_with = "lenient")]
    pub host: Option<Host>,
    #[serde(deserialize_with = "lenient_list")]
    pub runs: Vec<Run>,
    #[serde(deserialize_with = "lenient_list")]
    pub reasons: Vec<Reason>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Host {
    #[serde(deserialize_with = "lenient")]
    pub cpu_capacity_millicores: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    pub cpu_busy_millicores: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    pub ram_total_mib: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    pub ram_available_mib: Option<u64>,
    #[serde(deserialize_with = "lenient_list")]
    pub gpus: Vec<Gpu>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Gpu {
    #[serde(deserialize_with = "lenient")]
    pub uuid: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub memory_total_mib: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    pub memory_used_mib: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    pub utilization_percent: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Run {
    #[serde(deserialize_with = "lenient")]
    pub run_id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub state: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub exit_code: Option<i32>,
    #[serde(deserialize_with = "lenient")]
    pub signal: Option<i32>,
    /// Resource kind to mode; present only while the run is not over.
    #[serde(deserialize_with = "lenient")]
    pub modes: BTreeMap<String, String>,
    #[serde(deserialize_with = "lenient")]
    pub usage: Option<Usage>,
    /// Why `usage` is unknown.
    #[serde(deserialize_with = "lenient")]
    pub usage_unknown: Option<String>,
    #[serde(deserialize_with = "lenient_list")]
    pub steps: Vec<Step>,
    #[serde(deserialize_with = "lenient")]
    pub granted_cores: Option<Vec<u32>>,
    /// Flags as the agent sends them: objects with a `kind` and its details.
    #[serde(deserialize_with = "lenient_list")]
    pub flags: Vec<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Usage {
    #[serde(deserialize_with = "lenient")]
    pub cpu_millicores: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    pub ram_mib: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    pub gpu_memory_mib: BTreeMap<String, u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Step {
    #[serde(deserialize_with = "lenient")]
    pub resource: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub step: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub code: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub target: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Reason {
    #[serde(deserialize_with = "lenient")]
    pub code: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub text: Option<String>,
}

/// A field that does not read as `T` reads as its default (missing, or empty).
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// A list whose items each read leniently, so one odd item does not hide the others.
fn lenient_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Array(items) => items
            .into_iter()
            .map(|item| serde_json::from_value(item).unwrap_or_default())
            .collect(),
        _ => Vec::new(),
    })
}

/// How a line is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Title,
    Caution,
    Refusal,
    Dim,
}

impl Tone {
    fn style(self, palette: Palette) -> Style {
        match self {
            Tone::Plain => Style::default(),
            Tone::Title => palette.title(),
            Tone::Caution => palette.caution(),
            Tone::Refusal => palette.refusal(),
            Tone::Dim => palette.dim(),
        }
    }
}

/// The view's lines, the same on the screen and in plain output. `now_ms` dates the snapshot's
/// age; a starved flag's duration counts to the snapshot's own time when it has one.
pub fn view(snapshot: &Snapshot, now_ms: u64) -> Vec<(Tone, String)> {
    view_at(snapshot, now_ms, usize::MAX)
}

/// The view for a terminal `columns` wide: a reason or flag longer than that wraps at a
/// word, under its own text; the tables of runs keep their width.
pub fn view_at(snapshot: &Snapshot, now_ms: u64, columns: usize) -> Vec<(Tone, String)> {
    let mut lines = vec![(Tone::Title, "cedegrid top".to_owned())];
    let mut labeled: Vec<(&str, String)> = Vec::new();
    if snapshot.host.is_some() {
        labeled.push(("Observed", observed(snapshot.observed_at_unix_ms, now_ms)));
    }
    let level = level_name(snapshot.control_level.as_deref());
    labeled.push((
        "Control level",
        match snapshot.control_reason.as_deref().filter(|r| !r.is_empty()) {
            Some(reason) => format!("{level}: {reason}"),
            None => level,
        },
    ));
    if let Some(host) = &snapshot.host {
        labeled.push((
            "CPU",
            format!(
                "busy {} of {} cores",
                known(host.cpu_busy_millicores, cores),
                known(host.cpu_capacity_millicores, cores)
            ),
        ));
        let used = host
            .ram_total_mib
            .zip(host.ram_available_mib)
            .map(|(total, available)| total.saturating_sub(available));
        labeled.push((
            "RAM",
            format!(
                "used {} of {} MiB",
                known(used, |mib| mib.to_string()),
                known(host.ram_total_mib, |mib| mib.to_string())
            ),
        ));
        if host.gpus.is_empty() {
            labeled.push(("GPU", "none".to_owned()));
        }
        for gpu in &host.gpus {
            labeled.push((
                "GPU",
                format!(
                    "{}: busy {}, memory used {} of {} MiB",
                    gpu.uuid.as_deref().unwrap_or("unknown GPU"),
                    known(gpu.utilization_percent, |percent| format!("{percent}%")),
                    known(gpu.memory_used_mib, |mib| mib.to_string()),
                    known(gpu.memory_total_mib, |mib| mib.to_string())
                ),
            ));
        }
    }
    let width = labeled
        .iter()
        .map(|(label, _)| label.len())
        .max()
        .unwrap_or(0)
        + 2;
    for (label, value) in labeled {
        lines.push((Tone::Plain, format!("{label:width$}{value}")));
    }
    if snapshot.host.is_none() {
        lines.push((
            Tone::Dim,
            "waiting for the agent's first interval".to_owned(),
        ));
    }

    lines.push((Tone::Plain, String::new()));
    if snapshot.runs.is_empty() {
        lines.push((Tone::Plain, "no runs".to_owned()));
    } else {
        // RUN, STATE, CPU and STEP come first, so an 80-column terminal still shows them.
        let mut rows = vec![(
            Tone::Title,
            [
                "RUN", "STATE", "CPU", "RAM", "GPU MEM", "STEP", "RESOURCE", "REASON", "CORES",
                "MODES",
            ]
            .map(str::to_owned)
            .to_vec(),
        )];
        let waiting = waiting_phrase(
            snapshot
                .reasons
                .iter()
                .filter_map(|reason| reason.code.as_deref()),
        );
        for run in &snapshot.runs {
            rows.extend(run_rows(run, &waiting));
        }
        lines.extend(table(rows, ""));
    }

    let reasons = reason_lines(snapshot);
    if !reasons.is_empty() {
        lines.push((Tone::Plain, String::new()));
        lines.push((Tone::Title, "Reasons".to_owned()));
        lines.extend(wrapped(table(reasons, "  "), columns));
    }

    let reference = snapshot.observed_at_unix_ms.unwrap_or(now_ms);
    let mut flags = Vec::new();
    for run in &snapshot.runs {
        let id = run_id(run);
        for flag in run.flags.iter().filter(|flag| !flag.is_null()) {
            flags.push((Tone::Caution, vec![id.clone(), flag_text(flag, reference)]));
        }
        if run.usage.is_none()
            && let Some(why) = run.usage_unknown.as_deref().filter(|why| !why.is_empty())
        {
            flags.push((
                Tone::Caution,
                vec![id.clone(), format!("usage unknown: {why}")],
            ));
        }
    }
    if !flags.is_empty() {
        lines.push((Tone::Plain, String::new()));
        lines.push((Tone::Title, "Flags".to_owned()));
        lines.extend(wrapped(table(flags, "  "), columns));
    }
    // The agent's text never reaches the terminal as control characters.
    for (_, text) in &mut lines {
        if text.chars().any(char::is_control) {
            *text = text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
        }
    }
    lines
}

/// One snapshot as plain text, as `top -b` prints it: no escape sequence of any kind.
pub fn plain(snapshot: &Snapshot, now_ms: u64) -> String {
    let mut text = String::new();
    for (_, line) in view(snapshot, now_ms) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// How long `--follow` waits between requests: the agent's monitor interval, else 1 s. The floor
/// keeps a bad value from turning the viewer into a busy loop.
pub fn refresh_interval(snapshot: &Snapshot) -> std::time::Duration {
    let ms = snapshot
        .interval_ms
        .filter(|ms| *ms > 0)
        .unwrap_or(1000)
        .max(100);
    std::time::Duration::from_millis(ms)
}

/// Draws the live view: the snapshot's lines, then the keys that quit on the last row.
pub fn draw(frame: &mut Frame, snapshot: &Snapshot, now_ms: u64, palette: Palette) {
    let area = frame.area();
    let lines: Vec<Line> = view_at(snapshot, now_ms, usize::from(area.width))
        .into_iter()
        .map(|(tone, text)| Line::styled(text, tone.style(palette)))
        .collect();
    let body = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    frame.render_widget(Paragraph::new(lines), body);
    if area.height > 1 {
        let hint = Rect {
            y: area.bottom() - 1,
            height: 1,
            ..area
        };
        frame.render_widget(
            Paragraph::new(Line::styled("q, Esc or Ctrl-C quits", palette.dim())),
            hint,
        );
    }
}

/// A run's ID as `ps` shows it: `run-` and the first 8 hex characters, which `logs` and
/// `stop` accept as a unique prefix. Other IDs show whole.
fn run_id(run: &Run) -> String {
    match run.run_id.as_deref() {
        None => UNKNOWN.to_owned(),
        Some(id) if id.starts_with("run-") => id.chars().take(12).collect(),
        Some(id) => id.to_owned(),
    }
}

/// A run's row, then one row for each further step.
fn run_rows(run: &Run, waiting: &str) -> Vec<(Tone, Vec<String>)> {
    let mut state = run
        .state
        .as_deref()
        .map_or_else(|| UNKNOWN.to_owned(), words);
    if let Some(code) = run.exit_code {
        state.push_str(&format!(" (exit {code})"));
    } else if let Some(signal) = run.signal {
        state.push_str(&format!(" (signal {signal})"));
    }
    let tone = match run.state.as_deref() {
        Some("failed") => Tone::Refusal,
        Some("needs_reconciliation") => Tone::Caution,
        _ => Tone::Plain,
    };
    let starting = run.state.as_deref() == Some("starting");
    let over = matches!(run.state.as_deref(), Some("stopped" | "failed"));
    let (cpu, ram, gpu) = match &run.usage {
        // A run that has not started, or is over, uses nothing; unknown is for a measurement that
        // failed.
        None if starting || over => ("-".to_owned(), "-".to_owned(), "-".to_owned()),
        None => (UNKNOWN.to_owned(), UNKNOWN.to_owned(), UNKNOWN.to_owned()),
        Some(usage) => (
            known(usage.cpu_millicores, |m| format!("{} cores", cores(m))),
            known(usage.ram_mib, |mib| format!("{mib} MiB")),
            if usage.gpu_memory_mib.is_empty() {
                "-".to_owned()
            } else {
                format!(
                    "{} MiB",
                    usage
                        .gpu_memory_mib
                        .values()
                        .fold(0u64, |sum, mib| sum.saturating_add(*mib))
                )
            },
        ),
    };
    let granted = match &run.granted_cores {
        None => "-".to_owned(),
        Some(list) if list.is_empty() => "none".to_owned(),
        Some(list) => core_ranges(list),
    };
    let steps: Vec<[String; 3]> = if run.steps.is_empty() && starting {
        vec![["none".to_owned(), "-".to_owned(), waiting.to_owned()]]
    } else if run.steps.is_empty() {
        vec![["none".to_owned(), "-".to_owned(), "-".to_owned()]]
    } else {
        run.steps
            .iter()
            .map(|step| {
                [
                    step_text(step),
                    step.resource
                        .as_deref()
                        .map_or_else(|| UNKNOWN.to_owned(), resource_name),
                    step.code.clone().unwrap_or_else(|| "-".to_owned()),
                ]
            })
            .collect()
    };
    let head = [run_id(run), state, cpu, ram, gpu];
    let tail = [granted, modes_text(&run.modes)];
    steps
        .into_iter()
        .enumerate()
        .map(|(index, step)| {
            // Further steps leave the run's own cells empty.
            let row = if index == 0 {
                head.iter()
                    .cloned()
                    .chain(step)
                    .chain(tail.iter().cloned())
                    .collect()
            } else {
                vec![String::new(); head.len()]
                    .into_iter()
                    .chain(step)
                    .collect()
            };
            (tone, row)
        })
        .collect()
}

/// Why a run that has not started waits, in a few plain words, from the reasons the agent's
/// last decision gave; the Reasons section below says more.
pub fn waiting_phrase<'a>(codes: impl IntoIterator<Item = &'a str>) -> String {
    let codes: Vec<&str> = codes.into_iter().collect();
    let phrase = [
        ("cpu_usage_unknown", "waiting for CPU measurement"),
        ("admission_measurement_unknown", "waiting for a measurement"),
        ("admission_floor_breached", "waiting for free memory"),
        (
            "admission_own_work_yielding",
            "waiting while own work gives way",
        ),
        (
            "admission_over_own_target",
            "waiting for own work to shrink",
        ),
        ("admission_draining", "waiting: the host is draining"),
        ("admission_spool_exhausted", "waiting for spool space"),
        ("cooldown_pending", "waiting for the cooldown"),
        ("admission_cooling_down", "waiting for the cooldown"),
        ("admission_reclaim_backoff", "waiting for the cooldown"),
    ]
    .into_iter()
    .find(|(code, _)| codes.contains(code))
    .map_or("waiting for room to start", |(_, phrase)| phrase);
    phrase.to_owned()
}

/// Each reason code the steps name, then any other the agent sent, with its text.
fn reason_lines(snapshot: &Snapshot) -> Vec<(Tone, Vec<String>)> {
    let mut codes: Vec<&str> = Vec::new();
    let named = snapshot
        .runs
        .iter()
        .flat_map(|run| run.steps.iter().filter_map(|step| step.code.as_deref()));
    let sent = snapshot
        .reasons
        .iter()
        .filter_map(|reason| reason.code.as_deref());
    for code in named.chain(sent) {
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    codes
        .into_iter()
        .map(|code| {
            let text = snapshot
                .reasons
                .iter()
                .filter(|reason| reason.code.as_deref() == Some(code))
                .find_map(|reason| reason.text.as_deref())
                .or_else(|| crate::contention::reason_text(code))
                .unwrap_or("no description");
            (Tone::Plain, vec![code.to_owned(), text.to_owned()])
        })
        .collect()
}

/// Two-column lines wrapped at a word to `width`, each further line under the second column's
/// start. A word longer than the room left keeps a line of its own.
fn wrapped(lines: Vec<(Tone, String)>, width: usize) -> Vec<(Tone, String)> {
    let mut out = Vec::new();
    for (tone, line) in lines {
        if line.chars().count() <= width {
            out.push((tone, line));
            continue;
        }
        // The second column starts after the indent, the first cell and its padding.
        let chars: Vec<char> = line.chars().collect();
        let indent = chars.iter().take_while(|c| **c == ' ').count();
        let cell = chars[indent..].iter().take_while(|c| **c != ' ').count();
        let pad = chars[indent + cell..]
            .iter()
            .take_while(|c| **c == ' ')
            .count();
        let hang = indent + cell + pad;
        let head: String = chars[..hang].iter().collect();
        let text: String = chars[hang..].iter().collect();
        let mut current = head;
        let mut empty = true;
        for word in text.split(' ').filter(|word| !word.is_empty()) {
            let length = current.chars().count() + usize::from(!empty) + word.chars().count();
            if !empty && length > width {
                out.push((tone, std::mem::replace(&mut current, " ".repeat(hang))));
                empty = true;
            }
            if !empty {
                current.push(' ');
            }
            current.push_str(word);
            empty = false;
        }
        out.push((tone, current));
    }
    out
}

/// Aligned columns, two spaces apart, each line starting with `indent`.
fn table(rows: Vec<(Tone, Vec<String>)>, indent: &str) -> Vec<(Tone, String)> {
    let columns = rows.iter().map(|(_, row)| row.len()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|(_, row)| row.get(column))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    rows.into_iter()
        .map(|(tone, row)| {
            let mut line = indent.to_owned();
            for (column, cell) in row.iter().enumerate() {
                if column > 0 {
                    line.push_str("  ");
                }
                line.push_str(cell);
                let pad = widths[column].saturating_sub(cell.chars().count());
                line.extend(std::iter::repeat_n(' ', pad));
            }
            (tone, line.trim_end().to_owned())
        })
        .collect()
}

/// A known value through `show`, or "unknown": unknown is never shown as zero.
fn known<T>(value: Option<T>, show: impl FnOnce(T) -> String) -> String {
    value.map_or_else(|| UNKNOWN.to_owned(), show)
}

/// Millicores as cores with two decimals.
fn cores(millicores: u64) -> String {
    format!("{}.{:02}", millicores / 1000, millicores % 1000 / 10)
}

/// An identifier as words: `needs_reconciliation` reads "needs reconciliation".
fn words(name: &str) -> String {
    name.replace('_', " ")
}

fn level_name(level: Option<&str>) -> String {
    match level {
        Some("full") => "Full".to_owned(),
        Some("tracked") => "Tracked".to_owned(),
        Some("system") => "System mode".to_owned(),
        Some(other) => words(other),
        None => UNKNOWN.to_owned(),
    }
}

fn mode_label(mode: &str) -> String {
    match mode {
        "yield_first" => "Yield First".to_owned(),
        "neutral" => "Neutral".to_owned(),
        "performance" => "Performance".to_owned(),
        "aggressive" => "Aggressive".to_owned(),
        other => words(other),
    }
}

fn kind_label(kind: &str) -> String {
    match kind {
        "cpu" => "CPU".to_owned(),
        "ram" => "RAM".to_owned(),
        "gpu_compute" => "GPU compute".to_owned(),
        "gpu_memory" => "GPU memory".to_owned(),
        other => words(other),
    }
}

/// One mode when every resource has the same, else each resource's mode.
fn modes_text(modes: &BTreeMap<String, String>) -> String {
    let mut values = modes.values();
    let Some(first) = values.next() else {
        return "-".to_owned();
    };
    if values.all(|mode| mode == first) {
        return mode_label(first);
    }
    const ORDER: [&str; 4] = ["cpu", "ram", "gpu_compute", "gpu_memory"];
    let mut kinds: Vec<&String> = modes.keys().collect();
    kinds.sort_by_key(|kind| {
        ORDER
            .iter()
            .position(|known| known == kind)
            .unwrap_or(ORDER.len())
    });
    kinds
        .into_iter()
        .map(|kind| format!("{} {}", kind_label(kind), mode_label(&modes[kind])))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `cpu`, `ram`, `gpu_memory:<uuid>` or `gpu_compute:<uuid>` as people read it.
fn resource_name(resource: &str) -> String {
    match resource.split_once(':') {
        Some((kind, device)) => format!("{} {device}", kind_label(kind)),
        None => kind_label(resource),
    }
}

/// The step and, when it has one, its target in the resource's unit.
fn step_text(step: &Step) -> String {
    let name = step
        .step
        .as_deref()
        .map_or_else(|| UNKNOWN.to_owned(), words);
    let Some(target) = step.target else {
        return name;
    };
    let kind = step
        .resource
        .as_deref()
        .map(|resource| resource.split(':').next().unwrap_or(resource));
    match kind {
        Some("cpu") => format!("{name} to {} cores", cores(target)),
        Some("ram" | "gpu_memory") => format!("{name} to {target} MiB"),
        _ => format!("{name} to {target}"),
    }
}

/// CPU IDs as ranges: 0, 1, 2, 3 and 8 read "0-3,8".
fn core_ranges(list: &[u32]) -> String {
    let mut ids = list.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut parts = Vec::new();
    let mut index = 0;
    while index < ids.len() {
        let start = ids[index];
        let mut end = start;
        while index + 1 < ids.len() && ids[index + 1] == end + 1 {
            index += 1;
            end = ids[index];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        index += 1;
    }
    parts.join(",")
}

/// When the snapshot was taken, in UTC, and how long ago.
fn observed(at_ms: Option<u64>, now_ms: u64) -> String {
    match at_ms {
        None => UNKNOWN.to_owned(),
        Some(at) if now_ms >= at => format!("{}, {} ago", utc(at), duration(now_ms - at)),
        Some(at) => utc(at),
    }
}

/// A Unix time in milliseconds as `YYYY-MM-DD HH:MM:SS UTC`.
fn utc(ms: u64) -> String {
    let seconds = ms / 1000;
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX / 2);
    let rest = seconds % 86_400;
    // Days to a civil date (Howard Hinnant's algorithm), with no time zone database.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// A duration as `45 s`, `4 min 10 s`, `2 h 5 min` or `3 d 4 h`.
fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min {} s", seconds / 60, seconds % 60),
        3600..86_400 => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{} d {} h", seconds / 86_400, seconds % 86_400 / 3600),
    }
}

fn flag_kind(kind: &str) -> String {
    match kind {
        "possibly_misdirected" => "possibly misdirected affinity change".to_owned(),
        other => words(other),
    }
}

/// A flag as one readable phrase. The agent's kinds read as their own phrases; any other kind
/// reads through `generic_flag`, so a new kind still shows.
fn flag_text(flag: &Value, reference_ms: u64) -> String {
    match flag.get("kind").and_then(Value::as_str) {
        Some("starved") => match flag.get("since_unix_ms").and_then(Value::as_u64) {
            Some(since) if since <= reference_ms => {
                format!("starved for {}", duration(reference_ms - since))
            }
            _ => "starved".to_owned(),
        },
        Some("own_affinity") => with_threads("own affinity change", flag),
        Some("possibly_misdirected") => with_threads("possibly misdirected affinity change", flag),
        Some("bottleneck") => {
            let causes: Vec<String> = flag
                .get("causes")
                .and_then(Value::as_array)
                .map(|causes| causes.iter().map(cause_text).collect())
                .unwrap_or_default();
            if causes.is_empty() {
                "single-core bottleneck".to_owned()
            } else {
                format!("single-core bottleneck: {}", causes.join(", "))
            }
        }
        _ => generic_flag(flag, reference_ms),
    }
}

/// The phrase and the flag's `thread_ids`.
fn with_threads(phrase: &str, flag: &Value) -> String {
    let ids: Vec<String> = flag
        .get("thread_ids")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().map(scalar).collect())
        .unwrap_or_default();
    match ids.as_slice() {
        [] => phrase.to_owned(),
        [one] => format!("{phrase}: thread {one}"),
        many => format!("{phrase}: threads {}", many.join(", ")),
    }
}

/// A likely cause of a single-core bottleneck, in words.
fn cause_text(cause: &Value) -> String {
    match cause.get("cause").and_then(Value::as_str) {
        Some("thread_variable") => match cause.get("name").and_then(Value::as_str) {
            Some(name) => format!("{name} limits the thread count"),
            None => "a thread-count variable limits the thread count".to_owned(),
        },
        Some("main_thread") => "the busiest thread is the main thread".to_owned(),
        Some("one_thread") => "one thread does the work".to_owned(),
        Some(other) => words(other),
        None => scalar(cause),
    }
}

/// Any other flag: a name, an object with a `kind` (or `name`, `flag`, `type`) and details, or an
/// object with one key, the kind, holding the details. A duration reads after the kind
/// ("starved for 4 min 10 s"); other details follow a colon.
fn generic_flag(flag: &Value, reference_ms: u64) -> String {
    let map = match flag {
        Value::String(name) => return flag_kind(name),
        Value::Object(map) => map,
        other => return scalar(other),
    };
    let tag = ["kind", "name", "flag", "type"]
        .into_iter()
        .find(|key| map.get(*key).is_some_and(Value::is_string));
    let (kind, details) = match tag {
        Some(key) => {
            let mut details = map.clone();
            let kind = details
                .remove(key)
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default();
            (kind, details)
        }
        None if map.len() == 1 => {
            let (kind, value) = map.iter().next().expect("one entry");
            let details = match value {
                Value::Object(inner) => inner.clone(),
                Value::Null => serde_json::Map::new(),
                other => serde_json::Map::from_iter([("value".to_owned(), other.clone())]),
            };
            (kind.clone(), details)
        }
        None => ("flag".to_owned(), map.clone()),
    };
    let mut text = flag_kind(&kind);
    let mut others = Vec::new();
    for (key, value) in details.iter().filter(|(_, value)| !value.is_null()) {
        match flag_detail(key, value, reference_ms) {
            Detail::Duration(phrase) => {
                text.push(' ');
                text.push_str(&phrase);
            }
            Detail::Other(phrase) => others.push(phrase),
        }
    }
    if !others.is_empty() {
        text.push_str(": ");
        text.push_str(&others.join("; "));
    }
    text
}

enum Detail {
    Duration(String),
    Other(String),
}

fn flag_detail(key: &str, value: &Value, reference_ms: u64) -> Detail {
    let span = key.contains("duration") || key.starts_with("for");
    if key.starts_with("since") {
        return match value.as_u64() {
            Some(since) if since <= reference_ms => {
                Detail::Duration(format!("for {}", duration(reference_ms - since)))
            }
            _ => Detail::Other(format!("since {}", scalar(value))),
        };
    }
    if let Some(amount) = value.as_u64().filter(|_| span) {
        if key.ends_with("_ms") {
            return Detail::Duration(format!("for {}", duration(amount)));
        }
        if ["_s", "_secs", "_seconds"]
            .iter()
            .any(|suffix| key.ends_with(suffix))
        {
            return Detail::Duration(format!("for {}", duration(amount.saturating_mul(1000))));
        }
    }
    Detail::Other(match key {
        "reason" | "text" | "message" | "detail" | "details" | "value" => scalar(value),
        "causes" => format!("causes {}", scalar(value)),
        "thread_ids" | "tids" | "threads" | "misdirected_tids" => {
            format!("threads {}", scalar(value))
        }
        other => format!("{} {}", words(other), scalar(value)),
    })
}

/// A JSON value as text: strings bare, lists joined with commas.
fn scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(scalar).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// Whether `bytes`, read from the terminal, hold a key that quits: q, Ctrl-C, or Esc alone.
/// Arrow and function keys arrive as escape sequences and are skipped whole. A final Esc
/// quits only when `final_escape_alone`, that is when nothing followed it in time.
pub fn holds_quit(bytes: &[u8], final_escape_alone: bool) -> bool {
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'q' | b'Q' | 0x03 => return true,
            0x1b => match bytes.get(index + 1) {
                None => return final_escape_alone,
                // CSI: parameters up to a final byte.
                Some(b'[') => {
                    index += 2;
                    while index < bytes.len() && !(0x40..=0x7e).contains(&bytes[index]) {
                        index += 1;
                    }
                }
                // SS3 and Alt: one more byte.
                Some(_) => index += 1 + usize::from(bytes[index + 1] == b'O'),
            },
            _ => {}
        }
        index += 1;
    }
    false
}

/// `cedegrid top`: the exit code to leave with. Errors go to stderr, as the contract's error
/// object with `--json`, else as one line.
#[cfg(unix)]
pub fn main(args: &TopArgs) -> i32 {
    match client::run(args) {
        Ok(code) => code,
        Err(error) => report(&error, args.json),
    }
}

#[cfg(not(unix))]
pub fn main(args: &TopArgs) -> i32 {
    report(
        &anyhow::anyhow!("cedegrid top needs Linux or macOS"),
        args.json,
    )
}

/// A failure with its contract code. `raw` holds the agent's own error object, passed through.
#[derive(Debug)]
struct TopError {
    code: String,
    message: String,
    raw: Option<String>,
}

impl std::fmt::Display for TopError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TopError {}

fn report(error: &anyhow::Error, json: bool) -> i32 {
    use std::io::Write;
    let (code, message, raw) = match error.downcast_ref::<TopError>() {
        Some(error) => (error.code.clone(), error.message.clone(), error.raw.clone()),
        None => (TOP_ERROR.to_owned(), format!("{error:#}"), None),
    };
    let line = if json {
        raw.unwrap_or_else(|| {
            serde_json::json!({"error": {"code": code, "message": message}}).to_string()
        })
    } else {
        let message: String = message
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        format!("cedegrid: {message}")
    };
    // Nothing is left to report to when stderr itself is closed.
    let _ = writeln!(std::io::stderr(), "{line}");
    1
}

/// The socket client and the three ways to show what it reads.
#[cfg(unix)]
mod client {
    use super::{NO_AGENT, Snapshot, TOP_ERROR, TopArgs, TopError};
    use crate::tui_style::Palette;
    use anyhow::{Context, Result, bail, ensure};
    use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// The most one snapshot line may hold.
    const MAX_LINE: u64 = 16 * 1024 * 1024;
    /// How long the agent has to answer one request.
    const REPLY_WITHIN: Duration = Duration::from_secs(15);
    /// One request, one reply line; the agent then closes the connection.
    const REQUEST: &[u8] = b"{\"op\":\"top\"}\n";

    fn coded(code: &str, message: impl Into<String>) -> anyhow::Error {
        TopError {
            code: code.to_owned(),
            message: message.into(),
            raw: None,
        }
        .into()
    }

    pub fn run(args: &TopArgs) -> Result<i32> {
        let socket = crate::agent::local::socket_path()?;
        let interactive = !args.json
            && std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
            && cursor_control();
        let mut asked = Instant::now();
        let mut reply = match fetch(&socket)? {
            Fetched::Reply(reply) => *reply,
            Fetched::NoAgent => return Err(no_agent()),
            Fetched::Closed => {
                return Err(coded(
                    TOP_ERROR,
                    "the agent closed the connection without a snapshot",
                ));
            }
        };
        if interactive {
            let color = std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
            return live(socket, reply, asked, Palette { color });
        }
        let mut separator = "";
        loop {
            let text = if args.json {
                format!("{}\n", reply.line)
            } else {
                format!("{separator}{}", super::plain(&reply.snapshot, now_ms()))
            };
            if !emit(text.as_bytes())? || !args.follow {
                return Ok(0);
            }
            separator = "\n";
            let every = super::refresh_interval(&reply.snapshot);
            match next(&socket, every, &mut asked)? {
                Some(next) => reply = next,
                None => return ended(&reply.snapshot, args.json),
            }
        }
    }

    /// The next snapshot, asked for `every` after the last request, or `None` once the agent no
    /// longer answers.
    fn next(socket: &Path, every: Duration, asked: &mut Instant) -> Result<Option<Reply>> {
        std::thread::sleep((*asked + every).saturating_duration_since(Instant::now()));
        *asked = Instant::now();
        Ok(match fetch(socket)? {
            Fetched::Reply(reply) => Some(*reply),
            Fetched::NoAgent | Fetched::Closed => None,
        })
    }

    /// The agent stopped answering. A local agent leaves on its own once it has no runs, so a
    /// last snapshot without runs ends the viewer normally.
    fn ended(last: &Snapshot, json: bool) -> Result<i32> {
        ensure!(
            last.runs.is_empty(),
            TopError {
                code: TOP_ERROR.to_owned(),
                message: "the agent stopped answering while it still listed runs".to_owned(),
                raw: None,
            }
        );
        if !json {
            // Nothing is left to report to when stderr itself is closed.
            let _ = writeln!(
                std::io::stderr(),
                "cedegrid: the agent has exited with no runs left"
            );
        }
        Ok(0)
    }

    /// Writes to stdout; false when stdout is closed, which ends the viewer quietly.
    fn emit(bytes: &[u8]) -> Result<bool> {
        let mut out = std::io::stdout().lock();
        match out.write_all(bytes).and_then(|()| out.flush()) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
            Err(error) => Err(error).context("stdout could not be written"),
        }
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            })
    }

    fn cursor_control() -> bool {
        std::env::var("TERM").map_or(true, |term| term != "dumb" && !term.is_empty())
    }

    /// One snapshot line as the agent sent it, and as read.
    pub struct Reply {
        pub line: String,
        pub snapshot: Snapshot,
    }

    enum Fetched {
        Reply(Box<Reply>),
        /// Nothing listens: no socket directory, no socket, or a socket left by an agent that
        /// ended.
        NoAgent,
        /// The agent took the connection and ended it without a reply.
        Closed,
    }

    /// One request on its own connection, and the agent's one reply line. A viewer never starts
    /// an agent, and never talks to a socket in a directory other users could reach.
    fn fetch(socket: &Path) -> Result<Fetched> {
        use std::io::ErrorKind;
        if !private_socket_dir(socket)? {
            return Ok(Fetched::NoAgent);
        }
        let mut stream = match UnixStream::connect(socket) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(Fetched::NoAgent);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "the agent's socket {} could not be opened",
                        socket.display()
                    )
                });
            }
        };
        stream.set_read_timeout(Some(REPLY_WITHIN))?;
        stream.set_write_timeout(Some(REPLY_WITHIN))?;
        // An agent that ends while answering is gone, as one that does not listen.
        let gone = |error: &std::io::Error| {
            matches!(
                error.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            )
        };
        match stream.write_all(REQUEST) {
            Ok(()) => {}
            Err(error) if gone(&error) => return Ok(Fetched::Closed),
            Err(error) => return Err(error).context("the request could not be sent to the agent"),
        }
        let mut line = Vec::new();
        match BufReader::new(stream)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
        {
            Ok(0) => return Ok(Fetched::Closed),
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                bail!(
                    "the agent did not answer within {} s",
                    REPLY_WITHIN.as_secs()
                )
            }
            Err(error) if gone(&error) => return Ok(Fetched::Closed),
            Err(error) => return Err(error).context("the agent's reply could not be read"),
        }
        ensure!(
            line.ends_with(b"\n") || (line.len() as u64) < MAX_LINE,
            "a snapshot from the agent is over 16 MiB"
        );
        let line = String::from_utf8(line).context("the agent's reply is not UTF-8")?;
        let line = line.trim_end().to_owned();
        let value: serde_json::Value =
            serde_json::from_str(&line).context("the agent's reply is not JSON")?;
        ensure!(value.is_object(), "the agent's reply is not a JSON object");
        if let Some(error) = value.get("error") {
            return Err(TopError {
                code: error["code"].as_str().unwrap_or(TOP_ERROR).to_owned(),
                message: error["message"]
                    .as_str()
                    .unwrap_or("the agent refused the request")
                    .to_owned(),
                raw: Some(line),
            }
            .into());
        }
        let snapshot = serde_json::from_value(value).context("the agent's snapshot")?;
        Ok(Fetched::Reply(Box::new(Reply { line, snapshot })))
    }

    fn no_agent() -> anyhow::Error {
        coded(
            NO_AGENT,
            "no agent is running for this account; cedegrid run starts one",
        )
    }

    /// Whether the socket's directory exists, refusing one that is not this user's alone.
    /// Unlike the agent, the viewer never makes it.
    fn private_socket_dir(socket: &Path) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let dir = socket
            .parent()
            .context("the socket path has no directory")?;
        let meta = match std::fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(error).with_context(|| format!("{} could not be read", dir.display()));
            }
        };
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
        Ok(true)
    }

    enum Ended {
        Quit,
        /// The agent stopped answering after this snapshot.
        Stopped(Box<Snapshot>),
    }

    /// The live view: a reader asks once per interval, and the screen is redrawn on each
    /// snapshot and once a second, so the age stays current, until a quit key. The terminal is
    /// restored before any error is reported.
    fn live(socket: PathBuf, first: Reply, asked: Instant, palette: Palette) -> Result<i32> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut every = super::refresh_interval(&first.snapshot);
        std::thread::spawn(move || {
            let mut asked = asked;
            loop {
                let next = next(&socket, every, &mut asked);
                if let Ok(Some(reply)) = &next {
                    every = super::refresh_interval(&reply.snapshot);
                }
                let more = matches!(next, Ok(Some(_)));
                if sender.send(next).is_err() || !more {
                    break;
                }
            }
        });
        let shown = {
            let _screen = screen::Screen::enter().context("cannot drive the terminal")?;
            show(&receiver, first.snapshot, palette)
        };
        match shown? {
            Ended::Quit => Ok(0),
            Ended::Stopped(last) => ended(&last, false),
        }
    }

    fn show(
        receiver: &std::sync::mpsc::Receiver<Result<Option<Reply>>>,
        mut snapshot: Snapshot,
        palette: Palette,
    ) -> Result<Ended> {
        use ratatui::layout::Rect;
        use std::sync::mpsc::TryRecvError;
        // The window's size only: asking the terminal for the cursor would hang under a pty.
        let mut size = crossterm::terminal::size().unwrap_or((80, 24));
        let mut terminal = ratatui::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(std::io::stdout()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, size.0, size.1)),
            },
        )
        .context("cannot drive the terminal")?;
        let mut drawn: Option<Instant> = None;
        loop {
            let mut changed = false;
            loop {
                match receiver.try_recv() {
                    Ok(Ok(Some(reply))) => {
                        snapshot = reply.snapshot;
                        changed = true;
                    }
                    Ok(Ok(None)) | Err(TryRecvError::Disconnected) => {
                        return Ok(Ended::Stopped(Box::new(snapshot)));
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(TryRecvError::Empty) => break,
                }
            }
            let now = crossterm::terminal::size().unwrap_or(size);
            if now != size {
                size = now;
                terminal.resize(Rect::new(0, 0, size.0, size.1))?;
                changed = true;
            }
            if changed || drawn.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                terminal.draw(|frame| super::draw(frame, &snapshot, now_ms(), palette))?;
                drawn = Some(Instant::now());
            }
            if screen::quit_within(100)? {
                return Ok(Ended::Quit);
            }
        }
    }

    /// Raw input and the alternate screen, restored by a drop guard and on signals.
    mod screen {
        use std::sync::atomic::{AtomicBool, Ordering};

        static ACTIVE: AtomicBool = AtomicBool::new(false);
        static mut SAVED: std::mem::MaybeUninit<libc::termios> = std::mem::MaybeUninit::uninit();
        const SIGNALS: [libc::c_int; 4] =
            [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT];
        /// Leaves the alternate screen and shows the cursor.
        const RESTORE: &[u8] = b"\x1b[?1049l\x1b[?25h";

        extern "C" fn restore_and_reraise(signal: libc::c_int) {
            // tcsetattr, write, signal and raise are async-signal-safe.
            unsafe {
                if ACTIVE.load(Ordering::SeqCst) {
                    libc::tcsetattr(0, libc::TCSANOW, (&raw const SAVED).cast());
                    libc::write(1, RESTORE.as_ptr().cast(), RESTORE.len());
                }
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
        }

        pub struct Screen {
            saved: libc::termios,
            previous: Vec<(libc::c_int, libc::sigaction)>,
        }

        impl Screen {
            pub fn enter() -> std::io::Result<Self> {
                let mut saved = std::mem::MaybeUninit::<libc::termios>::uninit();
                // SAFETY: tcgetattr fills the termios on success, checked before use.
                if unsafe { libc::tcgetattr(0, saved.as_mut_ptr()) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: tcgetattr succeeded.
                let saved = unsafe { saved.assume_init() };
                // SAFETY: written before the handlers that read it are installed.
                unsafe {
                    (&raw mut SAVED).write(std::mem::MaybeUninit::new(saved));
                }
                ACTIVE.store(true, Ordering::SeqCst);
                let mut previous = Vec::new();
                for signal in SIGNALS {
                    // SAFETY: zeroed sigaction structs are valid; the handler is async-signal-safe.
                    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
                    action.sa_sigaction = restore_and_reraise as *const () as libc::sighandler_t;
                    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
                    if unsafe { libc::sigaction(signal, &action, &mut old) } == 0 {
                        previous.push((signal, old));
                    }
                }
                let guard = Self { saved, previous };
                let mut raw = saved;
                raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
                raw.c_iflag &= !(libc::IXON | libc::ICRNL | libc::INLCR);
                raw.c_cc[libc::VMIN] = 1;
                raw.c_cc[libc::VTIME] = 0;
                // SAFETY: raw is a valid termios derived from the saved one.
                if unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Cleared directly: ratatui's clear asks the terminal for the cursor first.
                crossterm::execute!(
                    std::io::stdout(),
                    crossterm::terminal::EnterAlternateScreen,
                    crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
                    crossterm::cursor::MoveTo(0, 0)
                )?;
                Ok(guard)
            }
        }

        impl Drop for Screen {
            fn drop(&mut self) {
                use std::io::Write;
                // The terminal is being given back; a failed write leaves nothing else to try.
                let mut out = std::io::stdout();
                let _ = out.write_all(RESTORE).and_then(|()| out.flush());
                // SAFETY: the saved termios came from tcgetattr on the same descriptor.
                unsafe {
                    libc::tcsetattr(0, libc::TCSANOW, &self.saved);
                }
                ACTIVE.store(false, Ordering::SeqCst);
                for (signal, old) in &self.previous {
                    // SAFETY: restores the action sigaction returned for this signal.
                    unsafe {
                        libc::sigaction(*signal, old, std::ptr::null_mut());
                    }
                }
            }
        }

        /// Reads what fd 0 holds within `wait_ms`, or `None` when nothing arrived.
        fn read_within(wait_ms: i32) -> std::io::Result<Option<Vec<u8>>> {
            let mut poll = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut poll, 1, wait_ms) };
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(error);
            }
            if ready == 0 {
                return Ok(None);
            }
            let mut buffer = [0u8; 64];
            // SAFETY: the buffer is valid for its length.
            let read = unsafe { libc::read(0, buffer.as_mut_ptr().cast(), buffer.len()) };
            if read < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(error);
            }
            Ok(Some(buffer[..read as usize].to_vec()))
        }

        /// Whether a quit key, or the end of input, arrives within `wait_ms`.
        pub fn quit_within(wait_ms: i32) -> std::io::Result<bool> {
            let Some(mut bytes) = read_within(wait_ms)? else {
                return Ok(false);
            };
            if bytes.is_empty() {
                return Ok(true);
            }
            // An Esc alone quits; one that starts a key's sequence is followed within 50 ms.
            let mut alone = true;
            if bytes.last() == Some(&0x1b)
                && let Some(more) = read_within(50)?
            {
                alone = false;
                bytes.extend(more);
            }
            Ok(super::super::holds_quit(&bytes, alone))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    /// 2025-11-29 10:00:00 UTC.
    const OBSERVED: u64 = 1_764_410_400_000;
    const GPU: &str = "GPU-00000000-1111-2222-3333-444444444444";

    fn snapshot(value: serde_json::Value) -> Snapshot {
        serde_json::from_value(value).unwrap()
    }

    fn fixed() -> Snapshot {
        snapshot(serde_json::json!({
            "observed_at_unix_ms": OBSERVED,
            "interval_ms": 2000,
            "control_level": "tracked",
            "control_reason": "the user's service manager does not delegate the cpu controller",
            "host": {
                "cpu_capacity_millicores": 16000,
                "cpu_busy_millicores": 3250,
                "ram_total_mib": 64000,
                "ram_available_mib": 51966,
                "gpus": [{"uuid": GPU, "memory_total_mib": 24576,
                          "memory_used_mib": 2048, "utilization_percent": 45}]
            },
            "runs": [
                {
                    "run_id": "run-1a2b3c4d5e6f708192a3b4c5d6e7f809",
                    "state": "running",
                    "modes": {"cpu": "yield_first", "ram": "yield_first",
                              "gpu_compute": "yield_first", "gpu_memory": "yield_first"},
                    "usage": {"cpu_millicores": 2500, "ram_mib": 1024,
                              "gpu_memory_mib": {GPU: 2048}},
                    "usage_unknown": null,
                    "steps": [
                        {"resource": "cpu", "step": "cap", "code": "external_growth", "target": 1500},
                        {"resource": format!("gpu_memory:{GPU}"), "step": "hint",
                         "code": "yield_step_hint", "target": 1024},
                        {"resource": format!("gpu_compute:{GPU}"), "step": "cap",
                         "code": "external_growth", "target": 40}
                    ],
                    "granted_cores": [0, 1, 2, 3, 8],
                    "flags": [
                        {"kind": "starved", "since_unix_ms": OBSERVED - 250_000},
                        {"kind": "bottleneck", "since_interval": 12, "causes": [
                            {"cause": "thread_variable", "name": "OMP_NUM_THREADS"},
                            {"cause": "main_thread"},
                            {"cause": "one_thread"}
                        ]},
                        {"kind": "own_affinity", "thread_ids": [4242]},
                        {"kind": "possibly_misdirected", "thread_ids": [4242, 4243]}
                    ]
                },
                {
                    "run_id": "run-2b3c4d5e6f708192a3b4c5d6e7f8091a",
                    "state": "running",
                    "modes": {"cpu": "performance", "ram": "neutral"},
                    "usage": null,
                    "usage_unknown": "the run's cgroup could not be read",
                    "steps": [],
                    "granted_cores": null,
                    "flags": [{"kind": "below_fair_share", "reason": "the other users' threads get more of the CPU"}]
                },
                {
                    "run_id": "run-3c4d5e6f708192a3b4c5d6e7f8091a2b",
                    "state": "stopped",
                    "exit_code": 0,
                    "usage": null,
                    "steps": [],
                    "granted_cores": null,
                    "flags": []
                }
            ],
            "reasons": [
                {"code": "external_growth", "text": "Other users' demand grew into what own work holds."}
            ]
        }))
    }

    /// Audit: a run that has not started says why it waits instead of showing unknowns, and a
    /// long reason wraps at a word under its own text instead of being cut.
    #[test]
    fn a_starting_run_says_why_and_reasons_wrap_at_words() {
        let waiting = snapshot(serde_json::json!({
            "observed_at_unix_ms": OBSERVED,
            "host": {"cpu_capacity_millicores": 8000, "ram_total_mib": 16384},
            "runs": [{"run_id": "run-1a2b3c4d5e6f708192a3b4c5d6e7f809", "state": "starting",
                      "usage": null, "steps": [], "granted_cores": null, "flags": []},
                     {"run_id": "run-9f8e7d6c5b4a39281706f5e4d3c2b1a0", "state": "stopped",
                      "usage": null, "steps": [], "granted_cores": null, "flags": []}],
            "reasons": [{"code": "cooldown_pending",
                         "text": "New work waits for a short cooldown after the last change on this host, and this sentence is long enough to wrap."}]
        }));
        let (wide, _) = drawn_at(&waiting, false, 120);
        let row = wide
            .lines()
            .find(|line| line.contains("run-1a2b3c4d"))
            .unwrap();
        assert!(row.contains("waiting for the cooldown"), "{row}");
        assert!(!row.contains("unknown"), "{row}");
        // A run that is over uses nothing, which is not unknown.
        let over = wide
            .lines()
            .find(|line| line.contains("run-9f8e7d6c"))
            .unwrap();
        assert!(!over.contains("unknown"), "{over}");
        let (text, _) = drawn_at(&waiting, false, 60);
        let reason: Vec<&str> = text
            .lines()
            .skip_while(|line| !line.starts_with("Reasons"))
            .skip(1)
            .take_while(|line| !line.trim().is_empty())
            .collect();
        assert!(reason.len() > 1, "{text}");
        let hang = reason[0].find("New").unwrap();
        for line in &reason[1..] {
            assert_eq!(line.len() - line.trim_start().len(), hang, "{text}");
        }
        let joined: Vec<&str> = reason
            .iter()
            .flat_map(|line| line.split_whitespace())
            .collect();
        assert!(joined.ends_with(&["enough", "to", "wrap."]), "{joined:?}");
    }

    fn drawn(snapshot: &Snapshot, color: bool) -> (String, Buffer) {
        drawn_at(snapshot, color, 200)
    }

    fn drawn_at(snapshot: &Snapshot, color: bool, width: u16) -> (String, Buffer) {
        let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, snapshot, OBSERVED + 2_000, Palette { color }))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n");
        (text, buffer)
    }

    fn row<'a>(text: &'a str, start: &str) -> &'a str {
        text.lines()
            .find(|line| line.starts_with(start))
            .unwrap_or_else(|| panic!("no line starts with {start:?} in:\n{text}"))
    }

    #[test]
    fn the_host_block_shows_each_resource_and_the_control_level() {
        let (text, _) = drawn(&fixed(), true);
        assert!(text.starts_with("cedegrid top\n"), "{text}");
        assert!(
            text.contains("Observed       2025-11-29 10:00:00 UTC, 2 s ago"),
            "{text}"
        );
        assert!(
            text.contains(
                "Control level  Tracked: the user's service manager does not delegate the cpu controller"
            ),
            "{text}"
        );
        assert!(
            text.contains("CPU            busy 3.25 of 16.00 cores"),
            "{text}"
        );
        assert!(
            text.contains("RAM            used 12034 of 64000 MiB"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "GPU            {GPU}: busy 45%, memory used 2048 of 24576 MiB"
            )),
            "{text}"
        );
        assert!(text.contains("q, Esc or Ctrl-C quits"), "{text}");
    }

    #[test]
    fn each_run_has_a_row_with_aligned_columns_and_a_row_per_further_step() {
        let (text, _) = drawn(&fixed(), true);
        let header = row(&text, "RUN");
        let columns: Vec<&str> = header
            .split("  ")
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect();
        assert_eq!(
            columns,
            [
                "RUN", "STATE", "CPU", "RAM", "GPU MEM", "STEP", "RESOURCE", "REASON", "CORES",
                "MODES"
            ]
        );
        // The ID is cut to what `ps` shows.
        let first = row(&text, "run-1a2b3c4d ");
        let cells: Vec<&str> = first
            .split("  ")
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect();
        assert_eq!(
            cells,
            [
                "run-1a2b3c4d",
                "running",
                "2.50 cores",
                "1024 MiB",
                "2048 MiB",
                "cap to 1.50 cores",
                "CPU",
                "external_growth",
                "0-3,8",
                "Yield First"
            ]
        );
        // Columns line up under the header.
        assert_eq!(header.find("STATE"), first.find("running"));
        assert_eq!(header.find("REASON"), first.find("external_growth"));
        assert_eq!(header.find("MODES"), first.find("Yield First"));
        // Further steps continue under the same run; a GPU compute target is a bare number.
        let lines: Vec<&str> = text.lines().collect();
        let at = lines.iter().position(|line| *line == first).unwrap();
        let next = lines[at + 1];
        assert!(next.starts_with(' '), "{next}");
        assert_eq!(next.find("hint to 1024 MiB"), header.find("STEP"));
        assert_eq!(
            next.find(&format!("GPU memory {GPU}")),
            header.find("RESOURCE")
        );
        assert!(next.ends_with("yield_step_hint"), "{next}");
        let compute = lines[at + 2];
        assert_eq!(compute.find("cap to 40 "), header.find("STEP"), "{compute}");
        assert!(compute.contains(&format!("GPU compute {GPU}")), "{compute}");
        // No per-run level: the level is the agent's, shown once above.
        assert!(!header.contains("LEVEL"));
        assert_eq!(text.matches("Tracked").count(), 1, "{text}");
        // Mixed modes name each resource; an ended run shows its exit code.
        assert!(row(&text, "run-2b3c4d5e ").contains("CPU Performance, RAM Neutral"));
        assert!(row(&text, "run-3c4d5e6f ").contains("stopped (exit 0)"));
    }

    #[test]
    fn an_80_column_terminal_still_shows_run_state_cpu_and_step() {
        let (text, _) = drawn_at(&fixed(), true, 80);
        let header = row(&text, "RUN");
        for column in ["RUN", "STATE", "CPU", "STEP"] {
            assert!(header.contains(column), "{column} cut off in {header:?}");
        }
        let first = row(&text, "run-1a2b3c4d ");
        for cell in ["running", "2.50 cores", "cap to"] {
            assert!(first.contains(cell), "{cell:?} cut off in {first:?}");
        }
        assert_eq!(header.find("STEP"), first.find("cap to"));
    }

    #[test]
    fn each_reason_code_shows_its_text_from_the_reasons_list() {
        let (text, _) = drawn(&fixed(), true);
        assert!(text.contains("\nReasons\n"), "{text}");
        let line = row(&text, "  external_growth");
        // The agent's text, not the catalog's.
        assert!(
            line.ends_with("Other users' demand grew into what own work holds."),
            "{line}"
        );
        // A code the list does not carry falls back to the catalog.
        let line = row(&text, "  yield_step_hint");
        assert!(
            line.ends_with(crate::contention::reason_text("yield_step_hint").unwrap()),
            "{line}"
        );
    }

    #[test]
    fn flags_read_as_phrases() {
        let (text, _) = drawn(&fixed(), true);
        assert!(text.contains("\nFlags\n"), "{text}");
        for phrase in [
            "run-1a2b3c4d  starved for 4 min 10 s",
            "run-1a2b3c4d  single-core bottleneck: OMP_NUM_THREADS limits the thread count, \
             the busiest thread is the main thread, one thread does the work",
            "run-1a2b3c4d  own affinity change: thread 4242",
            "run-1a2b3c4d  possibly misdirected affinity change: threads 4242, 4243",
            "run-2b3c4d5e  below fair share: the other users' threads get more of the CPU",
            "run-2b3c4d5e  usage unknown: the run's cgroup could not be read",
        ] {
            assert!(text.contains(phrase), "{phrase:?} missing in:\n{text}");
        }
        let flag = |value: serde_json::Value| flag_text(&value, OBSERVED);
        // Known kinds with details missing still read.
        assert_eq!(flag(serde_json::json!({"kind": "starved"})), "starved");
        assert_eq!(
            flag(serde_json::json!({"kind": "starved", "since_unix_ms": OBSERVED + 1})),
            "starved"
        );
        assert_eq!(
            flag(serde_json::json!({"kind": "bottleneck"})),
            "single-core bottleneck"
        );
        assert_eq!(
            flag(
                serde_json::json!({"kind": "bottleneck", "causes": [{"cause": "thread_variable"}, {"cause": "new_cause"}]})
            ),
            "single-core bottleneck: a thread-count variable limits the thread count, new cause"
        );
        assert_eq!(
            flag(serde_json::json!({"kind": "own_affinity", "thread_ids": []})),
            "own affinity change"
        );
        // Any other kind or form reads generically.
        assert_eq!(
            flag(serde_json::json!({"kind": "waiting", "for_s": 45})),
            "waiting for 45 s"
        );
        assert_eq!(
            flag(serde_json::json!({"kind": "new_flag", "level": 3})),
            "new flag: level 3"
        );
        assert_eq!(
            flag(serde_json::json!("below_fair_share")),
            "below fair share"
        );
        assert_eq!(
            flag(serde_json::json!({"new_flag": {"reason": "why"}})),
            "new flag: why"
        );
    }

    #[test]
    fn before_the_first_interval_the_host_is_waited_for_not_zero() {
        let waiting = snapshot(serde_json::json!({
            "observed_at_unix_ms": null,
            "control_level": "full",
            "control_reason": "",
            "host": null,
            "runs": [],
            "reasons": []
        }));
        let (text, _) = drawn(&waiting, true);
        assert!(
            text.contains("waiting for the agent's first interval"),
            "{text}"
        );
        assert!(text.contains("Control level  Full"), "{text}");
        assert!(text.contains("no runs"), "{text}");
        assert!(
            !text.contains("Observed") && !text.contains("busy"),
            "{text}"
        );
        assert!(!text.contains(" 0 ") && !text.contains("0.00"), "{text}");
    }

    #[test]
    fn unknown_usage_and_host_values_read_unknown() {
        let unknown = snapshot(serde_json::json!({
            "observed_at_unix_ms": OBSERVED,
            "host": {"cpu_capacity_millicores": 8000, "cpu_busy_millicores": null,
                     "ram_total_mib": 32000, "ram_available_mib": null,
                     "gpus": [{"uuid": "GPU-0000", "memory_total_mib": 24576,
                               "memory_used_mib": null, "utilization_percent": null}]},
            "runs": [{"run_id": "run-0001", "state": "running",
                      "usage": {"cpu_millicores": null, "ram_mib": 512}}]
        }));
        let (text, _) = drawn(&unknown, true);
        assert!(text.contains("busy unknown of 8.00 cores"), "{text}");
        assert!(text.contains("used unknown of 32000 MiB"), "{text}");
        assert!(
            text.contains("GPU-0000: busy unknown, memory used unknown of 24576 MiB"),
            "{text}"
        );
        assert!(text.contains("Control level  unknown"), "{text}");
        let line = row(&text, "run-0001");
        assert!(
            line.contains("unknown") && line.contains("512 MiB"),
            "{line}"
        );
        assert!(!line.contains("0.00"), "{line}");
        // A missing usage leaves every usage cell unknown.
        let (text, _) = drawn(&fixed(), true);
        let line = row(&text, "run-2b3c4d5e ");
        assert_eq!(line.matches("unknown").count(), 3, "{line}");
    }

    #[test]
    fn no_middle_dot_or_similar_separator_appears() {
        for (text, _) in [drawn(&fixed(), true), drawn(&Snapshot::default(), false)] {
            for separator in ['\u{b7}', '\u{2022}', '\u{2027}', '\u{22c5}', '|'] {
                assert!(!text.contains(separator), "{separator:?} in:\n{text}");
            }
        }
        assert!(!plain(&fixed(), OBSERVED).contains('\u{b7}'));
    }

    #[test]
    fn without_color_no_cell_has_a_color_or_modifier() {
        let (_, buffer) = drawn(&fixed(), false);
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                assert_eq!(cell.fg, ratatui::style::Color::Reset);
                assert_eq!(cell.bg, ratatui::style::Color::Reset);
                assert!(cell.modifier.is_empty(), "({x}, {y})");
            }
        }
        // With color the title is bold, so the palette is what turns it off.
        let (_, buffer) = drawn(&fixed(), true);
        assert!(
            buffer[(0, 0)]
                .modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
    }

    #[test]
    fn plain_output_is_the_screen_without_escape_sequences() {
        let fixed = fixed();
        let text = plain(&fixed, OBSERVED + 2_000);
        let (screen, _) = drawn(&fixed, true);
        assert!(screen.starts_with(text.trim_end()), "{text}\n---\n{screen}");
        assert!(!text.contains('\u{1b}'));
        // The agent's text cannot carry control characters to the terminal.
        let hostile = snapshot(serde_json::json!({
            "control_level": "full",
            "control_reason": "a\u{1b}[31m red\nline",
        }));
        let text = plain(&hostile, 0);
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.contains("Full: a [31m red line"), "{text:?}");
    }

    #[test]
    fn an_unexpected_shape_reads_as_unknown_instead_of_failing() {
        let odd = snapshot(serde_json::json!({
            "observed_at_unix_ms": "soon",
            "new_top_level_field": {"x": 1},
            "host": {"cpu_capacity_millicores": "many", "ram_total_mib": 1024, "gpus": "none"},
            "runs": [
                {"run_id": "run-0001", "state": 7, "steps": [{"step": "cap", "target": "low"}],
                 "flags": [3, null, {"kind": "starved", "since_unix_ms": "earlier"}], "extra": true},
                "not a run"
            ],
            "reasons": {"code": "x"}
        }));
        assert_eq!(odd.observed_at_unix_ms, None);
        assert_eq!(odd.runs.len(), 2);
        let text = plain(&odd, OBSERVED);
        assert!(text.contains("Observed       unknown"), "{text}");
        assert!(text.contains("busy unknown of unknown cores"), "{text}");
        assert!(text.contains("GPU            none"), "{text}");
        let line = row(&text, "run-0001");
        assert!(line.contains("unknown") && line.contains("cap"), "{line}");
        assert!(text.contains("run-0001  3"), "{text}");
        assert!(text.contains("run-0001  starved\n"), "{text}");
    }

    #[test]
    fn values_format_as_people_read_them() {
        assert_eq!(core_ranges(&[8, 0, 1, 2, 3, 5, 5]), "0-3,5,8");
        assert_eq!(cores(1500), "1.50");
        assert_eq!(cores(999), "0.99");
        assert_eq!(duration(45_000), "45 s");
        assert_eq!(duration(250_000), "4 min 10 s");
        assert_eq!(duration(7_500_000), "2 h 5 min");
        assert_eq!(duration(273_600_000), "3 d 4 h");
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(951_782_400_000), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc(OBSERVED), "2025-11-29 10:00:00 UTC");
        assert_eq!(resource_name("gpu_compute:GPU-1"), "GPU compute GPU-1");
        assert_eq!(observed(Some(OBSERVED + 5), OBSERVED), utc(OBSERVED + 5));
    }

    #[test]
    fn follow_asks_again_each_agent_interval() {
        let every = |value: serde_json::Value| refresh_interval(&snapshot(value)).as_millis();
        assert_eq!(every(serde_json::json!({"interval_ms": 2000})), 2000);
        // Missing or zero: one second; too short a value is held to the floor.
        assert_eq!(every(serde_json::json!({})), 1000);
        assert_eq!(every(serde_json::json!({"interval_ms": 0})), 1000);
        assert_eq!(every(serde_json::json!({"interval_ms": 5})), 100);
    }

    #[test]
    fn q_esc_and_ctrl_c_quit_but_arrow_and_function_keys_do_not() {
        assert!(holds_quit(b"q", true));
        assert!(holds_quit(b"Q", true));
        assert!(holds_quit(&[0x03], true));
        assert!(holds_quit(&[0x1b], true));
        assert!(!holds_quit(&[0x1b], false));
        assert!(!holds_quit(b"\x1b[A", true));
        assert!(!holds_quit(b"\x1b[1;5D", true));
        // F2 is ESC O Q: its Q is part of the key.
        assert!(!holds_quit(b"\x1bOQ", true));
        assert!(!holds_quit(b"x", true));
        assert!(holds_quit(b"\x1b[Aq", true));
    }
}
