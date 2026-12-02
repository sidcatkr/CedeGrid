//! The Full level for a local agent (003 T037, research R2). Where the user's service manager
//! delegates the cpu and memory controllers, the agent runs itself in a transient scope of that
//! manager (`systemd-run --user --scope -p Delegate=yes`), moves into the scope's `agent` cgroup
//! and hands the scope's `jobs` cgroup to the cgroup backend as its delegated root, as System
//! mode does with its unit. Supervisors and gates start from the agent as before, so the launch
//! barrier and every ownership check stay as they are.

use crate::cgroup::CgroupConfig;
use crate::config::Config;
use crate::control_level::ControlLevel;
use anyhow::{Context, Result, ensure};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Names the scope a local agent ran itself in; read once at start and removed.
pub const SCOPE_VARIABLE: &str = "CEDEGRID_AGENT_SCOPE";

/// The scope's cgroup the runs' leaves go under.
pub const JOBS_DIR: &str = "jobs";

/// The scope's cgroup the agent and its supervisors move to.
pub const AGENT_DIR: &str = "agent";

/// What entering the scope gave this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The scope's jobs cgroup, laid out for the backend.
    Jobs(PathBuf),
    /// No scope, and why.
    Tracked(String),
}

static ENTRY: std::sync::OnceLock<Entry> = std::sync::OnceLock::new();

/// A scope's unit name: `cedegrid-<kind>-<nonce>.scope`.
pub fn unit_name(kind: &str, nonce: &str) -> String {
    format!("cedegrid-{kind}-{nonce}.scope")
}

