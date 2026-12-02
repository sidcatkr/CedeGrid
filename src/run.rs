//! `cedegrid run` (003 US1, contracts/cli.md): one command starts work under CedeGrid through
//! this user's local agent, starting the agent first when none runs.

pub mod scope;

use crate::execution_model::{AllocationClass, LaunchRequest};
use crate::model::Resources;
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The run's flags; their names follow the task schema (`crate::task_schema`). Settings a
/// per-job entry may store have no clap default: an unset flag leaves the entry's value or the
/// schema's default to `scope::resolve`.
#[derive(Debug, clap::Args)]
pub struct RunArgs {
    /// CPU to reserve, in thousandths of a core (default 1000).
    #[arg(long)]
    pub cpu_millicores: Option<u64>,
    /// RAM to reserve, in MiB (default 512).
    #[arg(long)]
    pub ram_mib: Option<u64>,
    /// GPU memory to reserve on a GPU, as GPU=MiB, or MiB on the device --gpu picks.
    #[arg(long = "gpu-vram-mib", value_name = "[GPU=]MIB")]
    pub gpu_vram_mib: Vec<String>,
    /// The GPU to run on: a device index, or auto for the one with the most free memory.
    #[arg(long, value_name = "N|auto")]
    pub gpu: Option<String>,
    /// An environment value for the run, as NAME=VALUE, or NAME to pass this shell's value.
    #[arg(long = "env", value_name = "NAME[=VALUE]")]
    pub env: Vec<String>,
    /// Whether the run may start again from the beginning after a loss.
    #[arg(long)]
    pub replay_safe: bool,
    /// guaranteed or opportunistic (default guaranteed).
    #[arg(long)]
    pub allocation_class: Option<String>,
    /// A control the run needs; it never starts without it.
    #[arg(long = "required-control")]
    pub required_controls: Vec<String>,
    /// The run is one process with no children.
    #[arg(long)]
    pub single_process: bool,
    /// How many children the supervisor may start for the run.
    #[arg(long, default_value_t = 0)]
    pub managed_child_limit: u16,
    /// The most attempts the run may take.
    #[arg(long)]
    pub max_attempts: Option<u32>,
    /// The mode for every resource, or RESOURCE=MODE for one; the node cap still applies.
    #[arg(long = "mode", value_name = "[RESOURCE=]MODE")]
    pub modes: Vec<String>,
    /// Start beside protected first-comers at once (006); needs --confirm-admit-immediately.
    #[arg(long)]
    pub admit_immediately: bool,
    /// The second confirmation for --admit-immediately.
    #[arg(long)]
    pub confirm_admit_immediately: bool,
    /// Run unprotected (006); needs --confirm-unprotected and the host's allowance.
    #[arg(long)]
    pub unprotected: bool,
    /// The second confirmation for --unprotected.
    #[arg(long)]
    pub confirm_unprotected: bool,
    /// With auto, set OpenMP, MKL and OpenBLAS thread counts to the CPUs the run may use at
    /// launch, unless --env sets them.
    #[arg(long, value_parser = ["auto"])]
    pub threads: Option<String>,
    /// Use this profile of the script's per-job entry.
    #[arg(short = 'p', long = "profile", value_name = "NAME")]
    pub profile: Option<String>,
    /// Start without the setup a script with no per-job entry would offer.
    #[arg(long)]
    pub no_setup: bool,
    /// Save these flags as the script's per-job entry.
    #[arg(long)]
    pub save: bool,
    /// With --save, store environment values too, not only their names.
    #[arg(long, requires = "save")]
    pub save_env: bool,
    /// Print each effective setting and where it came from; with a command, then run it.
    #[arg(long)]
    pub explain: bool,
    /// Refuse to start unless the run is contained: the Full level or System mode.
    #[arg(long)]
    pub require_containment: bool,
    /// Give the run a pseudo-terminal for its input and output, so tools that check for a
    /// terminal behave as at a prompt; its output then has one stream.
    #[arg(long)]
    pub tty: bool,
    /// Return at once instead of waiting for the run to end.
    #[arg(short = 'd', long)]
    pub detach: bool,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
    /// Run the task in this job JSON, the SDK's task or a job with one task; flags override
    /// its fields, and a command given here replaces its command.
    #[arg(long, value_name = "FILE")]
    pub from_json: Option<PathBuf>,
    /// The command and its arguments.
    #[arg(
        trailing_var_arg = true,
        required_unless_present_any = ["explain", "from_json"],
        num_args = 1..
    )]
    pub command: Vec<String>,
}

/// Environment variables a run takes from this shell without being named, so it runs as the
/// command would here (FR-009).
/// What the agent keeps of the starting shell's environment: what locates its own files and
/// tools. Variables named `CEDEGRID_*` are kept too, for test and gate switches.
const AGENT_KEEPS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
];

const PASSED: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "TERM",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "CONDA_DEFAULT_ENV",
    "PYTHONPATH",
    "CUDA_VISIBLE_DEVICES",
];

/// The user's configuration for the local agent: `$XDG_CONFIG_HOME/cedegrid/cedegrid.toml`, else
/// `~/.config/cedegrid/cedegrid.toml`. It may not exist; the agent then takes every default.
pub fn config_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("cedegrid").join("cedegrid.toml"))
}

/// A `--gpu` choice the agent's GPU list resolves: the device index or `auto`, and the MiB to
/// reserve on it.
pub type GpuChoice = Option<(String, u64)>;

