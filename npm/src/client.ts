import * as https from 'node:https';
import { readFileSync, createReadStream, constants as fsConstants, promises as fs } from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { createHash, randomUUID } from 'node:crypto';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';
import { parseJson, stringifyJson, protocolValue, integer, IntegerInput, JsonValue, I64_MAX } from './codec';
import { ClientOptions, endpointOrigin, loadClientConfig, positiveNumber } from './config';
import { CedeGridError, DeadlineExceeded, DownloadUncertain, RemoteError, ValidationError } from './errors';
async function syncDirectory(path: string): Promise<void> {
    const directory = await fs.open(path, 'r');
    try { await directory.sync(); } finally { await directory.close(); }
}
/**
 * Whether an existing destination is this account's own regular file with that content. The
 * file is opened once without following a link and checked and hashed through that handle, so
 * what is checked is what is read. A file another account owns or may write is refused: it
 * could change after the check.
 */
async function sameContent(destination: string, sha256: string): Promise<boolean> {
    let handle;
    try {
        handle = await fs.open(destination, fsConstants.O_RDONLY | (fsConstants.O_NOFOLLOW ?? 0) | (fsConstants.O_NONBLOCK ?? 0));
    }
    catch {
        return false;
    }
    try {
        const info = await handle.stat();
        if (!info.isFile())
            return false;
        if (typeof process.getuid === 'function' && (info.uid !== process.getuid() || (info.mode & 0o022) !== 0))
            return false;
        const hash = createHash('sha256');
        for await (const chunk of handle.createReadStream({ autoClose: false }))
            hash.update(chunk);
        return hash.digest('hex') === sha256;
    }
    finally {
        await handle.close().catch(() => { });
    }
}
async function downloadDirectory(path: string, strict: boolean): Promise<void> {
    const missing: string[] = [];
    let cursor = path;
    for (;;) {
        try {
            if (!(await fs.stat(cursor)).isDirectory())
                throw new ValidationError('download parent must be a directory');
            break;
        } catch (cause) {
            if ((cause as NodeJS.ErrnoException).code !== 'ENOENT') throw cause;
            missing.push(cursor);
            const parent = dirname(cursor);
            if (parent === cursor) throw cause;
            cursor = parent;
        }
    }
    for (const directory of missing.reverse()) {
        try { await fs.mkdir(directory); }
        catch (cause) { if ((cause as NodeJS.ErrnoException).code !== 'EEXIST') throw cause; }
        if (strict) { await syncDirectory(directory); await syncDirectory(dirname(directory)); }
    }
}
export type RpcReply = Record<string, any>;
/** Task statuses in status replies. `completed` and `cancelled` are terminal. */
export const TASK_STATUSES = ['queued', 'assigned', 'completed', 'needs_reconciliation', 'cancelled'] as const;
export type TaskStatus = typeof TASK_STATUSES[number];
export const TERMINAL_TASK_STATUSES: readonly TaskStatus[] = ['completed', 'cancelled'];
export type StatusCollection = 'tasks' | 'jobs' | 'pools' | 'nodes' | 'allocations' | 'pool_nodes' | 'reported_allocations' | 'unrecognized_allocations';
export interface StatusFilters {
    jobId?: string;
    nodeId?: string;
    poolId?: string;
    limit?: IntegerInput;
    cursor?: string;
}
export interface Artifact {
    sha256: string;
    size: bigint;
}
export interface CommandOptions {
    cpuMillicores?: IntegerInput;
    ramMib?: IntegerInput;
    gpuVramMib?: Record<string, IntegerInput>;
    env?: Record<string, string>;
    replaySafe?: boolean;
    allocationClass?: 'guaranteed' | 'opportunistic';
    requiredControls?: string[];
    singleProcess?: boolean;
    noEscape?: boolean;
    managedChildLimit?: IntegerInput;
    inputArtifacts?: JsonValue[];
    maxAttempts?: IntegerInput;
    /** Requested mode per resource; the node's max_mode still caps it. */
    contentionModes?: Partial<Record<ContentionResource, ContentionMode>>;
    /** Admit immediately for this submission (006); needs the confirmation too. */
    admitImmediately?: boolean;
    /** The second explicit confirmation for admit immediately. */
    confirmAdmitImmediately?: boolean;
    /** Unprotected for this submission (006); needs the confirmation and the host's allowance. */
    unprotected?: boolean;
    /** The second explicit confirmation for unprotected. */
    confirmUnprotected?: boolean;
    /** With 'auto', the agent sets OpenMP, MKL and OpenBLAS thread counts to the CPUs the run may use at launch (003 FR-061). */
    threads?: 'auto';
}
/** The task schema's fields as `commandTask` takes them (003 FR-060): its three arguments, then
 * every `CommandOptions` key. The type check below fails to compile when the two drift apart. */
