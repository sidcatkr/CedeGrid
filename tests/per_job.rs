//! Per-job settings through the library (003 US3, FR-021 to FR-026, SC-007): the lookup, the
//! script's key, precedence with a source for every value, profiles, `--no-setup`, `--save`,
//! the refused host-wide keys, the node cap and the explain shapes.

use cedegrid::run::scope::{self, Flags, Place, Resolved, Source};
use std::fs;
use std::path::{Path, PathBuf};

/// A directory tree with a fake home inside it, so the lookup's stop can be seen.
struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

fn tree() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    fs::create_dir_all(home.join("project/sub")).unwrap();
    Tree {
        _dir: dir,
        root,
        home,
    }
}

impl Tree {
    fn place(&self, cwd: &Path) -> Place {
        Place {
            cwd: cwd.to_path_buf(),
            home: Some(self.home.clone()),
            global: self.home.join(".config/cedegrid/cedegrid.toml"),
        }
    }

    fn project(&self) -> PathBuf {
        self.home.join("project")
    }

    fn sub(&self) -> PathBuf {
        self.home.join("project/sub")
    }

    fn global(&self, text: &str) {
        let path = self.home.join(".config/cedegrid/cedegrid.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn command(text: &str) -> Flags {
    Flags {
        command: text.split_whitespace().map(str::to_owned).collect(),
        ..Flags::default()
    }
}

fn resolve(flags: &Flags, place: &Place) -> Resolved {
    scope::resolve_flags(flags, place).unwrap()
}

fn error(result: anyhow::Result<impl std::fmt::Debug>) -> String {
    format!("{:#}", result.unwrap_err())
}

fn row<'a>(resolved: &'a Resolved, field: &str) -> &'a Source {
    resolved
        .sources
        .iter()
        .find(|source| source.field == field)
        .unwrap_or_else(|| panic!("no row {field} in {:?}", resolved.sources))
}

#[test]
fn the_nearest_file_wins_and_the_lookup_stops_after_home() {
    let tree = tree();
    fs::write(tree.sub().join("train.py"), "").unwrap();
    // Above home: never read.
    write(
        &tree.root.join("cedegrid.toml"),
        "[run.\"home/project/sub/train.py\"]\ncpu_millicores = 9000\n",
    );
    write(
        &tree.home.join("cedegrid.toml"),
        "[run.\"project/sub/train.py\"]\ncpu_millicores = 3000\n",
    );
    write(
        &tree.project().join("cedegrid.toml"),
        "[run.\"sub/train.py\"]\ncpu_millicores = 2000\n",
    );
    // A CedeGrid configuration named cedegrid.toml is not a per-job file.
    write(&tree.sub().join("cedegrid.toml"), "config_version = 1\n");
    let place = tree.place(&tree.sub());
    let flags = command("train.py");

    let resolved = resolve(&flags, &place);
    assert_eq!(resolved.cpu_millicores, 2000);
    let source = row(&resolved, "cpu_millicores");
    assert_eq!(source.from, "per_job");
    assert_eq!(source.key.as_deref(), Some("run.\"sub/train.py\""));
    assert_eq!(
        source.file.as_deref(),
        Some(tree.project().join("cedegrid.toml").as_path())
    );
    assert_eq!(
        resolved.notice.as_deref(),
        Some("cedegrid: using [run.\"sub/train.py\"] from ../cedegrid.toml")
    );

    fs::remove_file(tree.project().join("cedegrid.toml")).unwrap();
    let resolved = resolve(&flags, &place);
    assert_eq!(resolved.cpu_millicores, 3000);
    assert_eq!(
        row(&resolved, "cpu_millicores").key.as_deref(),
        Some("run.\"project/sub/train.py\"")
    );
    assert_eq!(
        resolved.notice.as_deref(),
        Some("cedegrid: using [run.\"project/sub/train.py\"] from ../../cedegrid.toml")
    );

    fs::remove_file(tree.home.join("cedegrid.toml")).unwrap();
    let resolved = resolve(&flags, &place);
    assert_eq!(resolved.cpu_millicores, 1000);
    assert_eq!(row(&resolved, "cpu_millicores").from, "default");
    assert_eq!(resolved.notice, None);
}