/// The task in `--from-json`'s file (FR-005): a task as the SDKs build it, or a job holding
/// exactly one.
pub fn read_job(path: &Path) -> Result<LaunchRequest> {
    let at = path.display();
    let text = std::fs::read(path).with_context(|| format!("--from-json {at}"))?;
    let value: serde_json::Value =
        serde_json::from_slice(&text).with_context(|| format!("{at} is not JSON"))?;
    let task = if value.get("tasks").is_some() {
        let job: crate::protocol::JobSpec =
            serde_json::from_value(value).with_context(|| format!("{at} is not a job"))?;
        let count = job.tasks.len();
        ensure!(
            count == 1,
            "{at} holds {count} tasks; run takes one, and `cedegrid submit` takes a job"
        );
        job.tasks
            .into_iter()
            .next()
            .context("the job has no task")?
    } else {
        serde_json::from_value(value).with_context(|| format!("{at} is not a task"))?
    };
    ensure!(
        task.input_artifacts.is_empty(),
        "{at}: a local run cannot fetch input artifacts; submit the job to a coordinator"
    );
    ensure!(
        task.cwd.is_absolute(),
        "{at}: cwd must be an absolute directory"
    );
    Ok(task)
}

/// The task this run submits, its environment values, its effective settings and any `--gpu`
/// choice still to resolve.
pub fn task(
    args: &RunArgs,
    cwd: &Path,
) -> Result<(
    LaunchRequest,
    BTreeMap<String, String>,
    scope::Resolved,
    GpuChoice,
)> {
    let job = match &args.from_json {
        Some(path) => Some(read_job(path)?),
        None => None,
    };
    let job_json = match (&args.from_json, &job) {
        (Some(path), Some(task)) => Some(scope::JobJson::of(path, task)?),
        _ => None,
    };
    // The job's command runs in the job's directory; a command typed here runs in this one.
    let cwd = match &job {
        Some(job) if args.command.is_empty() => {
            ensure!(
                job.cwd.is_dir(),
                "the job's cwd {} is not a directory",
                job.cwd.display()
            );
            job.cwd.as_path()
        }
        _ => cwd,
    };
    let resolved = scope::resolve(args, cwd, job_json)?;
    let command = match &job {
        Some(job) if args.command.is_empty() => job.argv.clone(),
        _ => args.command.clone(),
    };
    let class = match resolved.allocation_class.as_str() {
        "guaranteed" => AllocationClass::Guaranteed,
        "opportunistic" => AllocationClass::Opportunistic,
        other => bail!("--allocation-class must be guaranteed or opportunistic, not {other}"),
    };
    let mut gpu_memory_mib = BTreeMap::new();
    let mut on_chosen = None;
    for item in &resolved.gpu_vram_mib {
        match item.split_once('=') {
            Some((gpu, mib)) => {
                gpu_memory_mib.insert(gpu.to_owned(), mib.parse().context("--gpu-vram-mib MiB")?);
            }
            None if resolved.gpu.is_some() => {
                on_chosen = Some(item.parse::<u64>().context("--gpu-vram-mib MiB")?);
            }
            None => bail!("--gpu-vram-mib takes GPU=MIB, or MIB with --gpu, not {item}"),
        }
    }
    let choice = match &resolved.gpu {
        Some(_) if !gpu_memory_mib.is_empty() => {
            bail!("--gpu picks one device; give its memory as --gpu-vram-mib MIB")
        }
        Some(gpu) if gpu == "auto" || gpu.parse::<usize>().is_ok() => {
            // Nothing extra is reserved unless asked; the run's use is measured either way.
            Some((gpu.clone(), on_chosen.unwrap_or(0)))
        }
        Some(gpu) => bail!("--gpu takes a device index or auto, not {gpu}"),
        None => None,
    };
    let mut env = BTreeMap::new();
    for name in PASSED {
        if let Some(value) = std::env::var_os(name) {
            env.insert((*name).to_owned(), value.to_string_lossy().into_owned());
        }
    }
    for item in &resolved.env {
        match item.split_once('=') {
            Some((name, value)) => {
                env.insert(name.to_owned(), value.to_owned());
            }
            None => {
                let value = std::env::var(item)
                    .with_context(|| format!("--env {item}: this shell has no such value"))?;
                env.insert(item.clone(), value);
            }
        }
    }
    ensure!(
        env.keys()
            .all(|name| !name.is_empty() && !name.contains('=')),
        "an environment name is empty or holds '='"
    );
    // A flag overrides the job's field; a true flag adds to a false one (FR-005).
    let required_controls = match &job {
        Some(job) if args.required_controls.is_empty() => job.required_controls.clone(),
        _ => args.required_controls.clone(),
    };
    let managed_child_limit = match &job {
        Some(job) if args.managed_child_limit == 0 => job.managed_child_limit,
        _ => args.managed_child_limit,
    };
    let from_job = |field: fn(&LaunchRequest) -> bool| job.as_ref().is_some_and(field);
    let task: LaunchRequest = serde_json::from_value(serde_json::json!({
        "task_id": "",
        "assignment_id": "",
        "argv": command,
        "cwd": cwd,
        "env": {},
        "resources": Resources {
            cpu_millicores: resolved.cpu_millicores,
            ram_mib: resolved.ram_mib,
            gpu_memory_mib,
        },
        "replay_safe": args.replay_safe || from_job(|job| job.replay_safe),
        "class": class,
        // A run's processes stay in its tree; work started outside it is not tracked (FR-054).
        "no_escape": true,
        // Linux tracks a run's whole tree through its subreaper; elsewhere a rootless run is one
        // process (plan: macOS keeps today's rootless limits).
        "single_process": args.single_process
            || from_job(|job| job.single_process)
            || !cfg!(target_os = "linux"),
        "managed_child_limit": managed_child_limit,
        "max_attempts": resolved.max_attempts,
        "required_controls": required_controls,
        // A run that must be contained never falls back to a rootless launch (FR-040), nor
        // does a job that refuses one.
        "allow_fallback": !args.require_containment
            && job.as_ref().is_none_or(|job| job.allow_fallback),
        // Where the agent has the lever, the run gives CPU back by cores, not pauses (FR-043).
        "core_lever": true,
        "contention": contention(
            &resolved.modes,
            args,
            job.as_ref().and_then(|job| job.contention.as_ref()),
        )?,
        "threads": resolved.threads,
    }))?;
    Ok((task, env, resolved, choice))
}

