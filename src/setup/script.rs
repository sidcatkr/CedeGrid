//! `cedegrid setup <script>` (003 FR-020, FR-026): setup scoped to one script's per-job entry in
//! `./cedegrid.toml`. Floors, the node cap and margins are host-wide: the interface shows them
//! read-only, and their flags are refused here.

use super::*;
use crate::run::scope::{self, Changes, EntryPlan, EntryTarget, Global};

/// The note under the host-wide values.
pub const READ_ONLY_NOTE: &str = "Floors, the node cap and margins are host settings; `cedegrid setup` without a script changes them.";

/// What a scoped run reports: 001's setup report, with the table it edits.
#[derive(Debug, Clone, Serialize)]
pub struct ScriptReport {
    pub written: bool,
    pub path: PathBuf,
    /// `run."<script>"`, or `run."<script>".profiles.NAME`.
    pub entry: String,
    pub choices: BTreeMap<String, serde_json::Value>,
    pub exceptions: Vec<ExceptionNotice>,
}

/// Runs scoped setup and prints its result; returns the exit status.
pub fn main(args: &SetupArgs) -> i32 {
    match run(args) {
        Ok(report) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
                );
            } else {
                if report.written {
                    println!("wrote {}", report.path.display());
                } else {
                    println!("{} unchanged", report.path.display());
                }
                println!("  entry [{}]", report.entry);
                for (key, value) in &report.choices {
                    println!("  {key} = {value}");
                }
            }
            0
        }
        Err(error) => report_error(&error, args.json),
    }
}

/// Refuses the flags a script's entry cannot hold.
fn refuse_host_wide(args: &SetupArgs) -> Result<()> {
    let host_wide: Vec<&str> = [
        ("--default-mode", args.default_mode.is_some()),
        ("--max-mode", args.max_mode.is_some()),
        ("--ram-floor-mib", args.ram_floor_mib.is_some()),
        ("--gpu-floor-mib", args.gpu_floor_mib.is_some()),
        ("--margin", !args.margins.is_empty()),
        (
            "--guaranteed-hint-deadline-s",
            args.guaranteed_hint_deadline_s.is_some(),
        ),
        ("--set", !args.sets.is_empty()),
        ("--acknowledge-caution", !args.acknowledge.is_empty()),
        ("--allow-unprotected", args.allow_unprotected),
        ("--disallow-unprotected", args.disallow_unprotected),
        ("--priority-over-plain", args.priority_over_plain),
        ("--no-priority-over-plain", args.no_priority_over_plain),
    ]
    .into_iter()
    .filter(|(_, set)| *set)
    .map(|(flag, _)| flag)
    .collect();
    if !host_wide.is_empty() {
        return Err(argument(format!(
            "{} cannot be set for a script; {} without a script",
            host_wide.join(", "),
            scope::HOST_WIDE_REFUSAL
        )));
    }
    let other: Vec<&str> = [
        ("--role", args.role.is_some()),
        ("--endpoint", args.endpoint.is_some()),
        ("--listen", args.listen.is_some()),
        ("--state-dir", args.state_dir.is_some()),
        (
            "--operator-fingerprint",
            args.operator_fingerprint.is_some(),
        ),
        ("--ca-cert", args.ca_cert.is_some()),
        ("--certificate", args.certificate.is_some()),
        ("--private-key", args.private_key.is_some()),
    ]
    .into_iter()
    .filter(|(_, set)| *set)
    .map(|(flag, _)| flag)
    .collect();
    if !other.is_empty() {
        return Err(argument(format!(
            "{} {} not apply to a script's entry",
            other.join(", "),
            if other.len() == 1 { "does" } else { "do" }
        )));
    }
    if args.script.is_some() && !args.command.is_empty() {
        return Err(argument(
            "give either a script or a command after --, not both",
        ));
    }
    Ok(())
}

/// The command whose script names the entry.
fn command(args: &SetupArgs) -> Vec<String> {
    match &args.script {
        Some(script) => vec![script.clone()],
        None => args.command.clone(),
    }
}