#[test]
fn the_nearest_file_wins_even_without_an_entry_for_the_script() {
    let tree = tree();
    write(
        &tree.home.join("cedegrid.toml"),
        "[run.\"project/train.py\"]\nram_mib = 4096\n",
    );
    write(
        &tree.project().join("cedegrid.toml"),
        "[run.\"other.py\"]\nram_mib = 2048\n",
    );
    let resolved = resolve(&command("python3 train.py"), &tree.place(&tree.project()));
    assert_eq!(resolved.ram_mib, 512);
    assert_eq!(resolved.notice, None);
}

#[test]
fn commands_are_keyed_by_their_script() {
    let tree = tree();
    write(
        &tree.project().join("cedegrid.toml"),
        concat!(
            "[run.\"sub/train.py\"]\ncpu_millicores = 2000\n",
            "[run.\"-m pkg\"]\ncpu_millicores = 3000\n",
            "[run.\"make\"]\ncpu_millicores = 4000\n",
        ),
    );
    let place = tree.place(&tree.sub());
    for (text, cpu) in [
        ("python3 -u train.py --epochs 3", 2000),
        ("./train.py", 2000),
        ("python -m pkg --flag", 3000),
        ("make -j4", 4000),
        ("python3 -c print(1)", 1000),
    ] {
        assert_eq!(
            resolve(&command(text), &place).cpu_millicores,
            cpu,
            "{text}"
        );
    }
}

#[test]
fn flags_beat_the_entry_which_beats_the_global_setup_and_the_defaults() {
    let tree = tree();
    tree.global("config_version = 1\n[contention]\ndefault_mode = \"neutral\"\n");
    write(
        &tree.project().join("cedegrid.toml"),
        concat!(
            "# per-job settings\n",
            "[run.\"train.py\"]\n",
            "cpu_millicores = 2000\n",
            "ram_mib = 1024\n",
            "allocation_class = \"opportunistic\"\n",
            "env = [\"HF_HOME\"]\n",
            "contention_modes = { ram = \"yield_first\", gpu_compute = \"yield_first\" }\n",
        ),
    );
    let flags = Flags {
        ram_mib: Some(4096),
        contention_modes: vec!["gpu-compute=neutral".into()],
        env: vec!["DEBUG=1".into()],
        ..command("python3 train.py")
    };
    let resolved = resolve(&flags, &tree.place(&tree.project()));
    let global_file = tree.home.join(".config/cedegrid/cedegrid.toml");

    assert_eq!(resolved.ram_mib, 4096);
    assert_eq!(row(&resolved, "ram_mib").from, "flag");
    assert_eq!(resolved.cpu_millicores, 2000);
    assert_eq!(row(&resolved, "cpu_millicores").from, "per_job");
    assert_eq!(resolved.allocation_class, "opportunistic");
    assert_eq!(resolved.max_attempts, None);
    assert_eq!(row(&resolved, "max_attempts").from, "default");
    assert_eq!(resolved.threads, None);
    assert_eq!(row(&resolved, "threads").from, "default");
    assert_eq!(row(&resolved, "gpu_vram_mib").from, "default");
    assert_eq!(
        resolved.env,
        vec!["DEBUG=1".to_owned(), "HF_HOME".to_owned()]
    );

    let mode = |kind: &str| row(&resolved, &format!("contention_modes.{kind}")).clone();
    assert_eq!(
        (
            mode("gpu_compute").from.as_str(),
            mode("gpu_compute").value.as_str()
        ),
        ("flag", "neutral")
    );
    assert_eq!(
        (mode("ram").from.as_str(), mode("ram").value.as_str()),
        ("per_job", "yield_first")
    );
    assert_eq!(
        (mode("cpu").from.as_str(), mode("cpu").value.as_str()),
        ("global_setup", "neutral")
    );
    assert_eq!(mode("cpu").file.as_deref(), Some(global_file.as_path()));
    // Only the modes a flag or the entry asks for go with the run; the rest stay the node's.
    assert_eq!(
        resolved.modes,
        vec![
            "ram=yield_first".to_owned(),
            "gpu_compute=neutral".to_owned()
        ]
    );

    // SC-007: every row names a source, and every task field the resolver reads has a row.
    for source in &resolved.sources {
        assert!(
            ["flag", "per_job", "global_setup", "default"].contains(&source.from.as_str()),
            "{source:?}"
        );
        assert_eq!(
            source.file.is_some(),
            matches!(source.from.as_str(), "per_job" | "global_setup"),
            "{source:?}"
        );
    }
    for field in [
        "cpu_millicores",
        "ram_mib",
        "gpu_vram_mib",
        "env",
        "allocation_class",
        "max_attempts",
        "threads",
        "contention_modes.cpu",
        "contention_modes.ram",
        "contention_modes.gpu_compute",
        "contention_modes.gpu_memory",
    ] {
        row(&resolved, field);
    }
}