/// The device a `--gpu` choice names in the agent's GPU list (`top`'s `host.gpus`, in NVML
/// index order): index N, or for `auto` the one with the most free memory. A device whose use is
/// unknown is never the free one.
pub fn pick_gpu(choice: &str, gpus: &[serde_json::Value]) -> Result<String> {
    ensure!(!gpus.is_empty(), "this host has no GPU the agent can see");
    let uuid = |gpu: &serde_json::Value| -> Result<String> {
        Ok(gpu["uuid"]
            .as_str()
            .context("the agent listed a GPU without a UUID")?
            .to_owned())
    };
    if choice != "auto" {
        let index: usize = choice.parse().context("--gpu index")?;
        let gpu = gpus.get(index).with_context(|| {
            format!("--gpu {index}: this host has GPUs 0 to {}", gpus.len() - 1)
        })?;
        return uuid(gpu);
    }
    let free = |gpu: &&serde_json::Value| {
        Some(
            gpu["memory_total_mib"]
                .as_u64()?
                .saturating_sub(gpu["memory_used_mib"].as_u64()?),
        )
    };
    let best = gpus
        .iter()
        .filter(|gpu| free(gpu).is_some())
        .max_by_key(|gpu| free(gpu))
        .context("no GPU's memory use is known yet; give --gpu N")?;
    uuid(best)
}