/// Whether `unit` is an agent scope's name as `unit_name` makes it, with 16 lowercase hex digits.
pub fn agent_unit(unit: &str) -> bool {
    unit.strip_prefix("cedegrid-agent-")
        .and_then(|rest| rest.strip_suffix(".scope"))
        .is_some_and(|nonce| {
            nonce.len() == 16
                && nonce
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// The command that runs `exe` with `args` in place in a new scope `unit` of the user's service
/// manager, delegated to the user. The scope holds only the process that runs it.
pub fn scope_command(unit: &str, exe: &Path, args: &[OsString]) -> Vec<OsString> {
    let mut argv: Vec<OsString> = [
        "systemd-run",
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--property=Delegate=yes",
    ]
    .map(OsString::from)
    .into();
    argv.push(format!("--unit={unit}").into());
    argv.push("--".into());
    argv.push(exe.into());
    argv.extend(args.iter().cloned());
    argv
}

/// The scope's directory when this process's cgroup is exactly the agent scope `unit` in the
/// user's service manager and that directory belongs to the user; anything else is refused.
pub fn scope_dir(
    self_cgroup: &str,
    uid: u32,
    unit: &str,
    mount: &Path,
    owner_of: impl Fn(&Path) -> Option<u32>,
) -> Result<PathBuf> {
    ensure!(agent_unit(unit), "{unit} is not an agent scope's name");
    let manager = format!("/user.slice/user-{uid}.slice/user@{uid}.service/");
    let inner = self_cgroup
        .strip_prefix(&manager)
        .with_context(|| format!("cgroup {self_cgroup} is not in this user's service manager"))?;
    let parts: Vec<&str> = inner.split('/').collect();
    ensure!(
        parts
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != "..")
            && parts.last() == Some(&unit),
        "cgroup {self_cgroup} is not the scope {unit}"
    );
    let dir = mount.join(self_cgroup.trim_start_matches('/'));
    ensure!(
        owner_of(&dir) == Some(uid),
        "{} is not delegated to user ID {uid}",
        dir.display()
    );
    Ok(dir)
}

/// The cgroup settings for runs in the scope's jobs cgroup: the backend on, that cgroup as its
/// delegated root and Full's controls authorized, as in a System mode unit. Any other setting
/// stays as configured, and a configured delegated root is replaced.
pub fn jobs_settings(cgroup: &CgroupConfig, jobs: &Path) -> CgroupConfig {
    let mut settings = cgroup.clone();
    settings.enabled = true;
    settings.delegated_root = Some(jobs.to_owned());
    for control in crate::system_mode::UNIT_CONTROLS {
        if !settings.authorized_controls.iter().any(|c| c == control) {
            settings.authorized_controls.push((*control).to_owned());
        }
    }
    settings
}

/// The level this agent's launches get, and the configuration it needs: System in a System mode
/// unit; Full on the scope's jobs cgroup where the backend opens there; else the configured
/// backend's level; else Tracked with the entry's reason. `opens` opens a backend read-only.
pub fn choose(
    entry: Option<&Entry>,
    config: &mut Config,
    in_unit: bool,
    opens: impl Fn(&CgroupConfig) -> Result<()>,
) -> (ControlLevel, String) {
    if in_unit {
        return (
            ControlLevel::System,
            "this agent runs in its System mode unit".to_owned(),
        );
    }
    if let Some(Entry::Jobs(jobs)) = entry {
        let settings = jobs_settings(&config.cgroup, jobs);
        return match settings.validate().and_then(|()| opens(&settings)) {
            Ok(()) => {
                config.cgroup = settings;
                config.kernel.delegated_root = Some(jobs.clone());
                (
                    ControlLevel::Full,
                    "the user's service manager delegates the cpu and memory controllers to this agent's scope"
                        .to_owned(),
                )
            }
            Err(error) => (
                ControlLevel::Tracked,
                format!("this agent's scope cannot hold its runs: {error:#}"),
            ),
        };
    }
    if config.cgroup.enabled {
        return match opens(&config.cgroup) {
            Ok(()) => (
                ControlLevel::Full,
                "the configured delegated cgroup subtree holds this agent's runs".to_owned(),
            ),
            Err(error) => (
                ControlLevel::Tracked,
                format!("the configured delegated cgroup subtree cannot be used: {error:#}"),
            ),
        };
    }
    match entry {
        Some(Entry::Tracked(reason)) => (ControlLevel::Tracked, reason.clone()),
        _ => (
            ControlLevel::Tracked,
            "no delegated cgroup subtree is configured for this agent".to_owned(),
        ),
    }
}

/// Enters the scope for `cedegrid agent --local`, before any thread starts. Where this host
/// gives Full, the process is replaced by `systemd-run`, which runs the same command again in
/// a new scope; that run then lays the scope out. Any failure leaves the agent Tracked.
pub fn enter() {
    let entry = enter_scope()
        .unwrap_or_else(|error| Entry::Tracked(format!("the agent's scope failed: {error:#}")));
    // Only the first entry counts; main enters once.
    let _ = ENTRY.set(entry);
}

/// Chooses and records the level this agent's launches get, once its configuration is loaded.
pub fn select(config: &mut Config) {
    let opens =
        |settings: &CgroupConfig| crate::cgroup::CgroupBackend::new(settings.clone()).map(drop);
    let (level, reason) = choose(ENTRY.get(), config, crate::system_mode::in_unit(), opens);
    crate::control_level::set_agent_level(level, reason);
}

#[cfg(target_os = "linux")]
fn enter_scope() -> Result<Entry> {
    use std::os::unix::process::CommandExt;
    if let Some(unit) = std::env::var_os(SCOPE_VARIABLE) {
        // SAFETY: main calls this before any thread starts, so nothing reads the environment
        // meanwhile; the runs never see the variable.
        unsafe { std::env::remove_var(SCOPE_VARIABLE) };
        let unit = unit
            .into_string()
            .ok()
            .filter(|unit| agent_unit(unit))
            .with_context(|| format!("{SCOPE_VARIABLE} names no agent scope"))?;
        return lay_out(&own_scope(&unit)?).map(Entry::Jobs);
    }
    let detected = crate::control_level::detect_now();
    if detected.level != ControlLevel::Full {
        return Ok(Entry::Tracked(detected.reason));
    }
    let exe = std::env::current_exe().context("this executable cannot be named")?;
    probe(&exe)?;
    let unit = unit_name("agent", &nonce());
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let argv = scope_command(&unit, &exe, &args);
    let error = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .env(SCOPE_VARIABLE, &unit)
        .exec();
    Err(anyhow::Error::new(error).context("systemd-run could not start"))
}

#[cfg(not(target_os = "linux"))]
fn enter_scope() -> Result<Entry> {
    Ok(Entry::Tracked(crate::control_level::detect_now().reason))
}

#[cfg(target_os = "linux")]
fn nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_owned()
}

/// Runs `exe --version` in a throwaway delegated scope, bounded to 2 s, so that a manager that
/// refuses such scopes leaves the agent Tracked instead of ending it after the replacement.
#[cfg(target_os = "linux")]
fn probe(exe: &Path) -> Result<()> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let argv = scope_command(&unit_name("check", &nonce()), exe, &["--version".into()]);
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .context("systemd-run could not run")?;
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait()? {
            Some(status) => {
                ensure!(
                    status.success(),
                    "systemd-run could not start a delegated scope ({status})"
                );
                return Ok(());
            }
            None if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            None => {
                // The child is ours; it is ended and reaped either way.
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("systemd-run did not start a delegated scope within 2 s");
            }
        }
    }
}

