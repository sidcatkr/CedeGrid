//! 003 FR-040, FR-047, research R2: the control level from the host's state, read only.

use cedegrid::control_level::{
    ControlLevel, Detected, Sharing, detect_from, detect_in, inputs_now, require_containment,
    sharing_in, tracked_notice,
};
use std::fs;
use std::path::Path;

fn manager(root: &Path, uid: u32, controllers: &str) {
    let dir = root
        .join("user.slice")
        .join(format!("user-{uid}.slice"))
        .join(format!("user@{uid}.service"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("cgroup.controllers"), controllers).unwrap();
}

fn me() -> u32 {
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions and cannot fail.
    return unsafe { libc::getuid() };
    #[cfg(not(unix))]
    0
}

/// Full only when the manager answers and holds cpu and memory; every other case is Tracked
/// with one sentence saying why.
#[test]
fn full_needs_an_answering_manager_with_cpu_and_memory() {
    let root = tempfile::tempdir().unwrap();
    let uid = me();
    manager(root.path(), uid, "cpu memory pids\n");
    let full = detect_in(root.path(), uid, true);
    assert_eq!(full.level, ControlLevel::Full, "{}", full.reason);
    let silent = detect_in(root.path(), uid, false);
    assert_eq!(silent.level, ControlLevel::Tracked);
    assert!(
        silent.reason.contains("does not answer"),
        "{}",
        silent.reason
    );
    manager(root.path(), uid, "pids memory\n");
    let no_cpu = detect_in(root.path(), uid, true);
    assert_eq!(no_cpu.level, ControlLevel::Tracked);
    assert!(no_cpu.reason.contains("cpu"), "{}", no_cpu.reason);
    let nobody = detect_in(root.path(), uid + 1, true);
    assert_eq!(nobody.level, ControlLevel::Tracked, "{}", nobody.reason);
    for reason in [&full.reason, &silent.reason, &no_cpu.reason, &nobody.reason] {
        assert!(
            !reason.contains('\u{b7}') && !reason.ends_with('.'),
            "{reason}"
        );
    }
}

/// Contenders share the CPU cgroup unless user.slice passes cpu down to each account.
#[test]
fn sharing_follows_user_slice_subtree_control() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(sharing_in(root.path()), Sharing::Unknown);
    fs::create_dir_all(root.path().join("user.slice")).unwrap();
    fs::write(
        root.path().join("user.slice/cgroup.subtree_control"),
        "cpu memory\n",
    )
    .unwrap();
    assert_eq!(sharing_in(root.path()), Sharing::No);
    fs::write(
        root.path().join("user.slice/cgroup.subtree_control"),
        "memory pids\n",
    )
    .unwrap();
    assert_eq!(sharing_in(root.path()), Sharing::Yes);
}

/// Where `control_level_probe` writes its report.
const PROBE_OUT: &str = "CEDEGRID_TEST_CONTROL_LEVEL_PROBE_OUT";

/// 003 FR-082, T088: the level comes from the host's state alone. Run from the test's own path
/// and from two other install paths, each with and without sudo's variables, detection reports
/// the same inputs and the same level, and the inputs hold neither the variables nor a path.
#[cfg(unix)]
#[test]
fn control_level_ignores_sudo() {
    use std::process::{Command, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let test = std::env::current_exe().unwrap();
    let mut paths = vec![test.clone()];
    for place in ["usr/local/bin", "home/user/.local/bin"] {
        let directory = dir.path().join(place);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("cedegrid");
        if fs::hard_link(&test, &path).is_err() {
            fs::copy(&test, &path).unwrap();
        }
        paths.push(path);
    }
    let sudo_uid = me().wrapping_add(1).to_string();
    let sudo = [
        ("SUDO_UID", sudo_uid.as_str()),
        ("SUDO_USER", "sudo-invoker"),
        ("SUDO_COMMAND", "/opt/sudo-invoked/bin/cedegrid run -- tool"),
    ];
    let mut reports = Vec::new();
    for path in &paths {
        for with_sudo in [false, true] {
            let out = dir.path().join(format!("probe-{}.json", reports.len()));
            let mut command = Command::new(path);
            command
                .args(["--ignored", "--exact", "control_level_probe"])
                .env(PROBE_OUT, &out)
                .stdin(Stdio::null())
                .stdout(Stdio::null());
            for (key, value) in sudo {
                if with_sudo {
                    command.env(key, value);
                } else {
                    command.env_remove(key);
                }
            }
            let status = command.status().unwrap();
            assert!(status.success(), "{}: {status}", path.display());
            let mut report: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
            // The probe saw exactly the variables this run set, so the comparison means something.
            assert_eq!(report["sudo_seen"], with_sudo, "{report}");
            report.as_object_mut().unwrap().remove("sudo_seen");
            let inputs = report["inputs"].to_string();
            assert_eq!(report["inputs"]["uid"], me(), "{inputs}");
            for needle in [
                "sudo-invoker",
                "sudo-invoked",
                "SUDO",
                dir.path().to_str().unwrap(),
                test.parent().unwrap().to_str().unwrap(),
            ] {
                assert!(!inputs.contains(needle), "{needle} in {inputs}");
            }
            reports.push(report);
        }
    }
    for report in &reports[1..] {
        assert_eq!(report, &reports[0]);
    }
}

/// Writes what detection read and decided, for `control_level_ignores_sudo`.
#[test]
#[ignore = "launched only by control_level_ignores_sudo"]
fn control_level_probe() {
    let out = std::env::var_os(PROBE_OUT).expect("launched only by control_level_ignores_sudo");
    let inputs = inputs_now();
    let detected = detect_from(&inputs);
    let sudo_seen = ["SUDO_UID", "SUDO_USER", "SUDO_COMMAND"]
        .iter()
        .all(|key| std::env::var_os(key).is_some());
    let report = serde_json::json!({
        "inputs": inputs,
        "detected": detected,
        "sudo_seen": sudo_seen,
    });
    fs::write(out, report.to_string()).unwrap();
}

fn detected(level: ControlLevel, reason: &str) -> Detected {
    Detected {
        level,
        reason: reason.to_owned(),
        contenders_share_cgroup: Sharing::Unknown,
    }
}

/// A Tracked run says in one line that it is tracked rather than contained, and why; Full and
/// System runs print no such line (FR-040, US6 scenario 2).
#[test]
fn only_a_tracked_run_gets_the_one_line_notice() {
    let tracked = detected(
        ControlLevel::Tracked,
        "the user's service manager does not answer (systemctl --user)",
    );
    let notice = tracked_notice("run-1", &tracked).unwrap();
    assert_eq!(
        notice,
        "run run-1 is tracked, not contained, because the user's service manager does not answer (systemctl --user)"
    );
    assert!(!notice.contains('\n') && !notice.contains('\u{b7}'));
    for level in [ControlLevel::Full, ControlLevel::System] {
        assert_eq!(tracked_notice("run-1", &detected(level, "delegated")), None);
    }
}

/// `--require-containment` refuses Tracked with its code and reason, and lets Full and System
/// runs start (FR-040, US6 scenario 3).
#[test]
fn require_containment_refuses_only_tracked() {
    let error = require_containment(&detected(
        ControlLevel::Tracked,
        "this platform has no cgroup delegation",
    ))
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        "ERR_CEDEGRID_CONTAINMENT_REQUIRED: the run would be tracked, not contained, because this platform has no cgroup delegation"
    );
    for level in [ControlLevel::Full, ControlLevel::System] {
        require_containment(&detected(level, "delegated")).unwrap();
        assert!(level.contains());
    }
    assert!(!ControlLevel::Tracked.contains());
}