export const COMMAND_TASK_FIELDS = ['taskId', 'argv', 'cwd', 'cpuMillicores', 'ramMib', 'gpuVramMib', 'env', 'replaySafe',
    'allocationClass', 'requiredControls', 'singleProcess', 'noEscape', 'managedChildLimit', 'inputArtifacts', 'maxAttempts',
    'contentionModes', 'admitImmediately', 'confirmAdmitImmediately', 'unprotected', 'confirmUnprotected', 'threads'] as const;
type ListedOption = Exclude<typeof COMMAND_TASK_FIELDS[number], 'taskId' | 'argv' | 'cwd'>;
const optionsListed: Exclude<keyof CommandOptions, ListedOption> extends never ? true : false = true;
const listedOptionsExist: Exclude<ListedOption, keyof CommandOptions> extends never ? true : false = true;
void optionsListed; void listedOptionsExist;
export const CONTENTION_RESOURCES = ['cpu', 'ram', 'gpu_compute', 'gpu_memory'] as const;
export const CONTENTION_MODES = ['yield_first', 'neutral', 'performance', 'aggressive'] as const;
export type ContentionResource = typeof CONTENTION_RESOURCES[number];
export type ContentionMode = typeof CONTENTION_MODES[number];
/** The most tasks the coordinator accepts in one job (`submit` in src/coordinator.rs). */
export const MAX_JOB_TASKS = 100000;
/** The largest RPC request body the coordinator accepts. */
export const MAX_REQUEST_BYTES = 3 * 1024 * 1024;
/** The exact body `request` sends for this operation. */
function requestBody(op: string, payload: Record<string, unknown>): Buffer {
    return Buffer.from(stringifyJson(protocolValue({ op, ...payload })));
}
export function textField(value: unknown, name: string, nonempty = false): asserts value is string { if (typeof value !== 'string' || value.includes('\0') || (nonempty && !value))
    throw new ValidationError(`${name} must be ${nonempty ? 'nonempty ' : ''}text without NUL`); }
export function argvField(argv: unknown): asserts argv is string[] { if (!Array.isArray(argv) || !argv.length)
    throw new ValidationError('argv must be an explicit nonempty string array'); argv.forEach(v => textField(v, 'argv')); textField(argv[0], 'executable', true); }