/// The run's per-job modes and 006 options, as the SDKs send them: each option only with its
/// confirmation, and the launching agent still checks the host's allowance for unprotected.
fn contention(
    modes_flags: &[String],
    args: &RunArgs,
    job: Option<&crate::execution_model::JobContention>,
) -> Result<Option<crate::execution_model::JobContention>> {
    use crate::contention::{ContentionMode, ResourceKind};
    use crate::execution_model::{JobContention, RunGrant};
    let name = |text: &str| serde_json::Value::from(text.replace('-', "_"));
    let mut modes = BTreeMap::new();
    for item in modes_flags {
        let (kinds, mode) = match item.split_once('=') {
            Some((kind, mode)) => {
                let kind: ResourceKind = serde_json::from_value(name(kind)).map_err(|_| {
                    anyhow::anyhow!(
                        "--mode takes cpu, ram, gpu_compute or gpu_memory before '=', not {kind}"
                    )
                })?;
                (vec![kind], mode)
            }
            None => (ResourceKind::ALL.to_vec(), item.as_str()),
        };
        let mode: ContentionMode = serde_json::from_value(name(mode)).map_err(|_| {
            anyhow::anyhow!(
                "--mode takes yield_first, neutral, performance or aggressive, not {mode}"
            )
        })?;
        modes.extend(kinds.into_iter().map(|kind| (kind, mode)));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    let grant =
        |wanted: bool, confirmed: bool, code: &str, flag: &str| -> Result<Option<RunGrant>> {
            if !wanted {
                return Ok(None);
            }
            ensure!(confirmed, "{code}: --{flag} is missing");
            Ok(Some(RunGrant {
                confirmed: true,
                requested_unix_ms: now,
            }))
        };
    // A job's opt-in was confirmed when the SDK built it; this run requests it now.
    let asked = |grant: Option<RunGrant>| {
        grant.filter(|grant| grant.confirmed).map(|_| RunGrant {
            confirmed: true,
            requested_unix_ms: now,
        })
    };
    let admit_immediately = grant(
        args.admit_immediately,
        args.confirm_admit_immediately,
        "ERR_CEDEGRID_ADMIT_CONFIRMATION",
        "confirm-admit-immediately",
    )?
    .or_else(|| asked(job.and_then(|job| job.admit_immediately)));
    let unprotected = grant(
        args.unprotected,
        args.confirm_unprotected,
        "ERR_CEDEGRID_UNPROTECTED_CONFIRMATION",
        "confirm-unprotected",
    )?
    .or_else(|| asked(job.and_then(|job| job.unprotected)));
    if modes.is_empty() && admit_immediately.is_none() && unprotected.is_none() {
        return Ok(None);
    }
    Ok(Some(JobContention {
        modes,
        admit_immediately,
        unprotected,
    }))
}

/// Sends one request to the local agent and reads its reply.
#[cfg(unix)]
pub fn ask(socket: &Path, request: &serde_json::Value) -> Result<serde_json::Value> {
    use std::io::{BufRead, BufReader, Read, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut reply = Vec::new();
    BufReader::new(stream.take(16 * 1024 * 1024)).read_until(b'\n', &mut reply)?;
    let reply: serde_json::Value = serde_json::from_slice(&reply).context("the agent's reply")?;
    if let Some(error) = reply.get("error") {
        bail!(
            "{}",
            error["message"]
                .as_str()
                .unwrap_or("the agent refused the request")
        );
    }
    Ok(reply)
}

/// The socket of this user's agent that answers, if one does: a System mode unit's agent or a
/// local one (contracts/local-agent.md).
#[cfg(unix)]
pub fn agent_socket() -> Result<Option<PathBuf>> {
    Ok(crate::agent::local::socket_candidates()?
        .into_iter()
        .find(|socket| std::os::unix::net::UnixStream::connect(socket).is_ok()))
}

/// Connects to this user's local agent, starting one in its own session when none answers, and
/// waits up to 3 s for its socket (contracts/local-agent.md).
#[cfg(unix)]
pub fn ensure_agent(executable: &Path) -> Result<PathBuf> {
    use std::os::unix::process::CommandExt;
    if let Some(socket) = agent_socket()? {
        return Ok(socket);
    }
    let socket = crate::agent::local::socket_path()?;
    let config = config_path()?;
    let log_dir = socket
        .parent()
        .context("the socket path has no directory")?;
    crate::agent::local::private_socket_dir(log_dir)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("agent.log"))?;
    let mut command = std::process::Command::new(executable);
    // The agent outlives this shell and every run's processes inherit from it, so it keeps
    // only what locates its own files; each run brings its environment itself (FR-009).
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        if AGENT_KEEPS.contains(&name_text.as_ref()) || name_text.starts_with("CEDEGRID_") {
            command.env(&name, value);
        }
    }
    command
        .arg("--config")
        .arg(&config)
        .args(["agent", "--local"])
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and the closure touches nothing else.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("the local agent could not start")?;
    let end = Instant::now() + Duration::from_secs(3);
    // An agent another `run` started at the same moment holds the lock and ends this one; its
    // socket comes up within the same wait.
    let mut ended = None;
    while Instant::now() < end {
        if let Some(socket) = agent_socket()? {
            return Ok(socket);
        }
        if ended.is_none() {
            ended = child.try_wait()?;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Some(status) = ended {
        print_log_tail(&log_dir.join("agent.log"));
        bail!(
            "the local agent ended at start ({status}); see {}",
            log_dir.join("agent.log").display()
        );
    }
    print_log_tail(&log_dir.join("agent.log"));
    bail!(
        "the local agent did not answer within 3 s; see {}",
        log_dir.join("agent.log").display()
    )
}

/// The last lines of the agent's log on stderr, so a failed start says why (T017).
#[cfg(unix)]
fn print_log_tail(log: &Path) {
    const LINES: usize = 10;
    let Ok(text) = std::fs::read_to_string(log) else {
        return;
    };
    let lines: Vec<&str> = text.lines().collect();
    for line in &lines[lines.len().saturating_sub(LINES)..] {
        eprintln!("  {line}");
    }
}

/// `cedegrid run`: the exit code to leave with.
#[cfg(unix)]
pub fn main(args: RunArgs) -> Result<i32> {
    // Exit 3 for flags the run refuses and 4 when no agent starts (contracts/cli.md).
    let refused = |code: i32, error: anyhow::Error| {
        let message = format!("{error:#}");
        if args.json {
            // A message that starts with its catalog code keeps it as the error's code.
            let (name, text) = match message.split_once(": ") {
                Some((name, text)) if name.starts_with("ERR_CEDEGRID_") => (name, text),
                _ if code == 3 => ("ERR_CEDEGRID_RUN_REFUSED", message.as_str()),
                _ => ("ERR_CEDEGRID_AGENT_UNAVAILABLE", message.as_str()),
            };
            eprintln!(
                "{}",
                serde_json::json!({"error": {"code": name, "message": text}})
            );
        } else {
            eprintln!("cedegrid: {message}");
        }
        Ok(code)
    };
    let cwd = std::env::current_dir()?;
    if args.save && args.from_json.is_some() {
        return refused(
            3,
            anyhow::anyhow!("--save stores flags as a per-job entry, not --from-json's job"),
        );
    }
    if args.save {
        match scope::save(&args, &cwd) {
            Ok(notice) => eprintln!("cedegrid: {notice}"),
            Err(error) => return refused(3, error),
        }
    }
    let (mut task, env, resolved, choice) = match task(&args, &cwd) {
        Ok(built) => built,
        Err(error) => return refused(3, error),
    };
    if let Some(notice) = &resolved.notice {
        eprintln!("cedegrid: {notice}");
    }
    if args.explain {
        if args.json && args.command.is_empty() {
            println!(
                "{}",
                serde_json::json!({ "effective": scope::explain_json(&resolved) })
            );
        } else if !args.json {
            eprintln!("{}", scope::explain_text(&resolved));
        }
        // `--explain` alone prints and starts nothing.
        if args.command.is_empty() {
            return Ok(0);
        }
    }
    let effective = scope::explain_json(&resolved);
    let executable = std::env::current_exe()?;
    let socket = match ensure_agent(&executable) {
        Ok(socket) => socket,
        Err(error) => return refused(4, error),
    };
    if let Some((gpu, mib)) = &choice {
        // The agent's first interval lists the GPUs; a new agent gets up to 3 s for it.
        let end = Instant::now() + Duration::from_secs(3);
        let gpus = loop {
            let top = ask(&socket, &serde_json::json!({"op": "top"}))?;
            if let Some(gpus) = top["host"]["gpus"].as_array() {
                break gpus.clone();
            }
            if Instant::now() >= end {
                return refused(
                    3,
                    anyhow::anyhow!("the agent has not listed this host's GPUs yet"),
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        match pick_gpu(gpu, &gpus) {
            Ok(uuid) => {
                task.resources.gpu_memory_mib = BTreeMap::from([(uuid, *mib)]);
            }
            Err(error) => return refused(3, error),
        }
    }
    // The agent's own level, before anything starts: --require-containment refuses a Tracked
    // run (FR-040).
    let agent_level = crate::agent::local::level(&socket);
    if args.require_containment
        && let Err(error) = crate::control_level::require_containment(&agent_level)
    {
        return refused(3, error);
    }
    let reply = ask(
        &socket,
        &serde_json::json!({"op": "run", "task": task, "env": env, "tty": args.tty}),
    )?;
    let run_id = reply["run_id"]
        .as_str()
        .context("the agent's reply names no run")?
        .to_owned();
    // The agent's level, which the run gets; an older agent's reply has none.
    let (level, reason) = (
        reply["control_level"].clone(),
        reply["control_reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    );
    if !args.json {
        // One line on where the run went and, when contained, how (FR-040); a Tracked run's
        // own line follows and says why.
        let agent = if level.as_str() == Some("system") {
            "System mode agent"
        } else {
            "local agent"
        };
        let how = match level.as_str() {
            Some("system") => format!(" (System mode: {reason})"),
            Some("full") => format!(" (Full: {reason})"),
            _ => String::new(),
        };
        eprintln!("cedegrid: run {run_id} started through this account's {agent}{how}");
        if let Some(notice) = crate::control_level::tracked_notice(&run_id, &agent_level) {
            eprintln!("cedegrid: {notice}");
        }
    }
    if args.detach {
        if args.json {
            // The run's log directory, once its first attempt has one; `ps --json` shows it later.
            let log = ask(&socket, &serde_json::json!({"op": "ps"}))
                .ok()
                .and_then(|reply| {
                    reply["runs"]
                        .as_array()?
                        .iter()
                        .find(|run| run["run_id"] == run_id.as_str())
                        .map(|run| run["log"].clone())
                })
                .unwrap_or_default();
            println!(
                "{}",
                serde_json::json!({"run_id": run_id, "control_level": level, "control_reason": reason, "effective": effective, "log": log})
            );
        }
        return Ok(0);
    }
    // Follow the run's output until it ends (FR-015); Ctrl-C asks the run to stop.
    let Some(last) = follow_to(&socket, &run_id, true, args.json, Some(&task.resources))? else {
        // The user pressed Ctrl-C twice: the shell's code for an interrupt.
        return Ok(130);
    };
    let (state, code) = ending(&last);
    if args.json {
        println!(
            "{}",
            serde_json::json!({"run_id": run_id, "state": state, "exit_code": last["exit_code"], "signal": last["signal"], "control_level": level, "control_reason": reason, "effective": effective, "log": last["log"], "bottleneck": last["bottleneck"]})
        );
    } else {
        eprintln!("cedegrid: run {run_id} {}", how(&last));
        // The end-of-run summary names a bottleneck the run had (FR-060).
        if let Ok(bottleneck) =
            serde_json::from_value::<crate::bottleneck::Bottleneck>(last["bottleneck"].clone())
        {
            eprintln!(
                "cedegrid: run {run_id} had a single-core bottleneck. {}",
                crate::bottleneck::message(&bottleneck)
            );
        }
    }
    Ok(code)
}

/// A finished run's state and the exit code `run` leaves with: the run's own, 128 plus the
/// signal that ended it, or 1 when neither is known.
fn ending(last: &serde_json::Value) -> (String, i32) {
    let state = last["state"].as_str().unwrap_or("ended").to_owned();
    let code = match (last["exit_code"].as_i64(), last["signal"].as_i64()) {
        (Some(code), _) => i32::try_from(code).unwrap_or(1),
        (None, Some(signal)) => i32::try_from(128 + signal).unwrap_or(1),
        (None, None) => 1,
    };
    (state, code)
}

/// One phrase for how a run ended.
fn how(last: &serde_json::Value) -> String {
    let state = last["state"].as_str().unwrap_or("ended");
    match (state, last["exit_code"].as_i64(), last["signal"].as_i64()) {
        ("needs_reconciliation", _, _) => {
            "needs reconciliation: the agent cannot confirm that its processes are gone".to_owned()
        }
        (_, Some(code), _) => format!("{state} with exit code {code}"),
        (_, None, Some(signal)) => format!("{state} by signal {signal}"),
        _ => state.to_owned(),
    }
}

/// Ctrl-C presses since `follow` began.
static INTERRUPTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(unix)]
extern "C" fn interrupted(_: libc::c_int) {
    INTERRUPTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Prints a run's output as it comes until the run ends, and returns the agent's last reply,
/// or None when the user left the viewer first. With `stop_on_interrupt`, the first Ctrl-C asks
/// the agent to stop the run and the viewer shows it drain, a second one forces the stop, and a
/// third leaves the viewer while the agent finishes it. Otherwise Ctrl-C leaves the run running.
#[cfg(unix)]
pub fn follow(
    socket: &Path,
    run_id: &str,
    stop_on_interrupt: bool,
) -> Result<Option<serde_json::Value>> {
    follow_to(socket, run_id, stop_on_interrupt, false, None)
}

/// As `follow`; with `output_to_stderr`, the run's standard output goes to stderr too, so
/// `run --json` keeps stdout for its one object (contracts/cli.md).
#[cfg(unix)]
pub fn follow_to(
    socket: &Path,
    run_id: &str,
    stop_on_interrupt: bool,
    output_to_stderr: bool,
    asked: Option<&Resources>,
) -> Result<Option<serde_json::Value>> {
    use std::io::Write;
    use std::sync::atomic::Ordering;
    // SAFETY: the handler only increments an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGINT,
            interrupted as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
    let mut cursor = LogCursor::default();
    // A prefix the user gave becomes the whole ID with the first reply.
    let mut run_id = run_id.to_owned();
    // How many presses the viewer has acted on.
    let mut handled = 0;
    // The run's flags are read every few seconds; a bottleneck is said once (FR-062).
    let (mut flags_read_at, mut bottleneck_said) = (Instant::now(), false);
    // A run still waiting for admission after a few seconds says why, once.
    let (viewer_started, mut wait_said) = (Instant::now(), false);
    loop {
        if !bottleneck_said && flags_read_at.elapsed() >= Duration::from_secs(5) {
            flags_read_at = Instant::now();
            if let Some(message) = bottleneck_message(socket, &run_id) {
                eprintln!("cedegrid: run {run_id}: {message}");
                bottleneck_said = true;
            }
        }
        let presses = INTERRUPTS.load(Ordering::SeqCst);
        if presses > 0 && !stop_on_interrupt {
            return Ok(None);
        }
        if presses > 2 {
            eprintln!("cedegrid: left the viewer; the agent still ends run {run_id}");
            return Ok(None);
        }
        if presses > handled {
            let force = presses > 1;
            ask(
                socket,
                &serde_json::json!({"op": "stop", "run_id": run_id, "force": force}),
            )?;
            if force {
                eprintln!(
                    "cedegrid: ending run {run_id} now; press Ctrl-C again to leave the viewer"
                );
            } else {
                eprintln!("cedegrid: stopping run {run_id}; press Ctrl-C again to end it now");
            }
            handled = presses;
        }
        let reply = ask(socket, &cursor.request(&run_id))?;
        note_lost(&run_id, &reply);
        if let Some(whole) = reply["run_id"].as_str() {
            run_id = whole.to_owned();
        }
        if !wait_said
            && reply["state"] == "starting"
            && viewer_started.elapsed() >= Duration::from_secs(3)
        {
            wait_said = true;
            eprintln!("cedegrid: run {run_id} {}", waiting_reason(socket, asked));
        }
        let out = reply["stdout"].as_str().unwrap_or_default();
        let err = reply["stderr"].as_str().unwrap_or_default();
        if !out.is_empty() && output_to_stderr {
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(out.as_bytes())?;
            stderr.flush()?;
        } else if !out.is_empty() {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(out.as_bytes())?;
            stdout.flush()?;
        }
        if !err.is_empty() {
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(err.as_bytes())?;
            stderr.flush()?;
        }
        let next = cursor.advanced(&reply);
        let drained = next == cursor;
        cursor = next;
        if reply["ended"].as_bool().unwrap_or(false) && drained {
            return Ok(Some(reply));
        }
        if drained {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Why the agent has not started a run yet, from its last decision's reasons.
#[cfg(unix)]
fn waiting_reason(socket: &Path, asked: Option<&Resources>) -> String {
    let top = ask(socket, &serde_json::json!({"op": "top"})).unwrap_or_default();
    let mut why: Vec<String> = top["reasons"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|reason| reason["text"].as_str().map(str::to_owned))
        .collect();
    // What the run asks beside what the agent can admit now says which resource holds it.
    let room = &top["headroom"];
    if let Some(asked) = asked {
        for (name, wanted, free, unit) in [
            (
                "CPU",
                asked.cpu_millicores,
                room["cpu_millicores"].as_u64(),
                "millicores",
            ),
            ("RAM", asked.ram_mib, room["ram_mib"].as_u64(), "MiB"),
        ] {
            if let Some(free) = free.filter(|free| *free < wanted) {
                why.push(format!(
                    "it asks {wanted} {unit} of {name} and the agent can admit {free} now"
                ));
            }
        }
    }
    if why.is_empty() {
        "is waiting for the agent to admit it".to_owned()
    } else {
        format!("is waiting for admission: {}", why.join("; "))
    }
}

/// The bottleneck message for a run whose flags carry one, as `ps --json` shows them.
#[cfg(unix)]
fn bottleneck_message(socket: &Path, run_id: &str) -> Option<String> {
    let runs = ask(socket, &serde_json::json!({"op": "ps"})).ok()?;
    let run = runs["runs"]
        .as_array()?
        .iter()
        .find(|run| run["run_id"] == run_id)?;
    run["flags"].as_array()?.iter().find_map(|flag| {
        let bottleneck: crate::bottleneck::Bottleneck =
            serde_json::from_value(flag.clone()).ok()?;
        Some(crate::bottleneck::message(&bottleneck))
    })
}

/// `cedegrid ps`: this user's runs.
#[cfg(unix)]
pub fn ps(json: bool) -> Result<i32> {
    let socket = agent_socket()?;
    let runs = match &socket {
        Some(socket) => ask(socket, &serde_json::json!({"op": "ps"}))?["runs"].clone(),
        // No agent runs, so no run does either.
        None => serde_json::json!([]),
    };
    if json {
        println!("{}", serde_json::json!({ "runs": runs }));
        return Ok(0);
    }
    // A run that has not started says why it waits, from the agent's last decision.
    let starting = runs
        .as_array()
        .is_some_and(|runs| runs.iter().any(|run| run["state"] == "starting"));
    let waiting = match (&socket, starting) {
        (Some(socket), true) => {
            let top = ask(socket, &serde_json::json!({"op": "top"})).unwrap_or_default();
            Some(crate::top::waiting_phrase(
                top["reasons"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|reason| reason["code"].as_str()),
            ))
        }
        _ => None,
    };
    let header = ["RUN", "STATE", "CPU", "RAM", "STEP", "FLAGS", "EXIT"]
        .map(str::to_owned)
        .to_vec();
    let rows: Vec<Vec<String>> = std::iter::once(header)
        .chain(runs.as_array().into_iter().flatten().map(|run| {
            let exit = match (run["exit_code"].as_i64(), run["signal"].as_i64()) {
                (Some(code), _) => code.to_string(),
                (None, Some(signal)) => format!("signal {signal}"),
                (None, None) => "-".to_owned(),
            };
            let usage = &run["usage"];
            // CPU in cores, with the cores the lever grants after a slash.
            let cpu = match (
                usage["cpu_millicores"].as_u64(),
                run["granted_cores"].as_array(),
            ) {
                (Some(used), Some(cores)) => format!("{:.1}/{}", used as f64 / 1000.0, cores.len()),
                (Some(used), None) => format!("{:.1}", used as f64 / 1000.0),
                (None, _) => "-".to_owned(),
            };
            let ram = usage["ram_mib"]
                .as_u64()
                .map_or_else(|| "-".to_owned(), |mib| format!("{mib} MiB"));
            // The first step in force, with its resource; "none" as top shows it.
            let step = run["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|step| step["step"].as_str().is_some_and(|name| name != "none"))
                .map_or_else(
                    || "none".to_owned(),
                    |step| {
                        format!(
                            "{} {}",
                            step["resource"].as_str().unwrap_or_default(),
                            step["step"].as_str().unwrap_or_default()
                        )
                    },
                );
            // `run-` and 8 hex digits; `logs` and `stop` take any unique prefix.
            let id: String = run["run_id"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(12)
                .collect();
            // Each flag's kind, with the threads of the lever's flags (T082).
            let flags: Vec<String> = run["flags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|flag| {
                    let kind = flag["kind"].as_str()?.replace('_', " ");
                    Some(match flag["thread_ids"].as_array() {
                        Some(threads) => format!(
                            "{kind} ({})",
                            threads
                                .iter()
                                .map(|tid| tid.to_string())
                                .collect::<Vec<_>>()
                                .join(" ")
                        ),
                        None => kind,
                    })
                })
                .collect();
            let flags = if flags.is_empty() {
                "-".to_owned()
            } else {
                flags.join(", ")
            };
            let state = match (run["state"].as_str(), &waiting) {
                (Some("starting"), Some(why)) => format!("starting, {why}"),
                (state, _) => state.unwrap_or_default().to_owned(),
            };
            vec![id, state, cpu, ram, step, flags, exit]
        }))
        .collect();
    for line in crate::explain::table(&rows, 0) {
        println!("{line}");
    }
    Ok(0)
}

/// `cedegrid logs <run> [-f]`.
#[cfg(unix)]
pub fn logs(run_id: &str, follow_on: bool, json: bool) -> Result<i32> {
    use std::io::Write;
    let socket = match agent_socket()?.context("no agent of this user is running") {
        Ok(socket) => socket,
        Err(error) => return Ok(refuse("ERR_CEDEGRID_LOGS", &error, json)),
    };
    if json {
        return logs_json(&socket, run_id, follow_on);
    }
    if follow_on {
        follow(&socket, run_id, false)?;
        return Ok(0);
    }
    let mut cursor = LogCursor::default();
    loop {
        let reply = ask(&socket, &cursor.request(run_id))?;
        note_lost(run_id, &reply);
        std::io::stdout().write_all(reply["stdout"].as_str().unwrap_or_default().as_bytes())?;
        std::io::stderr().write_all(reply["stderr"].as_str().unwrap_or_default().as_bytes())?;
        let next = cursor.advanced(&reply);
        if next == cursor {
            return Ok(0);
        }
        cursor = next;
    }
}

/// Says why a command was refused, as one line or the error object, and gives exit code 3.
#[cfg(unix)]
fn refuse(code: &str, error: &anyhow::Error, json: bool) -> i32 {
    if json {
        eprintln!(
            "{}",
            serde_json::json!({"error": {"code": code, "message": format!("{error:#}")}})
        );
    } else {
        eprintln!("cedegrid: {error:#}");
    }
    3
}

/// `logs --json`: one object with all the output so far, or with `-f` one object per line as
/// output comes, `{"run_id", "stream", "data"}`, and a last one with how the run ended
/// (contracts/cli.md).
#[cfg(unix)]
fn logs_json(socket: &Path, run_id: &str, follow_on: bool) -> Result<i32> {
    let mut cursor = LogCursor::default();
    let (mut stdout, mut stderr, mut lost) = (String::new(), String::new(), false);
    let mut run_id = run_id.to_owned();
    loop {
        let reply = ask(socket, &cursor.request(&run_id))?;
        if let Some(whole) = reply["run_id"].as_str() {
            run_id = whole.to_owned();
        }
        lost |= ["stdout_lost", "stderr_lost"]
            .iter()
            .any(|key| reply[*key].as_bool() == Some(true));
        for (stream, text) in [("stdout", &reply["stdout"]), ("stderr", &reply["stderr"])] {
            let text = text.as_str().unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            if follow_on {
                println!(
                    "{}",
                    serde_json::json!({"run_id": run_id, "stream": stream, "data": text})
                );
            } else if stream == "stdout" {
                stdout.push_str(text);
            } else {
                stderr.push_str(text);
            }
        }
        let next = cursor.advanced(&reply);
        let drained = next == cursor;
        cursor = next;
        let ended = reply["ended"].as_bool().unwrap_or(false);
        if drained && (!follow_on || ended) {
            let mut last = serde_json::json!({
                "run_id": run_id,
                "state": reply["state"],
                "exit_code": reply["exit_code"],
                "signal": reply["signal"],
                "ended": ended,
                "lost": lost,
            });
            if !follow_on {
                last["stdout"] = stdout.into();
                last["stderr"] = stderr.into();
            }
            println!("{last}");
            return Ok(0);
        }
        if drained {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Where a viewer is in a run's two streams, as the agent's last `logs` reply put it
/// (contracts/local-agent.md).
#[cfg(unix)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LogCursor {
    stdout_offset: u64,
    stderr_offset: u64,
    stdout_file: Option<u64>,
    stderr_file: Option<u64>,
}

#[cfg(unix)]
impl LogCursor {
    /// The next `logs` request. A stream's file goes back only once a reply gave one, so an
    /// agent that predates rotation never sees the field.
    fn request(&self, run_id: &str) -> serde_json::Value {
        let mut request = serde_json::json!({"op": "logs", "run_id": run_id, "stdout_offset": self.stdout_offset, "stderr_offset": self.stderr_offset});
        if let Some(file) = self.stdout_file {
            request["stdout_file"] = file.into();
        }
        if let Some(file) = self.stderr_file {
            request["stderr_file"] = file.into();
        }
        request
    }
    /// Where the reply leaves the viewer; a value it does not give stays as it was.
    fn advanced(&self, reply: &serde_json::Value) -> Self {
        Self {
            stdout_offset: reply["stdout_offset"]
                .as_u64()
                .unwrap_or(self.stdout_offset),
            stderr_offset: reply["stderr_offset"]
                .as_u64()
                .unwrap_or(self.stderr_offset),
            stdout_file: reply["stdout_file"].as_u64().or(self.stdout_file),
            stderr_file: reply["stderr_file"].as_u64().or(self.stderr_file),
        }
    }
}

/// Says on stderr when log rotation removed output before the viewer showed it.
#[cfg(unix)]
fn note_lost(run_id: &str, reply: &serde_json::Value) {
    for stream in ["stdout", "stderr"] {
        if reply[format!("{stream}_lost")].as_bool() == Some(true) {
            eprintln!(
                "cedegrid: some {stream} of run {run_id} was rotated out of its log before it was shown"
            );
        }
    }
}

/// `cedegrid stop <run> [--force]`: drains, then ends the run after the drain timeout;
/// `--force` ends it at once.
#[cfg(unix)]
pub fn stop(run_id: &str, force: bool, json: bool) -> Result<i32> {
    let reply = match agent_socket()?
        .context("no agent of this user is running")
        .and_then(|socket| {
            ask(
                &socket,
                &serde_json::json!({"op": "stop", "run_id": run_id, "force": force}),
            )
        }) {
        Ok(reply) => reply,
        // A run this agent does not hold, or no agent: refused (contracts/cli.md).
        Err(error) => return Ok(refuse("ERR_CEDEGRID_STOP_REFUSED", &error, json)),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({"run_id": reply["run_id"], "state": reply["state"], "force": force})
        );
    } else if force {
        eprintln!("cedegrid: ending run {run_id} now");
    } else {
        eprintln!("cedegrid: stopping run {run_id}");
    }
    Ok(0)
}

#[cfg(not(unix))]
pub fn main(_args: RunArgs) -> Result<i32> {
    bail!("cedegrid run needs Linux or macOS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contention::{ContentionMode, ResourceKind};
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        run: RunArgs,
    }

    fn contention_of(args: &RunArgs) -> Result<Option<crate::execution_model::JobContention>> {
        contention(&args.modes, args, None)
    }

    fn parse(flags: &[&str]) -> RunArgs {
        Cli::parse_from(["run"].iter().chain(flags).chain(&["--", "true"])).run
    }

    /// `--mode` sets every resource or one, later flags win, and each 006 option needs its
    /// confirmation, as in the SDKs.
    #[test]
    fn modes_and_options_follow_the_sdk_rules() {
        assert_eq!(contention_of(&parse(&[])).unwrap(), None);
        let set = contention_of(&parse(&["--mode", "neutral", "--mode", "cpu=yield-first"]))
            .unwrap()
            .unwrap();
        assert_eq!(set.modes[&ResourceKind::Cpu], ContentionMode::YieldFirst);
        assert_eq!(set.modes[&ResourceKind::Ram], ContentionMode::Neutral);
        assert_eq!(set.modes.len(), 4);
        assert!(set.admit_immediately.is_none() && set.unprotected.is_none());
        for refused in [
            &["--mode", "fast"][..],
            &["--mode", "disk=neutral"],
            &["--unprotected"],
            &["--admit-immediately"],
        ] {
            assert!(contention_of(&parse(refused)).is_err(), "{refused:?}");
        }
        let error = contention_of(&parse(&["--unprotected"]))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("ERR_CEDEGRID_UNPROTECTED_CONFIRMATION: "),
            "{error}"
        );
        let unprotected = contention_of(&parse(&["--unprotected", "--confirm-unprotected"]))
            .unwrap()
            .unwrap();
        assert!(unprotected.unprotected.is_some_and(|grant| grant.confirmed));
        assert!(unprotected.modes.is_empty());
    }

    /// `--gpu N` names device N; `auto` takes the most free memory among known devices; with
    /// none, or only unknown ones, the run is refused (FR-027).
    #[test]
    fn a_gpu_choice_names_one_device() {
        let gpu = |uuid: &str, total: u64, used: Option<u64>| serde_json::json!({"uuid": uuid, "memory_total_mib": total, "memory_used_mib": used});
        let gpus = [
            gpu("GPU-a", 8000, Some(6000)),
            gpu("GPU-b", 8000, Some(1000)),
            gpu("GPU-c", 24000, None),
        ];
        assert_eq!(pick_gpu("0", &gpus).unwrap(), "GPU-a");
        assert_eq!(pick_gpu("2", &gpus).unwrap(), "GPU-c");
        assert!(pick_gpu("3", &gpus).is_err());
        assert_eq!(pick_gpu("auto", &gpus).unwrap(), "GPU-b");
        assert!(pick_gpu("auto", &gpus[2..]).is_err());
        assert!(pick_gpu("auto", &[]).is_err());
        // --gpu takes its memory as a bare MiB, and refuses a second device.
        let (task, _, _, choice) = super::task(
            &parse(&["--gpu", "auto", "--gpu-vram-mib", "2048"]),
            Path::new("/"),
        )
        .unwrap();
        assert_eq!(choice, Some(("auto".to_owned(), 2048)));
        assert!(task.resources.gpu_memory_mib.is_empty());
        assert!(
            super::task(
                &parse(&["--gpu", "0", "--gpu-vram-mib", "GPU-a=1"]),
                Path::new("/")
            )
            .is_err()
        );
        assert!(super::task(&parse(&["--gpu-vram-mib", "2048"]), Path::new("/")).is_err());
        assert!(super::task(&parse(&["--gpu", "first"]), Path::new("/")).is_err());
    }

    /// T015: `run` takes a flag for every task-schema field that names one, by that name.
    #[test]
    fn run_has_a_flag_for_every_schema_field_with_one() {
        use clap::CommandFactory;
        let command = Cli::command();
        let flags: std::collections::BTreeSet<String> = command
            .get_arguments()
            .filter_map(|argument| argument.get_long().map(|long| format!("--{long}")))
            .collect();
        for field in crate::task_schema::FIELDS {
            if let Some(flag) = field.flag {
                assert!(flags.contains(flag), "{} has no {flag}", field.name);
            }
        }
    }
}
