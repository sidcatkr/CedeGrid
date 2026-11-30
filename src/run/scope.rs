//! Per-job settings (003 US3, FR-020 to FR-026): the `cedegrid.toml` lookup, the script's key,
//! entries and profiles, precedence with a source for every effective value, `--save` and
//! `--explain`.
//!
//! The logic works over [`Flags`]; [`flags`] is the one place that reads `run`'s arguments.

use super::RunArgs;
use crate::config::Config;
use crate::contention::{ContentionMode, ResourceKind};
use crate::task_schema::FIELDS;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use toml_edit::{DocumentMut, Item};

/// `run`'s arguments as [`Flags`]: an unset flag is `None` or empty, so `--from-json`'s job, an
/// entry or a default fills it. With no command given, the job's command runs.
fn flags(args: &RunArgs, job: Option<JobJson>) -> Flags {
    let command = match &job {
        Some(job) if args.command.is_empty() => job.argv.clone(),
        _ => args.command.clone(),
    };
    Flags {
        cpu_millicores: args.cpu_millicores,
        ram_mib: args.ram_mib,
        gpu_vram_mib: args.gpu_vram_mib.clone(),
        allocation_class: args.allocation_class.clone(),
        max_attempts: args.max_attempts,
        contention_modes: args.modes.clone(),
        threads: args.threads.clone(),
        env: args.env.clone(),
        profile: args.profile.clone(),
        no_setup: args.no_setup,
        save_env: args.save_env,
        unprotected: args.unprotected,
        confirm_unprotected: args.confirm_unprotected,
        admit_immediately: args.admit_immediately,
        confirm_admit_immediately: args.confirm_admit_immediately,
        command,
        gpu: args.gpu.clone(),
        job,
    }
}

/// The per-job file's name.
pub const FILE_NAME: &str = "cedegrid.toml";

/// Interpreters whose script, not the interpreter, names the entry (FR-022). `python3.N` stands
/// for any `python3.` followed by digits.
pub const INTERPRETERS: &[&str] = &[
    "python",
    "python3",
    "python3.N",
    "pypy",
    "pypy3",
    "bash",
    "sh",
    "zsh",
    "dash",
    "node",
    "deno",
    "bun",
    "ruby",
    "perl",
    "Rscript",
    "julia",
    "lua",
    "php",
];

/// Interpreter options that run inline code, which names no script.
const INLINE_CODE: &[&str] = &["-c", "-e", "-E", "--eval"];

/// Interpreter options whose value is the next word, so that word is not the script.
const OPTIONS_WITH_VALUE: &[&str] = &["-W", "-X", "-r", "--require", "-I", "-o", "-O"];

/// The keys a per-job table may hold (FR-026).
pub const ENTRY_KEYS: &[&str] = &[
    "contention_modes",
    "cpu_millicores",
    "ram_mib",
    "gpu_vram_mib",
    "allocation_class",
    "max_attempts",
    "threads",
    "env",
    "env_values",
    "profiles",
];

/// Words that mark a host-wide setting, which an entry refuses: floors, the node cap and margins.
pub const HOST_WIDE: &[&str] = &[
    "floor", "floors", "reserve", "cap", "max_mode", "margin", "margins",
];

/// The sentence that refuses a host-wide setting in a per-job place.
pub const HOST_WIDE_REFUSAL: &str =
    "floors, the node cap and margins are host-wide and set with `cedegrid setup`";

/// Task fields requested per run only (004 FR-012, 006): never stored.
const NOT_STORABLE: &[&str] = &[
    "unprotected",
    "confirm_unprotected",
    "admit_immediately",
    "confirm_admit_immediately",
    "allow_unprotected",
];

/// The error code for an opt-in that cannot be stored (004).
pub const NOT_STORABLE_CODE: &str = "ERR_CEDEGRID_UNPROTECTED_NOT_STORABLE";

/// The allocation classes `allocation_class` takes.
pub const CLASSES: &[&str] = &["guaranteed", "opportunistic"];

/// The one value `threads` takes (FR-061).
pub const THREADS_AUTO: &str = "auto";

/// The settings a run gives on its command line, by task-schema name. `None` and empty mean not
/// given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags {
    pub cpu_millicores: Option<u64>,
    pub ram_mib: Option<u64>,
    /// GPU=MIB items.
    pub gpu_vram_mib: Vec<String>,
    pub allocation_class: Option<String>,
    pub max_attempts: Option<u32>,
    /// MODE for every resource, or RESOURCE=MODE; `-` may stand for `_`.
    pub contention_modes: Vec<String>,
    /// `auto` (FR-061).
    pub threads: Option<String>,
    /// NAME=VALUE, or NAME to pass this shell's value.
    pub env: Vec<String>,
    /// `--gpu N|auto` (FR-027); a flag only for now, not stored in a per-job entry.
    pub gpu: Option<String>,
    /// `-p NAME`.
    pub profile: Option<String>,
    pub no_setup: bool,
    pub save_env: bool,
    pub unprotected: bool,
    pub confirm_unprotected: bool,
    pub admit_immediately: bool,
    pub confirm_admit_immediately: bool,
    /// The command and its arguments.
    pub command: Vec<String>,
    /// `--from-json`'s job: its fields count after the flags, before any per-job entry (FR-005).
    pub job: Option<JobJson>,
}

/// The settings `--from-json`'s job sets, and its command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobJson {
    pub file: PathBuf,
    pub settings: Settings,
    pub argv: Vec<String>,
}

impl JobJson {
    /// The settings of the job `task`, read from `file`. Its resources and class always count;
    /// its optional fields count only where the job sets them.
    pub fn of(file: &Path, task: &crate::execution_model::LaunchRequest) -> Result<Self> {
        let at = file.display();
        ensure!(
            task.resources.cpu_millicores >= 1 && task.resources.ram_mib >= 1,
            "{at}: cpu_millicores and ram_mib must be at least 1"
        );
        ensure!(
            task.max_attempts != Some(0),
            "{at}: max_attempts must be at least 1"
        );
        ensure!(!task.argv.is_empty(), "{at}: argv is empty");
        for name in task.env.keys() {
            ensure!(
                valid_env_name(name),
                "{at}: env holds an invalid name {name:?}"
            );
        }
        let class = match task.class {
            crate::execution_model::AllocationClass::Guaranteed => "guaranteed",
            crate::execution_model::AllocationClass::Opportunistic => "opportunistic",
        };
        Ok(Self {
            file: file.to_path_buf(),
            settings: Settings {
                contention_modes: task
                    .contention
                    .as_ref()
                    .map(|contention| contention.modes.clone())
                    .unwrap_or_default(),
                cpu_millicores: Some(task.resources.cpu_millicores),
                ram_mib: Some(task.resources.ram_mib),
                gpu_vram_mib: Some(task.resources.gpu_memory_mib.clone()),
                allocation_class: Some(class.to_owned()),
                max_attempts: task.max_attempts,
                threads: task.threads.map(|_| THREADS_AUTO.to_owned()),
                env: Vec::new(),
                env_values: task.env.clone(),
            },
            argv: task.argv.clone(),
        })
    }

    fn get<T>(&self, pick: impl Fn(&Settings) -> Option<T>) -> Option<(T, Origin)> {
        pick(&self.settings).map(|value| {
            (
                value,
                Origin::JobJson {
                    file: self.file.clone(),
                },
            )
        })
    }
}

/// Where a run looks for its settings.
#[derive(Debug, Clone)]
pub struct Place {
    /// The working directory.
    pub cwd: PathBuf,
    /// The lookup stops after this directory when the working directory is under it.
    pub home: Option<PathBuf>,
    /// The global setup's file; it need not exist.
    pub global: PathBuf,
}

impl Place {
    /// This process's home and global setup file, for `cwd`.
    pub fn current(cwd: &Path) -> Result<Self> {
        Ok(Self {
            cwd: cwd.to_path_buf(),
            home: std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
            global: super::config_path()?,
        })
    }
}