#[test]
fn without_any_setup_every_value_is_the_schema_default_and_modes_are_performance() {
    let tree = tree();
    let resolved = resolve(&command("train.py"), &tree.place(&tree.project()));
    assert_eq!(
        (
            resolved.cpu_millicores,
            resolved.ram_mib,
            resolved.allocation_class.as_str()
        ),
        (1000, 512, "guaranteed")
    );
    assert!(resolved.modes.is_empty());
    for kind in ["cpu", "ram", "gpu_compute", "gpu_memory"] {
        let source = row(&resolved, &format!("contention_modes.{kind}"));
        assert_eq!(
            (source.from.as_str(), source.value.as_str()),
            ("default", "performance")
        );
    }
}

#[test]
fn a_profile_is_layered_over_its_entry() {
    let tree = tree();
    write(
        &tree.project().join("cedegrid.toml"),
        concat!(
            "[run.\"train.py\"]\ncpu_millicores = 2000\nram_mib = 1024\n",
            "[run.\"train.py\".profiles.fast]\ncpu_millicores = 8000\nthreads = \"auto\"\n",
            "[run.\"train.py\".profiles.small]\nram_mib = 256\n",
        ),
    );
    let place = tree.place(&tree.project());
    let flags = Flags {
        profile: Some("fast".into()),
        ..command("train.py")
    };
    let resolved = resolve(&flags, &place);
    assert_eq!(resolved.cpu_millicores, 8000);
    assert_eq!(
        row(&resolved, "cpu_millicores").key.as_deref(),
        Some("run.\"train.py\".profiles.fast")
    );
    assert_eq!(resolved.ram_mib, 1024);
    assert_eq!(
        row(&resolved, "ram_mib").key.as_deref(),
        Some("run.\"train.py\"")
    );
    assert_eq!(resolved.threads.as_deref(), Some("auto"));
    assert_eq!(
        resolved.notice.as_deref(),
        Some("cedegrid: using [run.\"train.py\".profiles.fast] from ./cedegrid.toml")
    );

    let missing = Flags {
        profile: Some("huge".into()),
        ..command("train.py")
    };
    let message = error(scope::resolve_flags(&missing, &place));
    assert!(message.contains("has no profile huge"), "{message}");
    assert!(
        message.contains("its profiles are fast, small"),
        "{message}"
    );
    let nowhere = Flags {
        profile: Some("fast".into()),
        ..command("other.py")
    };
    let message = error(scope::resolve_flags(&nowhere, &place));
    assert!(message.contains("it has no profiles"), "{message}");
}