export function commandTask(taskId: string, argv: string[], cwd: string, options: CommandOptions = {}): Record<string, JsonValue> {
    textField(taskId, 'taskId', true);
    argvField(argv);
    textField(cwd, 'cwd', true);
    if (!/^(\/|[A-Za-z]:[\\/]|\\\\)/.test(cwd))
        throw new ValidationError('cwd must be absolute for the executing platform');
    for (const key of ['replaySafe', 'singleProcess', 'noEscape'] as const)
        if (options[key] !== undefined && typeof options[key] !== 'boolean')
            throw new ValidationError(`${key} must be boolean`);
    const childLimit = integer(options.managedChildLimit ?? 0n, 'managedChildLimit', 0n, 8n);
    if (childLimit && (options.singleProcess || !options.noEscape))
        throw new ValidationError('managed children require noEscape and singleProcess=false');
    const allocationClass = options.allocationClass ?? 'guaranteed';
    if (!['guaranteed', 'opportunistic'].includes(allocationClass))
        throw new ValidationError('invalid allocation class');
    const env = options.env ?? {};
    for (const [k, v] of Object.entries(env)) {
        textField(k, 'env key', true);
        textField(v, 'env value');
        if (k.includes('='))
            throw new ValidationError('invalid env key');
    }
    const controls = options.requiredControls ?? [];
    controls.forEach(v => textField(v, 'requiredControls'));
    const gpu: Record<string, bigint> = {};
    for (const [k, v] of Object.entries(options.gpuVramMib ?? {})) {
        textField(k, 'GPU key');
        Object.defineProperty(gpu, k, { value: integer(v, 'GPU memory'), enumerable: true });
    }
    const result: Record<string, JsonValue> = { task_id: taskId, assignment_id: '', argv: [...argv], cwd, env, resources: { cpu_millicores: integer(options.cpuMillicores ?? 1000n, 'cpuMillicores', 1n), ram_mib: integer(options.ramMib ?? 512n, 'ramMib', 1n), gpu_memory_mib: gpu }, replay_safe: options.replaySafe ?? false, class: allocationClass, no_escape: options.noEscape ?? false, single_process: options.singleProcess ?? false, required_controls: controls, allow_fallback: true };
    if (childLimit)
        result.managed_child_limit = childLimit;
    if (options.maxAttempts !== undefined)
        result.max_attempts = integer(options.maxAttempts, 'maxAttempts', 1n, 4294967295n);
    if (options.inputArtifacts)
        result.input_artifacts = options.inputArtifacts;
    if (options.contentionModes !== undefined) {
        const modes = options.contentionModes;
        const entries = typeof modes === 'object' && modes !== null && !Array.isArray(modes) ? Object.entries(modes) : [];
        if (!entries.length || entries.some(([k, v]) => !(CONTENTION_RESOURCES as readonly string[]).includes(k) || !(CONTENTION_MODES as readonly unknown[]).includes(v)))
            throw new ValidationError('contentionModes must map resources to modes');
        result.contention = { modes: Object.fromEntries(entries) as Record<string, string> };
    }
    // 006: each option is sent only with its confirmation; the launching agent still checks the
    // host's allowance for unprotected. On Yield First or Neutral work an option has no effect.
    const runOptions: [string, unknown, unknown, string][] = [
        ['admit_immediately', options.admitImmediately ?? false, options.confirmAdmitImmediately ?? false, 'ERR_CEDEGRID_ADMIT_CONFIRMATION'],
        ['unprotected', options.unprotected ?? false, options.confirmUnprotected ?? false, 'ERR_CEDEGRID_UNPROTECTED_CONFIRMATION'],
    ];
    for (const [name, value, confirmed, code] of runOptions) {
        if (typeof value !== 'boolean' || typeof confirmed !== 'boolean')
            throw new ValidationError(`${name} and confirm_${name} must be booleans`);
        if (!value)
            continue;
        if (!confirmed)
            throw new ValidationError(`${code}: confirm_${name} is missing`);
        const contention = (result.contention ??= { modes: {} }) as Record<string, unknown>;
        contention[name] = { confirmed: true, requested_unix_ms: Date.now() };
    }
    // 003 FR-061: the agent sets the thread-count variables the run does not set itself.
    if (options.threads !== undefined) {
        if (options.threads !== 'auto')
            throw new ValidationError("threads must be 'auto' or absent");
        result.threads = options.threads;
    }
    return result;
}
export class Client {
    readonly url: URL;
    readonly timeoutSeconds: number;
    readonly maxTransferBytesPerSecond: bigint;
    private readonly tls: {
        ca: Buffer;
        cert: Buffer;
        key: Buffer;
    };
    private nextPace = 0;
    constructor(endpoint: string, options: ClientOptions) {
        this.url = new URL(endpointOrigin(endpoint) + '/v1/rpc');
        this.timeoutSeconds = positiveNumber(options.timeoutSeconds ?? 15, 'timeoutSeconds');
        this.maxTransferBytesPerSecond = integer(options.maxTransferBytesPerSecond ?? 10485760n, 'maxTransferBytesPerSecond');
        const load = (value: string | Buffer) => Buffer.isBuffer(value) ? value : readFileSync(value);
        this.tls = { ca: load(options.ca), cert: load(options.certificate), key: load(options.privateKey) };
    }
    static fromConfig(path: string): Client { const { endpoint, ...options } = loadClientConfig(path); return new Client(endpoint, options); }
    private async pace(bytes: number, deadline: number): Promise<void> {
        if (this.maxTransferBytesPerSecond === 0n || bytes <= 0)
            return;
        const now = performance.now();
        const next = Math.max(now, this.nextPace) + 1000 * bytes / (Number(this.maxTransferBytesPerSecond) * 0.9);
        if (next >= deadline)
            throw new DeadlineExceeded('RPC deadline expires while pacing');
        this.nextPace = next;
        await delay(next - now);
        if (performance.now() >= deadline)
            throw new DeadlineExceeded();
    }
    async request(op: string, payload: Record<string, unknown> = {}): Promise<RpcReply> {
        const deadline = performance.now() + this.timeoutSeconds * 1000;
        textField(op, 'op', true);
        if ('op' in payload)
            throw new ValidationError('payload cannot override operation');
        const body = requestBody(op, payload);
        if (body.length > MAX_REQUEST_BYTES)
            throw new RemoteError('RPC request exceeds 3 MiB', 'ERR_CEDEGRID_REQUEST_TOO_LARGE');
        const reserve = op === 'read_artifact' ? 2 * Number(integer(payload.max_bytes ?? 0n, 'max_bytes', 0n, 1048576n)) + 512 : 0;
        await this.pace(body.length + reserve, deadline);
        const response = await new Promise<Buffer>((resolve, reject) => {
            let settled = false;
            const finish = (error?: Error, value?: Buffer) => { if (settled)
                return; settled = true; clearTimeout(timer); error ? reject(error) : resolve(value!); };
            const request = https.request(this.url, { method: 'POST', agent: false, ...this.tls, minVersion: 'TLSv1.2', rejectUnauthorized: true, headers: { 'content-type': 'application/json', 'content-length': body.length } }, res => {
                const limit = (op === 'status' || op === 'status_page' ? 8 : 3) * 1024 * 1024;
                const chunks: Buffer[] = [];
                let count = 0;
                res.on('data', (chunk: Buffer) => { count += chunk.length; if (count > limit) {
                    const error = new RemoteError('RPC response exceeds client bound', 'ERR_CEDEGRID_RESPONSE_TOO_LARGE');
                    finish(error);
                    request.destroy(error);
                    res.destroy(error);
                }
                else
                    chunks.push(chunk); });
                res.on('error', cause => finish(cause));
                res.on('end', () => { if (res.statusCode !== 200)
                    finish(new RemoteError(`RPC HTTP failure: ${res.statusCode}`, 'ERR_CEDEGRID_HTTP'));
                else
                    finish(undefined, Buffer.concat(chunks)); });
            });
            const timer = setTimeout(() => { const error = new DeadlineExceeded(); finish(error); request.destroy(error); }, Math.max(1, deadline - performance.now()));
            request.on('error', cause => finish(cause instanceof CedeGridError ? cause : new RemoteError('RPC transport failed', 'ERR_CEDEGRID_TRANSPORT', { cause })));
            request.end(body);
        }).catch(cause => { throw cause instanceof CedeGridError ? cause : new RemoteError('RPC transport failed', 'ERR_CEDEGRID_TRANSPORT', { cause }); });
        await this.pace(Math.max(0, response.length - reserve), deadline);
        if (performance.now() >= deadline)
            throw new DeadlineExceeded();
        let text: string;
        try {
            text = new TextDecoder('utf-8', { fatal: true }).decode(response);
        }
        catch (cause) {
            throw new ValidationError('invalid JSON', { cause });
        }
        const result = parseJson(text);
        if (performance.now() >= deadline)
            throw new DeadlineExceeded();
        if (!result || Array.isArray(result) || typeof result !== 'object')
            throw new RemoteError('invalid RPC response', 'ERR_CEDEGRID_PROTOCOL');
        if (result.kind === 'error')
            throw new RemoteError(typeof result.message === 'string' ? result.message : 'RPC rejected', typeof result.code === 'string' && result.code.startsWith('ERR_CEDEGRID_') ? result.code : undefined);
        return result;
    }
    putPool(poolId: string, nodeIds: string[], options: {
        maxWorkers: IntegerInput;
        minWorkers?: IntegerInput;
        allocationClass?: string;
    }): Promise<RpcReply> { return this.request('put_pool', { pool: { pool_id: poolId, node_ids: nodeIds, class: options.allocationClass ?? 'guaranteed', min_workers: integer(options.minWorkers ?? 0n, 'minWorkers'), max_workers: integer(options.maxWorkers, 'maxWorkers') } }); }
    submit(jobId: string, poolId: string, tasks: Record<string, JsonValue>[], options: {
        priority?: IntegerInput;
    } = {}): Promise<RpcReply> { return this.request('submit', { job: { job_id: jobId, pool_id: poolId, tasks, priority: integer(options.priority ?? 0n, 'priority', -2147483648n, 2147483647n) } }); }
    /** Submit many independent tasks as one job, in one request. The job is one coordinator
     * commit, so the agent receives the whole burst at once. The batch is checked here before
     * anything is sent; the coordinator accepts or refuses the whole job. */
    async submitBatch(jobId: string, poolId: string, tasks: Record<string, JsonValue>[], options: {
        priority?: IntegerInput;
    } = {}): Promise<RpcReply> {
        textField(jobId, 'jobId', true);
        textField(poolId, 'poolId', true);
        if (!Array.isArray(tasks))
            throw new ValidationError('tasks must be an array of commandTask tasks');
        if (!tasks.length)
            throw new ValidationError('a batch needs at least one task');
        if (tasks.length > MAX_JOB_TASKS)
            throw new ValidationError(`a batch holds at most ${MAX_JOB_TASKS} tasks`);
        const seen = new Set<string>();
        for (const task of tasks) {
            const taskId = task !== null && typeof task === 'object' && !Array.isArray(task) ? task.task_id : undefined;
            if (typeof taskId !== 'string' || !taskId)
                throw new ValidationError('each batch task must be a commandTask task with a task ID');
            if (seen.has(taskId))
                throw new ValidationError(`task ID ${taskId} appears more than once in the batch`);
            seen.add(taskId);
        }
        const job = { job_id: jobId, pool_id: poolId, tasks: [...tasks], priority: integer(options.priority ?? 0n, 'priority', -2147483648n, 2147483647n) };
        const size = requestBody('submit', { job }).length;
        if (size > MAX_REQUEST_BYTES)
            throw new ValidationError(`batch request is ${size} bytes, over the 3 MiB RPC limit; split it into smaller jobs`);
        return this.request('submit', { job });
    }
    status(jobId?: string): Promise<RpcReply> { return this.request('status', { job_id: jobId ?? null }); }
    statusPage(collection: StatusCollection, filters: StatusFilters = {}): Promise<RpcReply> { return this.request('status_page', { collection, job_id: filters.jobId ?? null, node_id: filters.nodeId ?? null, pool_id: filters.poolId ?? null, limit: integer(filters.limit ?? 100n, 'limit', 1n, 1000n), cursor: filters.cursor ?? null }); }
    async *iterStatus(collection: StatusCollection, filters: StatusFilters = {}): AsyncGenerator<RpcReply> { let cursor = filters.cursor; for (;;) {
        const page = await this.statusPage(collection, { ...filters, cursor });
        yield* page.items;
        const next = page.next_cursor;
        if (next === null || next === undefined)
            return;
        if (typeof next !== 'string' || !next || next === cursor)
            throw new RemoteError('status cursor did not advance', 'ERR_CEDEGRID_PROTOCOL');
        cursor = next;
    } }
    /** Queued tasks end at once, running ones after their drain. Cancellation is terminal. */
    cancel(jobId: string): Promise<RpcReply> { return this.request('cancel', { job_id: jobId }); }
    drainNode(nodeId: string, drain = true): Promise<RpcReply> { return this.request('drain_node', { node_id: nodeId, drain }); }
    async result(taskId: string): Promise<RpcReply | null> { return (await this.request('get_result', { task_id: taskId })).submission; }
    resume(taskId: string, options: {
        sideEffectsReconciled?: boolean;
    } = {}): Promise<RpcReply> { return this.request('retry', { task_id: taskId, confirm_side_effects_reconciled: options.sideEffectsReconciled ?? false }); }
    async upload(path: string, assignmentId: string, generation: IntegerInput): Promise<Artifact> {
        const hash = createHash('sha256');
        for await (const chunk of createReadStream(path))
            hash.update(chunk);
        const artifact = { sha256: hash.digest('hex'), size: (await fs.stat(path, { bigint: true })).size };
        let reply = await this.request('begin_upload', { assignment_id: assignmentId, generation: integer(generation, 'generation', 1n, I64_MAX), artifact });
        const uploadId = reply.upload_id;
        if (typeof uploadId !== 'string' || typeof reply.offset !== 'bigint')
            throw new RemoteError('invalid upload reply');
        if (reply.offset < 0n || reply.offset > artifact.size)
            throw new RemoteError('invalid resumable upload offset');
        let offset = reply.offset;
        const source = await fs.open(path, 'r');
        try {
            const buffer = Buffer.alloc(1024 * 1024);
            while (offset < artifact.size) {
                const { bytesRead } = await source.read(buffer, 0, Number(artifact.size - offset < 1048576n ? artifact.size - offset : 1048576n), offset);
                if (!bytesRead)
                    throw new RemoteError('artifact source changed');
                reply = await this.request('upload_chunk', { upload_id: uploadId, offset, data_hex: buffer.subarray(0, bytesRead).toString('hex') });
                offset += BigInt(bytesRead);
                if (reply.offset !== offset)
                    throw new RemoteError('upload offset mismatch');
            }
        }
        finally {
            await source.close();
        }
        const committed = (await this.request('commit_upload', { upload_id: uploadId })).artifact;
        if (!committed || Array.isArray(committed) || typeof committed !== 'object')
            throw new RemoteError('invalid upload reply');
        return committed;
    }
    async download(artifact: Artifact, destination: string, options: { durability?: 'strict' | 'portable' } = {}): Promise<string> {
        const durability = options.durability ?? 'strict';
        if (durability !== 'strict' && durability !== 'portable')
            throw new ValidationError('download durability must be strict or portable');
        if (durability === 'strict' && process.platform === 'win32')
            throw new ValidationError('strict download durability is unavailable on Windows; explicitly select portable');
        const size = integer(artifact.size, 'artifact size');
        if (typeof artifact.sha256 !== 'string' || !/^[0-9a-f]{64}$/.test(artifact.sha256))
            throw new ValidationError('artifact SHA256 must be lowercase hexadecimal');
        await downloadDirectory(dirname(destination), durability === 'strict');
        const operationId = randomUUID();
        const temporary = join(dirname(destination), `.${basename(destination)}.${operationId}.download`);
        // 0644 whatever the umask: a group-writable copy would not match itself on the next
        // download of the same artifact.
        const target = await fs.open(temporary, 'wx', 0o644);
        let offset = 0n;
        const hash = createHash('sha256');
        try {
            while (offset < size) {
                const reply = await this.request('read_artifact', { sha256: artifact.sha256, offset, max_bytes: size - offset < 1048576n ? size - offset : 1048576n });
                if (typeof reply.data_hex !== 'string' || !/^([a-fA-F0-9]{2})*$/.test(reply.data_hex))
                    throw new RemoteError('invalid artifact chunk');
                const chunk = Buffer.from(reply.data_hex, 'hex');
                if (!chunk.length || offset + BigInt(chunk.length) > size)
                    throw new RemoteError('invalid artifact chunk');
                await target.writeFile(chunk);
                hash.update(chunk);
                offset += BigInt(chunk.length);
            }
            await target.sync();
            await target.close();
            if (hash.digest('hex') !== artifact.sha256)
                throw new RemoteError('artifact integrity failure');
            let published = false;
            try {
                try {
                    await fs.link(temporary, destination);
                    published = true;
                }
                catch (error) {
                    if ((error as NodeJS.ErrnoException).code !== 'EEXIST')
                        throw error;
                    if (!await sameContent(destination, artifact.sha256))
                        throw new ValidationError('immutable download conflict');
                }
                await fs.unlink(temporary);
                if (durability === 'strict') await syncDirectory(dirname(destination));
            } catch (cause) {
                if (published) throw new DownloadUncertain(destination, operationId, artifact.sha256, { cause });
                throw cause;
            }
            return destination;
        }
        finally {
            await target.close().catch(() => { });
            await fs.unlink(temporary).catch(() => { });
        }
    }
}