/// One `--explain` row: an effective value and where it comes from (FR-024, SC-007).
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// The task-schema name; each resource's mode is `contention_modes.RESOURCE`, and `env`
    /// has one row per variable.
    pub field: &'static str,
    /// The value as people read it.
    pub value: String,
    /// `flag`, `job_json`, `per_job`, `global_setup`, `default` or `threads_auto`.
    pub from: String,
    /// The file, for `job_json`, `per_job` and `global_setup`.
    pub file: Option<PathBuf>,
    /// The table, for `per_job`: `run."train.py"` or `run."train.py".profiles.NAME`.
    pub key: Option<String>,
    /// The mode asked for, when the node cap lowered it.
    pub requested: Option<String>,
    /// The value as `--json` shows it.
    pub value_json: Json,
}

/// The values a run uses, each with its source.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub cpu_millicores: u64,
    pub ram_mib: u64,
    pub allocation_class: String,
    pub max_attempts: Option<u32>,
    /// GPU=MIB items.
    pub gpu_vram_mib: Vec<String>,
    /// NAME=VALUE, or NAME to pass this shell's value.
    pub env: Vec<String>,
    /// RESOURCE=MODE for each mode a flag or a per-job entry sets, within the node cap; a
    /// resource left out keeps the node's mode.
    pub modes: Vec<String>,
    /// `Some("auto")` when the thread variables are set at launch (FR-061).
    pub threads: Option<String>,
    /// `--gpu`: a device index or `auto`; None picks no GPU.
    pub gpu: Option<String>,
    /// The lines `run` prints before it starts: the entry used and any mode the cap lowered.
    pub notice: Option<String>,
    pub sources: Vec<Source>,
}

/// Where a value comes from, before it becomes a [`Source`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    Flag,
    JobJson { file: PathBuf },
    PerJob { file: PathBuf, key: String },
    GlobalSetup { file: PathBuf },
    Default,
}

impl Origin {
    fn row(&self, field: &'static str, value: String, value_json: Json) -> Source {
        let (from, file, key) = match self {
            Origin::Flag => ("flag", None, None),
            Origin::JobJson { file } => ("job_json", Some(file.clone()), None),
            Origin::PerJob { file, key } => ("per_job", Some(file.clone()), Some(key.clone())),
            Origin::GlobalSetup { file } => ("global_setup", Some(file.clone()), None),
            Origin::Default => ("default", None, None),
        };
        Source {
            field,
            value,
            from: from.to_owned(),
            file,
            key,
            requested: None,
            value_json,
        }
    }
}

/// The settings one per-job table holds, validated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub contention_modes: BTreeMap<ResourceKind, ContentionMode>,
    pub cpu_millicores: Option<u64>,
    pub ram_mib: Option<u64>,
    pub gpu_vram_mib: Option<BTreeMap<String, u64>>,
    pub allocation_class: Option<String>,
    pub max_attempts: Option<u32>,
    pub threads: Option<String>,
    pub env: Vec<String>,
    pub env_values: BTreeMap<String, String>,
}

/// One script's entry and its profiles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub settings: Settings,
    pub profiles: BTreeMap<String, Settings>,
}

/// A per-job file, validated as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobFile {
    pub path: PathBuf,
    pub entries: BTreeMap<String, Entry>,
}

impl JobFile {
    fn directory(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("/"))
    }
}

/// `path` with `.` dropped and `..` taken back, without touching the filesystem.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The real directory when it resolves, else its lexical form: the lookup and the key compare
/// paths as the working directory reports them.
fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| lexical(path))
}

/// What names a command's entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Script {
    /// A script path, as given.
    Path(String),
    /// A program found on PATH, or `-m pkg`.
    Name(String),
}

fn is_interpreter(word: &str) -> bool {
    let name = Path::new(word)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(word);
    INTERPRETERS
        .iter()
        .any(|pattern| match pattern.strip_suffix(".N") {
            Some(prefix) => name
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                }),
            None => name == *pattern,
        })
}

/// The script a command runs (FR-022): after an interpreter, its first argument that is not an
/// option (`-m pkg` for Python modules, none for inline code); otherwise the first word, a path
/// when it has a `/` or `is_file` says so, else a program name.
pub fn script(command: &[String], is_file: impl Fn(&str) -> bool) -> Option<Script> {
    let (first, rest) = command.split_first()?;
    if !is_interpreter(first) {
        return Some(if first.contains('/') || is_file(first) {
            Script::Path(first.clone())
        } else {
            Script::Name(first.clone())
        });
    }
    let python = Path::new(first)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("python") || name.starts_with("pypy"));
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--" => return words.next().map(|word| Script::Path(word.clone())),
            "-m" if python => {
                return words
                    .next()
                    .map(|module| Script::Name(format!("-m {module}")));
            }
            option if INLINE_CODE.contains(&option) => return None,
            option if OPTIONS_WITH_VALUE.contains(&option) => {
                words.next();
            }
            option if option.starts_with('-') && option.len() > 1 => {}
            path => return Some(Script::Path(path.to_owned())),
        }
    }
    None
}

impl Script {
    /// The entry key: a path relative to `directory`, absolute when outside it, or the name.
    pub fn key(&self, cwd: &Path, directory: &Path) -> Result<String> {
        let path = match self {
            Script::Name(name) => return Ok(name.clone()),
            Script::Path(path) => lexical(&cwd.join(path)),
        };
        let key = match path.strip_prefix(directory) {
            Ok(relative) if !relative.as_os_str().is_empty() => relative.to_path_buf(),
            _ => path,
        };
        let text = key
            .to_str()
            .with_context(|| format!("the script path {} is not UTF-8", key.display()))?;
        Ok(text.replace(std::path::MAIN_SEPARATOR, "/"))
    }
}

fn script_in(command: &[String], cwd: &Path) -> Option<Script> {
    script(command, |word| cwd.join(word).is_file())
}

/// A TOML basic string for `text`.
fn quoted(text: &str) -> String {
    Json::String(text.to_owned()).to_string()
}

/// The table an entry or profile lives in, as TOML names it: `run."train.py"` or
/// `run."train.py".profiles.fast`.
pub fn table_name(key: &str, profile: Option<&str>) -> String {
    match profile {
        Some(profile) => format!("run.{}.profiles.{profile}", quoted(key)),
        None => format!("run.{}", quoted(key)),
    }
}

/// The file as `run` names it: relative to the working directory when the file is there or in
/// a parent, else absolute.
pub fn display(path: &Path, cwd: &Path) -> String {
    let Some(directory) = path.parent() else {
        return path.display().to_string();
    };
    let name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    match cwd.strip_prefix(directory) {
        Ok(below) => match below.components().count() {
            0 => format!("./{name}"),
            depth => format!("{}{name}", "../".repeat(depth)),
        },
        Err(_) => path.display().to_string(),
    }
}

fn valid_profile(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('=') && !name.contains('\0')
}

/// A mode by name; `-` may stand for `_`, as `run --mode` takes it.
fn mode_named(text: &str) -> Option<ContentionMode> {
    let text = text.replace('-', "_");
    ContentionMode::ALL
        .into_iter()
        .find(|mode| mode.name() == text)
}

fn resource_named(text: &str) -> Option<ResourceKind> {
    let text = text.replace('-', "_");
    ResourceKind::ALL
        .into_iter()
        .find(|kind| kind.name() == text)
}

fn mode_names() -> String {
    ContentionMode::ALL.map(ContentionMode::name).join(", ")
}

fn resource_names() -> String {
    ResourceKind::ALL.map(ResourceKind::name).join(", ")
}

/// The explain row's field for a resource's mode.
fn mode_field(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Cpu => "contention_modes.cpu",
        ResourceKind::Ram => "contention_modes.ram",
        ResourceKind::GpuCompute => "contention_modes.gpu_compute",
        ResourceKind::GpuMemory => "contention_modes.gpu_memory",
    }
}

/// Whether `key` names a host-wide setting.
pub fn is_host_wide(key: &str) -> bool {
    let key = key.replace('-', "_");
    HOST_WIDE.iter().any(|word| {
        key == *word
            || key.starts_with(&format!("{word}_"))
            || key.ends_with(&format!("_{word}"))
            || key.contains(&format!("_{word}_"))
    })
}

