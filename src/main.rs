use anyhow::{Context, Result, ensure};
use cedegrid::{
    config::Config,
    model::{PolicyInput, Snapshot},
    policy::PolicyEngine,
    state::{self, StateStore},
    telemetry::Collector,
};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(
    version,
    about = "Durable resource scheduling, authenticated node services, and explicit workload supervision."
)]
struct Cli {
    #[arg(long, global = true, default_value = "cedegrid.toml")]
    config: PathBuf,
    /// Whether `--config` was given, rather than taken from its default.
    #[arg(skip)]
    config_given: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum DoctorRole {
    Agent,
    Coordinator,
}

#[derive(Subcommand)]
enum Command {
    /// Bounded linked-SQLite process-crash diagnostics in a new home directory.
    /// Does not override production filesystem durability admission.
    StorageQualify {
        #[arg(long)]
        directory: PathBuf,
        #[arg(long, default_value = "wal_full", value_parser = ["wal_full", "delete_extra", "burst_replay_delete_extra"])]
        profile: String,
    },
    #[command(hide = true)]
    StorageQualificationChild {
        #[arg(long)]
        directory: PathBuf,
        #[arg(long, value_parser = ["wal_full", "delete_extra", "burst_replay_delete_extra"])]
        profile: String,
        #[arg(long)]
        stage: String,
        #[arg(long)]
        token: String,
    },
    /// Create an immutable offline coordinator snapshot (no PKI or agent outboxes).
    Backup {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        destination: PathBuf,
        #[arg(long, default_value_t = 21474836480)]
        max_bytes: u64,
        #[arg(long, default_value_t = 100000)]
        max_files: usize,
        #[arg(long, default_value_t = 300)]
        timeout_seconds: u64,
    },
    /// Restore into a new private directory; retain and fence uncertain allocations.
    Restore {
        #[arg(long)]
        snapshot: PathBuf,
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        confirm_source_stopped: bool,
        #[arg(long, default_value_t = 21474836480)]
        max_bytes: u64,
        #[arg(long, default_value_t = 100000)]
        max_files: usize,
        #[arg(long, default_value_t = 300)]
        timeout_seconds: u64,
    },
    /// Run the single active coordinator with mandatory client-certificate authentication.
    Coordinator {
        #[arg(long)]
        deployment: PathBuf,
    },
    /// Run an explicitly enabled node agent with an operator-approved resource ceiling.
    Agent {
        /// The coordinator and TLS settings; not used with --local.
        #[arg(long, required_unless_present = "local", conflicts_with = "local")]
        deployment: Option<PathBuf>,
        /// Serve this user's own runs through a private socket, with no coordinator to set up
        /// (003).
        #[arg(long)]
        local: bool,
        /// The listening socket a System mode unit hands its local agent, as an open
        /// descriptor; the unit keeps the socket file.
        #[arg(long, hide = true, requires = "local")]
        listen_fd: Option<i32>,
    },
    /// Send a version-one authenticated JSON RPC request.
    Rpc {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        request: PathBuf,
    },
    /// Submit an immutable, idempotent job specification.
    Submit {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        job: PathBuf,
    },
    /// Query jobs, pools, node reports, and retained reservations.
    Status {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        job_id: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, value_enum)]
        collection: Option<cedegrid::pagination::Collection>,
        #[arg(long)]
        node_id: Option<String>,
        #[arg(long)]
        pool_id: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Create or update an elastic pool specification.
    Pool {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        spec: PathBuf,
    },
    /// Stop future placement and request draining of a job's active allocations.
    Cancel {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        job_id: String,
    },
    /// Retry a released task from its last durable checkpoint; unsafe side effects require acknowledgement.
    Resume {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        task_id: String,
        #[arg(long)]
        side_effects_reconciled: bool,
    },
    /// Drain a node, or permit placement again with --resume.
    Drain {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        node_id: String,
        #[arg(long)]
        resume: bool,
    },
    /// Reconcile local reservations without signaling or adopting numeric PIDs.
    Reconcile,