#[test]
fn no_setup_ignores_entries_and_the_global_setup_but_keeps_the_cap() {
    let tree = tree();
    tree.global(
        "config_version = 1\n[contention]\ndefault_mode = \"neutral\"\nmax_mode = \"neutral\"\n",
    );
    write(
        &tree.project().join("cedegrid.toml"),
        "[run.\"train.py\"]\ncpu_millicores = 2000\n",
    );
    let place = tree.place(&tree.project());
    let flags = Flags {
        no_setup: true,
        ..command("train.py")
    };
    let resolved = resolve(&flags, &place);
    assert_eq!(resolved.cpu_millicores, 1000);
    assert_eq!(row(&resolved, "cpu_millicores").from, "default");
    assert_eq!(resolved.notice, None);
    let cpu = row(&resolved, "contention_modes.cpu");
    assert_eq!(cpu.from, "default");
    // The default Performance runs at the host's Neutral cap.
    assert_eq!(cpu.value, "neutral");
    assert_eq!(cpu.requested.as_deref(), Some("performance"));

    let both = Flags {
        profile: Some("fast".into()),
        ..flags
    };
    let message = error(scope::resolve_flags(&both, &place));
    assert!(message.contains("cannot be used together"), "{message}");
}

#[test]
fn a_mode_above_the_node_cap_runs_at_the_cap_and_says_so() {
    let tree = tree();
    write(
        &tree.project().join("cedegrid.toml"),
        "[run.\"train.py\"]\ncontention_modes = { cpu = \"aggressive\" }\n",
    );
    let place = tree.place(&tree.project());
    // No global setup: the node cap is Performance.
    let resolved = resolve(&command("train.py"), &place);
    let cpu = row(&resolved, "contention_modes.cpu");
    assert_eq!(
        (cpu.value.as_str(), cpu.from.as_str()),
        ("performance", "per_job")
    );
    assert_eq!(cpu.requested.as_deref(), Some("aggressive"));
    assert_eq!(resolved.modes, vec!["cpu=performance".to_owned()]);
    let notice = resolved.notice.unwrap();
    assert!(
        notice.ends_with(
            "cedegrid: cpu=aggressive is above the node cap, so the run uses performance"
        ),
        "{notice}"
    );

    tree.global(
        "config_version = 1\n[contention]\ndefault_mode = \"yield_first\"\nmax_mode = \"neutral\"\n",
    );
    let flags = Flags {
        contention_modes: vec!["performance".into()],
        ..command("train.py")
    };
    let resolved = resolve(&flags, &place);
    assert!(resolved.modes.iter().all(|mode| mode.ends_with("=neutral")));
    assert_eq!(resolved.modes.len(), 4);
    let text = scope::explain_text_in(&resolved, &tree.project());
    assert!(
        text.contains("neutral (node cap; performance asked)"),
        "{text}"
    );
}

#[test]
fn floors_the_cap_and_margins_are_refused_in_an_entry() {
    let tree = tree();
    let place = tree.place(&tree.project());
    let file = tree.project().join("cedegrid.toml");
    for key in [
        "ram_floor_mib = 1024",
        "gpu_floor_mib = 1024",
        "reserve_mib = 1024",
        "max_mode = \"aggressive\"",
        "node_cap = \"neutral\"",
        "yield_first_margin_percent = 5",
        "margins = { cpu = 5 }",
    ] {
        write(&file, &format!("[run.\"train.py\"]\n{key}\n"));
        let message = error(scope::resolve_flags(&command("train.py"), &place));
        assert!(
            message.contains("cannot be set per job; floors, the node cap and margins are host-wide and set with `cedegrid setup`"),
            "{key}: {message}"
        );
    }
    write(&file, "[ram]\nreserve_mib = 1024\n");
    let message = error(scope::resolve_flags(&command("train.py"), &place));
    assert!(message.contains("host-wide"), "{message}");
    write(&file, "[run.\"train.py\"]\nreplay_safe = true\n");
    let message = error(scope::resolve_flags(&command("train.py"), &place));
    assert!(
        message.contains("run.\"train.py\".replay_safe is not a per-job setting"),
        "{message}"
    );
    for (text, expected) in [
        ("cpu_millicores = 0", "must be at least 1"),
        ("ram_mib = \"big\"", "must be an integer"),
        (
            "allocation_class = \"best\"",
            "must be guaranteed or opportunistic",
        ),
        (
            "contention_modes = { disk = \"neutral\" }",
            "takes the resources",
        ),
        ("contention_modes = { cpu = \"fast\" }", "must be one of"),
        ("env = [\"A=1\"]", "values go in env_values"),
        ("threads = \"8\"", "must be auto"),
    ] {
        write(&file, &format!("[run.\"train.py\"]\n{text}\n"));
        let message = error(scope::resolve_flags(&command("train.py"), &place));
        assert!(message.contains(expected), "{text}: {message}");
    }
}