/// Whether `value` at `key` holds a key of the node configuration, such as `ram.reserve_mib`.
fn names_config_key(key: &str, value: &toml::Value) -> bool {
    crate::config::key_class(key).is_some()
        || value.as_table().is_some_and(|table| {
            table
                .iter()
                .any(|(inner, value)| names_config_key(&format!("{key}.{inner}"), value))
        })
}

fn not_storable(at: &str) -> anyhow::Error {
    anyhow::anyhow!("{NOT_STORABLE_CODE}: {at} cannot be stored; it is requested per run only")
}

// Reading per-job files.

fn integer_at(value: &toml::Value, at: &str, file: &str) -> Result<u64> {
    let number = value
        .as_integer()
        .with_context(|| format!("{file}: {at} must be an integer"))?;
    u64::try_from(number).map_err(|_| anyhow::anyhow!("{file}: {at} cannot be negative"))
}

fn at_least_one(value: &toml::Value, at: &str, file: &str) -> Result<u64> {
    let number = integer_at(value, at, file)?;
    ensure!(number >= 1, "{file}: {at} must be at least 1");
    Ok(number)
}

fn table_of<'a>(value: &'a toml::Value, at: &str, file: &str) -> Result<&'a toml::Table> {
    value
        .as_table()
        .with_context(|| format!("{file}: {at} must be a table"))
}

fn string_at<'a>(value: &'a toml::Value, at: &str, file: &str) -> Result<&'a str> {
    value
        .as_str()
        .with_context(|| format!("{file}: {at} must be a string"))
}

/// One per-job table; profiles only directly under an entry.
fn parse_settings(
    table: &toml::Table,
    at: &str,
    file: &str,
    mut profiles: Option<&mut BTreeMap<String, Settings>>,
) -> Result<Settings> {
    let mut settings = Settings::default();
    for (key, value) in table {
        let here = format!("{at}.{key}");
        if NOT_STORABLE.contains(&key.as_str()) {
            return Err(not_storable(&format!("{file}: {here}")));
        }
        match key.as_str() {
            "contention_modes" => {
                for (resource, mode) in table_of(value, &here, file)? {
                    let kind = resource_named(resource).with_context(|| {
                        format!(
                            "{file}: {here} takes the resources {}, not {resource}",
                            resource_names()
                        )
                    })?;
                    let text = string_at(mode, &format!("{here}.{resource}"), file)?;
                    let mode = mode_named(text).with_context(|| {
                        format!(
                            "{file}: {here}.{resource} must be one of {}, not {text}",
                            mode_names()
                        )
                    })?;
                    settings.contention_modes.insert(kind, mode);
                }
            }
            "cpu_millicores" => settings.cpu_millicores = Some(at_least_one(value, &here, file)?),
            "ram_mib" => settings.ram_mib = Some(at_least_one(value, &here, file)?),
            "gpu_vram_mib" => {
                let mut gpus = BTreeMap::new();
                for (gpu, mib) in table_of(value, &here, file)? {
                    gpus.insert(
                        gpu.clone(),
                        integer_at(mib, &format!("{here}.{gpu}"), file)?,
                    );
                }
                settings.gpu_vram_mib = Some(gpus);
            }
            "allocation_class" => {
                let class = string_at(value, &here, file)?;
                ensure!(
                    CLASSES.contains(&class),
                    "{file}: {here} must be {}, not {class}",
                    CLASSES.join(" or ")
                );
                settings.allocation_class = Some(class.to_owned());
            }
            "max_attempts" => {
                let attempts = at_least_one(value, &here, file)?;
                settings.max_attempts = Some(
                    u32::try_from(attempts)
                        .map_err(|_| anyhow::anyhow!("{file}: {here} is too large"))?,
                );
            }
            "threads" => {
                let threads = string_at(value, &here, file)?;
                ensure!(
                    threads == THREADS_AUTO,
                    "{file}: {here} must be {THREADS_AUTO}, not {threads}"
                );
                settings.threads = Some(threads.to_owned());
            }
            "env" => {
                let names = value
                    .as_array()
                    .with_context(|| format!("{file}: {here} must be a list of names"))?;
                for name in names {
                    let name = string_at(name, &here, file)?;
                    ensure!(
                        valid_env_name(name),
                        "{file}: {here} holds {name:?}, which is not a variable name; values go in env_values"
                    );
                    if !settings.env.iter().any(|known| known == name) {
                        settings.env.push(name.to_owned());
                    }
                }
            }
            "env_values" => {
                for (name, text) in table_of(value, &here, file)? {
                    ensure!(
                        valid_env_name(name),
                        "{file}: {here} holds {name:?}, which is not a variable name"
                    );
                    let text = string_at(text, &format!("{here}.{name}"), file)?;
                    settings.env_values.insert(name.clone(), text.to_owned());
                }
            }
            "profiles" => {
                let Some(profiles) = profiles.as_deref_mut() else {
                    bail!("{file}: {here} is not allowed in a profile");
                };
                for (name, inner) in table_of(value, &here, file)? {
                    ensure!(
                        valid_profile(name),
                        "{file}: {here}.{name} is not a profile name; use letters, digits, '_' and '-'"
                    );
                    let inner_at = format!("{here}.{name}");
                    let inner = table_of(inner, &inner_at, file)?;
                    profiles.insert(name.clone(), parse_settings(inner, &inner_at, file, None)?);
                }
            }
            other if is_host_wide(other) => {
                bail!("{file}: {here} cannot be set per job; {HOST_WIDE_REFUSAL}")
            }
            _ => bail!(
                "{file}: {here} is not a per-job setting; an entry takes {}",
                ENTRY_KEYS.join(", ")
            ),
        }
    }
    Ok(settings)
}

/// A per-job file's text, validated as a whole; `None` for a CedeGrid configuration file, which
/// holds `config_version` and is never a per-job file.
pub fn parse_text(text: &str, path: &Path, cwd: &Path) -> Result<Option<JobFile>> {
    let file = display(path, cwd);
    let table: toml::Table =
        toml::from_str(text).with_context(|| format!("{file} is not valid TOML"))?;
    if table.contains_key("config_version") {
        return Ok(None);
    }
    let mut entries = BTreeMap::new();
    for (key, value) in &table {
        if NOT_STORABLE.contains(&key.as_str()) {
            return Err(not_storable(&format!("{file}: {key}")));
        }
        match key.as_str() {
            "run" => {
                for (script, entry) in table_of(value, "run", &file)? {
                    let at = format!("run.{}", quoted(script));
                    let mut profiles = BTreeMap::new();
                    let settings = parse_settings(
                        table_of(entry, &at, &file)?,
                        &at,
                        &file,
                        Some(&mut profiles),
                    )?;
                    entries.insert(script.clone(), Entry { settings, profiles });
                }
            }
            other if is_host_wide(other) || names_config_key(other, value) => {
                bail!("{file}: {other} cannot be set in a per-job file; {HOST_WIDE_REFUSAL}")
            }
            other => bail!(
                "{file}: {other} is not a per-job setting; a per-job file holds [run.\"<script>\"] entries only"
            ),
        }
    }
    Ok(Some(JobFile {
        path: path.to_path_buf(),
        entries,
    }))
}

fn read_file(path: &Path, cwd: &Path) -> Result<Option<JobFile>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read {}", display(path, cwd)))?;
    parse_text(&text, path, cwd)
}

/// Whether settings may come from `path`: the file, and a link to it, belong to this user or
/// root and no one else can write the file. A file another user put in a shared parent could
/// otherwise set this user's run, its environment included.
#[cfg(unix)]
pub fn trusted(path: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::geteuid() };
    let link = std::fs::symlink_metadata(path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let file =
        std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    let owned = |owner: u32| owner == uid || owner == 0;
    Ok(owned(link.uid()) && owned(file.uid()) && file.mode() & 0o022 == 0)
}

#[cfg(not(unix))]
pub fn trusted(_: &Path) -> Result<bool> {
    Ok(true)
}

/// What the lookup found: the nearest per-job file, and nearer ones it passed over because they
/// are not [`trusted`].
#[derive(Debug, Clone, Default)]
pub struct Lookup {
    pub file: Option<JobFile>,
    pub untrusted: Vec<PathBuf>,
}