    /// Explicit local CPU-only execution behind a durable preparation barrier.
    Supervise { job: PathBuf },
    /// Inspect retained local execution reservations; never reattach or signal a PID.
    Executions,
    /// Print a portable example configuration to stdout.
    ConfigExample {
        #[arg(long, value_enum, default_value_t = cedegrid::config::RuntimeConfigKind::Node)]
        kind: cedegrid::config::RuntimeConfigKind,
    },
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    State {
        #[command(subcommand)]
        command: StateCommand,
    },
    /// Validate configuration and show effective settings, without writing state.
    Validate,
    /// Inspect platform, telemetry, and actual storage filesystem without writing state.
    Doctor {
        #[arg(long, value_enum, default_value = "agent")]
        role: DoctorRole,
        /// Print readable text instead of JSON.
        #[arg(long)]
        text: bool,
        /// With --text, also print catalog codes, legacy GPU keys, available steps, derived
        /// settings and how descendants are found.
        #[arg(long, requires = "text")]
        verbose: bool,
    },
    /// Sample resources, explain policy, and optionally persist observations.
    Observe {
        /// Number of samples; 0 continues until Ctrl-C or SIGTERM.
        #[arg(long, default_value_t = 1)]
        samples: u64,
        /// Print observations without creating or opening a database.
        #[arg(long)]
        no_state: bool,
    },
    /// Evaluate a JSON array of synthetic frames. No real workloads are managed.
    Replay { input: PathBuf },
    /// Read recent persisted observations.
    History {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Choose roles, modes, the node cap, floors and margins; opens the keyboard
    /// interface on a terminal.
    Setup(Box<cedegrid::setup::SetupArgs>),
    /// Run a command under CedeGrid through this user's local agent, starting it when needed.
    Run(Box<cedegrid::run::RunArgs>),
    /// List this user's runs.
    Ps {
        #[arg(long)]
        json: bool,
    },
    /// Print a run's output; -f follows it until the run ends.
    Logs {
        run: String,
        #[arg(short = 'f', long)]
        follow: bool,
        /// Print one JSON object, or with -f one per line.
        #[arg(long)]
        json: bool,
    },
    /// Stop one of this user's runs: drain it, then end it after the drain timeout.
    Stop {
        run: String,
        /// End it at once, without the drain.
        #[arg(long)]
        force: bool,
        /// Print the reply as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show host resources, your runs and the reason for each step, as your local agent reports
    /// them each monitor interval.
    Top(cedegrid::top::TopArgs),
    /// Start, stop or show your System mode units (needs cedegrid-system on the host).
    #[command(subcommand)]
    System(SystemCommand),
}

#[derive(Subcommand)]
enum SystemCommand {
    /// Start your two units, or report them if they run.
    Start {
        #[arg(long, value_parser = ["yield_first", "neutral", "performance", "aggressive"])]
        mode: Option<String>,
        /// Fail instead of continuing without System mode.
        #[arg(long)]
        require_system: bool,
    },
    /// Stop your two units.
    Stop {
        #[arg(long)]
        require_system: bool,
    },
    /// Show your two units.
    Status {
        #[arg(long)]
        require_system: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    Migrate {
        #[arg(long, value_enum)]
        kind: cedegrid::config::RuntimeConfigKind,
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, value_enum)]
        legacy_client_semantics: Option<cedegrid::config_migration::LegacyClientSemantics>,
        #[arg(long)]
        legacy_cwd: Option<PathBuf>,
    },
}
#[derive(Subcommand)]
enum StateCommand {
    Upgrade {
        #[arg(long)]
        backup: PathBuf,
        #[arg(long)]
        confirm_legacy_stopped: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayFrame {
    elapsed_ms: u64,
    snapshot: Snapshot,
    #[serde(default)]
    input: PolicyInput,
}

/// Whether the file holds per-job entries only, `[run."<script>"]` tables and no
/// `config_version`; unreadable or other TOML is left for the configuration loader to report.
fn per_job_only(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|table| !table.is_empty() && table.keys().all(|key| key == "run"))
}

/// Set when a read-only check takes this account's local agent settings for want of a
/// configuration file (003 T623).
static LOCAL_SETTINGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn read_config(path: &Path) -> Result<Config> {
    Ok(read_config_reporting(path)?.0)
}

/// The configuration and the load-time warnings an operator should see.
fn read_config_reporting(path: &Path) -> Result<(Config, Vec<String>)> {
    // On a terminal, a missing configuration offers setup; never without one.
    cedegrid::setup::offer_for_missing(path)?;
    cedegrid::config::load_for_run(path)
}

fn emit(value: &impl Serialize) -> Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer(&mut output, value)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

fn main() -> Result<()> {
    // One effective UID read, before the hidden dispatch: the call starts no thread, and the
    // hidden commands refuse too, so no user code runs as root (003 FR-082, research R18).
    #[cfg(unix)]
    if let Some(line) = cedegrid::system_mode::root_refusal_line(
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() },
        &std::env::args_os().skip(1).collect::<Vec<_>>(),
    ) {
        // The refusal stands even when stderr cannot take the line.
        let _ = writeln!(io::stderr(), "{line}");
        std::process::exit(cedegrid::system_mode::ROOT_REFUSAL_EXIT);
    }
    #[cfg(windows)]
    ensure!(
        !matches!(
            std::env::args_os()
                .nth(1)
                .and_then(|v| v.into_string().ok())
                .as_deref(),
            Some("__worker-gate" | "__assignment-supervisor")
        ),
        "ERR_CEDEGRID_UNSUPPORTED_PLATFORM: Windows supports client commands only"
    );
    // Preparation code starts before any runtime/worker threads or child reaper.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__worker-gate")) {
        return cedegrid::supervision::worker_gate();
    }
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new("__assignment-supervisor"))
    {
        let spec = std::env::args_os()
            .nth(2)
            .context("missing supervisor spec")?;
        return cedegrid::agent::assignment_supervisor(Path::new(&spec));
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(cedegrid::broker::BROKER_SUBCOMMAND))
    {
        return cedegrid::broker::server::run();
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(cedegrid::broker::AGENT_SUBCOMMAND))
    {
        return cedegrid::system_mode::run_system_agent();
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            cedegrid::broker::IDLE_EXECUTOR_SUBCOMMAND,
        ))
    {
        return cedegrid::system_mode::hold_unit(cedegrid::broker::units::UnitKind::Idle);
    }
    let mut cli = match <Cli as clap::CommandFactory>::command()
        .try_get_matches()
        .and_then(|matches| {
            let mut cli = <Cli as clap::FromArgMatches>::from_arg_matches(&matches)?;
            cli.config_given =
                matches.value_source("config") == Some(clap::parser::ValueSource::CommandLine);
            Ok(cli)
        }) {
        Ok(cli) => cli,
        Err(error) => exit_parse_error(error),
    };
    // Read-only checks with no configuration named or here look at what `run` uses: this
    // account's local agent settings, or their defaults (003 T623). A `cedegrid.toml` that holds
    // only per-job entries is a script's settings, not a configuration (003 FR-021).
    if !cli.config_given
        && (!cli.config.exists() || per_job_only(&cli.config))
        && matches!(
            &cli.command,
            Command::Doctor { .. } | Command::Observe { .. } | Command::Executions
        )
    {
        cli.config = cedegrid::run::config_path()?;
        cli.config_given = true;
        LOCAL_SETTINGS.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(windows)]
    ensure!(
        matches!(
            &cli.command,
            Command::Rpc { .. }
                | Command::Submit { .. }
                | Command::Status { .. }
                | Command::Pool { .. }
                | Command::Cancel { .. }
                | Command::Resume { .. }
                | Command::Drain { .. }
                | Command::ConfigExample { .. }
                | Command::Config { .. }
                | Command::Validate
                | Command::Doctor { .. }
                | Command::Observe { no_state: true, .. }
                | Command::Replay { .. }
                | Command::Setup(..)
        ),
        "ERR_CEDEGRID_UNSUPPORTED_PLATFORM: Windows supports client commands only"
    );
    // `run` reads no configuration here: the local agent it reaches or starts does (003 US1).
    #[cfg(unix)]
    match &cli.command {
        Command::Run(_) => {
            if let Command::Run(args) = cli.command {
                std::process::exit(cedegrid::run::main(*args)?);
            }
            unreachable!()
        }
        Command::Ps { json } => std::process::exit(cedegrid::run::ps(*json)?),
        Command::Logs { run, follow, json } => {
            std::process::exit(cedegrid::run::logs(run, *follow, *json)?)
        }
        Command::Stop { run, force, json } => {
            std::process::exit(cedegrid::run::stop(run, *force, *json)?)
        }
        // `top` only reads what this user's agent reports.
        Command::Top(args) => std::process::exit(cedegrid::top::main(args)),
        _ => {}
    }
    match &cli.command {
        Command::Setup(args) => std::process::exit(cedegrid::setup::main(&cli.config, args)),
        Command::System(command) => {
            let (request, require_system) = match command {
                SystemCommand::Start {
                    mode,
                    require_system,
                } => (
                    cedegrid::broker::request::Request::Start {
                        mode: mode
                            .as_deref()
                            .and_then(cedegrid::broker::ModeName::from_name),
                    },
                    *require_system,
                ),
                SystemCommand::Stop { require_system } => {
                    (cedegrid::broker::request::Request::Stop, *require_system)
                }
                SystemCommand::Status { require_system } => {
                    (cedegrid::broker::request::Request::Status, *require_system)
                }
            };
            return emit(&cedegrid::system_mode::run(&request, require_system)?);
        }
        Command::StorageQualify { directory, profile } => {
            let profile = serde_json::from_value(serde_json::Value::String(profile.clone()))?;
            let report = cedegrid::storage_qualification::run(
                directory,
                profile,
                &std::env::current_exe()?,
            )?;
            emit(&report)?;
            ensure!(
                report.process_crash_compatibility_passed,
                "bounded storage qualification failed; inspect the emitted report"
            );
            return Ok(());
        }
        Command::StorageQualificationChild {
            directory,
            profile,
            stage,
            token,
        } => {
            let profile = serde_json::from_value(serde_json::Value::String(profile.clone()))?;
            return cedegrid::storage_qualification::child_main(directory, profile, stage, token);
        }
        _ => {}
    }
    if let Command::Supervise { job } = &cli.command {
        return run_supervisor(&read_config(&cli.config)?, job);
    }
    // A local agent at the Full level enters its delegated scope before any thread starts; this
    // may replace the process with the same command in the scope (003 T037, research R2).
    if matches!(&cli.command, Command::Agent { local: true, .. }) {
        cedegrid::agent::full::enter();
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> Result<()> {
    if let Command::ConfigExample { kind } = &cli.command {
        print!("{}", cedegrid::config::example(*kind)?);
        return Ok(());
    }
    match &cli.command {
        Command::Config {
            command:
                ConfigCommand::Migrate {
                    kind,
                    input,
                    output,
                    legacy_client_semantics,
                    legacy_cwd,
                },
        } => {
            return emit(&cedegrid::config_migration::migrate(
                &cedegrid::config_migration::MigrationOptions {
                    kind: *kind,
                    input: input.clone(),
                    output: output.clone(),
                    legacy_client_semantics: *legacy_client_semantics,
                    legacy_cwd: legacy_cwd.clone(),
                },
            )?);
        }
        Command::State {
            command:
                StateCommand::Upgrade {
                    backup,
                    confirm_legacy_stopped,
                },
        } => {
            let config = read_config(&cli.config)?;
            let backup = if backup.is_absolute() {
                backup.clone()
            } else {
                std::env::current_dir()?.join(backup)
            };
            return emit(&cedegrid::upgrade::upgrade(
                &config.state_dir,
                &backup,
                config.storage_profile,
                *confirm_legacy_stopped,
            )?);
        }
        Command::Backup {
            state_dir,
            destination,
            max_bytes,
            max_files,
            timeout_seconds,
        } => {
            return emit(&cedegrid::backup::create(
                state_dir,
                destination,
                cedegrid::backup::Limits {
                    max_bytes: *max_bytes,
                    max_files: *max_files,
                    timeout: Duration::from_secs(*timeout_seconds),
                },
            )?);
        }
        Command::Restore {
            snapshot,
            destination,
            confirm_source_stopped,
            max_bytes,
            max_files,
            timeout_seconds,
        } => {
            return emit(&cedegrid::backup::restore(
                snapshot,
                destination,
                cedegrid::backup::Limits {
                    max_bytes: *max_bytes,
                    max_files: *max_files,
                    timeout: Duration::from_secs(*timeout_seconds),
                },
                *confirm_source_stopped,
            )?);
        }
        Command::Coordinator { deployment } => {
            let settings = cedegrid::config::load_runtime(
                deployment,
                cedegrid::config::RuntimeConfigKind::Coordinator,
            )?;
            return cedegrid::coordinator::serve(settings).await;
        }
        Command::Rpc {
            deployment,
            request,
        } => {
            let request = read_json_data(request)?;
            return remote(deployment, request).await;
        }
        Command::Submit { deployment, job } => {
            return remote(
                deployment,
                cedegrid::protocol::Request::Submit {
                    job: read_json_data(job)?,
                },
            )
            .await;
        }
        Command::Status {
            deployment,
            job_id,
            all,
            collection,
            node_id,
            pool_id,
            limit,
            cursor,
        } => {
            let settings: cedegrid::config::RuntimeClientConfig = cedegrid::config::load_runtime(
                deployment,
                cedegrid::config::RuntimeConfigKind::Client,
            )?;
            let client = cedegrid::protocol::RpcClient::with_settings(
                &settings.endpoint,
                &settings.tls,
                settings.timeout_seconds,
                settings.max_transfer_bytes_per_second,
            )?;
            let mut query = cedegrid::pagination::PageQuery {
                collection: collection.clone().unwrap_or(if job_id.is_some() {
                    cedegrid::pagination::Collection::Tasks
                } else {
                    cedegrid::pagination::Collection::Jobs
                }),
                job_id: job_id.clone(),
                node_id: node_id.clone(),
                pool_id: pool_id.clone(),
                limit: *limit,
                cursor: cursor.clone(),
            };
            loop {
                let response = client
                    .request(&cedegrid::protocol::Request::StatusPage {
                        query: query.clone(),
                    })
                    .await?;
                emit(&response)?;
                let cedegrid::protocol::Response::StatusPage { page } = response else {
                    anyhow::bail!("unexpected status page response")
                };
                if !all || page.next_cursor.is_none() {
                    break;
                }
                query.cursor = page.next_cursor;
            }
            return Ok(());
        }
        Command::Pool { deployment, spec } => {
            return remote(
                deployment,
                cedegrid::protocol::Request::PutPool {
                    pool: read_json_data(spec)?,
                },
            )
            .await;
        }
        Command::Cancel { deployment, job_id } => {
            return remote(
                deployment,
                cedegrid::protocol::Request::Cancel {
                    job_id: job_id.clone(),
                },
            )
            .await;
        }
        Command::Resume {
            deployment,
            task_id,
            side_effects_reconciled,
        } => {
            return remote(
                deployment,
                cedegrid::protocol::Request::Retry {
                    task_id: task_id.clone(),
                    confirm_side_effects_reconciled: *side_effects_reconciled,
                },
            )
            .await;
        }
        Command::Drain {
            deployment,
            node_id,
            resume,
        } => {
            return remote(
                deployment,
                cedegrid::protocol::Request::DrainNode {
                    node_id: node_id.clone(),
                    drain: !resume,
                },
            )
            .await;
        }
        _ => {}
    }
    // Inside a System mode unit, the agent's jobs go to the unit's jobs cgroup (005 T022), which
    // the file need not name.
    #[cfg(target_os = "linux")]
    let unit_jobs = match &cli.command {
        Command::Agent { .. } => cedegrid::system_mode::unit_jobs_root()?,
        _ => None,
    };
    #[cfg(not(target_os = "linux"))]
    let unit_jobs: Option<PathBuf> = None;
    #[allow(unused_mut)]
    let local_agent = matches!(&cli.command, Command::Agent { local: true, .. });
    let (mut config, config_warnings) = match &unit_jobs {
        // A System mode unit's local agent takes the local defaults, then the unit's (003 Q1).
        Some(_) if local_agent && !cli.config.exists() => {
            (cedegrid::agent::local::default_config()?, Vec::new())
        }
        Some(jobs) => cedegrid::config::load_for_run_with(&cli.config, |table| {
            cedegrid::system_mode::unit_table(table, jobs)?;
            if local_agent {
                cedegrid::agent::local::local_table(table)?;
            }
            Ok(())
        })?,
        // A local agent with no configuration file runs with every default (003 US1); a file
        // it has goes over those defaults.
        None if matches!(&cli.command, Command::Agent { local: true, .. })
            || LOCAL_SETTINGS.load(std::sync::atomic::Ordering::Relaxed) =>
        {
            if cli.config.exists() {
                cedegrid::config::load_for_run_with(
                    &cli.config,
                    cedegrid::agent::local::local_table,
                )?
            } else {
                (cedegrid::agent::local::default_config()?, Vec::new())
            }
        }
        None => read_config_reporting(&cli.config)?,
    };
    if let Some(jobs) = unit_jobs {
        for warning in cedegrid::system_mode::apply_unit(&mut config, jobs) {
            eprintln!("cedegrid: warning: {warning}");
        }
        cedegrid::system_mode::set_in_unit();
    }
    // Every agent chooses once the level its launches get (003 T038).
    if matches!(&cli.command, Command::Agent { .. }) {
        cedegrid::agent::full::select(&mut config);
    }
    // Load-time warnings go to stderr, where they never mix with JSON output.
    for warning in &config_warnings {
        eprintln!("cedegrid: warning: {warning}");
    }
    match cli.command {
        Command::Backup { .. }
        | Command::Restore { .. }
        | Command::Coordinator { .. }
        | Command::Rpc { .. }
        | Command::Submit { .. }
        | Command::Status { .. }
        | Command::Pool { .. }
        | Command::Cancel { .. }
        | Command::Drain { .. }
        | Command::Resume { .. }
        | Command::Run(..)
        | Command::Ps { .. }
        | Command::Logs { .. }
        | Command::Stop { .. }
        | Command::Top(..) => unreachable!(),
        #[cfg(unix)]
        Command::Agent {
            local: true,
            listen_fd,
            ..
        } => {
            // A local agent exists to run the user's own runs (003).
            config.execution.enabled = true;
            cedegrid::agent::local::run_local(
                &config,
                Some(&cli.config),
                &std::env::current_exe()?,
                listen_fd,
            )
            .await
        }
        Command::Agent { deployment, .. } => {
            let deployment = deployment.context("--deployment is required without --local")?;
            let settings = cedegrid::config::load_runtime(
                &deployment,
                cedegrid::config::RuntimeConfigKind::Agent,
            )?;
            cedegrid::agent::run(
                &config,
                Some(&cli.config),
                &settings,
                &std::env::current_exe()?,
                None,
            )
            .await
        }
        Command::Reconcile => emit(&cedegrid::agent::reconcile(&config)?),
        Command::Supervise { .. }
        | Command::StorageQualify { .. }
        | Command::StorageQualificationChild { .. }
        | Command::Setup(..)
        | Command::System(..) => unreachable!(),
        Command::Executions => {
            let store =
                StateStore::open_read_only_with_profile(&config.state_dir, config.storage_profile)?;
            emit(&store.executions()?)
        }
        Command::ConfigExample { .. } | Command::Config { .. } | Command::State { .. } => {
            unreachable!()
        }
        Command::Validate => {
            emit(&json!({"valid": true, "config": config, "derived": config.derived_settings()}))
        }
        Command::Doctor {
            role,
            text,
            verbose,
        } => {
            let storage = state::preflight(&config.state_dir)?;
            let role_admitted = storage.admitted_by(config.storage_profile)
                && (role != DoctorRole::Coordinator
                    || config.storage_profile != state::StorageProfile::BurstReplayDeleteExtra);
            let mut collector = Collector::for_config(&config)?;
            // CPU use is a difference of two reads, so the first sample only primes it.
            sample_with_intent(&mut collector, &config)?;
            tokio::time::sleep_until(collector.next_cpu_sample_at().into()).await;
            let snapshot = sample_with_intent(&mut collector, &config)?;
            // One read-only evaluation shows each resource's state; no state is opened.
            let decision =
                PolicyEngine::new().evaluate(&config, &snapshot, &PolicyInput::default(), 0)?;
            // Priority over plain users: chosen, permitted, in force (006 FR-029).
            let priority = cedegrid::system_mode::plain_priority_status_now(
                config.contention.priority_over_plain,
                snapshot.principals.as_deref().unwrap_or_default(),
            );
            // System mode's level and why, its effective policy and limits (005 FR-010, FR-014).
            let system_mode = cedegrid::system_mode::system_mode_status_now();
            // The checklist (003 FR-071): the control level joins it with its detection (T011).
            let checks = cedegrid::explain::doctor_checks(
                &config,
                &snapshot,
                &cedegrid::explain::CheckInputs {
                    #[cfg(unix)]
                    // SAFETY: geteuid has no preconditions and cannot fail.
                    euid: Some(unsafe { libc::geteuid() }),
                    #[cfg(not(unix))]
                    euid: None,
                    storage_admitted: role_admitted,
                    storage_filesystem: storage.filesystem.clone(),
                    level: {
                        let detected = cedegrid::control_level::detect_now();
                        Some((detected.level.name().to_owned(), detected.reason))
                    },
                    proc_hidden: cedegrid::telemetry::proc_hides_other_users(),
                },
            );
            if text {
                // Unprotected is shown where the configuration names Aggressive or the
                // allowance is on; on a System mode host the administrator key applies too.
                let allowance = cedegrid::state::read_allowance(&config.state_dir);
                let (runs, unreadable) =
                    match cedegrid::state::read_unprotected_runs(&config.state_dir) {
                        Ok(runs) => (runs, None),
                        Err(error) => (
                            Vec::new(),
                            Some(format!("the state database cannot be read: {error:#}")),
                        ),
                    };
                let unprotected = if config.contention.names_aggressive()
                    || matches!(allowance, cedegrid::state::Allowance::On { .. })
                    || !runs.is_empty()
                    || unreadable.is_some()
                {
                    let policy = std::path::Path::new(cedegrid::broker::admin_policy::POLICY_DIR)
                        .join(cedegrid::broker::admin_policy::POLICY_FILE)
                        .exists()
                        .then(|| {
                            cedegrid::system_mode::unprotected_policy_gap(
                                cedegrid::broker::admin_policy::load(),
                            )
                        })
                        .flatten()
                        .map(|(_, gap)| gap);
                    // The raise this host offers unprotected runs (006 FR-016, FR-019).
                    format!(
                        "{}  raise on this host: {}\n",
                        cedegrid::explain::unprotected_text(
                            &cedegrid::system_mode::host_gaps(allowance, policy),
                            &runs,
                            unreadable.as_deref(),
                        ),
                        cedegrid::actuation::Raise::current().describe()
                    )
                } else {
                    String::new()
                };
                // Shown where chosen or where System mode could apply it.
                let priority = if priority.chosen
                    || std::path::Path::new(cedegrid::broker::admin_policy::POLICY_DIR)
                        .join(cedegrid::broker::admin_policy::POLICY_FILE)
                        .exists()
                {
                    cedegrid::system_mode::plain_priority_text(&priority)
                } else {
                    String::new()
                };
                let doctor = if verbose {
                    cedegrid::explain::doctor_text(&config, &snapshot, &decision, &config_warnings)
                } else {
                    cedegrid::explain::doctor_plain_text(
                        &config,
                        &snapshot,
                        &decision,
                        &config_warnings,
                    )
                };
                let developer = if verbose {
                    format!(
                        "{}{}",
                        cedegrid::explain::derived_text(&config),
                        cedegrid::explain::descendants_text(
                            cedegrid::supervision::descendant_lists()
                        )
                    )
                } else {
                    String::new()
                };
                // The checklist follows the title line.
                let (title, rest) = doctor.split_once('\n').unwrap_or((doctor.as_str(), ""));
                let text = format!(
                    "{title}\n{}{rest}{unprotected}{priority}{}{developer}",
                    cedegrid::explain::checks_text(&checks, cedegrid::explain::plain_marks()),
                    cedegrid::system_mode::system_mode_text(&system_mode),
                );
                // The caution and Aggressive labels in color on a terminal (004 FR-007).
                let style = cedegrid::setup::Style::detect();
                print!(
                    "{}",
                    text.replace("[caution]", &style.caution("[caution]"))
                        .replace("[Aggressive]", &style.refusal("[Aggressive]"))
                        .replace("UNPROTECTED", &style.refusal("UNPROTECTED"))
                );
            } else {
                emit(&json!({
                "schema_version": cedegrid::model::SCHEMA_VERSION,
                "mode": "observe_only",
                "os": std::env::consts::OS,
                "architecture": std::env::consts::ARCH,
                "sqlite_version": rusqlite::version(),
                "sqlite_wal_fix_present": state::runtime_sqlite_supported(),
                "storage": storage,
                "strict_durability_supported": storage.supported,
                "selected_profile_admitted": storage.admitted_by(config.storage_profile),
                "configured_storage_profile": config.storage_profile,
                "requested_role": role,
                "role_admitted": role_admitted,
                "requested_journal_mode": config.storage_profile.journal_mode(),
                "requested_synchronous": config.storage_profile.synchronous(),
                "snapshot": snapshot,
                "execution_available": cfg!(any(target_os="linux",target_os="macos")),
                "execution_configured": config.execution.enabled,
                "kernel_controls_applied": false,
                "config_warnings": config_warnings,
                "legacy_gpu": config.legacy_gpu(),
                "floors": config.floors(&snapshot),
                "caution_options": config.caution_details(&snapshot),
                "checks": checks,
                "max_mode": decision.max_mode,
                "resources": decision.resources,
                "actions": decision.actions,
                "exceptions": decision.exceptions,
                "reason_codes": decision.reason_codes,
                "available_steps": cedegrid::explain::available_steps(&config),
                "priority_over_plain": priority,
                "system_mode": system_mode,
                "descendant_lists": cedegrid::supervision::descendant_lists(),
                "derived": config.derived_settings()
                }))?;
            }
            ensure!(
                role_admitted,
                "storage or requested-role preflight failed: {}",
                storage.detail
            );
            ensure!(
                state::runtime_sqlite_supported(),
                "linked SQLite must contain the WAL-reset fix (>=3.51.3)"
            );
            Ok(())
        }
        Command::Observe { samples, no_state } => {
            let store = if no_state {
                None
            } else {
                Some(StateStore::open_with_profile(
                    &config.state_dir,
                    config.storage_profile,
                )?)
            };
            let mut collector = Collector::for_config(&config)?;
            let mut engine = PolicyEngine::new();
            let start = Instant::now();
            let mut count = 0u64;
            // Whether this account runs in System mode, read once (005 FR-014).
            let system_mode = cedegrid::system_mode::system_mode_status_now();
            let system_mode = json!({"level": system_mode.level, "why": system_mode.why});
            let shutdown = shutdown_signal();
            tokio::pin!(shutdown);
            loop {
                let snapshot = sample_with_intent(&mut collector, &config)?;
                // Reservations are retained without adopting or signaling persisted PIDs.
                let input = PolicyInput {
                    allocations: store
                        .as_ref()
                        .map(StateStore::execution_allocations)
                        .transpose()?
                        .unwrap_or_default(),
                    explicit_drain: false,
                    facts: Default::default(),
                    ..PolicyInput::default()
                };
                let decision = engine.evaluate(
                    &config,
                    &snapshot,
                    &input,
                    start.elapsed().as_millis().try_into()?,
                )?;
                let id = store
                    .as_ref()
                    .map(|s| s.append_observation(&snapshot, &decision))
                    .transpose()?;
                let mut observation = cedegrid::explain::observation(&snapshot, &decision, id);
                observation["system_mode"] = system_mode.clone();
                // Runs started under an unprotected grant, until they end (004 FR-016).
                observation["unprotected"] = serde_json::to_value(
                    store
                        .as_ref()
                        .map(StateStore::unprotected_runs)
                        .transpose()?
                        .unwrap_or_default(),
                )?;
                observation["priority_over_plain"] =
                    serde_json::to_value(cedegrid::system_mode::plain_priority_status_now(
                        config.contention.priority_over_plain,
                        snapshot.principals.as_deref().unwrap_or_default(),
                    ))?;
                emit(&observation)?;
                count = count.saturating_add(1);
                if samples != 0 && count >= samples {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(config.monitor.interval_ms)) => {},
                    signal = &mut shutdown => { signal?; break; }
                }
            }
            Ok(())
        }
        Command::Replay { input } => {
            let frames: Vec<ReplayFrame> = serde_json::from_slice(
                &std::fs::read(&input)
                    .with_context(|| format!("cannot read replay {}", input.display()))?,
            )?;
            let mut engine = PolicyEngine::new();
            let mut previous = None;
            for frame in frames {
                ensure!(
                    previous.is_none_or(|p| frame.elapsed_ms >= p),
                    "replay elapsed_ms must be monotonic"
                );
                previous = Some(frame.elapsed_ms);
                let decision =
                    engine.evaluate(&config, &frame.snapshot, &frame.input, frame.elapsed_ms)?;
                emit(&json!({"elapsed_ms": frame.elapsed_ms, "decision": decision}))?;
            }
            Ok(())
        }
        Command::History { limit } => {
            ensure!(
                (1..=10_000).contains(&limit),
                "history limit must be between 1 and 10000"
            );
            ensure!(
                config.state_dir.join(state::DATABASE_FILENAME).is_file(),
                "no existing observation database"
            );
            let store =
                StateStore::open_read_only_with_profile(&config.state_dir, config.storage_profile)?;
            emit(&store.observations(limit)?)
        }
    }
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("Ctrl-C listener failed"),
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .context("Ctrl-C listener failed")
    }
}

