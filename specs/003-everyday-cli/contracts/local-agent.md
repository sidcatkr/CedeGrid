# Contract: the local agent socket

## Location and access
- Socket: `$XDG_RUNTIME_DIR/cedegrid/agent.sock`, else `$HOME/.local/state/cedegrid/agent.sock`.
- The directory has mode 0700 and is owned by the user. The agent refuses to listen otherwise,
  and checks the peer's UID (`SO_PEERCRED`) on every connection, refusing any other user.
- One agent per user per host: the agent holds the namespace lifetime lock for its life.
- State: `~/.local/state/cedegrid/state` unless the configuration names `state_dir`. Where that
  default is on FUSE and the nearest existing directory is on exactly one mergerfs branch
  (`user.mergerfs.allpaths`) on a local disk, the state is kept at the same place on that
  branch, so it shows at the default path in the union. Otherwise opening it is refused with a
  message that names the file system type, such as `fuse.mergerfs`.

## Lifecycle
1. `run` connects. If nothing listens and the lock is free, it starts `cedegrid agent --local`
   in a new session and waits up to 3 s for the socket.
2. In System mode the account's unit runs a configured cluster agent, which does not serve the
   socket in 0.3.0; `run` then starts a rootless local agent beside it, with its own state.
   Without a cluster configuration the unit holds its cgroups (005 T022) and binds the home state
   socket; when a client waits on it, the unit starts the local agent inside itself with the
   listening socket handed down (`agent --local --listen-fd 3`), so its runs get the unit's jobs
   cgroup and the System mode level (Q1). That agent leaves the socket file to the unit when it
   idles out, and the unit starts it again for the next client. An agent that ends at start
   gets the waiting clients closed, and the unit tries again after 10 s. `run`, `ps`, `logs` and
   `stop` look at the runtime socket, then the home state one.
3. A local agent exits after `local.idle_exit_s` (default 600) with no runs, in a unit too. A
   cluster agent never idles out.
4. Where the host gives the Full level, a local agent first runs itself in a new delegated scope
   of the user's service manager, and its runs' cgroups go under that scope (research R2). Its
   level stays the same for its life.

## Requests (one JSON object per line; one response per request)
| Request | Response |
|---|---|
| `{"op":"run","task":{…},"env":{…},"tty":bool}` | `{"run_id", "control_level", "control_reason"}` or an error. `env` is used at launch and never stored. |
| `{"op":"level"}` | `{"control_level","control_reason","contenders_share_cgroup"}`: the level this agent's launches get. `run` asks it before it submits, and treats an agent that does not answer it as Tracked. |
| `{"op":"ps"}` | `{"runs":[Run]}`: each run's `run_id`, `state`, `exit_code`, `signal`, `log` (its latest attempt's directory, holding `stdout.log`, `stderr.log` and their rotated files, or null before its first attempt), `thread_identity` (`thread_pidfd` or `proc_start_time` on Linux, null elsewhere), `control_level` and `control_reason` (the agent's), and while it is not over, from the agent's last interval: `modes`, `usage` (`cpu_millicores`, `ram_mib`, `gpu_memory_mib`) or null, `usage_unknown`, `steps` (`resource`, `step`, `code`, `target`), `granted_cores` and `flags` (`{"kind": "bottleneck" \| "starved" \| "own_affinity" \| "possibly_misdirected", ...}`). An ended run's `flags` hold the last bottleneck flag it had, if any, as `logs`' `bottleneck` does, while this agent runs (FR-060). |
| `{"op":"logs","run_id","stdout_offset","stderr_offset","stdout_file"?,"stderr_file"?}` | `{"run_id","log","bottleneck","state","exit_code","signal","ended","stdout","stderr","stdout_offset","stderr_offset","stdout_file","stderr_file","stdout_lost","stderr_lost"}`: at most 64 KiB of each stream past its position, and the position to ask from next. A stream's files rotate (`logs.max_bytes`, `logs.keep`): a position is a kept file, named by its inode in `*_file`, and the offset in it. A read goes on through newer files in order; `*_lost` is true when rotation removed that file before it was read, and the read starts at the oldest kept file. A request sends `*_file` only as an earlier reply gave it. Without it, offset 0 starts at the oldest kept file, and another offset is in the current file; if the current file is shorter, the rest of `.1` comes first. `logs -f` and the `run` viewer ask again until `ended` and nothing new comes. |
| `{"op":"stop","run_id","force":bool}` | `{"run_id","state":"draining"}`; `run_id` may be a unique prefix, with or without `run-`, as for `logs`. |
| `{"op":"top"}` | `{"interval_ms","observed_at_unix_ms","control_level","control_reason","host","runs","reasons"}`: `host` holds `cpu_capacity_millicores`, `cpu_busy_millicores`, `ram_total_mib`, `ram_available_mib` and `gpus` (`uuid`, `memory_total_mib`, `memory_used_mib`, `utilization_percent`); `runs` as for `ps`; `reasons` the decision's `{code,text}`. `observed_at_unix_ms` and `host` are null before the agent's first interval. `top --follow` asks again each `interval_ms`. |

The `task` of a `run` request carries `core_lever: true`: the run gives CPU back by the cores it
may use instead of by pauses (FR-043). Only a local agent on Linux at the Tracked level honors
it, with the cores it may use, those nearest the run's GPUs first; a cluster agent ignores it,
so SDK and cluster tasks keep pauses.

`run --explain` works out the effective values on the client (`run::scope`), so the agent has
no `explain` request.

Requests for a run owned by another user cannot occur (the peer check refuses the connection),
and a run ID is resolved only within this agent's state.