/// The nearest per-job file (FR-022): the working directory, then its parents, stopping after
/// the home directory, or at the root when the working directory is outside home.
pub fn find(place: &Place) -> Result<Lookup> {
    let cwd = real(&place.cwd);
    let home = place.home.as_deref().map(real);
    let under_home = home.as_deref().is_some_and(|home| cwd.starts_with(home));
    let mut lookup = Lookup::default();
    for directory in cwd.ancestors() {
        let candidate = directory.join(FILE_NAME);
        if candidate.is_file() {
            if !trusted(&candidate)? {
                lookup.untrusted.push(candidate);
            } else if let Some(file) = read_file(&candidate, &cwd)? {
                lookup.file = Some(file);
                return Ok(lookup);
            }
        }
        if under_home && Some(directory) == home.as_deref() {
            break;
        }
    }
    Ok(lookup)
}

// The global setup.

/// The global setup as `run` reads it: its modes and the node cap.
#[derive(Debug, Clone)]
pub struct Global {
    /// The file, when one exists.
    pub path: Option<PathBuf>,
    pub config: Config,
    /// The resources whose mode the file sets, itself or through `contention.default_mode`.
    pub sets: BTreeSet<ResourceKind>,
}

impl Global {
    /// Loads and validates the file at `path` when it exists; otherwise every default.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self {
                path: None,
                config: Config::default(),
                sets: BTreeSet::new(),
            });
        }
        let (config, _) = crate::config::load_for_run(path)
            .with_context(|| format!("the global setup {} does not load", path.display()))?;
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let raw: toml::Table = toml::from_str(&text)
            .with_context(|| format!("{} is not valid TOML", path.display()))?;
        let default_set = raw
            .get("contention")
            .and_then(|contention| contention.get("default_mode"))
            .is_some();
        let sets = ResourceKind::ALL
            .into_iter()
            .filter(|kind| default_set || config.contention.resource(*kind).mode.is_some())
            .collect();
        Ok(Self {
            path: Some(path.to_path_buf()),
            config,
            sets,
        })
    }

    /// The node cap (004 FR-008).
    pub fn cap(&self) -> ContentionMode {
        self.config.contention.max_mode()
    }
}

// Defaults: the task schema's words, the one place they live.

fn schema_default(name: &str) -> Result<&'static str> {
    FIELDS
        .iter()
        .find(|field| field.name == name)
        .map(|field| field.default)
        .with_context(|| format!("the task schema has no field {name}"))
}

pub fn default_number(name: &str) -> Result<u64> {
    let text = schema_default(name)?;
    text.parse()
        .with_context(|| format!("the task schema's default for {name} is not a number: {text}"))
}

pub fn default_attempts() -> Result<Option<u32>> {
    match schema_default("max_attempts")? {
        "unbounded" => Ok(None),
        text => Ok(Some(text.parse().with_context(|| {
            format!("the task schema's default for max_attempts is not a number: {text}")
        })?)),
    }
}

fn default_none(name: &str) -> Result<()> {
    let text = schema_default(name)?;
    ensure!(
        text == "none",
        "the task schema's default for {name} is {text}, which per-job settings do not read"
    );
    Ok(())
}

pub fn default_class() -> Result<String> {
    let text = schema_default("allocation_class")?;
    ensure!(
        CLASSES.contains(&text),
        "the task schema's default for allocation_class is {text}, not a class"
    );
    Ok(text.to_owned())
}

/// `threads` is off unless asked for (FR-061); the schema names its default once it has the
/// field.
pub fn default_threads() -> Result<Option<String>> {
    match FIELDS.iter().find(|field| field.name == "threads") {
        None => Ok(None),
        Some(field) => {
            ensure!(
                matches!(field.default, "off" | "absent" | "none"),
                "the task schema's default for threads is {}, which per-job settings do not read",
                field.default
            );
            Ok(None)
        }
    }
}

/// The built-in mode of `kind` when nothing else sets it: the node's modes with no setup, which
/// are Performance (001 FR-030).
pub fn default_mode(kind: ResourceKind) -> Result<ContentionMode> {
    let text = schema_default("contention_modes")?;
    ensure!(
        text == "the node's modes",
        "the task schema's default for contention_modes is {text}, which per-job settings do not read"
    );
    Ok(Config::default().contention.configured_mode(kind))
}

// Flags, validated.

#[derive(Debug, Default)]
struct Given {
    modes: BTreeMap<ResourceKind, ContentionMode>,
    gpu_vram_mib: Option<BTreeMap<String, u64>>,
    env: BTreeMap<String, Option<String>>,
}

fn parse_modes(items: &[String]) -> Result<BTreeMap<ResourceKind, ContentionMode>> {
    let mut modes = BTreeMap::new();
    for item in items {
        let (kinds, text) = match item.split_once('=') {
            Some((resource, mode)) => (
                vec![resource_named(resource).with_context(|| {
                    format!(
                        "--mode takes the resources {}, not {resource}",
                        resource_names()
                    )
                })?],
                mode,
            ),
            None => (ResourceKind::ALL.to_vec(), item.as_str()),
        };
        let mode = mode_named(text)
            .with_context(|| format!("--mode takes {}, not {text}", mode_names()))?;
        for kind in kinds {
            modes.insert(kind, mode);
        }
    }
    Ok(modes)
}

fn parse_gpus(items: &[String]) -> Result<Option<BTreeMap<String, u64>>> {
    if items.is_empty() {
        return Ok(None);
    }
    let mut gpus = BTreeMap::new();
    for item in items {
        let (gpu, mib) = item
            .split_once('=')
            .filter(|(gpu, _)| !gpu.is_empty())
            .with_context(|| format!("--gpu-vram-mib takes GPU=MIB, not {item}"))?;
        let mib = mib
            .parse()
            .with_context(|| format!("--gpu-vram-mib takes a whole number of MiB, not {mib}"))?;
        gpus.insert(gpu.to_owned(), mib);
    }
    Ok(Some(gpus))
}

fn parse_env(items: &[String]) -> Result<BTreeMap<String, Option<String>>> {
    let mut env = BTreeMap::new();
    for item in items {
        let (name, value) = match item.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (item.as_str(), None),
        };
        ensure!(
            valid_env_name(name),
            "--env takes NAME or NAME=VALUE, not {item:?}"
        );
        env.insert(name.to_owned(), value);
    }
    Ok(env)
}

impl Given {
    fn parse(flags: &Flags) -> Result<Self> {
        for (flag, value) in [
            ("--cpu-millicores", flags.cpu_millicores),
            ("--ram-mib", flags.ram_mib),
            ("--max-attempts", flags.max_attempts.map(u64::from)),
        ] {
            ensure!(value != Some(0), "{flag} must be at least 1");
        }
        if let Some(class) = &flags.allocation_class {
            ensure!(
                CLASSES.contains(&class.as_str()),
                "--allocation-class must be {}, not {class}",
                CLASSES.join(" or ")
            );
        }
        if let Some(threads) = &flags.threads {
            ensure!(
                threads == THREADS_AUTO,
                "--threads takes {THREADS_AUTO}, not {threads}"
            );
        }
        if let Some(profile) = &flags.profile {
            ensure!(
                valid_profile(profile),
                "-p takes a profile name of letters, digits, '_' and '-', not {profile:?}"
            );
        }
        Ok(Self {
            modes: parse_modes(&flags.contention_modes)?,
            // With `--gpu`, the memory is a bare MiB for the device run picks, which run checks.
            gpu_vram_mib: if flags.gpu.is_some() {
                None
            } else {
                parse_gpus(&flags.gpu_vram_mib)?
            },
            env: parse_env(&flags.env)?,
        })
    }
}

// Resolution.

/// The entry a run applies, with the profile chosen over it.
struct Matched {
    file: PathBuf,
    display: String,
    key: String,
    entry: Settings,
    profile: Option<(String, Settings)>,
}