fn run_supervisor(config: &Config, job: &Path) -> Result<()> {
    // The workload leads a session of its own, so a terminal's Ctrl-C reaches only this
    // supervisor, which drains the run as an agent's supervisor does (FR-078).
    supervision::install_stop_handlers()?;
    ensure!(
        !config.storage_profile.is_replayable(),
        "replayable storage requires an authenticated coordinator agent session"
    );
    cedegrid::backup::ensure_runnable_state(&config.state_dir)?;
    use cedegrid::{
        cgroup::CgroupBackend,
        execution_model::*,
        rootless::RootlessBackend,
        supervision::{self, SupervisorOptions},
    };
    ensure!(
        config.execution.enabled,
        "execution is disabled; explicitly set execution.enabled in configuration"
    );
    let request: LaunchRequest = serde_json::from_slice(&std::fs::read(job)?)?;
    ensure!(
        request.resources.gpu_memory_mib.is_empty(),
        "local supervise supports CPU-only commands; GPU workloads require the continuously observing agent service"
    );
    ensure!(
        config.node_mode == cedegrid::config::NodeMode::Guaranteed
            || request.class == AllocationClass::Opportunistic,
        "opportunistic nodes cannot host a guaranteed allocation"
    );
    let mut backend: Box<dyn LaunchBackend> = if config.cgroup.enabled {
        match CgroupBackend::new(config.cgroup.clone()) {
            Ok(backend) => Box::new(backend),
            Err(error) if request.allow_fallback => {
                ensure!(
                    request
                        .required_controls
                        .iter()
                        .all(|c| !c.starts_with("cgroup.")
                            && !["cpu.weight", "cpu.max", "memory.high", "memory.max"]
                                .contains(&c.as_str())),
                    "required cgroup control unavailable: {error:#}"
                );
                let mut baseline = RootlessBackend::new(config.effective_nice());
                baseline.fallback_evidence.push(ControlEvidence {
                    control: "cgroup_backend".into(),
                    available: None,
                    permitted: None,
                    configured: true,
                    applied: false,
                    fallback: true,
                    scope: config
                        .cgroup
                        .delegated_root
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                    requested: Some("cgroup_v2".into()),
                    effective: Some("rootless".into()),
                    detail: format!("Explicitly permitted pre-preparation fallback: {error:#}"),
                });
                Box::new(baseline)
            }
            Err(error) => return Err(error),
        }
    } else {
        Box::new(RootlessBackend::new(config.effective_nice()))
    };
    let store = StateStore::open_with_profile(&config.state_dir, config.storage_profile)?;
    let _execution_lock = cedegrid::backup::execution_lock(&config.state_dir)?;
    let mut collector = Collector::for_config(config)?;
    let mut engine = PolicyEngine::new();
    let start = Instant::now();
    let capacity = loop {
        let mut snapshot = sample_with_intent(&mut collector, config)?;
        cedegrid::agent::restrict_gpu_scope(&mut snapshot, &request.resources);
        let input = PolicyInput {
            allocations: store.execution_allocations()?,
            explicit_drain: false,
            facts: Default::default(),
            ..PolicyInput::default()
        };
        let decision = engine.evaluate(
            config,
            &snapshot,
            &input,
            start.elapsed().as_millis().try_into()?,
        )?;
        if decision.expansion_allowed {
            break decision.managed_budget;
        }
        ensure!(
            start.elapsed() < Duration::from_millis(config.execution.admission_timeout_ms),
            "admission remains blocked: {}",
            decision.reasons.join("; ")
        );
        std::thread::sleep(Duration::from_millis(config.monitor.interval_ms));
    };
    let options = SupervisorOptions {
        nice: config.launch_nice(&request),
        drain_timeout_ms: config.lifecycle.drain_timeout_ms,
        term_grace_ms: config.lifecycle.term_grace_ms,
        lease_ms: config.lifecycle.allocation_lease_ms,
        prepare_timeout_ms: config.execution.prepare_timeout_ms,
        release_confirm_timeout_ms: config.execution.release_confirm_timeout_ms,
        duty_period_ms: config.monitor.interval_ms,
        hint_deadline_ms: config.contention.hint_deadline_ms(),
        prefer_own_oom_victim: config.ram.prefer_own_oom_victim,
        ram_noise_tolerance_mib: config.ram_cap_check().0,
        ram_calm_window_ms: config.ram_cap_check().1,
        nofile_soft: None,
        cpu_placement: None,
        sched_idle: false,
        tty: false,
        logs: config.logs,
    };
    let outcome = match supervision::supervise(
        &request,
        &capacity,
        &options,
        &store,
        backend.as_mut(),
        &std::env::current_exe()?,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            // Only confirmed release permits retry. Uncertain allocations keep their
            // reservation and cannot be displaced by a replacement attempt.
            if let Some(record) = store.executions()?.into_iter().find(|e| {
                e.assignment_id == request.assignment_id && e.phase == ExecutionPhase::Released
            }) {
                store.mark_uncertain(&record.task_id, record.generation)?;
            }
            return Err(error);
        }
    };
    if outcome.exit_code == Some(0) {
        // This is a durable command-exit receipt, not artifact publication.
        store.accept_result(
            &outcome.record.task_id,
            outcome.record.generation,
            &format!(
                "local-exit:0:{}:{}",
                outcome.record.assignment_id, outcome.record.generation
            ),
        )?;
    } else {
        store.mark_uncertain(&outcome.record.task_id, outcome.record.generation)?;
    }
    emit(&outcome)?;
    ensure!(
        outcome.exit_code == Some(0),
        "workload did not exit successfully"
    );
    Ok(())
}

