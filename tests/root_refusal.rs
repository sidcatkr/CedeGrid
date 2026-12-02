//! 003 FR-082, SC-011 (T086): every command run with effective UID 0 refuses with one line and
//! exit 3, the hidden ones included, and nothing changes for any other user.
//!
//! A test cannot make itself root, so as any other user these tests check that each command still
//! reaches its own handling, and the CI step that runs every command under `sudo -n` checks the
//! refusal. Run as root, the same tests check the refusal here. The decision itself is unit-tested
//! in `src/system_mode.rs`.
#![cfg(unix)]

use cedegrid::broker::{AGENT_SUBCOMMAND, BROKER_SUBCOMMAND, IDLE_EXECUTOR_SUBCOMMAND};
use cedegrid::system_mode::{ROOT_REFUSAL_CODE, ROOT_REFUSAL_EXIT, root_refusal_line};
use std::path::Path;
use std::process::{Command, Output, Stdio};

const LINE: &str =
    "cedegrid: refusing to run as root; run the same command as your own user, without sudo";

/// The commands `--help` does not list: those dispatched before clap, and clap's hidden one.
const HIDDEN: [&str; 5] = [
    "__worker-gate",
    "__assignment-supervisor",
    AGENT_SUBCOMMAND,
    IDLE_EXECUTOR_SUBCOMMAND,
    "storage-qualification-child",
];

