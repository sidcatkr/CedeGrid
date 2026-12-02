//! `cedegrid setup <script>` (003 FR-020, FR-026, US3 scenarios 1 and 5): the per-job entry in
//! `./cedegrid.toml`, written from flags with comments kept, host-wide flags refused, the JSON
//! report, and the interface with floors, the node cap and margins read-only.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A project directory under a fake home.
struct Project {
    _dir: tempfile::TempDir,
    home: PathBuf,
    path: PathBuf,
}

fn project() -> Project {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap().join("home");
    let path = home.join("project");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("train.py"), "").unwrap();
    Project {
        _dir: dir,
        home,
        path,
    }
}

impl Project {
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cedegrid"));
        command
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env_remove("XDG_CONFIG_HOME");
        command
    }

    fn setup(&self, args: &[&str]) -> Output {
        self.command()
            .arg("setup")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn file(&self) -> PathBuf {
        self.path.join("cedegrid.toml")
    }

    fn text(&self) -> String {
        fs::read_to_string(self.file()).unwrap()
    }
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn flags_write_the_entry_and_keep_comments() {
    let project = project();
    let original = "# shared per-job settings\n[run.\"other.py\"]\nram_mib = 1024 # enough\n";
    fs::write(project.file(), original).unwrap();
    let output = project.setup(&[
        "train.py",
        "--cpu-millicores",
        "2000",
        "--mode",
        "cpu=yield_first",
        "--env",
        "HF_HOME",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = json(&output);
    let mut keys: Vec<&str> = report
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["choices", "entry", "exceptions", "path", "written"]);
    assert_eq!(report["written"], true);
    assert_eq!(
        Path::new(report["path"].as_str().unwrap()),
        project.file().as_path()
    );
    assert_eq!(report["entry"], "run.\"train.py\"");
    assert_eq!(report["exceptions"], serde_json::json!([]));
    assert_eq!(
        report["choices"],
        serde_json::json!({
            "run.\"train.py\".cpu_millicores": 2000,
            "run.\"train.py\".contention_modes.cpu": "yield_first",
            "run.\"train.py\".env": ["HF_HOME"],
        })
    );
    let text = project.text();
    assert!(text.starts_with(original), "{text}");
    assert!(
        text.ends_with(concat!(
            "[run.\"train.py\"]\n",
            "cpu_millicores = 2000\n",
            "contention_modes = { cpu = \"yield_first\" }\n",
            "env = [\"HF_HOME\"]\n",
        )),
        "{text}"
    );

    // The same flags again leave the file byte for byte; `default` removes a mode.
    let again = project.setup(&["train.py", "--cpu-millicores", "2000", "--json"]);
    assert_eq!(json(&again)["written"], false);
    assert_eq!(project.text(), text);
    let removed = project.setup(&["train.py", "--mode", "cpu=default", "--json"]);
    assert_eq!(
        json(&removed)["choices"],
        serde_json::json!({"run.\"train.py\".contention_modes.cpu": null})
    );
    assert!(!project.text().contains("contention_modes"));
}

#[test]
fn a_command_after_dashes_and_a_profile_name_the_table() {
    let project = project();
    let output = project.setup(&[
        "-p",
        "fast",
        "--ram-mib",
        "4096",
        "--threads",
        "auto",
        "--",
        "python3",
        "-u",
        "train.py",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("wrote "), "{stdout}");
    assert!(
        stdout.contains("  entry [run.\"train.py\".profiles.fast]"),
        "{stdout}"
    );
    assert_eq!(
        project.text(),
        "[run.\"train.py\".profiles.fast]\nram_mib = 4096\nthreads = \"auto\"\n"
    );
}

#[test]
fn floors_the_cap_and_margins_are_refused_for_a_script() {
    let project = project();
    for flags in [
        &["--ram-floor-mib", "2048"][..],
        &["--gpu-floor-mib", "2048"],
        &["--max-mode", "neutral"],
        &["--margin", "cpu.neutral=10"],
        &["--default-mode", "neutral"],
    ] {
        let mut args = vec!["train.py", "--json"];
        args.extend(flags);
        let output = project.setup(&args);
        assert_eq!(output.status.code(), Some(2), "{flags:?}: {output:?}");
        let error = &json(&output)["error"];
        assert_eq!(error["code"], "ERR_CEDEGRID_ARGUMENT");
        assert_eq!(
            error["message"],
            format!(
                "{} cannot be set for a script; floors, the node cap and margins are host-wide and set with `cedegrid setup` without a script",
                flags[0]
            )
        );
        assert!(!project.file().exists());
    }
    // Per-job flags in turn belong to a script.
    let output = project.setup(&["--cpu-millicores", "2000", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        json(&output)["error"]["message"],
        "--cpu-millicores applies to `cedegrid setup <script>` only"
    );
    // An entry that holds a host-wide key does not load, so setup does not start from it.
    fs::write(project.file(), "[run.\"train.py\"]\nram_floor_mib = 2048\n").unwrap();
    let output = project.setup(&["train.py", "--ram-mib", "1024", "--json"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(
        json(&output)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("host-wide"),
        "{output:?}"
    );
}

#[test]
fn a_configuration_file_is_never_written_as_a_per_job_file() {
    let project = project();
    fs::write(project.file(), "config_version = 1\n").unwrap();
    let output = project.setup(&["train.py", "--ram-mib", "1024", "--json"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "ERR_CEDEGRID_CONFIG");
    assert_eq!(project.text(), "config_version = 1\n");
}

/// The per-job screen, drawn to ratatui's test backend.
#[cfg(unix)]
mod screen {
    use super::*;
    use cedegrid::run::scope::{self, Global, Place};
    use cedegrid::setup::interface::Glyphs;
    use cedegrid::setup::interface::screen::Key;
    use cedegrid::setup::script::screen::{self as per_job, Outcome, Row, Screen, State, Value};
    use ratatui::{Terminal, backend::TestBackend};

    const GLYPHS: Glyphs = Glyphs {
        pointer: ">",
        chosen: ">",
        other: " ",
        arrows: "Up/Down",
        sideways: "Left/Right",
    };

    fn state(project: &Project, global: &str) -> State {
        let config = project.home.join(".config/cedegrid/cedegrid.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, global).unwrap();
        let place = Place {
            cwd: project.path.clone(),
            home: Some(project.home.clone()),
            global: config.clone(),
        };
        let target = scope::local_target(&place, &["train.py".into()], None).unwrap();
        State::new(target, Global::load(&config).unwrap(), Default::default())
    }

    fn drawn(state: &State, screen: &Screen) -> String {
        let mut terminal = Terminal::new(TestBackend::new(140, 60)).unwrap();
        terminal
            .draw(|frame| per_job::draw(frame, state, screen, false, GLYPHS))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn host_wide_values_are_read_only_and_entry_values_change_in_place() {
        let project = project();
        let mut state = state(
            &project,
            "config_version = 1\n[contention]\ndefault_mode = \"neutral\"\nmax_mode = \"performance\"\n[ram]\nreserve_mib = 4096\n",
        );
        let mut screen = Screen::default();
        let text = drawn(&state, &screen);
        assert!(text.contains("CedeGrid setup for train.py"), "{text}");
        assert!(
            text.contains("Entry: [run.\"train.py\"] in ./cedegrid.toml"),
            "{text}"
        );
        assert!(text.contains("Host settings (read-only)"), "{text}");
        // The list without the side pane, its wrapped lines joined.
        let flat = text
            .lines()
            .map(|line| line.split('\u{2502}').next().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            flat.contains(cedegrid::setup::script::READ_ONLY_NOTE),
            "{text}"
        );
        for label in [
            "Node cap",
            "RAM floor",
            "GPU memory floor",
            "CPU margin, Neutral",
        ] {
            assert!(text.contains(label), "{label}: {text}");
        }
        assert!(
            text.contains("4096 MiB") || text.contains("4 096 MiB"),
            "{text}"
        );
        assert!(text.contains("not set (host setting: Neutral)"), "{text}");
        assert!(!text.contains('\u{b7}'), "{text}");

        // Only the entry's rows take the selection: Down from the last one reaches Review.
        for _ in 0..screen.rows.len() {
            assert!(screen.key(&mut state, Key::Down).is_none());
        }
        assert!(drawn(&state, &screen).contains("> Review and write"));

        // Right steps the CPU mode in place; modes above the node cap are not offered.
        screen.row = 0;
        assert_eq!(
            state
                .options(Row::Mode(cedegrid::contention::ResourceKind::Cpu))
                .len(),
            4
        );
        screen.key(&mut state, Key::Right);
        assert_eq!(
            state.values[&Row::Mode(cedegrid::contention::ResourceKind::Cpu)],
            Value::Mode(cedegrid::contention::ContentionMode::YieldFirst)
        );
        screen.row = screen.rows.len();
        assert!(screen.key(&mut state, Key::Enter).is_none());
        let review = drawn(&state, &screen);
        assert!(review.contains("Review before writing"), "{review}");
        assert!(
            review.contains("run.\"train.py\".contention_modes.cpu = \"yield_first\""),
            "{review}"
        );
        let Some(Outcome::Done(changes)) = screen.key(&mut state, Key::Enter) else {
            panic!("Enter on the review writes");
        };
        scope::write(&state.target, &changes).unwrap();
        assert_eq!(
            project.text(),
            "[run.\"train.py\"]\ncontention_modes = { cpu = \"yield_first\" }\n"
        );
    }
}

/// The interface on a pseudo-terminal, without color, so each screen is plain text.
#[cfg(unix)]
mod terminal {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// The terminal's output so far, read on a thread so the interface never blocks writing.
    struct Output(Arc<Mutex<String>>);

    impl Output {
        fn read(mut master: fs::File) -> Self {
            let seen = Arc::new(Mutex::new(String::new()));
            let sink = seen.clone();
            std::thread::spawn(move || {
                let mut buffer = [0u8; 4096];
                loop {
                    let mut poll = libc::pollfd {
                        fd: master.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    if unsafe { libc::poll(&mut poll, 1, 50) } <= 0 {
                        continue;
                    }
                    match master.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => sink
                            .lock()
                            .unwrap()
                            .push_str(&String::from_utf8_lossy(&buffer[..read])),
                    }
                }
            });
            Self(seen)
        }

        fn len(&self) -> usize {
            self.0.lock().unwrap().len()
        }

        /// Waits until the output after `from` holds `needle`.
        fn wait(&self, from: usize, needle: &str) {
            let started = Instant::now();
            loop {
                let seen = self.0.lock().unwrap().clone();
                if seen.get(from..).is_some_and(|text| text.contains(needle)) {
                    return;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "waited for {needle:?} in:\n{seen}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn arrows_and_enter_write_the_entry() {
        let project = project();
        let (mut master, mut slave) = (0, 0);
        let size = libc::winsize {
            ws_row: 60,
            ws_col: 140,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut::<libc::termios>() as _,
                &size as *const libc::winsize as _,
            )
        };
        assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
        let (mut master, slave) =
            unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
        let mut command = project.command();
        command
            .args(["setup", "train.py"])
            .env("TERM", "xterm")
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap());
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let output = Output::read(master.try_clone().unwrap());
        output.wait(0, "Review and write");
        output.wait(0, "Host settings (read-only)");
        // CPU mode: not set, then Yield First; Up twice wraps to Review and write.
        for (bytes, needle) in [
            (&b"\x1b[C"[..], "Value: Yield First"),
            (b"\x1b[A", "> Cancel"),
            (b"\x1b[A", "> Review and write"),
            (b"\r", "Review before writing"),
            (b"\r", "wrote "),
        ] {
            let from = output.len();
            master.write_all(bytes).unwrap();
            output.wait(from, needle);
        }
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "setup did not exit"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(slave);
        assert!(status.success(), "{status}");
        assert_eq!(
            project.text(),
            "[run.\"train.py\"]\ncontention_modes = { cpu = \"yield_first\" }\n"
        );
    }
}