impl Matched {
    fn origin(&self, from_profile: bool) -> Origin {
        let profile = self
            .profile
            .as_ref()
            .filter(|_| from_profile)
            .map(|(name, _)| name.as_str());
        Origin::PerJob {
            file: self.file.clone(),
            key: table_name(&self.key, profile),
        }
    }

    /// The profile's value when it sets one, else the entry's.
    fn get<T>(&self, pick: impl Fn(&Settings) -> Option<T>) -> Option<(T, Origin)> {
        if let Some((_, profile)) = &self.profile
            && let Some(value) = pick(profile)
        {
            return Some((value, self.origin(true)));
        }
        pick(&self.entry).map(|value| (value, self.origin(false)))
    }
}

fn profile_list(entry: Option<&Entry>) -> String {
    match entry.map(|entry| entry.profiles.keys().cloned().collect::<Vec<_>>()) {
        Some(names) if !names.is_empty() => format!("its profiles are {}", names.join(", ")),
        _ => "it has no profiles".to_owned(),
    }
}

/// The entry for `flags`' command in the nearest per-job file, with `-p`'s profile.
fn matched(flags: &Flags, file: Option<JobFile>, cwd: &Path) -> Result<Option<Matched>> {
    let script = script_in(&flags.command, cwd);
    let (Some(file), Some(script)) = (file, script) else {
        if let Some(profile) = &flags.profile {
            bail!(
                "-p {profile}: no {FILE_NAME} in this directory or its parents has an entry for this command"
            );
        }
        return Ok(None);
    };
    let key = script.key(cwd, file.directory())?;
    let shown = display(&file.path, cwd);
    let entry = file.entries.get(&key);
    let profile = match &flags.profile {
        None => None,
        Some(name) => {
            let Some(settings) = entry.and_then(|entry| entry.profiles.get(name)) else {
                bail!(
                    "-p {name}: [{}] in {shown} has no profile {name}; {}",
                    table_name(&key, None),
                    profile_list(entry)
                );
            };
            Some((name.clone(), settings.clone()))
        }
    };
    let Some(entry) = entry else {
        return Ok(None);
    };
    Ok(Some(Matched {
        file: file.path.clone(),
        display: shown,
        key,
        entry: entry.settings.clone(),
        profile,
    }))
}

/// `--from-json`'s value when its job sets one, else the per-job entry's (FR-005, FR-025).
fn saved<T>(
    job: Option<&JobJson>,
    matched: Option<&Matched>,
    pick: impl Fn(&Settings) -> Option<T>,
) -> Option<(T, Origin)> {
    job.and_then(|job| job.get(&pick))
        .or_else(|| matched.and_then(|entry| entry.get(&pick)))
}

/// The first of flag, `--from-json`'s job or the per-job entry, global setup and default that
/// has a value (FR-005, FR-025).
fn layer<T>(
    flag: Option<T>,
    per_job: Option<(T, Origin)>,
    global: Option<(T, Origin)>,
    default: T,
) -> (T, Origin) {
    flag.map(|value| (value, Origin::Flag))
        .or(per_job)
        .or(global)
        .unwrap_or((default, Origin::Default))
}

fn gpu_items(gpus: &BTreeMap<String, u64>) -> Vec<String> {
    gpus.iter()
        .map(|(gpu, mib)| format!("{gpu}={mib}"))
        .collect()
}

/// The values a run uses and where each comes from (FR-021, FR-024 to FR-026).
pub fn resolve_flags(flags: &Flags, place: &Place) -> Result<Resolved> {
    ensure!(
        !(flags.no_setup && flags.profile.is_some()),
        "-p picks a saved profile and --no-setup ignores saved settings, so they cannot be used together"
    );
    let given = Given::parse(flags)?;
    let cwd = real(&place.cwd);
    // The node cap holds with --no-setup too: it is the host's limit, not a saved choice.
    let global = Global::load(&place.global)?;
    let lookup = if flags.no_setup {
        Lookup::default()
    } else {
        find(place)?
    };
    let matched = matched(flags, lookup.file, &cwd)?;
    let job = flags.job.as_ref();
    let per_job = |pick: &dyn Fn(&Settings) -> Option<u64>| -> Option<(u64, Origin)> {
        saved(job, matched.as_ref(), pick)
    };
    let mut sources = Vec::new();

    let (cpu_millicores, origin) = layer(
        flags.cpu_millicores,
        per_job(&|s| s.cpu_millicores),
        None,
        default_number("cpu_millicores")?,
    );
    sources.push(origin.row(
        "cpu_millicores",
        cpu_millicores.to_string(),
        json!(cpu_millicores),
    ));
    let (ram_mib, origin) = layer(
        flags.ram_mib,
        per_job(&|s| s.ram_mib),
        None,
        default_number("ram_mib")?,
    );
    sources.push(origin.row("ram_mib", ram_mib.to_string(), json!(ram_mib)));

    default_none("gpu_vram_mib")?;
    let (gpus, origin) = layer(
        given.gpu_vram_mib.clone(),
        saved(job, matched.as_ref(), |s| s.gpu_vram_mib.clone()),
        None,
        BTreeMap::new(),
    );
    let picked = flags.gpu.is_some() && !flags.gpu_vram_mib.is_empty();
    let shown = if picked {
        flags.gpu_vram_mib.join(", ")
    } else if gpus.is_empty() {
        "none".to_owned()
    } else {
        gpu_items(&gpus).join(", ")
    };
    sources.push(if picked {
        Origin::Flag.row("gpu_vram_mib", shown, json!(flags.gpu_vram_mib))
    } else {
        origin.row("gpu_vram_mib", shown, json!(gpus))
    });

    default_none("env")?;
    let mut env: BTreeMap<String, (Option<String>, Origin)> = BTreeMap::new();
    if let Some(entry) = &matched {
        let layers = std::iter::once((&entry.entry, false))
            .chain(entry.profile.iter().map(|(_, settings)| (settings, true)));
        for (settings, from_profile) in layers {
            for name in &settings.env {
                let value = settings.env_values.get(name).cloned();
                env.insert(name.clone(), (value, entry.origin(from_profile)));
            }
            for (name, value) in &settings.env_values {
                env.insert(
                    name.clone(),
                    (Some(value.clone()), entry.origin(from_profile)),
                );
            }
        }
    }
    if let Some(job) = job {
        for (name, value) in &job.settings.env_values {
            env.insert(
                name.clone(),
                (
                    Some(value.clone()),
                    Origin::JobJson {
                        file: job.file.clone(),
                    },
                ),
            );
        }
    }
    for (name, value) in &given.env {
        env.insert(name.clone(), (value.clone(), Origin::Flag));
    }
    if env.is_empty() {
        sources.push(Origin::Default.row("env", "none".into(), json!([])));
    }
    for (name, (value, origin)) in &env {
        // Values are never shown: they may hold secrets.
        let shown = match value {
            Some(_) => format!("{name} (value set)"),
            None => format!("{name} (from this shell)"),
        };
        sources.push(origin.row("env", shown, json!(name)));
    }

    let (allocation_class, origin) = layer(
        flags.allocation_class.clone(),
        saved(job, matched.as_ref(), |s| s.allocation_class.clone()),
        None,
        default_class()?,
    );
    sources.push(origin.row(
        "allocation_class",
        allocation_class.clone(),
        json!(allocation_class),
    ));
    let (max_attempts, origin) = layer(
        flags.max_attempts.map(Some),
        saved(job, matched.as_ref(), |s| s.max_attempts.map(Some)),
        None,
        default_attempts()?,
    );
    sources.push(origin.row(
        "max_attempts",
        max_attempts.map_or_else(|| "unbounded".to_owned(), |n| n.to_string()),
        json!(max_attempts),
    ));
    let (threads, origin) = layer(
        flags.threads.clone().map(Some),
        saved(job, matched.as_ref(), |s| s.threads.clone().map(Some)),
        None,
        default_threads()?,
    );
    sources.push(origin.row(
        "threads",
        threads.clone().unwrap_or_else(|| "off".to_owned()),
        json!(threads),
    ));

    let cap = global.cap();
    let mut modes = Vec::new();
    let mut capped = Vec::new();
    for kind in ResourceKind::ALL {
        let from_global = (!flags.no_setup && global.sets.contains(&kind)).then(|| {
            (
                global.config.contention.configured_mode(kind),
                Origin::GlobalSetup {
                    file: global.path.clone().unwrap_or_default(),
                },
            )
        });
        let (mode, origin) = layer(
            given.modes.get(&kind).copied(),
            saved(job, matched.as_ref(), |s| {
                s.contention_modes.get(&kind).copied()
            }),
            from_global,
            default_mode(kind)?,
        );
        let runs = mode.min(cap);
        let mut row = origin.row(mode_field(kind), runs.name().to_owned(), json!(runs.name()));
        let requested = matches!(
            origin,
            Origin::Flag | Origin::JobJson { .. } | Origin::PerJob { .. }
        );
        if mode > cap {
            row.requested = Some(mode.name().to_owned());
            if requested {
                capped.push(format!("{}={}", kind.name(), mode.name()));
            }
        }
        if requested {
            modes.push(format!("{}={}", kind.name(), runs.name()));
        }
        sources.push(row);
    }

    let mut notice: Vec<String> = lookup
        .untrusted
        .iter()
        .map(|path| {
            format!(
                "cedegrid: ignoring {}, which another user owns or others can write",
                display(path, &cwd)
            )
        })
        .collect();
    if let Some(entry) = &matched {
        let profile = entry.profile.as_ref().map(|(name, _)| name.as_str());
        notice.push(format!(
            "cedegrid: using [{}] from {}",
            table_name(&entry.key, profile),
            entry.display
        ));
    }
    if !capped.is_empty() {
        notice.push(format!(
            "cedegrid: {} {} above the node cap, so the run uses {}",
            capped.join(", "),
            if capped.len() == 1 { "is" } else { "are" },
            cap.name()
        ));
    }

    // `--gpu` is a flag only for now; its row keeps a source for every field (SC-007).
    sources.push(match &flags.gpu {
        Some(gpu) => Origin::Flag.row("gpu", gpu.clone(), json!(gpu)),
        None => Origin::Default.row("gpu", "none".to_owned(), Json::Null),
    });
    Ok(Resolved {
        cpu_millicores,
        ram_mib,
        allocation_class,
        max_attempts,
        gpu_vram_mib: if picked {
            flags.gpu_vram_mib.clone()
        } else {
            gpu_items(&gpus)
        },
        env: env
            .into_iter()
            .map(|(name, (value, _))| match value {
                Some(value) => format!("{name}={value}"),
                None => name,
            })
            .collect(),
        modes,
        threads,
        gpu: flags.gpu.clone(),
        notice: (!notice.is_empty()).then(|| notice.join("\n")),
        sources,
    })
}