fn root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn cedegrid(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cedegrid"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The subcommands `cedegrid --help` lists, read as the CI step reads them: the lines under
/// `Commands:` that start with exactly two spaces, up to the first empty line.
fn listed(help: &str) -> Vec<String> {
    help.lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter(|line| line.starts_with("  ") && !line[2..].starts_with(' '))
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

fn assert_refused(output: &Output, json: bool, what: &str) {
    assert_eq!(
        output.status.code(),
        Some(ROOT_REFUSAL_EXIT),
        "{what}: {output:?}"
    );
    assert!(output.stdout.is_empty(), "{what}: {output:?}");
    let stderr = text(&output.stderr);
    if json {
        let value: serde_json::Value = serde_json::from_str(&stderr).unwrap();
        assert_eq!(
            value["error"]["code"], ROOT_REFUSAL_CODE,
            "{what}: {stderr}"
        );
        assert_eq!(stderr.lines().count(), 1, "{what}: {stderr}");
    } else {
        assert_eq!(stderr, format!("{LINE}\n"), "{what}");
    }
}

fn assert_not_refused(output: &Output, what: &str) {
    let stderr = text(&output.stderr);
    assert!(
        !stderr.contains("refusing to run as root") && !stderr.contains(ROOT_REFUSAL_CODE),
        "{what}: {output:?}"
    );
}

/// The line the binary prints is the library's, text and JSON alike.
#[test]
fn root_refusal_line_is_the_contract_line() {
    assert_eq!(root_refusal_line(0, &[] as &[&str]).as_deref(), Some(LINE));
    let json = root_refusal_line(0, &["--json"]).unwrap();
    assert_eq!(
        json,
        format!(
            r#"{{"error":{{"code":"ERR_CEDEGRID_ROOT","message":"{}"}}}}"#,
            LINE.trim_start_matches("cedegrid: ")
        )
    );
}

/// Every subcommand `--help` lists still reaches clap as any other user, and writes nothing.
#[test]
fn root_refusal_leaves_every_listed_subcommand_alone() {
    let dir = tempfile::tempdir().unwrap();
    let help = cedegrid(dir.path(), &["--help"]);
    if root() {
        return assert_refused(&help, false, "--help");
    }
    assert!(help.status.success(), "{help:?}");
    let commands = listed(&text(&help.stdout));
    for expected in ["agent", "doctor", "help", "run", "setup", "system"] {
        assert!(
            commands.iter().any(|command| command == expected),
            "{expected} not in {commands:?}"
        );
    }
    for command in &commands {
        let args: &[&str] = if command == "help" {
            &["help"]
        } else {
            &[command.as_str(), "--help"]
        };
        let output = cedegrid(dir.path(), args);
        assert!(output.status.success(), "{command}: {output:?}");
        assert!(
            text(&output.stdout).contains("Usage:"),
            "{command}: {output:?}"
        );
        assert!(output.stderr.is_empty(), "{command}: {output:?}");
    }
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "--help wrote into its directory"
    );
}

/// The hidden commands reach their own handling as any other user: the gate reads its setup from
/// stdin and refuses an empty one, and the supervisor wants its spec.
#[test]
fn root_refusal_leaves_the_hidden_commands_alone() {
    let dir = tempfile::tempdir().unwrap();
    let gate = cedegrid(dir.path(), &["__worker-gate"]);
    let supervisor = cedegrid(dir.path(), &["__assignment-supervisor"]);
    let child = cedegrid(dir.path(), &["storage-qualification-child", "--help"]);
    if root() {
        assert_refused(&gate, false, "__worker-gate");
        assert_refused(&supervisor, false, "__assignment-supervisor");
        return assert_refused(&child, false, "storage-qualification-child");
    }
    assert_eq!(gate.status.code(), Some(1), "{gate:?}");
    assert!(
        text(&gate.stderr).contains("missing or oversized gate setup"),
        "{gate:?}"
    );
    assert_eq!(supervisor.status.code(), Some(1), "{supervisor:?}");
    assert!(
        text(&supervisor.stderr).contains("missing supervisor spec"),
        "{supervisor:?}"
    );
    assert!(child.status.success(), "{child:?}");
    for (output, what) in [
        (&gate, "__worker-gate"),
        (&supervisor, "__assignment-supervisor"),
        (&child, "storage-qualification-child"),
    ] {
        assert_not_refused(output, what);
    }
}

/// As any other user `--json` is clap's to judge: where no command takes it, it is a usage error
/// (exit 2), and where one does, the command runs.
#[test]
fn root_refusal_leaves_json_to_clap() {
    let dir = tempfile::tempdir().unwrap();
    let bare = cedegrid(dir.path(), &["--json"]);
    let run = cedegrid(dir.path(), &["run", "--json", "--help"]);
    if root() {
        assert_refused(&bare, true, "--json");
        return assert_refused(&run, true, "run --json --help");
    }
    assert_eq!(bare.status.code(), Some(2), "{bare:?}");
    assert!(text(&bare.stderr).contains("'--json'"), "{bare:?}");
    assert!(run.status.success(), "{run:?}");
    assert_not_refused(&bare, "--json");
    assert_not_refused(&run, "run --json --help");
}

/// As root, commands that would otherwise start work refuse before anything starts, with and
/// without `--json`; a `--json` after `--` is the command's own. As any other user there is
/// nothing to check here.
#[test]
fn root_refusal_as_root_refuses_before_anything_starts() {
    if !root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let commands: [&[&str]; 6] = [
        &[],
        &["run", "--", "true"],
        &["doctor"],
        &["agent", "--local"],
        &["setup", "script.sh"],
        &["system", "status"],
    ];
    for args in commands {
        assert_refused(&cedegrid(dir.path(), args), false, &args.join(" "));
        let mut json = vec!["--json"];
        json.extend_from_slice(args);
        assert_refused(&cedegrid(dir.path(), &json), true, &json.join(" "));
    }
    for command in HIDDEN {
        assert_refused(&cedegrid(dir.path(), &[command]), false, command);
    }
    let own = cedegrid(dir.path(), &["run", "--", "tool", "--json"]);
    assert_refused(&own, false, "run -- tool --json");
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

/// T090: the CI step runs every command `--help` lists and every hidden one under `sudo -n`, never
/// the broker's own, and expects exactly the contract's line and exit 3.
#[test]
fn root_refusal_ci_step_covers_every_command() {
    let workflow = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/ci.yml"),
    )
    .unwrap();
    let start = workflow
        .find("- name: Refuse every command as root")
        .expect("ci.yml has the root refusal step");
    let rest = &workflow[start + 1..];
    let step = &rest[..rest.find("\n      - ").unwrap_or(rest.len())];
    for needed in [
        "sudo -n",
        "--help",
        "awk",
        "--json",
        "runner.os == 'Linux'",
        LINE,
        &root_refusal_line(0, &["--json"]).unwrap(),
        &format!("-eq {ROOT_REFUSAL_EXIT}"),
    ] {
        assert!(step.contains(needed), "{needed} not in the step:\n{step}");
    }
    for command in HIDDEN {
        assert!(step.contains(command), "{command} not in the step:\n{step}");
    }
    assert!(!step.contains(BROKER_SUBCOMMAND), "{step}");
}
