# Contract: Everyday CLI commands

Every command accepts `--json`. It then prints one JSON object (or one per line for `logs -f`
and `top --json --follow`) and no other text on stdout. Errors go to stderr as
`{"error": {"code": "...", "message": "..."}}` with a nonzero exit code.

Text output follows the project's terminal rules: a plain title line, then labeled lines or
aligned columns. No line joins its parts with a middle dot (U+00B7) or a similar decorative
separator (user, 2026-11-26).

Every command, the hidden supervisor commands included, refuses at effective UID 0 (FR-082): one
line on stderr saying to run the same command as the user without `sudo`, or with `--json` the
error object with code `ERR_CEDEGRID_ROOT`, and exit 3.

## `cedegrid run [options] <script> [args...]` and `cedegrid run [options] -- <command...>`
- Options: one flag per task-schema field ([task-schema.md](task-schema.md)), plus:
  - `--from-json <file>`: the existing job JSON, a task as the SDKs build it or a job with
    exactly one task; flags override its fields, and its fields override a per-job entry. A
    command given on the line replaces the job's and runs in the current directory; otherwise
    the job's command runs in the job's `cwd`. `task_id` and `assignment_id` are the agent's.
    A job with more than one task or with input artifacts, and `--save` beside it, exit 3;
  - `-p NAME`, `--no-setup`, `--save`, `--save-env`, `--explain`;
  - `--gpu N|auto`, `--threads auto`, `--tty`, `-d`, `--require-containment`. `--gpu N` takes
    device N in NVML order, `--gpu auto` the device with the most free memory whose use is
    known; `--gpu-vram-mib MIB` sets what is reserved on it (0 by default), and no fitting
    device exits 3.
  - The schema's 004 and 006 fields keep the SDK's names: `--mode`, `--unprotected` with
    `--confirm-unprotected`, `--admit-immediately` with `--confirm-admit-immediately`. `--save`
    never stores either opt-in (004 `ERR_CEDEGRID_UNPROTECTED_NOT_STORABLE`).
- Prints, in order:
  - the one-line per-job notice when an entry applies;
  - one line saying whether the run went to this account's System mode agent or a local
    rootless one (FR-040);
  - the one-line Tracked notice when the run is Tracked;
  - the output tail;
  - once the run ends in the foreground, the summary: how it ended, and when it had a
    single-core bottleneck, that bottleneck's message (FR-060).
- Exit codes: the job's exit code once it ends in the foreground, or 128 plus the signal that
  ended it; 0 after `-d`; 3 when refused (`--require-containment`, invalid flags); 4 when the
  agent cannot start; 130 when the user leaves the viewer.
- Ctrl-C in the viewer: the first stops the run as `stop` does and shows it drain, the second
  ends it at once as `stop --force` does, and the third leaves the viewer while the agent
  finishes the stop.
- `--explain`: prints each effective value with its source and exits without starting, unless
  combined with a run (`--explain --` prints, then runs). A command from `--from-json` alone
  does not count: `--explain --from-json job.json` prints and starts nothing.
- `--json`: `{"run_id", "control_level", "control_reason", "effective": [...], "log"}`, and in
  the foreground also `state`, `exit_code`, `signal` and `bottleneck` (the flag, or null); `log` is
  the run's log directory (data-model Run), null with `-d` when the first attempt has not
  started yet.

## `cedegrid ps`
- Lists own runs: id, state, control level, modes, CPU, RAM, GPU, step and reason, and flags
  (starved with duration, below fair share with reason, bottleneck with causes, possibly
  misdirected affinity changes with their thread IDs).
- `--json`: `{"runs": [Run]}` (see [data-model.md](../data-model.md)).

## `cedegrid logs <run> [-f]`
- Prints the log, then follows it with `-f`. The run is unaffected when the viewer exits.

## `cedegrid stop <run> [--force]`
- Drains, then ends the run after the drain timeout. `--force` skips the drain. It acts through
  verified processes only, and refuses another user's run (exit 3).

## `cedegrid top [--json [--follow]]`
- A live view of host resources, own runs and the reason for each step, refreshed every monitor
  interval. `--json` prints one snapshot; `--follow` prints one per interval.

## `cedegrid setup <script>` and `cedegrid setup [options] -- <command...>`
- The per-job setup interface (FR-020, FR-026). Floors, the node cap and margins are shown
  read-only. With flags instead of a terminal, it writes the entry non-interactively, as 001's
  setup does.
- It writes `./cedegrid.toml` under `[run."<key>"]`, or `[run."<key>".profiles.NAME]` with
  `-p NAME`, keeping comments, and refuses a file that holds `config_version`.
- Flags: `--mode RESOURCE=MODE` (`default` removes it), `--cpu-millicores`, `--ram-mib`,
  `--gpu-vram-mib`, `--allocation-class`, `--max-attempts`, `--threads auto` and
  `--env NAME[=VALUE]`, whose value is kept only with `--save-env`. The host-wide flags
  (`--default-mode`, `--max-mode`, the floors, `--margin`, `--set` and the rest) exit 2 with
  `ERR_CEDEGRID_ARGUMENT`; per-job flags without a script do too.
- `--json`: `{"written", "path", "entry", "choices", "exceptions"}`, where `entry` names the
  table and `choices` maps each edited key, dotted from `run`, to its new value or `null`.

## `cedegrid doctor`
- One line per check: `✓` or `✗` (`[ok]` or `[fail]` with `NO_COLOR`), the check, and a fix hint
  on failure; `-` (`[n/a]`) marks a check this platform cannot provide, with no fix, and in JSON
  `"platform_limit": true`. Checks include the user it runs as (the `user` check, ID and not
  root, FR-082), the control level and its reason, the state storage with its file system,
  per-user evidence availability and GPU telemetry.
- `--text` says everything in words, without catalog codes. `--text --verbose` adds the codes,
  the legacy GPU keys, the available steps, the node-wide reasons, the CPU pressure line, the
  derived settings and how descendants are found.
- With no `--config`, and no `./cedegrid.toml` or one that holds only per-job entries, `doctor`,
  `observe` and `executions` read what `run` uses: this account's local agent settings
  (`~/.config/cedegrid/cedegrid.toml` over the local defaults), else the defaults. A
  configuration named with `--config` and missing is still an error (T623).