/// `run`'s values for this working directory, with `--from-json`'s job when given.
pub fn resolve(args: &RunArgs, cwd: &Path, job: Option<JobJson>) -> Result<Resolved> {
    resolve_flags(&flags(args, job), &Place::current(cwd)?)
}

// Explain.

fn source_text(source: &Source, cwd: &Path) -> String {
    match (source.from.as_str(), &source.file, &source.key) {
        ("per_job", Some(file), Some(key)) => {
            format!("per-job [{key}] in {}", display(file, cwd))
        }
        ("global_setup", Some(file), _) => format!("global setup {}", display(file, cwd)),
        ("job_json", Some(file), _) => format!("job JSON {}", display(file, cwd)),
        (from, _, _) => from.replace('_', " "),
    }
}

/// `--explain` for people: a title line, then the field, value and source of each value in
/// aligned columns (FR-024, SC-007).
pub fn explain_text(resolved: &Resolved) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    explain_text_in(resolved, &real(&cwd))
}

/// [`explain_text`] with files named from `cwd`.
pub fn explain_text_in(resolved: &Resolved, cwd: &Path) -> String {
    let mut rows = vec![vec!["Field".to_owned(), "Value".into(), "Source".into()]];
    for source in &resolved.sources {
        let value = match &source.requested {
            Some(requested) => format!("{} (node cap; {requested} asked)", source.value),
            None => source.value.clone(),
        };
        rows.push(vec![
            source.field.to_owned(),
            value,
            source_text(source, cwd),
        ]);
    }
    let mut text = String::from("Effective values\n");
    for line in crate::explain::table(&rows, 0) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// The effective values as JSON: `run --json`'s and `--explain --json`'s `effective` list, each
/// `{"field", "value", "source"}` with `file` and `key` where they apply.
pub fn explain_json(resolved: &Resolved) -> Json {
    Json::Array(
        resolved
            .sources
            .iter()
            .map(|source| {
                let mut object = serde_json::Map::new();
                object.insert("field".into(), json!(source.field));
                object.insert("value".into(), source.value_json.clone());
                object.insert("source".into(), json!(source.from));
                if let Some(file) = &source.file {
                    object.insert("file".into(), json!(file));
                }
                if let Some(key) = &source.key {
                    object.insert("key".into(), json!(key));
                }
                if let Some(requested) = &source.requested {
                    object.insert("requested".into(), json!(requested));
                }
                Json::Object(object)
            })
            .collect(),
    )
}

// Writing entries.

/// Edits to one per-job table. `Some(None)` and `None` map values remove the key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub cpu_millicores: Option<Option<u64>>,
    pub ram_mib: Option<Option<u64>>,
    /// Replaces the whole table.
    pub gpu_vram_mib: Option<Option<BTreeMap<String, u64>>>,
    pub allocation_class: Option<Option<String>>,
    pub max_attempts: Option<Option<u32>>,
    pub threads: Option<Option<String>>,
    pub contention_modes: BTreeMap<ResourceKind, Option<ContentionMode>>,
    /// Names added to `env`.
    pub env: Vec<String>,
    /// Values set in `env_values`.
    pub env_values: BTreeMap<String, String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The table one write edits, and what it holds now.
#[derive(Debug, Clone)]
pub struct EntryTarget {
    pub path: PathBuf,
    /// The file as messages name it.
    pub display: String,
    pub original: Option<String>,
    pub key: String,
    pub profile: Option<String>,
    pub current: Settings,
}

impl EntryTarget {
    /// The table's TOML name.
    pub fn table(&self) -> String {
        table_name(&self.key, self.profile.as_deref())
    }
}

/// The file a write would produce, and each edited key with its new value (`null` when removed).
#[derive(Debug, Clone)]
pub struct EntryPlan {
    pub text: String,
    pub changes: BTreeMap<String, Json>,
    pub changed: bool,
}

/// The entry for `command` in the per-job file at `path`.
pub fn target_at(
    path: &Path,
    cwd: &Path,
    command: &[String],
    profile: Option<&str>,
) -> Result<EntryTarget> {
    let cwd = real(cwd);
    let shown = display(path, &cwd);
    let script = script_in(command, &cwd)
        .context("this command names no script, so it has no per-job entry")?;
    if let Some(profile) = profile {
        ensure!(
            valid_profile(profile),
            "-p takes a profile name of letters, digits, '_' and '-', not {profile:?}"
        );
    }
    let original = if path.exists() {
        ensure!(
            trusted(path)?,
            "{shown} belongs to another user or others can write it, so it is not edited"
        );
        Some(std::fs::read_to_string(path).with_context(|| format!("cannot read {shown}"))?)
    } else {
        None
    };
    let file = match &original {
        Some(text) => Some(parse_text(text, path, &cwd)?.with_context(|| {
            format!(
                "{shown} is a CedeGrid configuration file, so per-job entries cannot be saved in it"
            )
        })?),
        None => None,
    };
    let directory = path.parent().context("the per-job file has no directory")?;
    let key = script.key(&cwd, directory)?;
    let entry = file.as_ref().and_then(|file| file.entries.get(&key));
    let current = match profile {
        Some(name) => entry.and_then(|entry| entry.profiles.get(name)).cloned(),
        None => entry.map(|entry| entry.settings.clone()),
    }
    .unwrap_or_default();
    Ok(EntryTarget {
        path: path.to_path_buf(),
        display: shown,
        original,
        key,
        profile: profile.map(str::to_owned),
        current,
    })
}

/// The entry `cedegrid setup <script>` edits: in `./cedegrid.toml` (FR-020).
pub fn local_target(
    place: &Place,
    command: &[String],
    profile: Option<&str>,
) -> Result<EntryTarget> {
    let cwd = real(&place.cwd);
    target_at(&cwd.join(FILE_NAME), &cwd, command, profile)
}

/// The entry `--save` edits: in the nearest per-job file, else `./cedegrid.toml`.
pub fn save_target(
    place: &Place,
    command: &[String],
    profile: Option<&str>,
) -> Result<EntryTarget> {
    let cwd = real(&place.cwd);
    let path = match find(place)?.file {
        Some(file) => file.path,
        None => cwd.join(FILE_NAME),
    };
    target_at(&path, &cwd, command, profile)
}

fn toml_integer(value: u64) -> Result<toml_edit::Value> {
    Ok(toml_edit::Value::from(
        i64::try_from(value).map_err(|_| anyhow::anyhow!("{value} is too large"))?,
    ))
}

/// The standard table `key` under `parent`, created when missing.
fn child_table<'a>(
    parent: &'a mut toml_edit::Table,
    key: &str,
    repr: Option<&str>,
    implicit: bool,
    at: &str,
) -> Result<&'a mut toml_edit::Table> {
    if !parent.contains_key(key) {
        let mut table = toml_edit::Table::new();
        table.set_implicit(implicit);
        let name = repr
            .and_then(|repr| toml_edit::Key::parse(repr).ok())
            .and_then(|keys| keys.into_iter().next())
            .unwrap_or_else(|| toml_edit::Key::new(key));
        parent.insert_formatted(&name, Item::Table(table));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .with_context(|| format!("{at} must be a standard table for setup to edit it"))
}

