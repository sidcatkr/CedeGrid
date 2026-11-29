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
    /// The run's own level; the agent's level stands in when the run names none.
    #[serde(deserialize_with = "lenient")]
    pub control_level: Option<String>,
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
    /// Flags as the agent sends them: names, or objects with a kind and details.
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
        let mut rows = vec![(
            Tone::Title,
            [
                "RUN", "STATE", "LEVEL", "MODES", "CPU", "RAM", "GPU MEM", "CORES", "RESOURCE",
                "STEP", "REASON",
            ]
            .map(str::to_owned)
            .to_vec(),
        )];
        for run in &snapshot.runs {
            rows.extend(run_rows(run, snapshot.control_level.as_deref()));
        }
        lines.extend(table(rows, ""));
    }

    let reasons = reason_lines(snapshot);
    if !reasons.is_empty() {
        lines.push((Tone::Plain, String::new()));
        lines.push((Tone::Title, "Reasons".to_owned()));
        lines.extend(table(reasons, "  "));
    }

    let reference = snapshot.observed_at_unix_ms.unwrap_or(now_ms);
    let mut flags = Vec::new();
    for run in &snapshot.runs {
        let id = run.run_id.clone().unwrap_or_else(|| UNKNOWN.to_owned());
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
        lines.extend(table(flags, "  "));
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

/// Draws the live view: the snapshot's lines, then the keys that quit on the last row.
pub fn draw(frame: &mut Frame, snapshot: &Snapshot, now_ms: u64, palette: Palette) {
    let area = frame.area();
    let lines: Vec<Line> = view(snapshot, now_ms)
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

/// A run's row, then one row for each further step.
fn run_rows(run: &Run, agent_level: Option<&str>) -> Vec<(Tone, Vec<String>)> {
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
    let (cpu, ram, gpu) = match &run.usage {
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
    let first = vec![
        run.run_id.clone().unwrap_or_else(|| UNKNOWN.to_owned()),
        state,
        level_short(run.control_level.as_deref().or(agent_level)),
        modes_text(&run.modes),
        cpu,
        ram,
        gpu,
        granted,
    ];
    let steps: Vec<[String; 3]> = if run.steps.is_empty() {
        vec![["-".to_owned(), "none".to_owned(), "-".to_owned()]]
    } else {
        run.steps
            .iter()
            .map(|step| {
                [
                    step.resource
                        .as_deref()
                        .map_or_else(|| UNKNOWN.to_owned(), resource_name),
                    step_text(step),
                    step.code.clone().unwrap_or_else(|| "-".to_owned()),
                ]
            })
            .collect()
    };
    steps
        .into_iter()
        .enumerate()
        .map(|(index, step)| {
            let mut row = if index == 0 {
                first.clone()
            } else {
                vec![String::new(); first.len()]
            };
            row.extend(step);
            (tone, row)
        })
        .collect()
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

fn level_short(level: Option<&str>) -> String {
    match level {
        Some("full") => "Full".to_owned(),
        Some("tracked") => "Tracked".to_owned(),
        Some("system") => "System".to_owned(),
        Some(other) => words(other),
        None => UNKNOWN.to_owned(),
    }
}

fn level_name(level: Option<&str>) -> String {
    match level {
        Some("system") => "System mode".to_owned(),
        other => level_short(other),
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

/// A flag as one readable phrase. A flag is a name, an object with a `kind` (or `name`, `flag`,
/// `type`) and details, or an object with one key, the kind, holding the details. A duration
/// reads after the kind ("starved for 4 min 10 s"); other details follow a colon.
fn flag_text(flag: &Value, reference_ms: u64) -> String {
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
    use std::path::Path;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// The most one snapshot line may hold.
    const MAX_LINE: u64 = 16 * 1024 * 1024;
    /// How long the agent has to send its first snapshot; later ones come once per interval.
    const FIRST_REPLY: Duration = Duration::from_secs(15);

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
        let mut feed = Feed::open(&socket, args.follow || interactive)?;
        let first = feed.next()?.ok_or_else(|| {
            coded(
                TOP_ERROR,
                "the agent closed the connection without a snapshot",
            )
        })?;
        if interactive {
            let color = std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
            return live(feed, first.snapshot, Palette { color });
        }
        let mut reply = first;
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
            reply = feed.next()?.ok_or_else(closed)?;
        }
    }

    fn closed() -> anyhow::Error {
        coded(TOP_ERROR, "the agent closed the connection")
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

    /// The connection to this account's agent, reading one snapshot per line.
    pub struct Feed {
        reader: BufReader<UnixStream>,
        follow: bool,
        first: bool,
    }

    impl Feed {
        /// Connects and asks for snapshots. A viewer never starts an agent, and never talks to
        /// a socket in a directory other users could reach.
        pub fn open(socket: &Path, follow: bool) -> Result<Self> {
            if !private_socket_dir(socket)? {
                return Err(no_agent());
            }
            let mut stream = match UnixStream::connect(socket) {
                Ok(stream) => stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Err(no_agent());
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
            stream.set_read_timeout(Some(FIRST_REPLY))?;
            stream.set_write_timeout(Some(FIRST_REPLY))?;
            let mut request =
                serde_json::to_vec(&serde_json::json!({"op": "top", "follow": follow}))?;
            request.push(b'\n');
            stream
                .write_all(&request)
                .context("the request could not be sent to the agent")?;
            Ok(Self {
                reader: BufReader::new(stream),
                follow,
                first: true,
            })
        }

        /// The connection's other handle, to end it from another thread.
        fn handle(&self) -> Result<UnixStream> {
            Ok(self.reader.get_ref().try_clone()?)
        }

        /// The next snapshot, or `None` once the agent closes the connection.
        pub fn next(&mut self) -> Result<Option<Reply>> {
            let mut line = Vec::new();
            let read = match (&mut self.reader)
                .take(MAX_LINE)
                .read_until(b'\n', &mut line)
            {
                Ok(read) => read,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    bail!(
                        "the agent did not answer within {} s",
                        FIRST_REPLY.as_secs()
                    )
                }
                Err(error) => return Err(error).context("the agent's reply could not be read"),
            };
            if read == 0 {
                return Ok(None);
            }
            ensure!(
                line.ends_with(b"\n") || (line.len() as u64) < MAX_LINE,
                "a snapshot from the agent is over 16 MiB"
            );
            if self.first && self.follow {
                // Later snapshots come once per monitor interval, however long it is.
                self.reader.get_ref().set_read_timeout(None)?;
            }
            self.first = false;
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
            Ok(Some(Reply { line, snapshot }))
        }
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
        Closed,
    }

    /// The live view: redrawn on each snapshot and once a second, so the age stays current,
    /// until a quit key. The terminal is restored before any error is reported.
    fn live(feed: Feed, first: Snapshot, palette: Palette) -> Result<i32> {
        let handle = feed.handle()?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut feed = feed;
            loop {
                let next = feed.next();
                let more = matches!(next, Ok(Some(_)));
                if sender.send(next).is_err() || !more {
                    break;
                }
            }
        });
        let ended = {
            let _screen = screen::Screen::enter().context("cannot drive the terminal")?;
            show(&receiver, first, palette)
        };
        // Ends the reader; the agent sees the viewer leave, and its runs are unaffected.
        let _ = handle.shutdown(std::net::Shutdown::Both);
        match ended? {
            Ended::Quit => Ok(0),
            Ended::Closed => Err(closed()),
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
                    Ok(Ok(None)) | Err(TryRecvError::Disconnected) => return Ok(Ended::Closed),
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

    fn snapshot(value: serde_json::Value) -> Snapshot {
        serde_json::from_value(value).unwrap()
    }

    fn fixed() -> Snapshot {
        snapshot(serde_json::json!({
            "observed_at_unix_ms": OBSERVED,
            "control_level": "tracked",
            "control_reason": "the user's service manager does not delegate the cpu controller",
            "host": {
                "cpu_capacity_millicores": 16000,
                "cpu_busy_millicores": 3250,
                "ram_total_mib": 64000,
                "ram_available_mib": 51966,
                "gpus": [{"uuid": "GPU-0000", "memory_total_mib": 24576,
                          "memory_used_mib": 2048, "utilization_percent": 45}]
            },
            "runs": [
                {
                    "run_id": "run-0001",
                    "state": "running",
                    "modes": {"cpu": "yield_first", "ram": "yield_first",
                              "gpu_compute": "yield_first", "gpu_memory": "yield_first"},
                    "usage": {"cpu_millicores": 2500, "ram_mib": 1024,
                              "gpu_memory_mib": {"GPU-0000": 2048}},
                    "usage_unknown": null,
                    "steps": [
                        {"resource": "cpu", "step": "cap", "code": "external_growth", "target": 1500},
                        {"resource": "gpu_memory:GPU-0000", "step": "hint",
                         "code": "yield_step_hint", "target": 1024}
                    ],
                    "granted_cores": [0, 1, 2, 3, 8],
                    "flags": [
                        {"kind": "starved", "since_unix_ms": OBSERVED - 250_000},
                        {"kind": "below_fair_share", "reason": "the other users' threads get more of the CPU"},
                        {"bottleneck": {"causes": ["OMP_NUM_THREADS=1"]}},
                        {"name": "possibly_misdirected", "thread_ids": [4242, 4243]}
                    ]
                },
                {
                    "run_id": "run-0002",
                    "state": "running",
                    "modes": {"cpu": "performance", "ram": "neutral"},
                    "usage": null,
                    "usage_unknown": "the run's cgroup could not be read",
                    "steps": [],
                    "granted_cores": null,
                    "flags": ["below_fair_share"]
                },
                {
                    "run_id": "run-0003",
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

    fn drawn(snapshot: &Snapshot, color: bool) -> (String, Buffer) {
        let mut terminal = Terminal::new(TestBackend::new(200, 40)).unwrap();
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
            text.contains("GPU            GPU-0000: busy 45%, memory used 2048 of 24576 MiB"),
            "{text}"
        );
        assert!(text.contains("q, Esc or Ctrl-C quits"), "{text}");
    }

    #[test]
    fn each_run_has_a_row_with_aligned_columns_and_a_row_per_further_step() {
        let (text, _) = drawn(&fixed(), true);
        let header = row(&text, "RUN");
        for column in [
            "STATE", "LEVEL", "MODES", "CPU", "RAM", "GPU MEM", "CORES", "RESOURCE", "STEP",
            "REASON",
        ] {
            assert!(header.contains(column), "{header}");
        }
        let first = row(&text, "run-0001");
        let cells: Vec<&str> = first
            .split("  ")
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect();
        assert_eq!(
            cells,
            [
                "run-0001",
                "running",
                "Tracked",
                "Yield First",
                "2.50 cores",
                "1024 MiB",
                "2048 MiB",
                "0-3,8",
                "CPU",
                "cap to 1.50 cores",
                "external_growth"
            ]
        );
        // Columns line up under the header.
        assert_eq!(header.find("STATE"), first.find("running"));
        assert_eq!(header.find("REASON"), first.find("external_growth"));
        // The second step continues under the same run.
        let lines: Vec<&str> = text.lines().collect();
        let at = lines.iter().position(|line| *line == first).unwrap();
        let next = lines[at + 1];
        assert_eq!(next.find("GPU memory GPU-0000"), header.find("RESOURCE"));
        assert!(next.contains("hint to 1024 MiB") && next.contains("yield_step_hint"));
        assert!(next.trim_start().starts_with("GPU memory"), "{next}");
        // Mixed modes name each resource; an ended run shows its exit code.
        assert!(row(&text, "run-0002").contains("CPU Performance, RAM Neutral"));
        assert!(row(&text, "run-0003").contains("stopped (exit 0)"));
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
            "run-0001  starved for 4 min 10 s",
            "run-0001  below fair share: the other users' threads get more of the CPU",
            "run-0001  bottleneck: causes OMP_NUM_THREADS=1",
            "run-0001  possibly misdirected affinity change: threads 4242, 4243",
            "run-0002  below fair share",
            "run-0002  usage unknown: the run's cgroup could not be read",
        ] {
            assert!(text.contains(phrase), "{phrase:?} missing in:\n{text}");
        }
        assert_eq!(
            flag_text(&serde_json::json!({"kind": "starved", "for_s": 45}), 0),
            "starved for 45 s"
        );
        assert_eq!(
            flag_text(&serde_json::json!({"type": "new_flag", "level": 3}), 0),
            "new flag: level 3"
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
        let line = row(&text, "run-0002");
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
        assert!(text.contains("run-0001  starved: since earlier"), "{text}");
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
