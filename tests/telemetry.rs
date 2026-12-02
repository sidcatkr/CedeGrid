use cedegrid::model::{CapabilityStatus, SCHEMA_VERSION, Snapshot};
use cedegrid::telemetry::Collector;

#[test]
fn empty_node_identity_is_rejected() {
    assert!(Collector::new(" \n").is_err());
}

#[test]
fn observation_is_serializable_and_never_claims_enforcement() {
    let snapshot = Collector::new("portable-test-node")
        .unwrap()
        .sample()
        .unwrap();
    assert_eq!(snapshot.schema_version, SCHEMA_VERSION);
    assert_eq!(snapshot.node_id, "portable-test-node");
    assert!(
        snapshot
            .capabilities
            .values()
            .all(|capability| !capability.enforced)
    );
    assert_eq!(
        snapshot.capabilities["process_supervision"].status,
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unsupported
        }
    );
    assert!(
        snapshot
            .cpu_busy_millicores
            .is_none_or(|usage| usage <= snapshot.cpu_capacity_millicores)
    );
    let json = serde_json::to_string(&snapshot).unwrap();
    let decoded: Snapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.node_id, snapshot.node_id);
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[test]
fn unsupported_gpu_adapter_does_not_invent_available_capacity() {
    let snapshot = Collector::new("non-nvml-platform")
        .unwrap()
        .sample()
        .unwrap();
    assert_eq!(snapshot.gpu_inventory, CapabilityStatus::Unsupported);
    assert!(snapshot.gpus.is_empty());
    assert_eq!(
        snapshot.capabilities["pidfd"].status,
        CapabilityStatus::Unsupported
    );
}

/// A node whose scope holds no GPU reads none: NVML sampling was most of the agent's own CPU on
/// a CPU-only scope, and every reading was dropped by the scope afterwards (006, SC-014).
#[test]
fn a_node_without_gpus_in_scope_reads_none() {
    let mut collector = Collector::new("cpu-only-node").unwrap();
    collector.read_gpus(false);
    let snapshot = collector.sample().unwrap();
    assert!(snapshot.gpus.is_empty());
    assert_eq!(snapshot.gpu_inventory, CapabilityStatus::Available);
    assert!(
        snapshot.capabilities["gpu_inventory"]
            .detail
            .contains("scope")
    );
}

/// Contended CPUs (003 FR-057, T099): per-CPU busy time from `/proc/stat` less own work's
/// per-CPU use, joined with the CPUs waiting users are pinned to; unknown counts as contended.
mod contended {
    use cedegrid::model::PrincipalUsage;
    use cedegrid::telemetry::{CpuBusy, contended_cpus};
    use std::collections::BTreeMap;
    use std::path::Path;

    /// A `/proc/stat` with each CPU's busy and idle ticks.
    fn stat(root: &Path, cpus: &[(u64, u64)]) {
        let mut text = String::from("cpu  0 0 0 0 0 0 0 0 0 0\n");
        for (cpu, (busy, idle)) in cpus.iter().enumerate() {
            text.push_str(&format!("cpu{cpu} {busy} 0 0 {idle} 0 0 0 0 0 0\n"));
        }
        text.push_str("intr 0\nbtime 1700000000\n");
        std::fs::write(root.join("stat"), text).unwrap();
    }

    /// Four CPUs read twice, 100 ticks apart: busy 100, 100, 50 and 0 ticks of each 100.
    fn four_cpus(root: &Path) -> BTreeMap<u32, Option<u64>> {
        let mut reader = CpuBusy::new(root);
        stat(root, &[(0, 0); 4]);
        let first = reader.sample().unwrap();
        assert!(first.values().all(Option::is_none), "{first:?}");
        stat(root, &[(100, 0), (100, 0), (50, 50), (0, 100)]);
        reader.sample().unwrap()
    }

    fn user(uid: u32, wait: Option<u64>, allowed: Option<Vec<u32>>) -> PrincipalUsage {
        PrincipalUsage {
            uid: Some(uid),
            cpu_millicores: 1000,
            cpu_wait_millicores: wait,
            allowed_cpus: allowed,
            ..PrincipalUsage::default()
        }
    }