/// Set `key`, keeping its comments and the value's inline comment.
fn set_value(table: &mut dyn toml_edit::TableLike, key: &str, mut value: toml_edit::Value) {
    match table.get_mut(key) {
        Some(item) => {
            if let Some(old) = item.as_value() {
                *value.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(value);
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

/// The map `key` of `table`, an inline table when created.
fn map_at<'a>(
    table: &'a mut toml_edit::Table,
    key: &str,
    at: &str,
) -> Result<&'a mut dyn toml_edit::TableLike> {
    if !table.contains_key(key) {
        table.insert(
            key,
            Item::Value(toml_edit::Value::InlineTable(toml_edit::InlineTable::new())),
        );
    }
    table
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .with_context(|| format!("{at}.{key} must be a table"))
}

fn json_of(value: &toml_edit::Value) -> Json {
    match value {
        toml_edit::Value::String(text) => Json::String(text.value().clone()),
        toml_edit::Value::Integer(number) => Json::from(*number.value()),
        toml_edit::Value::Boolean(flag) => Json::Bool(*flag.value()),
        other => Json::String(other.to_string().trim().to_owned()),
    }
}

/// Applies `changes` to `table`, recording each edited key under `at`.
fn edit(
    table: &mut toml_edit::Table,
    at: &str,
    current: &Settings,
    changes: &Changes,
    edits: &mut BTreeMap<String, Json>,
) -> Result<()> {
    let mut scalar = |table: &mut toml_edit::Table,
                      key: &str,
                      now: Option<toml_edit::Value>,
                      was: Option<Json>| {
        let wanted = now.as_ref().map(json_of);
        if wanted == was {
            return;
        }
        match now {
            Some(value) => set_value(table, key, value),
            None => {
                table.remove(key);
            }
        }
        edits.insert(format!("{at}.{key}"), wanted.unwrap_or(Json::Null));
    };
    if let Some(value) = changes.cpu_millicores {
        let now = value.map(toml_integer).transpose()?;
        scalar(
            table,
            "cpu_millicores",
            now,
            current.cpu_millicores.map(Json::from),
        );
    }
    if let Some(value) = changes.ram_mib {
        let now = value.map(toml_integer).transpose()?;
        scalar(table, "ram_mib", now, current.ram_mib.map(Json::from));
    }
    if let Some(value) = &changes.allocation_class {
        scalar(
            table,
            "allocation_class",
            value.as_deref().map(toml_edit::Value::from),
            current.allocation_class.clone().map(Json::from),
        );
    }
    if let Some(value) = changes.max_attempts {
        scalar(
            table,
            "max_attempts",
            value.map(|n| toml_edit::Value::from(i64::from(n))),
            current.max_attempts.map(Json::from),
        );
    }
    if let Some(value) = &changes.threads {
        scalar(
            table,
            "threads",
            value.as_deref().map(toml_edit::Value::from),
            current.threads.clone().map(Json::from),
        );
    }
    if let Some(gpus) = &changes.gpu_vram_mib
        && gpus.as_ref() != current.gpu_vram_mib.as_ref()
    {
        match gpus {
            None => {
                table.remove("gpu_vram_mib");
                edits.insert(format!("{at}.gpu_vram_mib"), Json::Null);
            }
            Some(gpus) => {
                let map = map_at(table, "gpu_vram_mib", at)?;
                let stale: Vec<String> = map
                    .iter()
                    .map(|(gpu, _)| gpu.to_owned())
                    .filter(|gpu| !gpus.contains_key(gpu))
                    .collect();
                for gpu in stale {
                    map.remove(&gpu);
                }
                for (gpu, mib) in gpus {
                    set_value(map, gpu, toml_integer(*mib)?);
                }
                edits.insert(format!("{at}.gpu_vram_mib"), json!(gpus));
            }
        }
    }
    for (kind, mode) in &changes.contention_modes {
        if current.contention_modes.get(kind) == mode.as_ref() {
            continue;
        }
        let field = format!("{at}.contention_modes.{}", kind.name());
        match mode {
            Some(mode) => {
                set_value(
                    map_at(table, "contention_modes", at)?,
                    kind.name(),
                    toml_edit::Value::from(mode.name()),
                );
                edits.insert(field, json!(mode.name()));
            }
            None => {
                if let Some(map) = table
                    .get_mut("contention_modes")
                    .and_then(Item::as_table_like_mut)
                {
                    map.remove(kind.name());
                    if map.is_empty() {
                        table.remove("contention_modes");
                    }
                }
                edits.insert(field, Json::Null);
            }
        }
    }
    let added: Vec<&String> = changes
        .env
        .iter()
        .filter(|name| !current.env.contains(name))
        .collect();
    if !added.is_empty() {
        if !table.contains_key("env") {
            table.insert("env", Item::Value(toml_edit::Array::new().into()));
        }
        let names = table
            .get_mut("env")
            .and_then(Item::as_array_mut)
            .with_context(|| format!("{at}.env must be a list of names"))?;
        for name in &added {
            names.push(name.as_str());
        }
        let mut all = current.env.clone();
        all.extend(added.into_iter().cloned());
        edits.insert(format!("{at}.env"), json!(all));
    }
    for (name, value) in &changes.env_values {
        if current.env_values.get(name) == Some(value) {
            continue;
        }
        set_value(
            map_at(table, "env_values", at)?,
            name,
            toml_edit::Value::from(value.as_str()),
        );
        // Values are not echoed: they may hold secrets.
        edits.insert(format!("{at}.env_values.{name}"), json!("set"));
    }
    Ok(())
}

/// The file `changes` give, validated; only keys whose value differs are edited, so equal
/// choices leave the file byte for byte.
pub fn plan(target: &EntryTarget, changes: &Changes) -> Result<EntryPlan> {
    let original = target.original.clone().unwrap_or_default();
    let mut document: DocumentMut = original
        .parse()
        .with_context(|| format!("{} is not valid TOML", target.display))?;
    let at = target.table();
    let entry_at = table_name(&target.key, None);
    let mut edits = BTreeMap::new();
    let run = child_table(document.as_table_mut(), "run", None, true, "run")?;
    let entry = child_table(
        run,
        &target.key,
        Some(&quoted(&target.key)),
        target.profile.is_some(),
        &entry_at,
    )?;
    let table = match &target.profile {
        Some(name) => {
            let profiles = child_table(
                entry,
                "profiles",
                None,
                true,
                &format!("{entry_at}.profiles"),
            )?;
            child_table(profiles, name, None, false, &at)?
        }
        None => entry,
    };
    edit(table, &at, &target.current, changes, &mut edits)?;
    // Unchanged documents print byte for byte; a missing entry is created even without values.
    let text = document.to_string();
    // The result loads as a per-job file, or nothing is written.
    let directory = target
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    parse_text(&text, &target.path, &directory)?
        .context("the edited file reads as a CedeGrid configuration file")?;
    Ok(EntryPlan {
        changed: target.original.as_deref() != Some(text.as_str()),
        text,
        changes: edits,
    })
}

/// Plans `changes` and writes the file atomically when it changes.
pub fn write(target: &EntryTarget, changes: &Changes) -> Result<EntryPlan> {
    let plan = plan(target, changes)?;
    if plan.changed {
        crate::setup::write_atomic(&target.path, &plan.text)?;
    }
    Ok(plan)
}

/// The changes `--save` makes from `flags`: what was given, environment names only unless
/// `--save-env` (FR-023). The per-run opt-ins are refused (004).
pub fn save_changes(flags: &Flags) -> Result<Changes> {
    for (name, given) in [
        ("unprotected", flags.unprotected),
        ("confirm_unprotected", flags.confirm_unprotected),
        ("admit_immediately", flags.admit_immediately),
        ("confirm_admit_immediately", flags.confirm_admit_immediately),
    ] {
        if given {
            let flag = FIELDS
                .iter()
                .find(|field| field.name == name)
                .and_then(|field| field.flag)
                .unwrap_or(name);
            return Err(not_storable(flag));
        }
    }
    let given = Given::parse(flags)?;
    let mut changes = Changes {
        cpu_millicores: flags.cpu_millicores.map(Some),
        ram_mib: flags.ram_mib.map(Some),
        gpu_vram_mib: given.gpu_vram_mib.map(Some),
        allocation_class: flags.allocation_class.clone().map(Some),
        max_attempts: flags.max_attempts.map(Some),
        threads: flags.threads.clone().map(Some),
        contention_modes: given
            .modes
            .into_iter()
            .map(|(kind, mode)| (kind, Some(mode)))
            .collect(),
        ..Changes::default()
    };
    for (name, value) in given.env {
        changes.env.push(name.clone());
        if let (true, Some(value)) = (flags.save_env, value) {
            changes.env_values.insert(name, value);
        }
    }
    Ok(changes)
}

/// `--save` over `flags`: writes the given flags to the per-job entry and returns the line that
/// says what was saved where.
pub fn save_flags(flags: &Flags, place: &Place) -> Result<String> {
    let changes = save_changes(flags)?;
    ensure!(
        !changes.is_empty(),
        "--save stores the flags given, and this run gives none it can store"
    );
    let target = save_target(place, &flags.command, flags.profile.as_deref())?;
    let plan = write(&target, &changes)?;
    let table = target.table();
    if plan.changes.is_empty() {
        return Ok(format!(
            "cedegrid: [{table}] in {} already holds these values",
            target.display
        ));
    }
    let prefix = format!("{table}.");
    let fields: BTreeSet<&str> = plan
        .changes
        .keys()
        .filter_map(|key| key.strip_prefix(&prefix))
        .map(|field| field.split('.').next().unwrap_or(field))
        .collect();
    Ok(format!(
        "cedegrid: saved {} to [{table}] in {}",
        fields.into_iter().collect::<Vec<_>>().join(", "),
        target.display
    ))
}

/// `--save` for `run`'s arguments; returns the notice line.
pub fn save(args: &RunArgs, cwd: &Path) -> Result<String> {
    save_flags(&flags(args, None), &Place::current(cwd)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn no_file(_: &str) -> bool {
        false
    }

    #[test]
    fn lexical_paths_take_back_parents_without_the_filesystem() {
        assert_eq!(
            lexical(Path::new("/home/user/a/./b/../c")),
            Path::new("/home/user/a/c")
        );
        assert_eq!(lexical(Path::new("/../x")), Path::new("/x"));
        assert_eq!(lexical(Path::new("a/../../b")), Path::new("../b"));
    }

    #[test]
    fn keys_follow_the_script_not_the_interpreter() {
        let path = |text: &str| Some(Script::Path(text.to_owned()));
        let name = |text: &str| Some(Script::Name(text.to_owned()));
        let cases = [
            ("./train.py --epochs 3", path("./train.py")),
            ("python3 -u train.py", path("train.py")),
            ("/usr/bin/python3.12 x.py", path("x.py")),
            ("python -W ignore x.py", path("x.py")),
            ("python -m pkg.main --flag", name("-m pkg.main")),
            ("python3 -c print(1)", None),
            ("bash -- run.sh", path("run.sh")),
            ("node -r ts-node/register app.ts", path("app.ts")),
            ("make -j4", name("make")),
            ("python3", None),
        ];
        for (command, expected) in cases {
            assert_eq!(script(&words(command), no_file), expected, "{command}");
        }
        assert_eq!(script(&words("train.py"), |_| true), path("train.py"));
        assert_eq!(script(&[], no_file), None);
        assert!(!is_interpreter("python3.x"));
        assert!(is_interpreter("python3.12"));
    }

    #[test]
    fn keys_are_relative_to_the_file_and_absolute_outside_it() {
        let cwd = Path::new("/home/user/project/sub");
        let project = Path::new("/home/user/project");
        let key = |script: Script, directory: &Path| script.key(cwd, directory).unwrap();
        assert_eq!(
            key(Script::Path("../data/../train.py".into()), project),
            "train.py"
        );
        assert_eq!(
            key(Script::Path("train.py".into()), project),
            "sub/train.py"
        );
        assert_eq!(
            key(Script::Path("/opt/tools/run.sh".into()), project),
            "/opt/tools/run.sh"
        );
        assert_eq!(
            key(Script::Name("-m pkg".into()), Path::new("/home/user")),
            "-m pkg"
        );
    }

    #[test]
    fn files_are_named_from_the_working_directory() {
        let cwd = Path::new("/home/user/project/sub");
        assert_eq!(
            display(Path::new("/home/user/project/sub/cedegrid.toml"), cwd),
            "./cedegrid.toml"
        );
        assert_eq!(
            display(Path::new("/home/user/cedegrid.toml"), cwd),
            "../../cedegrid.toml"
        );
        assert_eq!(
            display(Path::new("/srv/cedegrid.toml"), cwd),
            "/srv/cedegrid.toml"
        );
        assert_eq!(
            table_name("train.py", Some("fast")),
            "run.\"train.py\".profiles.fast"
        );
    }

    #[test]
    fn host_wide_words_match_whole_words_only() {
        for key in [
            "ram_floor_mib",
            "reserve_vram_mib",
            "max_mode",
            "node_cap",
            "yield_first_margin_percent",
            "margins",
        ] {
            assert!(is_host_wide(key), "{key}");
        }
        for key in ["no_escape", "capacity", "threads"] {
            assert!(!is_host_wide(key), "{key}");
        }
    }

    #[test]
    fn modes_take_dashes_as_run_does() {
        let modes = parse_modes(&words("gpu-compute=yield-first neutral")).unwrap();
        assert_eq!(modes[&ResourceKind::GpuCompute], ContentionMode::Neutral);
        let modes = parse_modes(&words("gpu-compute=yield-first")).unwrap();
        assert_eq!(modes[&ResourceKind::GpuCompute], ContentionMode::YieldFirst);
        assert!(parse_modes(&words("disk=neutral")).is_err());
    }

    #[test]
    fn every_schema_default_the_resolver_reads_parses() {
        assert_eq!(default_number("cpu_millicores").unwrap(), 1000);
        assert_eq!(default_number("ram_mib").unwrap(), 512);
        assert_eq!(default_class().unwrap(), "guaranteed");
        assert_eq!(default_attempts().unwrap(), None);
        assert_eq!(default_threads().unwrap(), None);
        default_none("gpu_vram_mib").unwrap();
        default_none("env").unwrap();
        assert_eq!(
            default_mode(ResourceKind::Cpu).unwrap(),
            ContentionMode::Performance
        );
    }
}