/// This process's own cgroup, as a v2 path.
#[cfg(target_os = "linux")]
fn own_cgroup() -> Result<String> {
    let text = std::fs::read_to_string("/proc/self/cgroup").context("cannot read own cgroup")?;
    crate::broker::process_handle::parse_cgroup_v2(&text).context("not in a cgroup v2 hierarchy")
}

#[cfg(target_os = "linux")]
fn own_scope(unit: &str) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    scope_dir(
        &own_cgroup()?,
        uid,
        unit,
        Path::new("/sys/fs/cgroup"),
        |path| std::fs::metadata(path).ok().map(|meta| meta.uid()),
    )
}

/// Lays the new scope out as System mode lays out its unit (`system_mode::prepare_unit`): this
/// process moves into `<scope>/agent`, the cpu and memory controllers (and pids where held) are
/// passed down, and `<scope>/jobs` is made for the runs' leaves. Every write is read back.
/// Returns the jobs cgroup.
#[cfg(target_os = "linux")]
fn lay_out(scope: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let read = |path: &Path| {
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
    };
    let held = read(&scope.join("cgroup.controllers"))?;
    let held: Vec<&str> = held.split_whitespace().collect();
    for controller in ["cpu", "memory"] {
        ensure!(
            held.contains(&controller),
            "the scope is not delegated the {controller} controller"
        );
    }
    let agent = scope.join(AGENT_DIR);
    let jobs = scope.join(JOBS_DIR);
    // A new scope has neither; one that exists was not made here.
    for dir in [&agent, &jobs] {
        std::fs::DirBuilder::new()
            .mode(0o755)
            .create(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
    }
    // "0" moves the writing process; no other process is named.
    std::fs::write(agent.join("cgroup.procs"), "0")
        .context("cannot move into the scope's agent cgroup")?;
    let own = own_cgroup()?;
    ensure!(
        Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/')) == agent,
        "this agent is in {own}, not in {}",
        agent.display()
    );
    let wanted: Vec<String> = ["cpu", "memory", "pids"]
        .into_iter()
        .filter(|name| held.contains(name))
        .map(|name| format!("+{name}"))
        .collect();
    for dir in [scope, jobs.as_path()] {
        let file = dir.join("cgroup.subtree_control");
        std::fs::write(&file, wanted.join(" "))
            .with_context(|| format!("cannot pass controllers down in {}", dir.display()))?;
        let enabled = read(&file)?;
        ensure!(
            ["cpu", "memory"]
                .iter()
                .all(|name| enabled.split_whitespace().any(|have| have == *name)),
            "{} does not pass the cpu and memory controllers down",
            dir.display()
        );
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIT: &str = "cedegrid-agent-0123456789abcdef.scope";

    /// Agent scope names carry 16 lowercase hex digits and nothing else.
    #[test]
    fn agent_scope_names_are_checked_exactly() {
        assert_eq!(unit_name("agent", "0123456789abcdef"), UNIT);
        assert!(agent_unit(UNIT));
        for refused in [
            "cedegrid-check-0123456789abcdef.scope",
            "cedegrid-agent-0123456789ABCDEF.scope",
            "cedegrid-agent-0123456789abcde.scope",
            "cedegrid-agent-0123456789abcdef.service",
            "cedegrid-agent-../0123456789ab.scope",
            "app.slice/cedegrid-agent-0123456789abcdef.scope",
        ] {
            assert!(!agent_unit(refused), "{refused}");
        }
    }

    /// The scope runs this same command in place, so the agent keeps its process.
    #[test]
    fn the_scope_command_runs_this_command_in_a_delegated_user_scope() {
        let argv = scope_command(
            UNIT,
            Path::new("/opt/cedegrid/bin/cedegrid"),
            &[
                "--config".into(),
                "/home/user/c.toml".into(),
                "agent".into(),
            ],
        );
        let argv: Vec<&str> = argv.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(
            argv,
            [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--property=Delegate=yes",
                "--unit=cedegrid-agent-0123456789abcdef.scope",
                "--",
                "/opt/cedegrid/bin/cedegrid",
                "--config",
                "/home/user/c.toml",
                "agent",
            ]
        );
    }

    /// Only this user's agent scope in this user's manager, owned by the user, is accepted.
    #[test]
    fn only_this_users_own_agent_scope_is_accepted() {
        let mount = Path::new("/sys/fs/cgroup");
        let own = format!("/user.slice/user-4141.slice/user@4141.service/app.slice/{UNIT}");
        let owner = |uid| move |_: &Path| Some(uid);
        assert_eq!(
            scope_dir(&own, 4141, UNIT, mount, owner(4141)).unwrap(),
            mount.join(own.trim_start_matches('/'))
        );
        for (cgroup, uid, unit, by) in [
            // Another account's manager.
            (own.clone(), 4242, UNIT, 4242),
            // A login session, outside the manager.
            (
                format!("/user.slice/user-4141.slice/session-2.scope/{UNIT}"),
                4141,
                UNIT,
                4141,
            ),
            // Inside the scope, not the scope itself.
            (format!("{own}/agent"), 4141, UNIT, 4141),
            // Another scope's name.
            (
                own.replace("0123456789abcdef", "fedcba9876543210"),
                4141,
                UNIT,
                4141,
            ),
            // Traversal and empty parts.
            (
                format!("/user.slice/user-4141.slice/user@4141.service/../{UNIT}"),
                4141,
                UNIT,
                4141,
            ),
            (
                format!("/user.slice/user-4141.slice/user@4141.service//{UNIT}"),
                4141,
                UNIT,
                4141,
            ),
            // Not an agent scope's name at all.
            (
                "/user.slice/user-4141.slice/user@4141.service/app.slice/x.scope".to_owned(),
                4141,
                "x.scope",
                4141,
            ),
            // Not delegated to this user.
            (own.clone(), 4141, UNIT, 0),
        ] {
            assert!(
                scope_dir(&cgroup, uid, unit, mount, owner(by)).is_err(),
                "{cgroup} {uid} {unit} {by}"
            );
        }
    }

    fn reason_is_one_sentence(reason: &str) {
        assert!(
            !reason.is_empty() && !reason.ends_with('.') && !reason.contains('\u{b7}'),
            "{reason}"
        );
    }

    /// In its scope, the agent's backend gets the scope's jobs cgroup and Full's controls, and
    /// keeps every other cgroup setting; a configured delegated root is replaced.
    #[test]
    fn the_backend_gets_the_scopes_jobs_cgroup() {
        let jobs = PathBuf::from(format!(
            "/sys/fs/cgroup/user.slice/user-4141.slice/user@4141.service/app.slice/{UNIT}/jobs"
        ));
        let mut config = Config::default();
        config.cgroup.cpu_weight = Some(20);
        config.cgroup.delegated_root = Some(PathBuf::from("/sys/fs/cgroup/elsewhere"));
        config.cgroup.authorized_controls = vec!["cpu.weight".to_owned()];
        let opened = std::cell::RefCell::new(None);
        let (level, reason) = choose(
            Some(&Entry::Jobs(jobs.clone())),
            &mut config,
            false,
            |settings| {
                *opened.borrow_mut() = settings.delegated_root.clone();
                Ok(())
            },
        );
        assert_eq!(level, ControlLevel::Full, "{reason}");
        reason_is_one_sentence(&reason);
        assert_eq!(opened.into_inner().as_ref(), Some(&jobs));
        assert!(config.cgroup.enabled);
        assert_eq!(config.cgroup.delegated_root.as_ref(), Some(&jobs));
        assert_eq!(config.kernel.delegated_root.as_ref(), Some(&jobs));
        assert_eq!(config.cgroup.cpu_weight, Some(20));
        for control in crate::system_mode::UNIT_CONTROLS {
            assert_eq!(
                config
                    .cgroup
                    .authorized_controls
                    .iter()
                    .filter(|c| c == control)
                    .count(),
                1,
                "{control}"
            );
        }
        config.cgroup.validate().unwrap();
    }

    /// A scope the backend cannot open, or settings that do not validate, leave the agent
    /// Tracked with the reason and its configuration as it was.
    #[test]
    fn a_scope_the_backend_cannot_use_leaves_the_agent_tracked_and_unchanged() {
        let jobs = Entry::Jobs(PathBuf::from("/sys/fs/cgroup/scope/jobs"));
        let mut config = Config::default();
        let before = serde_json::to_value(&config).unwrap();
        let (level, reason) = choose(Some(&jobs), &mut config, false, |_| {
            anyhow::bail!("delegated root contains processes")
        });
        assert_eq!(level, ControlLevel::Tracked);
        assert!(
            reason.contains("delegated root contains processes"),
            "{reason}"
        );
        reason_is_one_sentence(&reason);
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        // A hard RAM limit is not one of Full's controls, so the settings do not validate.
        config.cgroup.memory_max_mib = Some(512);
        let before = serde_json::to_value(&config).unwrap();
        let (level, _) = choose(Some(&jobs), &mut config, false, |_| Ok(()));
        assert_eq!(level, ControlLevel::Tracked);
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
    }

    /// System mode keeps its level, a configured backend gives Full only where it opens, and
    /// with neither the agent is Tracked with the entry's reason.
    #[test]
    fn every_agent_gets_the_level_of_the_backend_its_launches_use() {
        let mut config = Config::default();
        let scope = Entry::Jobs(PathBuf::from("/sys/fs/cgroup/scope/jobs"));
        let (level, _) = choose(Some(&scope), &mut config, true, |_| Ok(()));
        assert_eq!(level, ControlLevel::System);
        assert!(!config.cgroup.enabled);
        let tracked = Entry::Tracked("the user's service manager does not answer".to_owned());
        assert_eq!(
            choose(Some(&tracked), &mut config, false, |_| Ok(())),
            (
                ControlLevel::Tracked,
                "the user's service manager does not answer".to_owned()
            )
        );
        let (level, reason) = choose(None, &mut config, false, |_| Ok(()));
        assert_eq!(level, ControlLevel::Tracked);
        reason_is_one_sentence(&reason);
        config.cgroup.enabled = true;
        config.cgroup.delegated_root = Some(PathBuf::from("/sys/fs/cgroup/delegated"));
        let (level, reason) = choose(Some(&tracked), &mut config, false, |_| Ok(()));
        assert_eq!(level, ControlLevel::Full, "{reason}");
        reason_is_one_sentence(&reason);
        let (level, reason) = choose(None, &mut config, false, |_| {
            anyhow::bail!("the subtree is gone")
        });
        assert_eq!(level, ControlLevel::Tracked);
        assert!(reason.contains("the subtree is gone"), "{reason}");
        reason_is_one_sentence(&reason);
    }
}