#[test]
fn opt_ins_are_never_stored_or_read() {
    let tree = tree();
    let place = tree.place(&tree.project());
    let file = tree.project().join("cedegrid.toml");
    for (flags, flag) in [
        (
            Flags {
                unprotected: true,
                confirm_unprotected: true,
                cpu_millicores: Some(2000),
                ..command("train.py")
            },
            "--unprotected",
        ),
        (
            Flags {
                admit_immediately: true,
                ..command("train.py")
            },
            "--admit-immediately",
        ),
        (
            Flags {
                confirm_admit_immediately: true,
                ..command("train.py")
            },
            "--confirm-admit-immediately",
        ),
    ] {
        let message = error(scope::save_flags(&flags, &place));
        assert_eq!(
            message,
            format!(
                "ERR_CEDEGRID_UNPROTECTED_NOT_STORABLE: {flag} cannot be stored; it is requested per run only"
            )
        );
        assert!(!file.exists());
    }
    write(&file, "[run.\"train.py\"]\nunprotected = true\n");
    let message = error(scope::resolve_flags(&command("train.py"), &place));
    assert!(
        message.starts_with("ERR_CEDEGRID_UNPROTECTED_NOT_STORABLE"),
        "{message}"
    );
}

#[test]
fn save_writes_names_only_unless_save_env_and_keeps_comments() {
    let tree = tree();
    let place = tree.place(&tree.project());
    let file = tree.project().join("cedegrid.toml");
    let original = "# shared settings\n[run.\"other.py\"]\nram_mib = 1024 # enough\n";
    write(&file, original);
    let flags = Flags {
        cpu_millicores: Some(2000),
        contention_modes: vec!["cpu=yield-first".into()],
        env: vec!["HF_HOME".into(), "TOKEN=secret".into()],
        ..command("python3 -u train.py")
    };
    let line = scope::save_flags(&flags, &place).unwrap();
    assert_eq!(
        line,
        "cedegrid: saved contention_modes, cpu_millicores, env to [run.\"train.py\"] in ./cedegrid.toml"
    );
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.starts_with(original), "{text}");
    assert!(text.contains("[run.\"train.py\"]"), "{text}");
    assert!(text.contains("env = [\"HF_HOME\", \"TOKEN\"]"), "{text}");
    assert!(!text.contains("secret"), "{text}");

    // The saved entry applies, and the shell passes the names' values.
    let resolved = resolve(&command("python3 train.py"), &place);
    assert_eq!(resolved.cpu_millicores, 2000);
    assert_eq!(resolved.modes, vec!["cpu=yield_first".to_owned()]);
    assert_eq!(resolved.env, vec!["HF_HOME".to_owned(), "TOKEN".to_owned()]);

    let with_values = Flags {
        save_env: true,
        ..flags.clone()
    };
    scope::save_flags(&with_values, &place).unwrap();
    let text = fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("env_values = { TOKEN = \"secret\" }"),
        "{text}"
    );
    assert!(text.starts_with(original), "{text}");
    let resolved = resolve(&command("python3 train.py"), &place);
    assert_eq!(
        resolved.env,
        vec!["HF_HOME".to_owned(), "TOKEN=secret".to_owned()]
    );
    let shown = resolved
        .sources
        .iter()
        .filter(|source| source.field == "env")
        .map(|source| source.value.clone())
        .collect::<Vec<_>>();
    assert_eq!(shown, ["HF_HOME (from this shell)", "TOKEN (value set)"]);

    // Saving the same flags again leaves the file byte for byte.
    let before = fs::read_to_string(&file).unwrap();
    let line = scope::save_flags(&with_values, &place).unwrap();
    assert!(line.ends_with("already holds these values"), "{line}");
    assert_eq!(fs::read_to_string(&file).unwrap(), before);

    // With -p the flags go to the profile; with nothing to store, --save refuses.
    let profile = Flags {
        ram_mib: Some(8192),
        profile: Some("big".into()),
        ..command("train.py")
    };
    scope::save_flags(&profile, &place).unwrap();
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .contains("[run.\"train.py\".profiles.big]\nram_mib = 8192\n")
    );
    let message = error(scope::save_flags(&command("train.py"), &place));
    assert!(message.contains("none it can store"), "{message}");
}