/// The edits the flags ask for; `--mode RESOURCE=default` removes that mode.
pub fn changes_from_args(args: &SetupArgs) -> Result<Changes> {
    let mut removed = Vec::new();
    let mut modes = Vec::new();
    for item in &args.modes {
        match item.split_once('=') {
            Some((resource, "default")) => removed.push(parse_resource(resource, "--mode")?),
            _ => modes.push(item.clone()),
        }
    }
    let flags = scope::Flags {
        cpu_millicores: args.cpu_millicores,
        ram_mib: args.ram_mib,
        gpu_vram_mib: args.gpu_vram_mib.clone(),
        allocation_class: args.allocation_class.clone(),
        max_attempts: args.max_attempts,
        contention_modes: modes,
        threads: args.threads.clone(),
        env: args.env.clone(),
        profile: args.profile.clone(),
        save_env: args.save_env,
        ..scope::Flags::default()
    };
    let mut changes = scope::save_changes(&flags).map_err(|error| argument(error.to_string()))?;
    for kind in removed {
        changes.contention_modes.insert(kind, None);
    }
    Ok(changes)
}

pub fn run(args: &SetupArgs) -> Result<ScriptReport> {
    refuse_host_wide(args)?;
    let mut changes = changes_from_args(args)?;
    let cwd = std::env::current_dir().context("cannot read the working directory")?;
    let place = scope::Place::current(&cwd)?;
    let target = scope::local_target(&place, &command(args), args.profile.as_deref())
        .map_err(|error| invalid(format!("{error:#}")))?;
    let global = Global::load(&place.global).map_err(|error| invalid(format!("{error:#}")))?;
    let interactive =
        !args.non_interactive && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if interactive {
        changes = interface(target.clone(), global, changes)?.ok_or_else(cancelled)?;
    }
    let plan = scope::write(&target, &changes).map_err(|error| invalid(format!("{error:#}")))?;
    Ok(ScriptReport {
        written: plan.changed,
        path: target.path.clone(),
        entry: target.table(),
        choices: plan.changes,
        exceptions: Vec::new(),
    })
}

#[cfg(unix)]
fn interface(target: EntryTarget, global: Global, flags: Changes) -> Result<Option<Changes>> {
    if !super::interface::cursor_control() {
        return Err(fail(
            2,
            "ERR_CEDEGRID_SETUP_TERMINAL",
            "this terminal cannot run setup's interface, which needs cursor movement",
        ));
    }
    let mut state = screen::State::new(target, global, flags);
    let glyphs = super::interface::Glyphs::detect();
    Ok(
        match screen::run(&mut state, Style::detect().color, glyphs)? {
            screen::Outcome::Done(changes) => Some(changes),
            screen::Outcome::Cancelled => None,
        },
    )
}

#[cfg(not(unix))]
fn interface(_: EntryTarget, _: Global, _: Changes) -> Result<Option<Changes>> {
    Err(fail(
        5,
        "ERR_CEDEGRID_UNSUPPORTED_PLATFORM",
        "the per-job setup interface needs Linux or macOS",
    ))
}

/// The keyboard interface for one script's entry, in the global setup's look: the entry's
/// settings, changed in place with Left and Right, then the host-wide values read-only.
#[cfg(unix)]
pub mod screen {
    use super::*;
    use crate::setup::interface::screen::{Key, drive};
    use crate::setup::interface::{Glyphs, window_start};
    use crate::tui_style::Palette;
    use ratatui::Frame;
    use ratatui::layout::{Constraint, Direction, Layout, Rect};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

