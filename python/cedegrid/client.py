"""Version-one RPC client. Workloads never receive operator credentials."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import ssl
import stat
import math
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid


from .errors import RemoteError, ValidationError, DeadlineExceeded
from .codec import integer, U64_MAX
from .config import endpoint_origin, positive_number, load_client_config
from .transport import MAX_REQUEST_BYTES, encode_request, exchange, remaining


def _validate_int_field(name, value, *, minimum=None, maximum=U64_MAX):
    if type(value) is not int:
        raise ValidationError(f"{name} must be an integer")
    if minimum is not None and value < minimum:
        raise ValidationError(f"{name} out of range")
    if maximum is not None and value > maximum:
        raise ValidationError(f"{name} out of range")
    return value


def _validate_text_field(name, value):
    if type(value) is not str:
        raise ValidationError(f"{name} must be a string")
    if "\x00" in value:
        raise ValidationError(f"{name} cannot include NUL bytes")
    return value


def _resolve_config_tls_path(config_path: Path, value: str | Path) -> Path:
    value = Path(value)
    if value.is_absolute():
        return value
    return config_path.parent.joinpath(value)


#: Task statuses in status replies. ``completed`` and ``cancelled`` are terminal.
TASK_STATUSES = ("queued", "assigned", "completed", "needs_reconciliation", "cancelled")
TERMINAL_TASK_STATUSES = ("completed", "cancelled")
CONTENTION_RESOURCES = ("cpu", "ram", "gpu_compute", "gpu_memory")
CONTENTION_MODES = ("yield_first", "neutral", "performance", "aggressive")
#: The most tasks the coordinator accepts in one job (`submit` in src/coordinator.rs).
MAX_JOB_TASKS = 100_000


def command_task(task_id: str, argv: list[str], cwd: str, *, cpu_millicores: int = 1000,
                 ram_mib: int = 512, gpu_vram_mib: dict[str, int] | None = None,
                 env: dict[str, str] | None = None, replay_safe: bool = False,
                 allocation_class: str = "guaranteed", required_controls: list[str] | None = None,
                 single_process: bool = False, no_escape: bool = False, managed_child_limit: int = 0,
                 input_artifacts: list[dict] | None = None, max_attempts: int | None = None,
                 contention_modes: dict[str, str] | None = None,
                 admit_immediately: bool = False, confirm_admit_immediately: bool = False,
                 unprotected: bool = False, confirm_unprotected: bool = False,
                 threads: str | None = None) -> dict:
    """Build a task; callers must explicitly acknowledge the workload contract."""
    _validate_text_field("task_id", task_id)
    _validate_text_field("cwd", cwd)
    if not task_id or not (cwd.startswith("/") or (len(cwd) > 2 and cwd[1:3] in (":\\", ":/")) or cwd.startswith("\\\\")):
        raise ValidationError("task_id and an absolute target cwd are required")
    for flag, value in (("replay_safe", replay_safe), ("single_process", single_process), ("no_escape", no_escape)):
        if type(value) is not bool: raise ValidationError(f"{flag} must be boolean")
    if type(argv) not in (list, tuple): raise ValidationError("argv must be an explicit list")
    if env is not None:
        if type(env) is not dict: raise ValidationError("env must be a string mapping")
        for key, value in env.items():
            _validate_text_field("env key", key)
            _validate_text_field("env value", value)
            if not key or "=" in key: raise ValidationError("invalid environment key")
    if required_controls is not None and (type(required_controls) is not list or any(type(v) is not str or "\x00" in v for v in required_controls)):
        raise ValidationError("required_controls must be a string array")
    if not argv or allocation_class not in {"guaranteed", "opportunistic"}:
        raise ValidationError("task identity, argv and a valid allocation class are required")
    if any(type(value) is not str for value in argv):
        raise ValidationError("argv items must be strings")
    if any("\x00" in value for value in argv):
        raise ValidationError("argv entries cannot include NUL bytes")
    if not argv[0]:
        raise ValidationError("argv executable name must be non-empty")
    _validate_int_field("cpu_millicores", cpu_millicores, minimum=1)
    _validate_int_field("ram_mib", ram_mib, minimum=1)
    if type(managed_child_limit) is not int or not 0 <= managed_child_limit <= 8 or (
            managed_child_limit and (single_process or not no_escape)):
        raise ValidationError("mediated children require no_escape, single_process=False, and a limit in 1..8")
    if gpu_vram_mib is not None:
        if type(gpu_vram_mib) is not dict:
            raise ValidationError("gpu_vram_mib must be a string-keyed mapping")
        for key, value in gpu_vram_mib.items():
            _validate_text_field("gpu_vram_mib key", key)
            _validate_int_field(f"gpu_vram_mib[{key}]", value, minimum=0)
    task = {"task_id": task_id, "assignment_id": "", "argv": argv, "cwd": cwd,
            "env": env or {}, "resources": {"cpu_millicores": cpu_millicores,
            "ram_mib": ram_mib, "gpu_memory_mib": gpu_vram_mib or {}},
            "replay_safe": replay_safe, "class": allocation_class, "no_escape": no_escape,
            "single_process": single_process, "required_controls": required_controls or [], "allow_fallback": True}
    if max_attempts is not None:
        if type(max_attempts) is not int or not 1 <= max_attempts <= 4294967295:
            raise ValidationError("max_attempts must be a positive explicit reservation bound")
        task["max_attempts"] = max_attempts
    if input_artifacts:
        task["input_artifacts"] = input_artifacts
    if managed_child_limit:
        task["managed_child_limit"] = managed_child_limit
    if contention_modes is not None:
        # Requested per resource; the node's max_mode still caps it.
        if type(contention_modes) is not dict or not contention_modes or any(
                key not in CONTENTION_RESOURCES or value not in CONTENTION_MODES
                for key, value in contention_modes.items()):
            raise ValidationError("contention_modes must map resources to modes")
        task["contention"] = {"modes": dict(contention_modes)}
    # 006: each option is sent only with its confirmation; the launching agent still checks the
    # host's allowance for unprotected. On Yield First or Neutral work an option has no effect.
    for name, value, confirm in (("admit_immediately", admit_immediately, confirm_admit_immediately),
                                 ("unprotected", unprotected, confirm_unprotected)):
        if type(value) is not bool or type(confirm) is not bool:
            raise ValidationError(f"{name} and confirm_{name} must be booleans")
        if not value:
            continue
        if not confirm:
            code = "ERR_CEDEGRID_ADMIT_CONFIRMATION" if name == "admit_immediately" else "ERR_CEDEGRID_UNPROTECTED_CONFIRMATION"
            raise ValidationError(f"{code}: confirm_{name} is missing")
        task.setdefault("contention", {"modes": {}})[name] = {
            "confirmed": True, "requested_unix_ms": int(time.time() * 1000)}
    # 003 FR-061: the agent sets the thread-count variables the run does not set itself.
    if threads is not None:
        if threads != "auto":
            raise ValidationError("threads must be 'auto' or None")
        task["threads"] = threads
    return task


class _TransferPacer:
    """Per-client aggregate application-byte pacing with 10% framing headroom.

    Counts serialized request and response bytes, including hexadecimal expansion.
    This is not kernel traffic shaping and cannot measure TLS retransmissions.
    """
    def __init__(self, bytes_per_second, *, clock=time.monotonic, sleep=time.sleep):
        if type(bytes_per_second) is not int or not 0 <= bytes_per_second <= U64_MAX:
            raise ValidationError("max_transfer_bytes_per_second must be finite and positive")
        self.rate = bytes_per_second * 0.9
        self.clock, self.sleep = clock, sleep
        self.lock, self.next = threading.Lock(), 0.0

    def account(self, byte_count, *, deadline=None):
        if byte_count <= 0 or self.rate == 0:
            return
        with self.lock:
            now = self.clock()
            next_time = max(now, self.next) + byte_count / self.rate
            delay = next_time - now
            if deadline is not None and delay >= remaining(deadline):
                raise DeadlineExceeded("RPC deadline expires while pacing")
            self.next = next_time
        self.sleep(delay)


class Client:
    def __init__(self, endpoint: str, *, ca: str | Path, certificate: str | Path,
                 private_key: str | Path, timeout: float = 15.0,
                 max_transfer_bytes_per_second: float = 10 * 1024 * 1024):
        self.url = endpoint_origin(endpoint) + "/v1/rpc"
        self.timeout = positive_number(timeout, "timeout")
        self.pacer = _TransferPacer(max_transfer_bytes_per_second)
        self._request_lock = threading.Lock()
        self.context = ssl.create_default_context(cafile=str(ca))
        self.context.minimum_version = ssl.TLSVersion.TLSv1_2
        self.context.load_cert_chain(str(certificate), str(private_key))

    @classmethod
    def from_config(cls, path: str | Path) -> "Client":
        return cls(**load_client_config(path))

    def request(self, op: str, **payload) -> dict:
        _validate_text_field("op", op)
        if "op" in payload:
            raise ValidationError("payload cannot override the operation")
        deadline = time.monotonic() + self.timeout
        if not self._request_lock.acquire(timeout=remaining(deadline)):
            raise DeadlineExceeded("RPC deadline expired in client queue")
        try:
            return exchange(self, op, payload, deadline)
        finally:
            self._request_lock.release()

    def status_page(self, collection: str, *, job_id=None, node_id=None, pool_id=None, limit=100, cursor=None) -> dict:
        _validate_int_field("limit", limit, minimum=1, maximum=1000)
        return self.request("status_page", collection=collection, job_id=job_id, node_id=node_id,
                            pool_id=pool_id, limit=limit, cursor=cursor)

    def iter_status(self, collection: str, **filters):
        """Traverse a fixed high-water bound; cursor errors are never restarted."""
        cursor = filters.pop("cursor", None)
        while True:
            page = self.status_page(collection, cursor=cursor, **filters)
            yield from page["items"]
            next_cursor = page.get("next_cursor")
            if next_cursor is None: return
            if type(next_cursor) is not str or not next_cursor or next_cursor == cursor:
                raise RemoteError("status cursor did not advance", code="ERR_CEDEGRID_PROTOCOL")
            cursor = next_cursor

    def put_pool(self, pool_id: str, node_ids: list[str], *, max_workers: int,
                 min_workers: int = 0, allocation_class: str = "guaranteed") -> dict:
        return self.request("put_pool", pool={"pool_id": pool_id, "node_ids": node_ids,
            "class": allocation_class, "min_workers": min_workers, "max_workers": max_workers})

    def submit(self, job_id: str, pool_id: str, tasks: list[dict], *, priority: int = 0) -> dict:
        return self.request("submit", job={"job_id": job_id, "pool_id": pool_id, "priority": priority, "tasks": tasks})

    def submit_batch(self, job_id: str, pool_id: str, tasks: list[dict], *, priority: int = 0) -> dict:
        """Submit many independent tasks as one job, in one request.

        The job is one coordinator commit, so the agent receives the whole burst at once. The
        batch is checked here before anything is sent; the coordinator accepts or refuses the
        whole job.
        """
        for name, value in (("job_id", job_id), ("pool_id", pool_id)):
            if type(value) is not str or not value or "\x00" in value:
                raise ValidationError(f"{name} must be nonempty text without NUL")
        if type(tasks) not in (list, tuple):
            raise ValidationError("tasks must be a list of command_task tasks")
        if not tasks:
            raise ValidationError("a batch needs at least one task")
        if len(tasks) > MAX_JOB_TASKS:
            raise ValidationError(f"a batch holds at most {MAX_JOB_TASKS} tasks")
        seen = set()
        for task in tasks:
            task_id = task.get("task_id") if type(task) is dict else None
            if type(task_id) is not str or not task_id:
                raise ValidationError("each batch task must be a command_task task with a task ID")
            if task_id in seen:
                raise ValidationError(f"task ID {task_id} appears more than once in the batch")
            seen.add(task_id)
        job = {"job_id": job_id, "pool_id": pool_id, "priority": priority, "tasks": list(tasks)}
        size = len(encode_request("submit", {"job": job}))
        if size > MAX_REQUEST_BYTES:
            raise ValidationError(f"batch request is {size} bytes, over the 3 MiB RPC limit; split it into smaller jobs")
        return self.request("submit", job=job)

    def status(self, job_id: str | None = None) -> dict:
        return self.request("status", job_id=job_id)

    def cancel(self, job_id: str) -> dict:
        """Cancel a job: queued tasks end at once, running ones after their drain.

        Cancellation is terminal; a cancelled job's tasks cannot be resumed.
        """
        return self.request("cancel", job_id=job_id)

    def drain_node(self, node_id: str, drain: bool = True) -> dict:
        return self.request("drain_node", node_id=node_id, drain=drain)

    def result(self, task_id: str) -> dict | None:
        return self.request("get_result", task_id=task_id)["submission"]

    def resume(self, task_id: str, *, side_effects_reconciled: bool = False) -> dict:
        """Retry after proven release; unsafe side effects require explicit acknowledgement."""
        return self.request("retry", task_id=task_id, confirm_side_effects_reconciled=side_effects_reconciled)

    def upload(self, path: Path, assignment_id: str, generation: int) -> dict:
        path = Path(path)
        integer(generation, "generation", 1, (1 << 63) - 1)
        digest = hashlib.sha256()
        with path.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        artifact = {"sha256": digest.hexdigest(), "size": path.stat().st_size}
        reply = self.request("begin_upload", assignment_id=assignment_id, generation=generation, artifact=artifact)
        upload_id, offset = _upload_reply(reply)
        if not 0 <= offset <= artifact["size"]:
            raise RemoteError("invalid resumable upload offset")
        with path.open("rb") as stream:
            stream.seek(offset)
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                reply = self.request("upload_chunk", upload_id=upload_id, offset=offset, data_hex=chunk.hex())
                offset += len(chunk)
                if _upload_reply(reply)[1] != offset:
                    raise RemoteError("upload offset mismatch")
        committed = self.request("commit_upload", upload_id=upload_id).get("artifact")
        if type(committed) is not dict:
            raise RemoteError("invalid upload reply")
        return committed

    def download(self, artifact: dict, destination: Path, *, durability="strict") -> Path:
        from .worker import durable_mkdir, sync_directory
        from .errors import DownloadUncertain
        if durability not in ("strict", "portable"):
            raise ValidationError("download durability must be strict or portable")
        if durability == "strict" and os.name == "nt":
            raise ValidationError("strict download durability is unavailable on Windows; explicitly select portable")
        _validate_int_field("artifact size", artifact["size"], minimum=0)
        if type(artifact["sha256"]) is not str or len(artifact["sha256"]) != 64 or any(c not in "0123456789abcdef" for c in artifact["sha256"]):
            raise ValidationError("artifact SHA256 must be lowercase hexadecimal")
        destination = Path(destination)
        durable_mkdir(destination.parent, durability=durability)
        operation_id = uuid.uuid4().hex
        temporary = destination.with_name("." + destination.name + "." + operation_id + ".download")
        digest = hashlib.sha256()
        offset = 0
        try:
            # 0644 whatever the umask: a group-writable copy would not match itself on the next
            # download of the same artifact.
            descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0), 0o644)
            with os.fdopen(descriptor, "wb") as stream:
                while offset < artifact["size"]:
                    reply = self.request("read_artifact", sha256=artifact["sha256"], offset=offset, max_bytes=min(1024 * 1024, artifact["size"] - offset))
                    try: chunk = bytes.fromhex(reply.get("data_hex"))
                    except (TypeError, ValueError) as cause: raise RemoteError("invalid artifact chunk", cause=cause) from cause
                    if not chunk or offset + len(chunk) > artifact["size"]:
                        raise RemoteError("invalid artifact chunk")
                    stream.write(chunk)
                    digest.update(chunk)
                    offset += len(chunk)
                stream.flush()
                os.fsync(stream.fileno())
            if digest.hexdigest() != artifact["sha256"]:
                raise RemoteError("artifact integrity failure")
            published = False
            try:
                try:
                    os.link(temporary, destination)
                    published = True
                except FileExistsError:
                    if not _same_content(destination, artifact["sha256"]):
                        raise ValidationError("immutable download conflict")
                temporary.unlink()
                if durability == "strict":
                    sync_directory(destination.parent)
            except OSError as cause:
                if published:
                    raise DownloadUncertain(destination, operation_id, artifact["sha256"], cause=cause) from cause
                raise
        finally:
            try: temporary.unlink(missing_ok=True)
            except OSError: pass
        return destination


def _upload_reply(reply):
    """The upload ID and offset of an upload reply, checked for their types."""
    upload_id, offset = reply.get("upload_id"), reply.get("offset")
    if type(upload_id) is not str or type(offset) is not int:
        raise RemoteError("invalid upload reply")
    return upload_id, offset


def _same_content(destination, sha256):
    """Whether an existing destination is this account's own regular file with that content.

    The file is opened once without following a link and checked and hashed through that
    descriptor, so what is checked is what is read. A file another account owns or may write
    is refused: it could change after the check.
    """
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    try: descriptor = os.open(destination, flags)
    except OSError: return False
    try:
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode):
            return False
        if hasattr(os, "getuid") and (info.st_uid != os.getuid() or info.st_mode & 0o022):
            return False
        digest = hashlib.sha256()
        for chunk in iter(lambda: os.read(descriptor, 1024 * 1024), b""):
            digest.update(chunk)
    except OSError:
        return False
    finally:
        os.close(descriptor)
    return digest.hexdigest() == sha256


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args, **_kwargs):
        raise RemoteError("RPC redirects are forbidden")