#[test]
fn save_goes_to_the_nearest_file_else_the_working_directory() {
    let tree = tree();
    let flags = Flags {
        ram_mib: Some(2048),
        ..command("python3 train.py")
    };
    scope::save_flags(&flags, &tree.place(&tree.sub())).unwrap();
    assert!(tree.sub().join("cedegrid.toml").exists());
    fs::remove_file(tree.sub().join("cedegrid.toml")).unwrap();

    write(&tree.project().join("cedegrid.toml"), "");
    let line = scope::save_flags(&flags, &tree.place(&tree.sub())).unwrap();
    assert!(
        line.ends_with("to [run.\"sub/train.py\"] in ../cedegrid.toml"),
        "{line}"
    );
    assert!(!tree.sub().join("cedegrid.toml").exists());

    // A configuration file is never written as a per-job file.
    write(
        &tree.project().join("cedegrid.toml"),
        "config_version = 1\n",
    );
    let message = error(scope::save_flags(&flags, &tree.place(&tree.project())));
    assert!(
        message.contains("is a CedeGrid configuration file"),
        "{message}"
    );
    assert_eq!(
        fs::read_to_string(tree.project().join("cedegrid.toml")).unwrap(),
        "config_version = 1\n"
    );
}

#[test]
fn explain_json_lists_field_value_and_source_with_file_and_key() {
    let tree = tree();
    tree.global("config_version = 1\n[contention.gpu_memory]\nmode = \"neutral\"\n");
    write(
        &tree.project().join("cedegrid.toml"),
        "[run.\"train.py\"]\nram_mib = 1024\ngpu_vram_mib = { GPU-0 = 2048 }\n",
    );
    let flags = Flags {
        cpu_millicores: Some(1500),
        ..command("train.py")
    };
    let resolved = resolve(&flags, &tree.place(&tree.project()));
    let rows = scope::explain_json(&resolved);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), resolved.sources.len());
    for item in rows {
        let object = item.as_object().unwrap();
        for key in ["field", "value", "source"] {
            assert!(object.contains_key(key), "{item}");
        }
        let extra: Vec<&str> = object
            .keys()
            .map(String::as_str)
            .filter(|key| !["field", "value", "source"].contains(key))
            .collect();
        match object["source"].as_str().unwrap() {
            "per_job" => assert_eq!(extra, ["file", "key"], "{item}"),
            "global_setup" => assert_eq!(extra, ["file"], "{item}"),
            _ => assert!(extra.is_empty(), "{item}"),
        }
    }
    let find = |field: &str| {
        rows.iter()
            .find(|item| item["field"] == field)
            .unwrap()
            .clone()
    };
    assert_eq!(find("cpu_millicores")["value"], 1500);
    assert_eq!(find("cpu_millicores")["source"], "flag");
    assert_eq!(find("ram_mib")["key"], "run.\"train.py\"");
    assert_eq!(
        find("gpu_vram_mib")["value"],
        serde_json::json!({"GPU-0": 2048})
    );
    assert_eq!(find("max_attempts")["value"], serde_json::Value::Null);
    assert_eq!(
        find("contention_modes.gpu_memory")["source"],
        "global_setup"
    );
    assert_eq!(resolved.gpu_vram_mib, vec!["GPU-0=2048".to_owned()]);

    let text = scope::explain_text_in(&resolved, &tree.project());
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("Effective values"));
    assert!(lines.next().unwrap().starts_with("Field"), "{text}");
    assert_eq!(text.lines().count(), 2 + resolved.sources.len(), "{text}");
    assert!(
        text.contains("per-job [run.\"train.py\"] in ./cedegrid.toml"),
        "{text}"
    );
    assert!(!text.contains('\u{b7}'), "{text}");
}