    /// A setting the entry holds.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub enum Row {
        Mode(ResourceKind),
        CpuMillicores,
        RamMib,
        AllocationClass,
        MaxAttempts,
        Threads,
    }

    /// A value a row can take; `Unset` leaves it to the global setup or the default.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Value {
        Unset,
        Mode(ContentionMode),
        Number(u64),
        Text(&'static str),
    }

    /// The rows, in order.
    pub fn rows() -> Vec<Row> {
        let mut rows: Vec<Row> = ResourceKind::ALL.into_iter().map(Row::Mode).collect();
        rows.extend([
            Row::CpuMillicores,
            Row::RamMib,
            Row::AllocationClass,
            Row::MaxAttempts,
            Row::Threads,
        ]);
        rows
    }

    impl Row {
        pub fn label(self) -> String {
            match self {
                Row::Mode(kind) => format!("{} mode", resource_label(kind)),
                Row::CpuMillicores => "CPU request".into(),
                Row::RamMib => "RAM request".into(),
                Row::AllocationClass => "Allocation class".into(),
                Row::MaxAttempts => "Max attempts".into(),
                Row::Threads => "Library thread counts".into(),
            }
        }

        /// The key the row writes, within the entry.
        pub fn key(self) -> String {
            match self {
                Row::Mode(kind) => format!("contention_modes.{}", kind.name()),
                Row::CpuMillicores => "cpu_millicores".into(),
                Row::RamMib => "ram_mib".into(),
                Row::AllocationClass => "allocation_class".into(),
                Row::MaxAttempts => "max_attempts".into(),
                Row::Threads => "threads".into(),
            }
        }

        /// What the row sets, from the task schema where it has the field; each mode row says
        /// which resource it covers.
        pub fn help(self) -> String {
            if let Row::Mode(kind) = self {
                return format!(
                    "How this script gives way on {} when other work needs it.",
                    super::resource_label(kind)
                );
            }
            let name = match self {
                Row::Mode(_) => "contention_modes",
                Row::CpuMillicores => "cpu_millicores",
                Row::RamMib => "ram_mib",
                Row::AllocationClass => "allocation_class",
                Row::MaxAttempts => "max_attempts",
                Row::Threads => "threads",
            };
            crate::task_schema::FIELDS
                .iter()
                .find(|field| field.name == name)
                .map_or(
                    "Sets OMP_NUM_THREADS, MKL_NUM_THREADS and OPENBLAS_NUM_THREADS to the granted cores at launch.",
                    |field| field.help,
                )
                .to_owned()
        }

        fn current(self, settings: &scope::Settings) -> Value {
            let number = |value: Option<u64>| value.map_or(Value::Unset, Value::Number);
            match self {
                Row::Mode(kind) => settings
                    .contention_modes
                    .get(&kind)
                    .map_or(Value::Unset, |mode| Value::Mode(*mode)),
                Row::CpuMillicores => number(settings.cpu_millicores),
                Row::RamMib => number(settings.ram_mib),
                Row::AllocationClass => settings
                    .allocation_class
                    .as_deref()
                    .and_then(|class| scope::CLASSES.iter().find(|known| **known == class))
                    .map_or(Value::Unset, |class| Value::Text(class)),
                Row::MaxAttempts => number(settings.max_attempts.map(u64::from)),
                Row::Threads => settings
                    .threads
                    .as_ref()
                    .map_or(Value::Unset, |_| Value::Text(scope::THREADS_AUTO)),
            }
        }

        /// Records `value` in `changes`.
        fn apply(self, changes: &mut Changes, value: &Value) {
            let number = match value {
                Value::Number(number) => Some(*number),
                _ => None,
            };
            let text = match value {
                Value::Text(text) => Some((*text).to_owned()),
                _ => None,
            };
            match self {
                Row::Mode(kind) => {
                    let mode = match value {
                        Value::Mode(mode) => Some(*mode),
                        _ => None,
                    };
                    changes.contention_modes.insert(kind, mode);
                }
                Row::CpuMillicores => changes.cpu_millicores = Some(number),
                Row::RamMib => changes.ram_mib = Some(number),
                Row::AllocationClass => changes.allocation_class = Some(text),
                Row::MaxAttempts => {
                    changes.max_attempts =
                        Some(number.and_then(|number| u32::try_from(number).ok()))
                }
                Row::Threads => changes.threads = Some(text),
            }
        }
    }

    /// The entry's values so far, over what the table holds.
    pub struct State {
        pub target: EntryTarget,
        pub global: Global,
        pub values: BTreeMap<Row, Value>,
        /// Flag edits no row shows: GPU memory and environment names.
        flags: Changes,
    }

    impl State {
        pub fn new(target: EntryTarget, global: Global, flags: Changes) -> Self {
            // A flag given with the terminal starts its row at the flag's value.
            let values = rows()
                .into_iter()
                .map(|row| {
                    let value =
                        flagged(row, &flags).unwrap_or_else(|| row.current(&target.current));
                    (row, value)
                })
                .collect();
            Self {
                target,
                global,
                values,
                flags,
            }
        }

        /// What the table falls back to for `row` when the entry does not set it.
        pub fn fallback(&self, row: Row) -> String {
            match row {
                Row::Mode(kind) if self.global.sets.contains(&kind) => format!(
                    "host setting: {}",
                    self.global.config.contention.configured_mode(kind).label()
                ),
                Row::Mode(kind) => scope::default_mode(kind).map_or_else(
                    |_| "default".into(),
                    |mode| format!("default: {}", mode.label()),
                ),
                Row::CpuMillicores => scope::default_number("cpu_millicores")
                    .map_or_else(|_| "default".into(), |n| format!("default: {} m", group(n))),
                Row::RamMib => scope::default_number("ram_mib").map_or_else(
                    |_| "default".into(),
                    |n| format!("default: {} MiB", group(n)),
                ),
                Row::AllocationClass => scope::default_class()
                    .map_or_else(|_| "default".into(), |class| format!("default: {class}")),
                Row::MaxAttempts => "default: unbounded".into(),
                Row::Threads => "default: off".into(),
            }
        }

        /// The options Left and Right step through, the current value included.
        pub fn options(&self, row: Row) -> Vec<Value> {
            let current = &self.values[&row];
            let mut options = vec![Value::Unset];
            match row {
                Row::Mode(_) => {
                    let cap = self.global.cap();
                    options.extend(
                        ContentionMode::ALL
                            .into_iter()
                            .filter(|mode| *mode <= cap)
                            .map(Value::Mode),
                    );
                }
                Row::CpuMillicores | Row::RamMib | Row::MaxAttempts => {
                    let mut numbers: Vec<u64> = match row {
                        Row::CpuMillicores => vec![250, 500, 1000, 2000, 4000, 8000, 16_000],
                        Row::RamMib => vec![256, 512, 1024, 2048, 4096, 8192, 16_384, 32_768],
                        _ => vec![1, 2, 3, 5, 10],
                    };
                    if let Value::Number(number) = current {
                        numbers.push(*number);
                    }
                    numbers.sort_unstable();
                    numbers.dedup();
                    options.extend(numbers.into_iter().map(Value::Number));
                }
                Row::AllocationClass => {
                    options.extend(scope::CLASSES.iter().copied().map(Value::Text))
                }
                Row::Threads => options.push(Value::Text(scope::THREADS_AUTO)),
            }
            if !options.contains(current) {
                options.push(current.clone());
            }
            options
        }

        /// The value as the screen shows it.
        pub fn show(&self, row: Row, value: &Value) -> String {
            match value {
                Value::Unset => format!("not set ({})", self.fallback(row)),
                Value::Mode(mode) if *mode > self.global.cap() => format!(
                    "{} (runs at {}, the node cap)",
                    mode.label(),
                    self.global.cap().label()
                ),
                Value::Mode(mode) => mode.label().into(),
                Value::Number(number) => match row {
                    Row::CpuMillicores => format!("{} m", group(*number)),
                    Row::RamMib => format!("{} MiB", group(*number)),
                    _ => number.to_string(),
                },
                Value::Text(text) => (*text).into(),
            }
        }

        pub fn changes(&self) -> Changes {
            let mut changes = self.flags.clone();
            for (row, value) in &self.values {
                row.apply(&mut changes, value);
            }
            changes
        }

        pub fn plan(&self) -> Result<EntryPlan> {
            scope::plan(&self.target, &self.changes())
        }

        /// The host-wide values, read-only: the node cap, the floors and the margins.
        pub fn host_wide(&self) -> Vec<(String, String)> {
            let config = &self.global.config;
            let mut lines = vec![(
                Field::MaxMode.label(),
                match config.contention.max_mode {
                    Some(mode) => mode.label().to_owned(),
                    None => format!("{} (no explicit cap)", self.global.cap().label()),
                },
            )];
            for field in node_fields() {
                if matches!(field, Field::RamFloor | Field::GpuFloor | Field::Margin(..)) {
                    lines.push((field.label(), field.show(field.current(config), config)));
                }
            }
            lines
        }
    }

    /// The value a flag gives `row`, if any.
    fn flagged(row: Row, flags: &Changes) -> Option<Value> {
        let number = |value: Option<Option<u64>>| {
            value.map(|value| value.map_or(Value::Unset, Value::Number))
        };
        let text = |value: &Option<Option<String>>, known: &[&'static str]| {
            value.as_ref().map(|value| {
                value
                    .as_deref()
                    .and_then(|value| known.iter().find(|known| **known == value))
                    .map_or(Value::Unset, |known| Value::Text(known))
            })
        };
        match row {
            Row::Mode(kind) => flags
                .contention_modes
                .get(&kind)
                .map(|mode| mode.map_or(Value::Unset, Value::Mode)),
            Row::CpuMillicores => number(flags.cpu_millicores),
            Row::RamMib => number(flags.ram_mib),
            Row::AllocationClass => text(&flags.allocation_class, scope::CLASSES),
            Row::MaxAttempts => number(flags.max_attempts.map(|value| value.map(u64::from))),
            Row::Threads => text(&flags.threads, &[scope::THREADS_AUTO]),
        }
    }

    pub enum Outcome {
        Done(Changes),
        Cancelled,
    }

    pub enum View {
        Main,
        Review(Box<Result<EntryPlan, String>>),
    }

    /// The highlighted row (the settings, then Review and write, then Cancel) and what is shown.
    pub struct Screen {
        pub rows: Vec<Row>,
        pub row: usize,
        pub view: View,
        pub notice: Option<String>,
    }

    impl Default for Screen {
        fn default() -> Self {
            Self {
                rows: rows(),
                row: 0,
                view: View::Main,
                notice: None,
            }
        }
    }

    impl Screen {
        /// One key; an outcome ends the screen.
        pub fn key(&mut self, state: &mut State, key: Key) -> Option<Outcome> {
            let total = self.rows.len() + 2;
            let view = std::mem::replace(&mut self.view, View::Main);
            self.view = match view {
                View::Main => match key {
                    Key::Cancel => return Some(Outcome::Cancelled),
                    Key::Up => {
                        self.row = (self.row + total - 1) % total;
                        View::Main
                    }
                    Key::Down => {
                        self.row = (self.row + 1) % total;
                        View::Main
                    }
                    Key::Left | Key::Right if self.row < self.rows.len() => {
                        let row = self.rows[self.row];
                        let options = state.options(row);
                        let at = options
                            .iter()
                            .position(|value| *value == state.values[&row])
                            .unwrap_or(0);
                        let next = if key == Key::Left {
                            at.saturating_sub(1)
                        } else {
                            (at + 1).min(options.len().saturating_sub(1))
                        };
                        if let Some(value) = options.get(next) {
                            state.values.insert(row, value.clone());
                        }
                        View::Main
                    }
                    Key::Enter if self.row == self.rows.len() => {
                        self.notice = None;
                        View::Review(Box::new(state.plan().map_err(|error| format!("{error:#}"))))
                    }
                    Key::Enter if self.row == self.rows.len() + 1 => {
                        return Some(Outcome::Cancelled);
                    }
                    _ => View::Main,
                },
                View::Review(plan) => match (key, *plan) {
                    (Key::Enter, Ok(_)) => return Some(Outcome::Done(state.changes())),
                    (Key::Enter, Err(error)) => {
                        self.notice = Some(error);
                        View::Main
                    }
                    (Key::Cancel, _) => View::Main,
                    (_, plan) => View::Review(Box::new(plan)),
                },
            };
            None
        }
    }

    /// One frame.
    pub fn draw(frame: &mut Frame, state: &State, screen: &Screen, color: bool, glyphs: Glyphs) {
        let palette = Palette { color };
        let [header, body, footer] = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(4),
                Constraint::Length(2),
            ])
            .areas(frame.area());
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(
                    format!("CedeGrid setup for {}", state.target.key),
                    palette.title(),
                ),
                Line::raw(format!(
                    "Entry: [{}] in {}",
                    state.target.table(),
                    state.target.display
                )),
                Line::raw(format!(
                    "Host settings: {}",
                    state.global.path.as_ref().map_or_else(
                        || "defaults (no host configuration file)".into(),
                        |path| path.display().to_string()
                    )
                )),
            ]),
            header,
        );
        let hint = match &screen.view {
            View::Main => super::interface::hint_main(&glyphs),
            View::Review(_) => super::interface::HINT_REVIEW.to_owned(),
        };
        let mut footer_lines = Vec::new();
        if let Some(notice) = &screen.notice {
            footer_lines.push(Line::from(vec![
                Span::styled("Cannot write: ", palette.refusal()),
                Span::raw(notice.clone()),
            ]));
        }
        footer_lines.push(Line::styled(hint, palette.dim()));
        frame.render_widget(Paragraph::new(footer_lines), footer);
        match &screen.view {
            View::Main => main(frame, body, state, screen, palette, glyphs),
            View::Review(plan) => {
                let mut lines = vec![
                    Line::styled("Review before writing", palette.title()),
                    Line::raw(""),
                    Line::raw(format!("File: {}", state.target.display)),
                    Line::raw(format!("Entry: [{}]", state.target.table())),
                    Line::raw(""),
                ];
                match plan.as_ref() {
                    Ok(plan) if plan.changes.is_empty() && !plan.changed => {
                        lines.push(Line::raw("No changes; the file stays as it is."))
                    }
                    Ok(plan) if plan.changes.is_empty() => {
                        lines.push(Line::raw("Creates the entry with no settings."))
                    }
                    Ok(plan) => lines.extend(plan.changes.iter().map(|(key, value)| {
                        Line::raw(if value.is_null() {
                            format!("  {key} removed")
                        } else {
                            format!("  {key} = {value}")
                        })
                    })),
                    Err(error) => lines.push(Line::from(vec![
                        Span::styled("Cannot write: ", palette.refusal()),
                        Span::raw(error.clone()),
                    ])),
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
            }
        }
    }

    fn entry_text(state: &State) -> [(String, String); 2] {
        let current = &state.target.current;
        let gpus = state
            .flags
            .gpu_vram_mib
            .clone()
            .unwrap_or_else(|| current.gpu_vram_mib.clone());
        let mut names = current.env.clone();
        names.extend(
            state
                .flags
                .env
                .iter()
                .filter(|name| !current.env.contains(name))
                .cloned(),
        );
        [
            (
                "GPU memory".into(),
                match gpus {
                    Some(gpus) if !gpus.is_empty() => gpus
                        .iter()
                        .map(|(gpu, mib)| format!("{gpu}={mib}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    _ => "none (set with --gpu-vram-mib)".into(),
                },
            ),
            (
                "Environment".into(),
                if names.is_empty() {
                    "none (set with --env)".into()
                } else {
                    names.join(", ")
                },
            ),
        ]
    }

    /// The entry's settings and the host-wide values on the left, the side pane on the right.
    fn main(
        frame: &mut Frame,
        body: Rect,
        state: &State,
        screen: &Screen,
        palette: Palette,
        glyphs: Glyphs,
    ) {
        let [list, pane] = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .areas(body);
        let host_wide = state.host_wide();
        let label_width = screen
            .rows
            .iter()
            .map(|row| row.label().chars().count())
            .chain(host_wide.iter().map(|(label, _)| label.chars().count()))
            .max()
            .unwrap_or(0)
            + 2;
        let pointer = |selected: bool| {
            Span::raw(if selected {
                format!("{} ", glyphs.pointer)
            } else {
                "  ".into()
            })
        };
        let highlight = |selected: bool| {
            if selected {
                palette.selected()
            } else {
                Default::default()
            }
        };
        let mut lines: Vec<(Option<usize>, Line)> =
            vec![(None, Line::styled("This script", palette.title()))];
        for (index, row) in screen.rows.iter().enumerate() {
            let selected = index == screen.row;
            lines.push((
                Some(index),
                Line::from(vec![
                    pointer(selected),
                    Span::styled(
                        format!("{:<label_width$}", row.label()),
                        highlight(selected),
                    ),
                    Span::raw(state.show(*row, &state.values[row])),
                ]),
            ));
        }
        for (label, value) in entry_text(state) {
            lines.push((None, Line::raw(format!("  {label:<label_width$}{value}"))));
        }
        lines.push((None, Line::raw("")));
        lines.push((
            None,
            Line::styled("Host settings (read-only)", palette.title()),
        ));
        for (label, value) in host_wide {
            lines.push((
                None,
                Line::styled(format!("  {label:<label_width$}{value}"), palette.dim()),
            ));
        }
        for line in wrap(
            READ_ONLY_NOTE,
            usize::from(list.width).saturating_sub(4).max(20),
        ) {
            lines.push((None, Line::styled(format!("  {line}"), palette.dim())));
        }
        lines.push((None, Line::raw("")));
        for (index, text) in [
            (screen.rows.len(), "Review and write"),
            (screen.rows.len() + 1, "Cancel"),
        ] {
            let selected = index == screen.row;
            lines.push((
                Some(index),
                Line::from(vec![
                    pointer(selected),
                    Span::styled(text, highlight(selected)),
                ]),
            ));
        }
        let height = usize::from(list.height);
        let at = lines
            .iter()
            .position(|(row, _)| *row == Some(screen.row))
            .unwrap_or(0);
        let start = window_start(lines.len(), height, at);
        frame.render_widget(
            Paragraph::new(
                lines
                    .into_iter()
                    .skip(start)
                    .take(height)
                    .map(|(_, line)| line)
                    .collect::<Vec<_>>(),
            ),
            list,
        );
        frame.render_widget(
            Paragraph::new(side_pane(state, screen, palette))
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::LEFT)
                        .title(" About this setting "),
                ),
            pane,
        );
    }

    /// What the side pane says about the highlighted row.
    pub fn side_pane(state: &State, screen: &Screen, palette: Palette) -> Vec<Line<'static>> {
        let Some(row) = screen.rows.get(screen.row).copied() else {
            return vec![Line::raw(if screen.row == screen.rows.len() {
                "Shows every change before anything is written; Enter there writes the file."
            } else {
                "Leaves the file as it is."
            })];
        };
        let mut lines = vec![
            Line::styled(row.label(), palette.title()),
            Line::raw(row.help()),
            Line::raw(""),
            Line::raw(format!("Value: {}", state.show(row, &state.values[&row]))),
            Line::raw(format!("Saved as {}.{}", state.target.table(), row.key())),
        ];
        if let Row::Mode(_) = row {
            lines.push(Line::raw(format!(
                "The node cap is {}; a higher mode runs at the cap.",
                state.global.cap().label()
            )));
        }
        lines
    }

    pub fn run(state: &mut State, color: bool, glyphs: Glyphs) -> Result<Outcome> {
        let mut app = (state, Screen::default());
        drive(
            &mut app,
            color,
            |frame, (state, screen), color| draw(frame, state, screen, color, glyphs),
            |(state, screen), key| screen.key(state, key),
        )
    }
}