/// Intent is separate from read-only capability evidence and actual launch readbacks.
fn sample_with_intent(collector: &mut Collector, config: &Config) -> Result<Snapshot> {
    let mut snapshot = collector.sample()?;
    if let Some(kernel) = &mut snapshot.kernel {
        for evidence in &mut kernel.controls {
            let requested = match evidence.control.as_str() {
                "cpu.weight" => config.cgroup.cpu_weight.map(|v| v.to_string()),
                "cpu.max" => config
                    .cgroup
                    .cpu_max
                    .as_ref()
                    .map(|v| format!("{} {}", v.quota_us, v.period_us)),
                "memory.high" => config.cgroup.memory_high_mib.map(|v| format!("{v} MiB")),
                "memory.max" => config.cgroup.memory_max_mib.map(|v| format!("{v} MiB")),
                "cgroup.procs" => Some("verified workload membership".into()),
                "cgroup.kill" if config.cgroup.allow_kill => Some("explicit cleanup policy".into()),
                _ => None,
            };
            if config.cgroup.enabled && requested.is_some() {
                evidence.configured = true;
                evidence.requested = requested;
                evidence.applied = false;
            }
        }
    }
    Ok(snapshot)
}

fn read_json_data<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    cedegrid::numeric::from_slice(
        &std::fs::read(path)
            .with_context(|| format!("cannot read JSON data {}", path.display()))?,
    )
    .with_context(|| format!("invalid JSON data {}", path.display()))
}
async fn remote(deployment: &Path, request: cedegrid::protocol::Request) -> Result<()> {
    let client: cedegrid::config::RuntimeClientConfig =
        cedegrid::config::load_runtime(deployment, cedegrid::config::RuntimeConfigKind::Client)?;
    emit(
        &cedegrid::protocol::RpcClient::with_settings(
            &client.endpoint,
            &client.tls,
            client.timeout_seconds,
            client.max_transfer_bytes_per_second,
        )?
        .request(&request)
        .await?,
    )
}

/// A command line clap refuses. For `run`, a refused flag exits 3 as its contract says, with
/// the error object under `--json` (003 contracts/cli.md); everything else exits as clap does.
fn exit_parse_error(error: clap::Error) -> ! {
    use clap::error::ErrorKind;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let before_command: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .take_while(|arg| *arg != "--")
        .collect();
    let subcommand = before_command.iter().find(|arg| !arg.starts_with('-'));
    let informational = matches!(
        error.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    if informational || subcommand != Some(&"run") {
        error.exit();
    }
    let detail = error
        .to_string()
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches("error: ")
        .to_owned();
    if before_command.contains(&"--json") {
        eprintln!(
            "{}",
            serde_json::json!({"error": {"code": "ERR_CEDEGRID_RUN_REFUSED", "message": detail}})
        );
    } else {
        eprintln!("cedegrid: {detail}");
    }
    std::process::exit(3);
}