/// A file others can write could set this user's run, its environment included, so the lookup
/// passes over it and says so, and `--save` does not edit it.
#[cfg(unix)]
#[test]
fn a_file_others_can_write_is_passed_over() {
    use std::os::unix::fs::PermissionsExt;
    let tree = tree();
    write(
        &tree.home.join("cedegrid.toml"),
        "[run.\"project/train.py\"]\ncpu_millicores = 3000\n",
    );
    let shared = tree.project().join("cedegrid.toml");
    write(
        &shared,
        "[run.\"train.py\"]\nenv_values = { LD_PRELOAD = \"/srv/shared/preload.so\" }\n",
    );
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o666)).unwrap();
    let place = tree.place(&tree.project());
    let resolved = resolve(&command("python3 train.py"), &place);
    assert_eq!(resolved.cpu_millicores, 3000);
    assert!(resolved.env.is_empty(), "{:?}", resolved.env);
    assert_eq!(
        resolved.notice.as_deref(),
        Some(concat!(
            "cedegrid: ignoring ./cedegrid.toml, which another user owns or others can write\n",
            "cedegrid: using [run.\"project/train.py\"] from ../cedegrid.toml",
        ))
    );
    let message = error(scope::target_at(
        &shared,
        &tree.project(),
        &["train.py".to_owned()],
        None,
    ));
    assert!(message.contains("so it is not edited"), "{message}");
}

/// FR-005: `--from-json`'s job counts after the flags and before the per-job entry; a field the
/// job leaves out falls to the entry, and each row names its source.
#[test]
fn a_job_json_sits_between_the_flags_and_the_entry() {
    let tree = tree();
    write(
        &tree.project().join("cedegrid.toml"),
        concat!(
            "[run.\"train.py\"]\n",
            "cpu_millicores = 2000\n",
            "max_attempts = 5\n",
            "threads = \"auto\"\n",
            "contention_modes = { ram = \"yield_first\" }\n",
        ),
    );
    let file = tree.project().join("job.json");
    let task: cedegrid::execution_model::LaunchRequest =
        serde_json::from_value(serde_json::json!({
            "task_id": "t",
            "assignment_id": "",
            "argv": ["python3", "train.py"],
            "cwd": tree.project(),
            "env": {"JOB_NOTE": "secret"},
            "resources": {"cpu_millicores": 3000, "ram_mib": 2048, "gpu_memory_mib": {}},
            "class": "guaranteed",
            "contention": {"modes": {"cpu": "neutral"}},
        }))
        .unwrap();
    let flags = Flags {
        ram_mib: Some(4096),
        job: Some(scope::JobJson::of(&file, &task).unwrap()),
        // `run` takes the job's command when none is typed.
        ..command("python3 train.py")
    };
    let resolved = resolve(&flags, &tree.place(&tree.project()));
    let from = |field: &str| row(&resolved, field).from.clone();
    assert_eq!((resolved.ram_mib, from("ram_mib")), (4096, "flag".into()));
    assert_eq!(
        (resolved.cpu_millicores, from("cpu_millicores")),
        (3000, "job_json".into())
    );
    assert_eq!(
        row(&resolved, "cpu_millicores").file.as_deref(),
        Some(file.as_path())
    );
    assert_eq!(
        (resolved.max_attempts, from("max_attempts")),
        (Some(5), "per_job".into())
    );
    assert_eq!(from("threads"), "per_job");
    assert_eq!(from("contention_modes.cpu"), "job_json");
    assert_eq!(from("contention_modes.ram"), "per_job");
    assert_eq!(resolved.env, vec!["JOB_NOTE=secret".to_owned()]);
    let env = row(&resolved, "env");
    assert_eq!(
        (env.from.as_str(), env.value.as_str()),
        ("job_json", "JOB_NOTE (value set)")
    );
    let text = scope::explain_text_in(&resolved, &tree.project());
    assert!(text.contains("job JSON ./job.json"), "{text}");
    assert!(!text.contains("secret"), "{text}");
}