    /// A CPU is contended where its busy time less own work's reaches 1% of it: CPU 1 is own
    /// work's alone, CPU 2 another user's half, CPU 3 idle.
    #[test]
    fn contended_cpus_are_per_cpu_busy_less_own_use() {
        let dir = tempfile::tempdir().unwrap();
        let busy = four_cpus(dir.path());
        assert_eq!(
            busy,
            BTreeMap::from([
                (0, Some(1000)),
                (1, Some(1000)),
                (2, Some(500)),
                (3, Some(0))
            ])
        );
        let own = BTreeMap::from([(0, 400), (1, 1000)]);
        assert_eq!(
            contended_cpus(Some(&busy), Some(&own), Some(&[]), 1),
            Some(vec![0, 2])
        );
        // A thread's whole time goes to the CPU it last ran on, so own use may read above the
        // CPU's busy time there and below it on the CPU it left.
        let own = BTreeMap::from([(0, 1500), (1, 500)]);
        assert_eq!(
            contended_cpus(Some(&busy), Some(&own), Some(&[]), 1),
            Some(vec![1, 2])
        );
        // Own use just short of the CPU leaves 10m, 1% of it: contended; 9m is not.
        let own = BTreeMap::from([(0, 990), (1, 991), (2, 500)]);
        assert_eq!(
            contended_cpus(Some(&busy), Some(&own), Some(&[]), 1),
            Some(vec![0])
        );
    }

    /// A waiting user pinned to fewer CPUs than the host's adds its CPUs, whatever their measured
    /// use; one below the wait floor, one that may use every CPU and the owner add nothing.
    #[test]
    fn contended_cpus_join_waiting_users_allowed_cpus() {
        let dir = tempfile::tempdir().unwrap();
        let busy = four_cpus(dir.path());
        let own = BTreeMap::from([(0, 1000), (1, 1000), (2, 500)]);
        // The floor is 1% of the 4000m host: 40m of wait.
        let principals = [
            user(2000, Some(40), Some(vec![3])),
            user(2001, Some(39), Some(vec![1])),
            user(2002, Some(900), Some(vec![0, 1, 2, 3])),
            PrincipalUsage {
                is_owner: true,
                ..user(1000, Some(900), Some(vec![0]))
            },
            user(2003, None, None),
        ];
        assert_eq!(
            contended_cpus(Some(&busy), Some(&own), Some(&principals), 1),
            Some(vec![3])
        );
        // A waiting user whose CPUs cannot be read may wait anywhere.
        let unknown = [user(2004, Some(500), None)];
        assert_eq!(
            contended_cpus(Some(&busy), Some(&own), Some(&unknown), 1),
            Some(vec![0, 1, 2, 3])
        );
    }

    /// Unknown counts as contended (Principle III): own work's per-CPU use, the principal list,
    /// a CPU's reading; without any per-CPU reading the set itself is unknown.
    #[test]
    fn contended_cpus_count_unknown_readings_as_contended() {
        let dir = tempfile::tempdir().unwrap();
        let busy = four_cpus(dir.path());
        let own = BTreeMap::from([(0, 1000), (1, 1000), (2, 500)]);
        let every = Some(vec![0, 1, 2, 3]);
        assert_eq!(contended_cpus(Some(&busy), None, Some(&[]), 1), every);
        assert_eq!(contended_cpus(Some(&busy), Some(&own), None, 1), every);
        let mut partly = busy.clone();
        partly.insert(1, None);
        assert_eq!(
            contended_cpus(Some(&partly), Some(&own), Some(&[]), 1),
            Some(vec![1])
        );
        assert_eq!(contended_cpus(None, Some(&own), Some(&[]), 1), None);
        // A CPU whose counters went back, as after a hotplug, has no reading.
        let mut reader = CpuBusy::new(dir.path());
        stat(dir.path(), &[(100, 100), (100, 100)]);
        reader.sample().unwrap();
        stat(dir.path(), &[(50, 100), (150, 150)]);
        assert_eq!(
            reader.sample().unwrap(),
            BTreeMap::from([(0, None), (1, Some(500))])
        );
        // No `/proc/stat` at all.
        assert_eq!(CpuBusy::new(dir.path().join("missing")).sample(), None);
    }

    /// The reader only reads: a read-only fixture reads the same, and is unchanged after.
    #[cfg(unix)]
    #[test]
    fn contended_cpus_reads_are_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proc");
        std::fs::create_dir(&root).unwrap();
        stat(&root, &[(10, 90), (20, 80)]);
        let path = root.join("stat");
        let before = std::fs::read(&path).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        let mut reader = CpuBusy::new(&root);
        let read = [reader.sample(), reader.sample()];
        let listed: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        // Writable again before any assertion, so the directory can be removed.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read.iter().all(Option::is_some), "{read:?}");
        assert_eq!(listed, vec![std::ffi::OsString::from("stat")]);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
    }
}
