//! One active user-space coordinator, using the existing durable task ledger.
use crate::{
    artifacts::{ArtifactStore, CHUNK_LIMIT},
    execution_model::AllocationClass,
    model::Resources,
    protocol::*,
    state::{StateStore, TaskStatus},
};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub struct Coordinator {
    store: StateStore,
    artifacts: ArtifactStore,
    artifact_io: Arc<Mutex<()>>,
    prepared_artifacts: Option<PreparedArtifacts>,
    config: CoordinatorConfig,
    epoch: u64,
    last_clock_ms: u64,
    /// Moves whenever a task becomes queued; nodes waiting for work watch it (006 SC-001).
    work: tokio::sync::watch::Sender<u64>,
    _lock: crate::backup::StateLock,
}
struct PreparedArtifacts {
    commit: Option<(String, crate::artifacts::UploadMetadata)>,
    proofs: Vec<crate::artifacts::VerifiedArtifact>,
}
/// Current coordinator distributed schema. Version 4 records yield causes and
/// rejects unknown reservation phases.
pub const DISTRIBUTED_SCHEMA: i64 = 4;

const RESERVATION_COLUMNS: &str = "assignment_id,node_id,phase,resources_json,observed_json,lease_sequence,lease_deadline_ms,epoch,detail";

fn has_column(tx: &rusqlite::Connection, table: &str, column: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        params![table, column],
        |r| r.get(0),
    )?)
}

/// Brings distributed tables to [`DISTRIBUTED_SCHEMA`] inside the caller's
/// schema transaction. Each step checks the shape it changes, so a resumed or
/// repeated run is a no-op. Rebuilding `reservations` drops its triggers and
/// index; `pagination::initialize` recreates them from the same definitions.
pub(crate) fn migrate_distributed_schema(tx: &rusqlite::Connection) -> Result<()> {
    if !has_column(tx, "drain_requests", "cause")? {
        tx.execute_batch(
            "ALTER TABLE drain_requests ADD COLUMN cause TEXT NOT NULL DEFAULT 'coordinator_drain'",
        )?;
    }
    if !has_column(tx, "reservations", "yield_cause")? {
        // Unknown phases fail the copy and leave the old schema in place.
        tx.execute_batch(&format!("DROP TRIGGER IF EXISTS status_reservations_insert;
 DROP TRIGGER IF EXISTS status_reservations_delete;
 CREATE TABLE reservations_v4(assignment_id TEXT PRIMARY KEY REFERENCES assignments(assignment_id),node_id TEXT NOT NULL,phase TEXT NOT NULL CHECK(phase IN ('offered','prepared','authorized','running','draining','uncertain','released')),resources_json TEXT NOT NULL,observed_json TEXT,lease_sequence INTEGER NOT NULL DEFAULT 0,lease_deadline_ms INTEGER NOT NULL DEFAULT 0,epoch INTEGER NOT NULL,detail TEXT NOT NULL DEFAULT '',yield_cause TEXT) STRICT;
 INSERT INTO reservations_v4({RESERVATION_COLUMNS}) SELECT {RESERVATION_COLUMNS} FROM reservations;
 DROP TABLE reservations;
 ALTER TABLE reservations_v4 RENAME TO reservations;"))?;
    }
    crate::pagination::initialize(tx)?;
    tx.execute(
        "UPDATE distributed_meta SET value=?1 WHERE key='schema'",
        [DISTRIBUTED_SCHEMA],
    )?;
    Ok(())
}

impl Coordinator {
    pub fn open(config: CoordinatorConfig) -> Result<Self> {
        ensure!(
            !config.storage_profile.is_replayable(),
            "coordinator authority requires durable local storage; replayable local state is node-only"
        );
        ensure!(
            config.lease_ms > 0 && config.telemetry_ttl_ms > 0,
            "lease and freshness must be positive"
        );
        ensure!(
            config.retry_limit > 0
                && config.retry_backoff_ms > 0
                && config.retry_backoff_max_ms >= config.retry_backoff_ms
                && config.yield_retry_backoff_ms > 0
                && config.yield_retry_backoff_max_ms >= config.yield_retry_backoff_ms,
            "invalid retry policy"
        );
        crate::backup::ensure_runnable_state(&config.state_dir)?;
        let store = StateStore::open_with_profile(&config.state_dir, config.storage_profile)?;
        let lock_path = store
            .database_path()
            .parent()
            .context("state database has no parent")?
            .join("coordinator.lock");
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = opts.open(lock_path)?;
        lock.try_lock_exclusive()
            .context("another coordinator owns this state directory")?;
        let lock = crate::backup::StateLock::from_locked(lock);
        let tx = Transaction::new_unchecked(&store.connection, TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS distributed_meta(key TEXT PRIMARY KEY,value INTEGER NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS pools(pool_id TEXT PRIMARY KEY,spec_json TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS jobs(job_id TEXT PRIMARY KEY,pool_id TEXT NOT NULL REFERENCES pools(pool_id),priority INTEGER NOT NULL,cancelled INTEGER NOT NULL DEFAULT 0,submitted_ms INTEGER NOT NULL,spec_json TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS task_specs(sequence INTEGER PRIMARY KEY AUTOINCREMENT,task_id TEXT NOT NULL UNIQUE REFERENCES tasks(task_id),job_id TEXT NOT NULL REFERENCES jobs(job_id),request_json TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS nodes(node_id TEXT PRIMARY KEY,report_json TEXT NOT NULL,received_ms INTEGER NOT NULL,drain INTEGER NOT NULL DEFAULT 0) STRICT;
 CREATE TABLE IF NOT EXISTS reservations(assignment_id TEXT PRIMARY KEY REFERENCES assignments(assignment_id),node_id TEXT NOT NULL,phase TEXT NOT NULL CHECK(phase IN ('offered','prepared','authorized','running','draining','uncertain','released')),resources_json TEXT NOT NULL,observed_json TEXT,lease_sequence INTEGER NOT NULL DEFAULT 0,lease_deadline_ms INTEGER NOT NULL DEFAULT 0,epoch INTEGER NOT NULL,detail TEXT NOT NULL DEFAULT '',yield_cause TEXT) STRICT;
 CREATE TABLE IF NOT EXISTS drain_requests(assignment_id TEXT PRIMARY KEY REFERENCES assignments(assignment_id),reason TEXT NOT NULL,cause TEXT NOT NULL DEFAULT 'coordinator_drain') STRICT;
 CREATE TABLE IF NOT EXISTS preparations(assignment_id TEXT PRIMARY KEY REFERENCES assignments(assignment_id),record_json TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS unrecognized_allocations(node_id TEXT NOT NULL,assignment_id TEXT NOT NULL,generation INTEGER NOT NULL,report_json TEXT NOT NULL,PRIMARY KEY(node_id,assignment_id)) STRICT;
 CREATE TABLE IF NOT EXISTS allocation_fences(assignment_id TEXT PRIMARY KEY REFERENCES assignments(assignment_id),reason TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS replay_node_sessions(node_id TEXT PRIMARY KEY,session_id TEXT NOT NULL,boot_id TEXT NOT NULL,ready INTEGER NOT NULL DEFAULT 0 CHECK(ready IN (0,1))) STRICT;
 CREATE TABLE IF NOT EXISTS replay_retired_sessions(node_id TEXT NOT NULL,session_id TEXT NOT NULL,PRIMARY KEY(node_id,session_id)) STRICT;
 CREATE TABLE IF NOT EXISTS retry_state(task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),failures INTEGER NOT NULL,not_before_ms INTEGER NOT NULL,yield_count INTEGER NOT NULL DEFAULT 0) STRICT;
 CREATE TABLE IF NOT EXISTS failure_receipts(assignment_id TEXT PRIMARY KEY REFERENCES assignments(assignment_id),failure_kind TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS publications(assignment_id TEXT NOT NULL REFERENCES assignments(assignment_id),generation INTEGER NOT NULL,sha256 TEXT NOT NULL,size INTEGER NOT NULL,PRIMARY KEY(assignment_id,sha256)) STRICT;
 CREATE TABLE IF NOT EXISTS result_payloads(task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),submission_json TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS checkpoints(task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),submission_json TEXT NOT NULL,receipt_hash TEXT NOT NULL) STRICT;
 INSERT OR IGNORE INTO distributed_meta(key,value) VALUES ('schema',4),('epoch',0),('last_clock_ms',0);")?;
        let mut columns = tx.prepare("PRAGMA table_info(retry_state)")?;
        let has_yield_count = columns
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .iter()
            .any(|name| name == "yield_count");
        drop(columns);
        if !has_yield_count {
            tx.execute_batch(
                "ALTER TABLE retry_state ADD COLUMN yield_count INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        let schema: i64 = tx.query_row(
            "SELECT value FROM distributed_meta WHERE key='schema'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            schema == 3 || schema == DISTRIBUTED_SCHEMA,
            "ERR_CEDEGRID_UPGRADE_REQUIRED: distributed schema requires offline state upgrade"
        );
        migrate_distributed_schema(&tx)?;
        let old_epoch: i64 = tx.query_row(
            "SELECT value FROM distributed_meta WHERE key='epoch'",
            [],
            |r| r.get(0),
        )?;
        ensure!(old_epoch < i64::MAX, "coordinator epoch exhausted");
        tx.execute(
            "UPDATE distributed_meta SET value=value+1 WHERE key='epoch'",
            [],
        )?;
        let epoch: i64 = tx.query_row(
            "SELECT value FROM distributed_meta WHERE key='epoch'",
            [],
            |r| r.get(0),
        )?;
        tx.execute("INSERT OR IGNORE INTO drain_requests(assignment_id,reason,cause) SELECT assignment_id,'drain persisted across coordinator restart',COALESCE(yield_cause,'coordinator_drain') FROM reservations WHERE phase='draining'",[])?;
        tx.execute("UPDATE reservations SET phase='uncertain',detail='coordinator restarted; require node reconciliation' WHERE phase!='released'",[])?;
        let last_clock_ms = tx.query_row(
            "SELECT value FROM distributed_meta WHERE key='last_clock_ms'",
            [],
            |r| row_u64(r, 0),
        )?;
        tx.commit()?;
        let artifacts = ArtifactStore::open(
            &config.state_dir.join("artifacts"),
            config.max_artifact_bytes,
            config.artifact_quota_bytes,
        )?;
        Ok(Self {
            store,
            artifacts,
            artifact_io: Arc::new(Mutex::new(())),
            prepared_artifacts: None,
            config,
            epoch: epoch as u64,
            last_clock_ms,
            // Each coordinator start begins its own range, so no node's last generation repeats.
            work: tokio::sync::watch::Sender::new((epoch as u64).wrapping_shl(32)),
            _lock: lock,
        })
    }
    /// The current work generation (006 SC-001).
    pub fn work_generation(&self) -> u64 {
        *self.work.borrow()
    }
    /// A receiver that wakes when the work generation moves.
    pub fn subscribe_work(&self) -> tokio::sync::watch::Receiver<u64> {
        self.work.subscribe()
    }
    fn queued_tasks(&self) -> Result<u64> {
        Ok(self.store.connection.query_row(
            "SELECT COUNT(*) FROM tasks WHERE status='queued'",
            [],
            |r| row_u64(r, 0),
        )?)
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn handle(&mut self, principal: &Principal, request: Request) -> Result<Response> {
        self.handle_at(principal, request, now_ms())
    }
    /// File verification runs on its own serialized lane. Authorization, fencing
    /// and the durable receipt transaction are rechecked after the file barriers.
    fn dispatch(
        state: &Arc<Mutex<Self>>,
        principal: &Principal,
        request: Request,
    ) -> Result<Response> {
        let inner = match &request {
            Request::NodeSession { request, .. } => request.as_ref(),
            other => other,
        };
        if !matches!(
            inner,
            Request::BeginUpload { .. }
                | Request::UploadChunk { .. }
                | Request::AbortUpload { .. }
                | Request::CommitUpload { .. }
                | Request::Complete { .. }
                | Request::PublishCheckpoint { .. }
                | Request::Submit { .. }
        ) {
            return state
                .lock()
                .map_err(|_| anyhow::anyhow!("coordinator state lock poisoned"))?
                .handle(principal, request);
        }
        let lane = state
            .lock()
            .map_err(|_| anyhow::anyhow!("coordinator state lock poisoned"))?
            .artifact_io
            .clone();
        let _lane = lane
            .lock()
            .map_err(|_| anyhow::anyhow!("artifact lane lock poisoned"))?;
        let (artifacts, inner, mut references) = {
            let mut coordinator = state
                .lock()
                .map_err(|_| anyhow::anyhow!("coordinator state lock poisoned"))?;
            let inner = coordinator.validate_node_session(principal, request.clone())?;
            coordinator.advance_clock(now_ms())?;
            let mut references = Vec::new();
            match &inner {
                Request::CommitUpload { upload_id } => {
                    let metadata = coordinator.artifacts.metadata(upload_id)?;
                    coordinator.authorize_assignment(
                        principal,
                        &metadata.assignment_id,
                        metadata.generation,
                    )?;
                    coordinator.current_attempt(&metadata.assignment_id, metadata.generation)?;
                }
                Request::Complete { submission } | Request::PublishCheckpoint { submission } => {
                    coordinator.authorize_assignment(
                        principal,
                        &submission.assignment_id,
                        submission.generation,
                    )?;
                    // Only what this attempt published is hashed on the lane. A name it did
                    // not publish is refused here, before any file is looked at.
                    for artifact in &submission.artifacts {
                        ensure!(
                            coordinator.published_by(
                                &submission.assignment_id,
                                submission.generation,
                                artifact
                            )?,
                            "result references unpublished artifact"
                        );
                    }
                    references.extend(submission.artifacts.iter().cloned());
                }
                Request::Submit { job } => {
                    operator(principal)?;
                    for task in &job.tasks {
                        references.extend(task.input_artifacts.iter().map(|input| ArtifactRef {
                            sha256: input.sha256.clone(),
                            size: input.size,
                        }));
                    }
                }
                _ => return coordinator.handle(principal, request),
            }
            (coordinator.artifacts.clone(), inner, references)
        };
        references.sort_by(|a, b| (&a.sha256, a.size).cmp(&(&b.sha256, b.size)));
        references.dedup_by(|a, b| a.sha256 == b.sha256 && a.size == b.size);
        ensure!(
            references.len() <= 64,
            "one request may pin at most 64 distinct artifacts; submit larger jobs in smaller batches"
        );
        let mut prepared = PreparedArtifacts {
            commit: None,
            proofs: Vec::new(),
        };
        if let Request::CommitUpload { upload_id } = inner {
            let (metadata, proof) = artifacts.publish_pinned(&upload_id)?;
            prepared.commit = Some((upload_id, metadata));
            prepared.proofs.push(proof);
        } else {
            for artifact in references {
                prepared.proofs.push(artifacts.verify_pinned(&artifact)?);
            }
        }
        let mut coordinator = state
            .lock()
            .map_err(|_| anyhow::anyhow!("coordinator state lock poisoned"))?;
        coordinator.prepared_artifacts = Some(prepared);
        let result = coordinator.handle(principal, request);
        coordinator.prepared_artifacts = None;
        result
    }
    /// Whether this attempt committed an upload of exactly this artifact.
    fn published_by(
        &self,
        assignment_id: &str,
        generation: u64,
        artifact: &ArtifactRef,
    ) -> Result<bool> {
        Ok(self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM publications WHERE assignment_id=?1 AND generation=?2 AND sha256=?3 AND size=?4)",
            params![assignment_id, db(generation)?, artifact.sha256, db(artifact.size)?],
            |r| r.get(0),
        )?)
    }
    /// Whether an attempt can still commit uploads: it is its task's current attempt and the
    /// task is still assigned. A completed task's result is fixed, so its attempt cannot.
    fn attempt_can_upload(&self, assignment_id: &str, generation: u64) -> Result<bool> {
        let task: Option<String> = self
            .store
            .connection
            .query_row(
                "SELECT task_id FROM assignments WHERE assignment_id=?1",
                [assignment_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(task) = task else {
            return Ok(false);
        };
        let current = self.store.task(&task)?;
        Ok(current.generation == generation
            && current.assignment_id.as_deref() == Some(assignment_id)
            && current.status == TaskStatus::Assigned)
    }
    /// Aborts every upload that was begun and never published by an attempt that can no
    /// longer commit it, which gives its reservation back. Returns how many went.
    fn drop_abandoned_uploads(&self) -> Result<usize> {
        let mut dropped = 0;
        for (id, upload) in self.artifacts.unpublished()? {
            if !self.attempt_can_upload(&upload.assignment_id, upload.generation)? {
                self.artifacts.abort(&id)?;
                dropped += 1;
            }
        }
        Ok(dropped)
    }
    fn verify_artifact(&self, artifact: &ArtifactRef) -> Result<()> {
        if let Some(prepared) = &self.prepared_artifacts {
            let proof = prepared
                .proofs
                .iter()
                .find(|proof| {
                    proof.artifact().sha256 == artifact.sha256
                        && proof.artifact().size == artifact.size
                })
                .context("artifact has no pinned verification for this request")?;
            proof.check(artifact)
        } else {
            self.artifacts.verify(artifact)
        }
    }
    /// Check a preparation record against its assignment and keep it, once per attempt: a
    /// later record must carry the same process identity and backend.
    fn record_preparation(
        &mut self,
        principal: &Principal,
        assignment_id: &str,
        generation: u64,
        coordinator_epoch: u64,
        record: &crate::execution_model::ExecutionRecord,
    ) -> Result<()> {
        self.authorize_assignment(principal, assignment_id, generation)?;
        ensure!(coordinator_epoch == self.epoch, "stale coordinator epoch");
        // The record is kept whole; an agent's is a few kilobytes of evidence.
        ensure!(
            serde_json::to_vec(record)?.len() <= MAX_PREPARATION_BYTES,
            "preparation record exceeds {MAX_PREPARATION_BYTES} bytes"
        );
        ensure!(
            record.assignment_id == assignment_id
                && record.generation == generation
                && record.phase == crate::execution_model::ExecutionPhase::Prepared,
            "preparation record identity/phase mismatch"
        );
        let identity = record
            .identity
            .as_ref()
            .context("prepared process identity absent")?;
        ensure!(
            identity.assignment_id == assignment_id
                && identity.generation == generation
                && identity.pid > 0
                && identity.start_time > 0
                && !identity.boot_id.is_empty(),
            "invalid prepared identity"
        );
        let owner_boot:String=self.store.connection.query_row("SELECT json_extract(n.report_json,'$.boot_id') FROM nodes n JOIN reservations r ON r.node_id=n.node_id WHERE r.assignment_id=?1",[assignment_id],|r|r.get(0))?;
        ensure!(
            identity.boot_id == owner_boot,
            "prepared identity boot differs from node report"
        );
        let req = self.assignment_request(assignment_id)?;
        ensure!(
            req.task_id == record.task_id
                && req.resources == record.resources
                && req.class == record.class
                && !record.backend.is_empty(),
            "prepared resources/task changed"
        );
        for control in &req.required_controls {
            ensure!(
                record.evidence.iter().any(|e| &e.control == control
                    && e.applied
                    && !e.fallback
                    && e.available == Some(true)
                    && e.permitted == Some(true)),
                "required control was not applied: {control}"
            );
        }
        self.current_attempt(assignment_id, generation)?;
        let prior: Option<String> = self
            .store
            .connection
            .query_row(
                "SELECT record_json FROM preparations WHERE assignment_id=?1",
                [assignment_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(prior) = prior {
            let prior: crate::execution_model::ExecutionRecord = serde_json::from_str(&prior)?;
            ensure!(
                prior.identity == record.identity && prior.backend == record.backend,
                "prepared process identity/backend changed within an attempt"
            );
        } else {
            self.store.connection.execute(
                "INSERT INTO preparations(assignment_id,record_json) VALUES (?1,?2)",
                params![assignment_id, serde_json::to_string(record)?],
            )?;
        }
        Ok(())
    }

    /// One agent iteration's lease requests (FR-074): renewals first, by lease deadline, then
    /// initial authorizations, all at one clock value, in one transaction with one commit. Each
    /// item runs in its own savepoint, so a refusal affects only that item, and a preparation
    /// record is kept before its grant, as for a single request.
    fn leases(
        &mut self,
        principal: &Principal,
        items: Vec<LeaseItem>,
        now: u64,
    ) -> Result<Response> {
        ensure!(
            items.len() <= MAX_LEASE_BATCH_ITEMS,
            "lease batch exceeds {MAX_LEASE_BATCH_ITEMS} items"
        );
        let mut order = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let deadline = match item {
                LeaseItem::Renew { assignment_id, .. } => Some(
                    self.store
                        .connection
                        .query_row(
                            "SELECT lease_deadline_ms FROM reservations WHERE assignment_id=?1",
                            [assignment_id],
                            |r| r.get::<_, Option<i64>>(0),
                        )
                        .optional()?
                        .flatten()
                        .unwrap_or(i64::MAX),
                ),
                LeaseItem::Prepared { .. } => None,
            };
            order.push((deadline.is_none(), deadline.unwrap_or(0), index));
        }
        order.sort();
        self.store.connection.execute_batch("BEGIN IMMEDIATE")?;
        let served = (|| -> Result<Vec<Option<LeaseResult>>> {
            let mut results = vec![None; items.len()];
            for (_, _, index) in order {
                let result = match &items[index] {
                    LeaseItem::Renew {
                        assignment_id,
                        generation,
                        coordinator_epoch,
                        previous_sequence,
                    } => self.savepoint(|this| {
                        this.authorize_assignment(principal, assignment_id, *generation)?;
                        ensure!(*coordinator_epoch == this.epoch, "stale coordinator epoch");
                        this.grant(assignment_id, *generation, Some(*previous_sequence), now)
                    })?,
                    LeaseItem::Prepared {
                        assignment_id,
                        generation,
                        coordinator_epoch,
                        record,
                    } => match self.savepoint(|this| {
                        this.record_preparation(
                            principal,
                            assignment_id,
                            *generation,
                            *coordinator_epoch,
                            record,
                        )
                    })? {
                        Ok(()) => self
                            .savepoint(|this| this.grant(assignment_id, *generation, None, now))?,
                        Err(error) => Err(error),
                    },
                };
                results[index] = Some(match result {
                    Ok(Response::Lease { lease }) => LeaseResult::Lease { lease },
                    Ok(other) => LeaseResult::Error {
                        message: format!("unexpected lease reply {other:?}"),
                    },
                    Err(error) => LeaseResult::Error {
                        message: format!("{error:#}"),
                    },
                });
            }
            Ok(results)
        })();
        match served {
            Ok(results) => {
                if let Err(error) = self.store.connection.execute_batch("COMMIT") {
                    // A commit that fails can leave the transaction open, and every later
                    // request would then run inside it.
                    if !self.store.connection.is_autocommit() {
                        self.store.connection.execute_batch("ROLLBACK")?;
                    }
                    return Err(error.into());
                }
                Ok(Response::Leases {
                    results: results.into_iter().flatten().collect(),
                })
            }
            Err(error) => {
                self.store.connection.execute_batch("ROLLBACK")?;
                Err(error)
            }
        }
    }

    /// Run one lease item in a savepoint: its writes stay only if it succeeds. The outer
    /// result fails only when the savepoint itself does.
    fn savepoint<T>(&mut self, item: impl FnOnce(&mut Self) -> Result<T>) -> Result<Result<T>> {
        self.store
            .connection
            .execute_batch("SAVEPOINT lease_item")?;
        let result = item(self);
        if result.is_ok() {
            self.store.connection.execute_batch("RELEASE lease_item")?;
        } else {
            self.store
                .connection
                .execute_batch("ROLLBACK TO lease_item; RELEASE lease_item")?;
        }
        Ok(result)
    }

    fn advance_clock(&mut self, now: u64) -> Result<()> {
        ensure!(
            now >= self.last_clock_ms,
            "coordinator wall clock moved backwards; refusing new authorization until its durable clock watermark is reached"
        );
        if now > self.last_clock_ms {
            self.store.connection.execute(
                "UPDATE distributed_meta SET value=?1 WHERE key='last_clock_ms'",
                [db(now)?],
            )?;
            self.last_clock_ms = now;
        }
        self.expire(now)
    }
    pub fn handle_at(
        &mut self,
        principal: &Principal,
        request: Request,
        now: u64,
    ) -> Result<Response> {
        // A submission or retry queues work; any other request may requeue some, through a
        // release, a lease expiry or a failure. Either wakes the nodes waiting for work.
        let queues = matches!(request, Request::Submit { .. } | Request::Retry { .. });
        let before = self.queued_tasks()?;
        let response = self.handle_request(principal, request, now)?;
        if queues || self.queued_tasks()? > before {
            self.work
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        Ok(response)
    }
    fn handle_request(
        &mut self,
        principal: &Principal,
        request: Request,
        now: u64,
    ) -> Result<Response> {
        // Check the durable session before any clock update, expiration, upload,
        // or receipt operation. An old agent cannot regain authority by omitting
        // the wrapper, and a new session never conveys operator privileges.
        let request = self.validate_node_session(principal, request)?;
        self.advance_clock(now)?;
        match request {
            Request::OpenReplaySession {
                node_id,
                boot_id,
                session_id,
            } => self.open_replay_session(&node_id, &boot_id, &session_id),
            Request::NodeSession { .. } => {
                unreachable!("session wrapper was validated and removed")
            }
            Request::PutPool { pool } => {
                operator(principal)?;
                valid_id(&pool.pool_id)?;
                ensure!(
                    pool.min_workers <= pool.max_workers && pool.max_workers <= 100_000,
                    "invalid pool worker bounds"
                );
                ensure!(
                    !pool.node_ids.is_empty(),
                    "pool must name eligible node IDs"
                );
                for n in &pool.node_ids {
                    valid_id(n)?;
                }
                if let Ok(existing) = self.pool(&pool.pool_id) {
                    let jobs: u32 = self.store.connection.query_row(
                        "SELECT count(*) FROM jobs WHERE pool_id=?1",
                        [&pool.pool_id],
                        |r| r.get(0),
                    )?;
                    ensure!(
                        jobs == 0 || existing.class == pool.class,
                        "pool allocation class is immutable after job submission"
                    );
                }
                self.store.connection.execute("INSERT INTO pools(pool_id,spec_json) VALUES (?1,?2) ON CONFLICT(pool_id) DO UPDATE SET spec_json=excluded.spec_json",params![pool.pool_id,serde_json::to_string(&pool)?])?;
                Ok(Response::Ok)
            }
            Request::Submit { job } => {
                operator(principal)?;
                self.submit(job, now)?;
                Ok(Response::Ok)
            }
            Request::Status { job_id } => {
                operator(principal)?;
                self.status(job_id.as_deref())
            }
            Request::StatusPage { query } => {
                operator(principal)?;
                Ok(Response::StatusPage {
                    page: crate::pagination::read(&self.store.connection, &query, self.epoch, now)?,
                })
            }
            Request::GetResult { task_id } => {
                operator(principal)?;
                let json: Option<String> = self
                    .store
                    .connection
                    .query_row(
                        "SELECT submission_json FROM result_payloads WHERE task_id=?1",
                        [task_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(Response::Result {
                    submission: json.map(|s| serde_json::from_str(&s)).transpose()?,
                })
            }
            Request::Retry {
                task_id,
                confirm_side_effects_reconciled,
            } => {
                operator(principal)?;
                let current = self.store.task(&task_id)?;
                // An assigned task may retry too once its node released the attempt: a node that
                // reported the release and then never sent a result or a failure would
                // otherwise hold the task for good. The reservation check below covers it.
                ensure!(
                    matches!(
                        current.status,
                        TaskStatus::Queued | TaskStatus::NeedsReconciliation | TaskStatus::Assigned
                    ),
                    "only queued, reconciled or released assigned tasks may retry"
                );
                ensure!(
                    current.replay_safe || confirm_side_effects_reconciled,
                    "unsafe retry requires explicit confirmation that external side effects were reconciled"
                );
                let cancelled: bool = self.store.connection.query_row(
                    "SELECT j.cancelled FROM task_specs s JOIN jobs j USING(job_id) WHERE s.task_id=?1",
                    [&task_id],
                    |r| r.get(0),
                )?;
                ensure!(
                    !cancelled,
                    "the task's job is cancelled; cancellation is terminal"
                );
                let request_json: String = self.store.connection.query_row(
                    "SELECT request_json FROM task_specs WHERE task_id=?1",
                    [&task_id],
                    |r| r.get(0),
                )?;
                let request: crate::execution_model::LaunchRequest =
                    serde_json::from_str(&request_json)?;
                let counted =
                    counted_attempts(&self.store.connection, &task_id, current.generation)?;
                ensure!(
                    request
                        .max_attempts
                        .is_none_or(|limit| counted < u64::from(limit)),
                    "task's immutable attempt budget is exhausted; Retry cannot increase it"
                );
                let held:i64=self.store.connection.query_row("SELECT count(*) FROM reservations r JOIN assignments a USING(assignment_id) WHERE a.task_id=?1 AND r.phase!='released'",[&task_id],|r|r.get(0))?;
                ensure!(
                    held == 0,
                    "uncertain allocations remain reserved; retry cannot reclaim their capacity"
                );
                let tx = Transaction::new_unchecked(
                    &self.store.connection,
                    TransactionBehavior::Immediate,
                )?;
                tx.execute(
                    "UPDATE tasks SET status='queued' WHERE task_id=?1",
                    [&task_id],
                )?;
                crate::protocol::validate_launch_request(&request)?;
                tx.execute(
                    "DELETE FROM upgrade_task_holds WHERE task_id=?1",
                    [&task_id],
                )?;
                tx.execute("DELETE FROM retry_state WHERE task_id=?1", [&task_id])?;
                tx.commit()?;
                Ok(Response::Ok)
            }
            Request::Cancel { job_id } => {
                operator(principal)?;
                let tx = Transaction::new_unchecked(
                    &self.store.connection,
                    TransactionBehavior::Immediate,
                )?;
                let n = tx.execute("UPDATE jobs SET cancelled=1 WHERE job_id=?1", [&job_id])?;
                ensure!(n == 1, "unknown job");
                // Queued work ends now; running work ends when its drain releases it.
                tx.execute("UPDATE tasks SET status='cancelled' WHERE status='queued' AND task_id IN (SELECT task_id FROM task_specs WHERE job_id=?1)", [&job_id])?;
                tx.commit()?;
                Ok(Response::Ok)
            }
            Request::DrainNode { node_id, drain } => {
                operator(principal)?;
                let n = self.store.connection.execute(
                    "UPDATE nodes SET drain=?2 WHERE node_id=?1",
                    params![node_id, drain],
                )?;
                ensure!(n == 1, "unknown node");
                Ok(Response::Ok)
            }
            Request::Heartbeat { report } => {
                node(principal, &report.node_id)?;
                self.heartbeat(report, now)
            }
            // The server holds the request; here it is answered at once (006 SC-001).
            Request::AwaitWork { .. } => {
                ensure!(
                    matches!(principal, Principal::Node { .. }),
                    "waiting for work requires a node certificate"
                );
                Ok(Response::Work {
                    generation: self.work_generation(),
                })
            }
            Request::Prepared {
                assignment_id,
                generation,
                coordinator_epoch,
                record,
            } => {
                self.record_preparation(
                    principal,
                    &assignment_id,
                    generation,
                    coordinator_epoch,
                    &record,
                )?;
                self.grant(&assignment_id, generation, None, now)
            }
            Request::Renew {
                assignment_id,
                generation,
                coordinator_epoch,
                previous_sequence,
            } => {
                self.authorize_assignment(principal, &assignment_id, generation)?;
                ensure!(coordinator_epoch == self.epoch, "stale coordinator epoch");
                self.grant(&assignment_id, generation, Some(previous_sequence), now)
            }
            Request::Leases { items } => self.leases(principal, items, now),
            Request::Complete { submission } => self.accept(principal, submission, false),
            Request::PublishCheckpoint { submission } => self.accept(principal, submission, true),
            Request::Fail {
                assignment_id,
                generation,
                detail,
                failure_kind,
                yield_cause,
            } => {
                self.authorize_assignment(principal, &assignment_id, generation)?;
                self.record_failure(
                    &assignment_id,
                    generation,
                    // Kept in the ledger and shown in status: bounded, never refused.
                    bounded_failure_detail(&detail),
                    failure_kind,
                    yield_cause,
                    now,
                )?;
                Ok(Response::Ok)
            }
            Request::BeginUpload {
                assignment_id,
                generation,
                artifact,
            } => {
                self.authorize_assignment(principal, &assignment_id, generation)?;
                self.current_attempt(&assignment_id, generation)?;
                let begun = self.artifacts.begin(&assignment_id, generation, &artifact);
                let (upload_id, offset) = match begun {
                    // An upload reserves its room when it begins. Reservations of attempts
                    // that ended without committing are given back before one is refused.
                    Err(error) if error.is::<crate::artifacts::QuotaExhausted>() => {
                        self.drop_abandoned_uploads()?;
                        self.artifacts
                            .begin(&assignment_id, generation, &artifact)?
                    }
                    begun => begun?,
                };
                Ok(Response::Upload { upload_id, offset })
            }
            Request::UploadChunk {
                upload_id,
                offset,
                data_hex,
            } => {
                ensure!(data_hex.len() <= CHUNK_LIMIT * 2, "upload chunk too large");
                let meta = self.artifacts.metadata(&upload_id)?;
                self.authorize_assignment(principal, &meta.assignment_id, meta.generation)?;
                self.current_attempt(&meta.assignment_id, meta.generation)?;
                let offset = self
                    .artifacts
                    .append(&upload_id, offset, &hex::decode(data_hex)?)?;
                Ok(Response::Upload { upload_id, offset })
            }
            Request::CommitUpload { upload_id } => {
                let m = self.artifacts.metadata(&upload_id)?;
                self.authorize_assignment(principal, &m.assignment_id, m.generation)?;
                self.current_attempt(&m.assignment_id, m.generation)?;
                let m = if let Some(prepared) = &self.prepared_artifacts {
                    let (id, published) = prepared
                        .commit
                        .as_ref()
                        .context("upload has no prepared publication")?;
                    ensure!(
                        id == &upload_id
                            && published.assignment_id == m.assignment_id
                            && published.generation == m.generation
                            && published.artifact.sha256 == m.artifact.sha256
                            && published.artifact.size == m.artifact.size,
                        "upload metadata changed during publication"
                    );
                    self.verify_artifact(&published.artifact)?;
                    published.clone()
                } else {
                    self.artifacts.publish(&upload_id)?
                };
                self.store.connection.execute("INSERT OR IGNORE INTO publications(assignment_id,generation,sha256,size) VALUES (?1,?2,?3,?4)",params![m.assignment_id,db(m.generation)?,m.artifact.sha256,db(m.artifact.size)?])?;
                Ok(Response::Artifact {
                    artifact: m.artifact,
                })
            }
            Request::AbortUpload { upload_id } => {
                let m = self.artifacts.metadata(&upload_id)?;
                self.authorize_assignment(principal, &m.assignment_id, m.generation)?;
                self.artifacts.abort(&upload_id)?;
                Ok(Response::Ok)
            }
            Request::ReadArtifact {
                sha256,
                offset,
                max_bytes,
            } => {
                self.authorize_read(principal, &sha256)?;
                let (data, eof) = self.artifacts.read(&sha256, offset, max_bytes)?;
                Ok(Response::Chunk {
                    data_hex: hex::encode(data),
                    eof,
                })
            }
        }
    }
    fn validate_node_session(&self, principal: &Principal, request: Request) -> Result<Request> {
        match request {
            Request::OpenReplaySession {
                node_id,
                boot_id,
                session_id,
            } => {
                node(principal, &node_id)?;
                valid_id(&node_id)?;
                ensure!(!boot_id.trim().is_empty(), "node boot identity absent");
                ensure!(
                    !uuid::Uuid::parse_str(&session_id)
                        .context("replay session must be a UUID")?
                        .is_nil(),
                    "replay session UUID must not be nil"
                );
                let retired: bool = self.store.connection.query_row("SELECT EXISTS(SELECT 1 FROM replay_retired_sessions WHERE node_id=?1 AND session_id=?2)", params![node_id, session_id], |r| r.get(0))?;
                ensure!(!retired, "retired replay node session cannot reopen");
                Ok(Request::OpenReplaySession {
                    node_id,
                    boot_id,
                    session_id,
                })
            }
            Request::NodeSession {
                session_id,
                request,
            } => {
                let Principal::Node { node_id } = principal else {
                    bail!("node session requires the owning node certificate");
                };
                ensure!(
                    !matches!(
                        &*request,
                        Request::NodeSession { .. } | Request::OpenReplaySession { .. }
                    ),
                    "nested node sessions and wrapped session opening are forbidden"
                );
                let current: Option<(String, String, bool)> = self.store.connection.query_row(
                    "SELECT session_id,boot_id,ready FROM replay_node_sessions WHERE node_id=?1",
                    [node_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                ).optional()?;
                let (current, boot_id, ready) =
                    current.context("node has no registered replay session")?;
                ensure!(session_id == current, "stale replay node session");
                ensure!(
                    ready || matches!(&*request, Request::Heartbeat { .. }),
                    "replay session requires a complete recovery heartbeat before other node operations"
                );
                if let Request::Heartbeat { report } = &*request {
                    node(principal, &report.node_id)?;
                    ensure!(
                        report.boot_id == boot_id,
                        "replay heartbeat boot identity differs from its session"
                    );
                }
                Ok(*request)
            }
            request => {
                if let Principal::Node { node_id } = principal {
                    let registered: bool = self.store.connection.query_row(
                        "SELECT EXISTS(SELECT 1 FROM replay_node_sessions WHERE node_id=?1)",
                        [node_id],
                        |r| r.get(0),
                    )?;
                    ensure!(
                        !registered,
                        "registered replay node requires a current session wrapper"
                    );
                }
                Ok(request)
            }
        }
    }

    fn open_replay_session(
        &self,
        node_id: &str,
        boot_id: &str,
        session_id: &str,
    ) -> Result<Response> {
        let tx =
            Transaction::new_unchecked(&self.store.connection, TransactionBehavior::Immediate)?;
        let old: Option<(String, String)> = tx
            .query_row(
                "SELECT session_id,boot_id FROM replay_node_sessions WHERE node_id=?1",
                [node_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if old
            .as_ref()
            .is_some_and(|(old_session, _)| old_session == session_id)
        {
            ensure!(
                old.as_ref()
                    .is_some_and(|(_, old_boot)| old_boot == boot_id),
                "same replay session cannot change boot identity"
            );
        } else {
            // Commit session replacement and allocation fencing together. The
            // distributed schema bump prevents older binaries bypassing this fence.
            tx.execute(
                "UPDATE distributed_meta SET value=?1 WHERE key='schema'",
                [DISTRIBUTED_SCHEMA],
            )?;
            if let Some((old_session, _)) = old {
                tx.execute(
                    "INSERT INTO replay_retired_sessions(node_id,session_id) VALUES (?1,?2)",
                    params![node_id, old_session],
                )?;
            }
            tx.execute("INSERT INTO replay_node_sessions(node_id,session_id,boot_id,ready) VALUES (?1,?2,?3,0) ON CONFLICT(node_id) DO UPDATE SET session_id=excluded.session_id,boot_id=excluded.boot_id,ready=0", params![node_id, session_id, boot_id])?;
            tx.execute("UPDATE tasks SET status=CASE WHEN replay_safe=0 THEN 'needs_reconciliation' WHEN EXISTS(SELECT 1 FROM task_specs s JOIN jobs j USING(job_id) WHERE s.task_id=tasks.task_id AND j.cancelled=1) THEN 'cancelled' ELSE 'queued' END WHERE status NOT IN ('completed','cancelled') AND assignment_id IN (SELECT assignment_id FROM reservations WHERE node_id=?1 AND phase!='released')", [node_id])?;
            tx.execute("UPDATE reservations SET phase='uncertain',detail='replay node session replaced; require authoritative recovery and verified release' WHERE node_id=?1 AND phase!='released'", [node_id])?;
            tx.execute("INSERT OR IGNORE INTO allocation_fences(assignment_id,reason) SELECT assignment_id,'replay node session replaced' FROM reservations WHERE node_id=?1 AND phase!='released'", [node_id])?;
        }
        let mut rows = tx.prepare("SELECT r.assignment_id,a.generation,s.request_json,p.record_json,COALESCE(json_extract(p.record_json,'$.identity.boot_id'),json_extract(n.report_json,'$.boot_id')),r.lease_sequence,c.submission_json FROM reservations r JOIN assignments a USING(assignment_id) JOIN task_specs s USING(task_id) LEFT JOIN preparations p USING(assignment_id) LEFT JOIN nodes n ON n.node_id=r.node_id LEFT JOIN checkpoints c ON c.task_id=a.task_id WHERE r.node_id=?1 AND r.phase!='released' ORDER BY r.assignment_id")?;
        let values = rows
            .query_map([node_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    row_u64(r, 1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    row_u64(r, 5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(rows);
        // Only an agent that negotiated `contention/1` accepts per-job modes.
        let negotiated: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM nodes n, json_each(n.report_json,'$.features') f WHERE n.node_id=?1 AND f.value=?2)",
            params![node_id, FEATURE_CONTENTION],
            |r| r.get(0),
        )?;
        let allocations = values
            .into_iter()
            .map(
                |(
                    id,
                    generation,
                    request,
                    prepared,
                    previous_boot_id,
                    lease_sequence,
                    checkpoint,
                )| {
                    let mut request: crate::execution_model::LaunchRequest =
                        serde_json::from_str(&request)?;
                    request.assignment_id = id;
                    if !negotiated {
                        request.contention = None;
                    }
                    Ok(ReplayRecoveryAllocation {
                        assignment: Assignment {
                            node_id: node_id.into(),
                            generation,
                            coordinator_epoch: self.epoch,
                            request,
                            checkpoint: checkpoint
                                .map(|json| serde_json::from_str(&json))
                                .transpose()?,
                        },
                        prepared: prepared
                            .map(|json| serde_json::from_str(&json))
                            .transpose()?,
                        previous_boot_id,
                        lease_sequence,
                    })
                },
            )
            .collect::<Result<Vec<_>>>()?;
        let mut rows = tx.prepare("SELECT report_json FROM unrecognized_allocations WHERE node_id=?1 ORDER BY assignment_id")?;
        let unrecognized = rows
            .query_map([node_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(|json| serde_json::from_str(&json))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(rows);
        tx.commit()?;
        Ok(Response::ReplayRecovery {
            snapshot: ReplayRecoverySnapshot {
                session_id: session_id.into(),
                coordinator_epoch: self.epoch,
                allocations,
                unrecognized,
            },
        })
    }

    fn submit(&self, job: JobSpec, now: u64) -> Result<()> {
        valid_id(&job.job_id)?;
        ensure!(
            !job.tasks.is_empty() && job.tasks.len() <= 100_000,
            "job must have bounded tasks"
        );
        let pool = self.pool(&job.pool_id)?;
        let serialized = serde_json::to_string(&job)?;
        let tx =
            Transaction::new_unchecked(&self.store.connection, TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row(
                "SELECT spec_json FROM jobs WHERE job_id=?1",
                [&job.job_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(old) = old {
            ensure!(
                serde_json::to_value(serde_json::from_str::<JobSpec>(&old)?)?
                    == serde_json::to_value(&job)?,
                "job ID already exists with different specification"
            );
            return Ok(());
        }
        tx.execute("INSERT INTO jobs(job_id,pool_id,priority,submitted_ms,spec_json) VALUES (?1,?2,?3,?4,?5)",params![job.job_id,job.pool_id,job.priority,db(now)?,serialized])?;
        for request in &job.tasks {
            crate::protocol::validate_launch_request(request)?;
            valid_id(&request.task_id)?;
            ensure!(
                request.assignment_id.is_empty(),
                "submission assignment_id must be empty; coordinator creates it"
            );
            ensure!(
                !request.argv.is_empty() && !request.argv[0].is_empty(),
                "empty workload command"
            );
            ensure!(
                request.class == pool.class,
                "task and pool allocation classes differ"
            );
            ensure!(request.cwd.is_absolute(), "workload cwd must be absolute");
            ensure!(
                request.max_attempts.is_none_or(|limit| limit > 0),
                "max_attempts must be positive when configured"
            );
            ensure!(
                request.resources.cpu_millicores > 0 && request.resources.ram_mib > 0,
                "explicit positive CPU/RAM request required"
            );
            ensure!(
                request.input_artifacts.len() <= 64,
                "too many input artifacts"
            );
            let mut input_names = std::collections::BTreeSet::new();
            let mut input_bytes = 0u64;
            for input in &request.input_artifacts {
                ensure!(
                    !input.name.is_empty()
                        && input.name.len() <= 128
                        && !matches!(input.name.as_str(), "." | "..")
                        && input
                            .name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        && input_names.insert(&input.name),
                    "input names must be unique safe basenames"
                );
                input_bytes = input_bytes
                    .checked_add(input.size)
                    .context("input size overflow")?;
                ensure!(
                    input_bytes <= self.config.artifact_quota_bytes,
                    "input artifacts exceed configured storage bound"
                );
                let published: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM publications WHERE sha256=?1 AND size=?2)",
                    params![input.sha256, db(input.size)?],
                    |r| r.get(0),
                )?;
                ensure!(published, "input artifact has no durable publication");
                self.verify_artifact(&ArtifactRef {
                    sha256: input.sha256.clone(),
                    size: input.size,
                })?;
            }
            tx.execute(
                "INSERT INTO tasks(task_id,replay_safe,status) VALUES (?1,?2,'queued')",
                params![request.task_id, request.replay_safe],
            )?;
            tx.execute(
                "INSERT INTO task_specs(task_id,job_id,request_json) VALUES (?1,?2,?3)",
                params![request.task_id, job.job_id, serde_json::to_string(request)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    fn pool(&self, id: &str) -> Result<PoolSpec> {
        let json: String = self
            .store
            .connection
            .query_row("SELECT spec_json FROM pools WHERE pool_id=?1", [id], |r| {
                r.get(0)
            })
            .context("unknown pool")?;
        Ok(serde_json::from_str(&json)?)
    }
    fn heartbeat(&mut self, report: NodeReport, now: u64) -> Result<Response> {
        report.validate_bounds()?;
        valid_id(&report.node_id)?;
        ensure!(!report.boot_id.is_empty(), "node boot identity absent");
        // A sample age makes the agent's wall clock informational only.
        ensure!(
            report.sample_age_ms.is_some()
                || report.observed_at_unix_ms <= now.saturating_add(self.config.telemetry_ttl_ms),
            "node observation is in the future"
        );
        let fresh = report.fresh_at(now, self.config.telemetry_ttl_ms);
        let observed_live = report.allocations.iter().all(|a| {
            !matches!(
                a.phase,
                RemotePhase::Running
                    | RemotePhase::Draining
                    | RemotePhase::Authorized
                    | RemotePhase::Uncertain
            ) || a.observed.is_some()
        });
        let previous_observed:Option<u64>=self.store.connection.query_row("SELECT json_extract(report_json,'$.observed_at_unix_ms') FROM nodes WHERE node_id=?1",[&report.node_id],|r|row_u64(r,0)).optional()?;
        ensure!(
            previous_observed.is_none_or(|old| report.observed_at_unix_ms >= old),
            "node observation regressed; refusing delayed report"
        );
        let replay_ready: Option<bool> = self
            .store
            .connection
            .query_row(
                "SELECT ready FROM replay_node_sessions WHERE node_id=?1",
                [&report.node_id],
                |r| r.get(0),
            )
            .optional()?;
        if replay_ready == Some(false) {
            let mut rows = self.store.connection.prepare("SELECT r.assignment_id,a.generation FROM reservations r JOIN assignments a USING(assignment_id) WHERE r.node_id=?1 AND r.phase!='released'")?;
            for row in rows.query_map([&report.node_id], |r| {
                Ok((r.get::<_, String>(0)?, row_u64(r, 1)?))
            })? {
                let (id, generation) = row?;
                ensure!(
                    report
                        .allocations
                        .iter()
                        .any(|allocation| allocation.assignment_id == id
                            && allocation.generation == generation
                            && matches!(
                                allocation.phase,
                                RemotePhase::Released | RemotePhase::Uncertain
                            )),
                    "initial replay recovery heartbeat must include every retained allocation at its exact generation as released or uncertain: {id}"
                );
            }
        }
        let tx =
            Transaction::new_unchecked(&self.store.connection, TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO nodes(node_id,report_json,received_ms) VALUES (?1,?2,?3) ON CONFLICT(node_id) DO UPDATE SET report_json=excluded.report_json,received_ms=excluded.received_ms",params![report.node_id,serde_json::to_string(&report)?,db(now)?])?;
        let mut unknown_allocations = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for allocation in &report.allocations {
            ensure!(
                seen.insert(&allocation.assignment_id),
                "duplicate allocation report"
            );
            let owned:Option<(String,u64,String)>=tx.query_row("SELECT r.node_id,a.generation,r.phase FROM reservations r JOIN assignments a USING(assignment_id) WHERE assignment_id=?1",[&allocation.assignment_id],|r|Ok((r.get(0)?,row_u64(r,1)?,r.get(2)?))).optional()?;
            let Some((owner, generation, oldphase)) = owned else {
                let prior:Option<u64>=tx.query_row("SELECT generation FROM unrecognized_allocations WHERE node_id=?1 AND assignment_id=?2",params![report.node_id,allocation.assignment_id],|r|row_u64(r,0)).optional()?;
                ensure!(
                    prior.is_none_or(|generation| generation == allocation.generation),
                    "unrecognized allocation generation changed before release"
                );
                if allocation.phase == RemotePhase::Released {
                    tx.execute("DELETE FROM unrecognized_allocations WHERE node_id=?1 AND assignment_id=?2",params![report.node_id,allocation.assignment_id])?;
                } else {
                    tx.execute("INSERT INTO unrecognized_allocations(node_id,assignment_id,generation,report_json) VALUES (?1,?2,?3,?4) ON CONFLICT(node_id,assignment_id) DO UPDATE SET report_json=excluded.report_json",params![report.node_id,allocation.assignment_id,db(allocation.generation)?,serde_json::to_string(allocation)?])?;
                }
                continue;
            };
            ensure!(
                owner == report.node_id && generation == allocation.generation,
                "reported allocation belongs to another node/attempt"
            );
            let requested_phase = phase_name(allocation.phase);
            let sequence: u64 = tx.query_row(
                "SELECT lease_sequence FROM reservations WHERE assignment_id=?1",
                [&allocation.assignment_id],
                |r| row_u64(r, 0),
            )?;
            let fenced: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM allocation_fences WHERE assignment_id=?1)",
                [&allocation.assignment_id],
                |r| r.get(0),
            )?;
            let contradiction = oldphase == "released"
                && allocation.phase != RemotePhase::Released
                && previous_observed.is_none_or(|old| report.observed_at_unix_ms > old);
            let invalid_running = sequence == 0
                && matches!(
                    allocation.phase,
                    RemotePhase::Running | RemotePhase::Authorized
                );
            let phase = if allocation.phase == RemotePhase::Released {
                "released"
            } else if contradiction || invalid_running || allocation.phase == RemotePhase::Uncertain
            {
                "uncertain"
            } else if oldphase == "released" {
                "released"
            } else if fenced {
                "uncertain"
            } else if oldphase == "draining" {
                "draining"
            } else if oldphase == "running"
                && matches!(
                    allocation.phase,
                    RemotePhase::Offered | RemotePhase::Prepared | RemotePhase::Authorized
                )
            {
                "running"
            } else if oldphase == "authorized"
                && matches!(
                    allocation.phase,
                    RemotePhase::Offered | RemotePhase::Prepared
                )
            {
                "authorized"
            } else {
                requested_phase
            };
            // The node's reported cause travels with the drain (FR-018). Nodes that
            // do not report one drained under local resource pressure.
            let reported_cause = allocation
                .yield_cause
                .map(|cause| {
                    serde_json::to_value(cause).map(|v| v.as_str().unwrap_or_default().to_owned())
                })
                .transpose()?;
            if phase == "draining" {
                tx.execute("INSERT OR IGNORE INTO drain_requests(assignment_id,reason,cause) VALUES (?1,'node-local drain began',COALESCE(?2,'external_growth'))",params![allocation.assignment_id,reported_cause])?;
            }
            if phase == "uncertain" {
                tx.execute(
                    "INSERT OR IGNORE INTO allocation_fences(assignment_id,reason) VALUES (?1,?2)",
                    params![
                        allocation.assignment_id,
                        "node lifecycle uncertainty or contradictory report"
                    ],
                )?;
            }
            if contradiction || invalid_running {
                unknown_allocations.push(allocation.assignment_id.clone());
            }
            // A release report is a node assertion backed by its local journal, never a timeout inference.
            tx.execute("UPDATE reservations SET phase=?2,observed_json=?3,detail=?4,yield_cause=COALESCE(?5,yield_cause) WHERE assignment_id=?1",params![allocation.assignment_id,phase,allocation.observed.as_ref().map(serde_json::to_string).transpose()?,allocation.detail,reported_cause])?;
            // A fresh report of an offer still being prepared keeps it alive, so a long
            // download or launch queue is not fenced; an unreported offer still expires.
            if fresh && matches!(phase, "offered" | "prepared") {
                tx.execute(
                    "UPDATE reservations SET lease_deadline_ms=MAX(lease_deadline_ms,?2) WHERE assignment_id=?1 AND lease_sequence=0 AND phase IN ('offered','prepared')",
                    params![allocation.assignment_id, db(now.saturating_add(self.config.lease_ms))?],
                )?;
            }
        }
        let mut outstanding=tx.prepare("SELECT assignment_id FROM reservations WHERE node_id=?1 AND phase!='released' AND (?2 OR lease_sequence>0 OR phase='prepared')")?;
        let missing = outstanding
            .query_map(params![report.node_id, replay_ready.is_some()], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(outstanding);
        for id in missing.into_iter().filter(|id| !seen.contains(id)) {
            tx.execute("UPDATE reservations SET phase='uncertain',observed_json=NULL,detail='owning node omitted a prepared or authorized allocation; require reconciliation' WHERE assignment_id=?1",[&id])?;
            tx.execute("INSERT OR IGNORE INTO allocation_fences(assignment_id,reason) VALUES (?1,'allocation missing from owning node report')",[&id])?;
            unknown_allocations.push(id);
        }
        // A node that keeps naming allocations the ledger does not know, each under a new ID,
        // must not grow the ledger without end. One report lists every allocation a node has,
        // so more unrecognized rows than a report holds are no node's real state: the report
        // is refused and nothing of it is kept.
        let unrecognized: u64 = tx.query_row(
            "SELECT count(*) FROM unrecognized_allocations WHERE node_id=?1",
            [&report.node_id],
            |r| row_u64(r, 0),
        )?;
        ensure!(
            unrecognized <= MAX_REPORT_ALLOCATIONS as u64,
            "ERR_CEDEGRID_INVENTORY_LIMIT: this node has reported more than {MAX_REPORT_ALLOCATIONS} allocations the coordinator does not know; report the ones that ended as released"
        );
        let mut orphaned=tx.prepare("SELECT assignment_id FROM unrecognized_allocations WHERE node_id=?1 ORDER BY assignment_id")?;
        unknown_allocations.extend(
            orphaned
                .query_map([&report.node_id], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?,
        );
        drop(orphaned);
        if replay_ready == Some(false) {
            tx.execute(
                "UPDATE replay_node_sessions SET ready=1 WHERE node_id=?1",
                [&report.node_id],
            )?;
        }
        tx.commit()?;
        for allocation in &report.allocations {
            if allocation.phase == RemotePhase::Released {
                let state:Option<(String,u64)>=self.store.connection.query_row("SELECT t.status,a.generation FROM reservations r JOIN assignments a USING(assignment_id) JOIN tasks t USING(task_id) WHERE r.assignment_id=?1 AND t.assignment_id=r.assignment_id",[&allocation.assignment_id],|r|Ok((r.get(0)?,row_u64(r,1)?))).optional()?;
                if state.is_some_and(|(status, generation)| {
                    generation == allocation.generation
                        && matches!(status.as_str(), "queued" | "needs_reconciliation")
                }) {
                    self.record_failure(
                        &allocation.assignment_id,
                        allocation.generation,
                        "release after authorization expiry",
                        FailureKind::Yielded,
                        None,
                        now,
                    )?;
                }
            }
        }
        // A negotiated report states admission per resource; placement checks it.
        if fresh
            && observed_live
            && unknown_allocations.is_empty()
            && (report.expansion_allowed || report.contention.is_some())
        {
            self.schedule(&report, now)?;
        }
        let mut assignments = Vec::new();
        let mut offer_bytes = 0usize;
        let mut drain = Vec::new();
        let mut uncertain = unknown_allocations;
        let negotiated = report.features.iter().any(|f| f == FEATURE_CONTENTION);
        let rows = self.reservation_rows(&report.node_id)?;
        for (id, generation, phase, task_id) in rows {
            if phase == "released" {
                continue;
            }
            // A durable drain decision is recorded with its cause when issued.
            let cause = self.drain_cause(&id)?;
            if let Some(cause) = cause {
                self.store.connection.execute(
                    "INSERT OR IGNORE INTO drain_requests(assignment_id,reason,cause) VALUES (?1,'coordinator issued drain',?2)",
                    params![id, cause],
                )?;
            }
            // A stale report withholds grants and offers; leases, not the report, drain (FR-079).
            let should_drain = cause.is_some()
                || (phase == "uncertain"
                    && self.assignment_request(&id)?.class == AllocationClass::Opportunistic);
            if should_drain {
                drain.push(id.clone());
            }
            if phase == "uncertain" {
                uncertain.push(id.clone());
            }
            let never_authorized: bool = self.store.connection.query_row(
                "SELECT lease_sequence=0 FROM reservations WHERE assignment_id=?1",
                [&id],
                |r| r.get(0),
            )?;
            if phase == "uncertain" && never_authorized && !should_drain {
                drain.push(id.clone());
            }
            // Include revoked offers so a node can reconcile a lost offer delivery
            // without inventing its generation or launching its workload.
            if phase == "offered" || (phase == "uncertain" && never_authorized) {
                let mut request = self.assignment_request(&id)?;
                // A 0.2 agent refuses the field. An offer re-sent without it would
                // launch without its mode, so it waits for a negotiated report.
                if request.contention.is_some() && !negotiated {
                    if phase == "offered" {
                        continue;
                    }
                    request.contention = None;
                }
                let checkpoint: Option<String> = self
                    .store
                    .connection
                    .query_row(
                        "SELECT submission_json FROM checkpoints WHERE task_id=?1",
                        [&task_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let assignment = Assignment {
                    node_id: report.node_id.clone(),
                    generation,
                    coordinator_epoch: self.epoch,
                    request,
                    checkpoint: checkpoint.map(|s| serde_json::from_str(&s)).transpose()?,
                };
                // The node's client refuses a reply over its limit and would then learn of no
                // offer at all. Offers that do not fit wait for a later heartbeat; the first
                // always goes, since one task with its checkpoint fits.
                let size = serde_json::to_vec(&assignment)?.len();
                if !assignments.is_empty() && offer_bytes + size > HEARTBEAT_OFFER_BYTES {
                    continue;
                }
                offer_bytes += size;
                assignments.push(assignment);
            }
        }
        uncertain.sort();
        uncertain.dedup();
        Ok(Response::Heartbeat {
            reply: HeartbeatReply {
                coordinator_epoch: self.epoch,
                assignments,
                drain,
                uncertain,
                features: COORDINATOR_FEATURES.map(String::from).to_vec(),
            },
        })
    }
    fn replay_node_can_admit(&self, node_id: &str) -> Result<bool> {
        let ready: Option<bool> = self
            .store
            .connection
            .query_row(
                "SELECT ready FROM replay_node_sessions WHERE node_id=?1",
                [node_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(ready) = ready else {
            return Ok(true);
        };
        if !ready {
            return Ok(false);
        }
        let blocked: bool = self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM reservations WHERE node_id=?1 AND phase='uncertain') OR EXISTS(SELECT 1 FROM unrecognized_allocations WHERE node_id=?1)",
            [node_id], |r| r.get(0),
        )?;
        Ok(!blocked)
    }

    fn replay_request_allowed(
        &self,
        node_id: &str,
        request: &crate::execution_model::LaunchRequest,
    ) -> Result<bool> {
        let replayable: bool = self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM replay_node_sessions WHERE node_id=?1)",
            [node_id],
            |r| r.get(0),
        )?;
        Ok(!replayable
            || (request.replay_safe
                && request.class == AllocationClass::Opportunistic
                && !request
                    .required_controls
                    .iter()
                    .any(|control| control == "storage.durable_local")))
    }

    /// The node's unreleased reservations, each at the larger of its request and its usage;
    /// CPU at the request where the node reports plain CPU admission (006 SC-002).
    fn node_charge(&self, report: &NodeReport) -> Result<Resources> {
        let plain_cpu = report.contention.as_ref().is_some_and(|contention| {
            contention
                .resources
                .get(&crate::contention::ResourceKey::Cpu)
                .is_some_and(|cpu| cpu.plain_admission)
        });
        let mut charge = Resources::default();
        let mut active=self.store.connection.prepare("SELECT resources_json,observed_json FROM reservations WHERE node_id=?1 AND phase!='released'")?;
        for row in active.query_map([&report.node_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })? {
            let (r, o) = row?;
            let r: Resources = serde_json::from_str(&r)?;
            let o: Option<Resources> = o.map(|o| serde_json::from_str(&o)).transpose()?;
            let mut one = Resources::charge(&r, o.as_ref());
            if plain_cpu {
                one.cpu_millicores = r.cpu_millicores;
            }
            charge.add_checked(&one)?;
        }
        Ok(charge)
    }
    fn schedule(&self, report: &NodeReport, now: u64) -> Result<()> {
        let drain: bool = self.store.connection.query_row(
            "SELECT drain FROM nodes WHERE node_id=?1",
            [&report.node_id],
            |r| r.get(0),
        )?;
        if drain || !self.replay_node_can_admit(&report.node_id)? {
            return Ok(());
        }
        let tx =
            Transaction::new_unchecked(&self.store.connection, TransactionBehavior::Immediate)?;
        let unstarted: u32 = tx.query_row(
            "SELECT count(*) FROM reservations WHERE node_id=?1 AND phase='offered'",
            [&report.node_id],
            |r| r.get(0),
        )?;
        let mut remaining_slots = report.launch_slots.saturating_sub(unstarted);
        let mut node_workers: u32 = tx.query_row(
            "SELECT count(*) FROM reservations WHERE node_id=?1 AND phase!='released'",
            [&report.node_id],
            |r| r.get(0),
        )?;
        let worker_limit = report.contention.as_ref().and_then(|c| c.max_workers);
        let mut charge = self.node_charge(report)?;
        let mut preemption = PreemptionPass {
            projected: charge.clone(),
            ..PreemptionPass::default()
        };
        // A negotiated report's open GPU compute admission is room for one more own process on
        // the device, by the node's time-slice rule, so this pass places at most one new GPU task
        // on each device; the next report counts it (FR-022, FR-028, FR-089). Where admission on
        // the device is plain, that rule does not apply and the device's memory alone bounds
        // the pass (006 FR-007).
        let mut gpu_placed: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut stmt=tx.prepare("SELECT t.task_id,t.generation,s.request_json,j.pool_id FROM tasks t JOIN task_specs s USING(task_id) JOIN jobs j USING(job_id) WHERE t.status='queued' AND j.cancelled=0 AND NOT EXISTS(SELECT 1 FROM upgrade_task_holds h WHERE h.task_id=t.task_id) ORDER BY j.priority DESC,s.sequence ASC")?;
        let queued = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    row_u64(r, 1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        for (task, generation, json, pool_id) in queued {
            let not_before: u64 = tx
                .query_row(
                    "SELECT not_before_ms FROM retry_state WHERE task_id=?1",
                    [&task],
                    |r| row_u64(r, 0),
                )
                .optional()?
                .unwrap_or(0);
            if now < not_before {
                continue;
            }
            let pool = self.pool(&pool_id)?;
            if !pool.node_ids.contains(&report.node_id) {
                continue;
            }
            // Only a task's current attempt counts as one of the pool's workers. A node that
            // reports an attempt the task has left as live again keeps its own capacity
            // charged, and takes no worker place from the pool's other nodes.
            let count:u32=tx.query_row("SELECT count(*) FROM reservations r JOIN assignments a USING(assignment_id) JOIN task_specs s USING(task_id) JOIN jobs j USING(job_id) JOIN tasks t USING(task_id) WHERE j.pool_id=?1 AND r.phase!='released' AND t.assignment_id=r.assignment_id AND t.status NOT IN ('completed','cancelled')",[&pool_id],|r|r.get(0))?;
            if pool.max_workers == 0 {
                continue;
            }
            let mut request: crate::execution_model::LaunchRequest = serde_json::from_str(&json)?;
            if !self.replay_request_allowed(&report.node_id, &request)? {
                continue;
            }
            if let Some(limit) = request.max_attempts
                && counted_attempts(&tx, &task, generation)? >= u64::from(limit)
            {
                tx.execute(
                    "UPDATE tasks SET status='needs_reconciliation' WHERE task_id=?1",
                    [&task],
                )?;
                continue;
            }
            if !request
                .required_controls
                .iter()
                .all(|c| report.available_controls.contains(c))
            {
                continue;
            }
            // A task retained on another node cannot preempt work while it is itself fenced.
            let held:i64=tx.query_row("SELECT count(*) FROM reservations r JOIN assignments a USING(assignment_id) WHERE a.task_id=?1 AND r.phase!='released'",[&task],|r|r.get(0))?;
            if held > 0 {
                continue;
            }
            if let Some(contention) = &report.contention
                && request.resources.gpu_memory_mib.keys().any(|uuid| {
                    gpu_placed.contains(uuid)
                        && !contention
                            .resources
                            .get(&crate::contention::ResourceKey::GpuCompute(uuid.clone()))
                            .is_some_and(|state| state.plain_admission)
                })
            {
                continue;
            }
            let mut next = charge.clone();
            next.add_checked(&request.resources)?;
            // Held admission is no exhaustion: the task waits and preempts nothing.
            let placement = placement(report, &request, &next);
            // Zero slots below the agent's worker limit mean it paces its growth.
            let paced =
                remaining_slots == 0 && worker_limit.is_some_and(|limit| node_workers < limit);
            if placement == Placement::Closed || paced {
                continue;
            }
            if remaining_slots == 0
                || count >= pool.max_workers
                || placement == Placement::Exhausted
            {
                self.request_preemption(&tx, report, &request, &pool, count, &mut preemption)?;
                continue;
            }
            request.assignment_id = uuid::Uuid::new_v4().to_string();
            let nextgen = generation.checked_add(1).context("generation overflow")?;
            tx.execute(
                "INSERT INTO assignments(assignment_id,task_id,generation) VALUES (?1,?2,?3)",
                params![request.assignment_id, task, db(nextgen)?],
            )?;
            tx.execute("UPDATE tasks SET status='assigned',generation=?2,assignment_id=?3 WHERE task_id=?1",params![task,db(nextgen)?,request.assignment_id])?;
            tx.execute("INSERT INTO reservations(assignment_id,node_id,phase,resources_json,lease_deadline_ms,epoch) VALUES (?1,?2,'offered',?3,?4,?5)",params![request.assignment_id,report.node_id,serde_json::to_string(&request.resources)?,db(now.saturating_add(self.config.lease_ms))?,db(self.epoch)?])?;
            charge = next;
            preemption.projected.add_checked(&request.resources)?;
            remaining_slots -= 1;
            gpu_placed.extend(request.resources.gpu_memory_mib.keys().cloned());
            node_workers += 1;
        }
        tx.commit()?;
        Ok(())
    }
    fn request_preemption(
        &self,
        tx: &Transaction<'_>,
        report: &NodeReport,
        request: &crate::execution_model::LaunchRequest,
        pool: &PoolSpec,
        count: u32,
        pass: &mut PreemptionPass,
    ) -> Result<()> {
        if placement(report, request, &request.resources) != Placement::Fits {
            return Ok(());
        }
        let priority: i32 = tx.query_row(
            "SELECT j.priority FROM jobs j JOIN task_specs s USING(job_id) WHERE s.task_id=?1",
            [&request.task_id],
            |r| r.get(0),
        )?;
        let mut statement=tx.prepare("SELECT r.assignment_id,r.resources_json,r.observed_json,j.pool_id,p.spec_json FROM reservations r JOIN assignments a USING(assignment_id) JOIN tasks t USING(task_id) JOIN task_specs s USING(task_id) JOIN jobs j USING(job_id) JOIN pools p USING(pool_id) WHERE r.node_id=?1 AND r.phase NOT IN ('released','uncertain') AND j.priority<?2 AND t.replay_safe=1 AND json_extract(s.request_json,'$.class')='opportunistic' ORDER BY j.priority ASC,s.sequence DESC")?;
        let candidates = statement
            .query_map(params![report.node_id, priority], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut projected = pass.projected.clone();
        let mut selected = Vec::new();
        let mut selected_counts = pass.pool_victims.clone();
        let mut frees_pool_slot = count < pool.max_workers;
        for (id, resources, observed, candidate_pool, pool_json) in candidates {
            // A victim another waiting task claimed in this pass frees nothing more.
            if pass.victims.contains(&id) {
                continue;
            }
            let protected: PoolSpec = serde_json::from_str(&pool_json)?;
            let active:u32=tx.query_row("SELECT count(*) FROM reservations r JOIN assignments a USING(assignment_id) JOIN task_specs s USING(task_id) JOIN jobs j USING(job_id) WHERE j.pool_id=?1 AND r.phase!='released'",[&candidate_pool],|r|r.get(0))?;
            let already = selected_counts.get(&candidate_pool).copied().unwrap_or(0);
            if active.saturating_sub(already) <= protected.min_workers {
                continue;
            }
            let resource: Resources = serde_json::from_str(&resources)?;
            let observed: Option<Resources> =
                observed.map(|o| serde_json::from_str(&o)).transpose()?;
            projected.subtract_saturating(&Resources::charge(&resource, observed.as_ref()));
            frees_pool_slot |= candidate_pool == pool.pool_id;
            *selected_counts.entry(candidate_pool).or_default() += 1;
            selected.push(id);
            let mut future = projected.clone();
            future.add_checked(&request.resources)?;
            if frees_pool_slot && placement(report, request, &future) == Placement::Fits {
                for id in &selected {
                    tx.execute(
                        "INSERT OR IGNORE INTO drain_requests(assignment_id,reason) VALUES (?1,?2)",
                        params![
                            id,
                            format!(
                                "higher-priority task {} awaits confirmed release",
                                request.task_id
                            )
                        ],
                    )?;
                }
                pass.victims.extend(selected);
                pass.pool_victims = selected_counts;
                pass.projected = future;
                break;
            }
        }
        Ok(())
    }
    fn record_failure(
        &self,
        id: &str,
        generation: u64,
        detail: &str,
        kind: FailureKind,
        cause: Option<crate::contention::YieldCause>,
        now: u64,
    ) -> Result<()> {
        let tx =
            Transaction::new_unchecked(&self.store.connection, TransactionBehavior::Immediate)?;
        let seen: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM failure_receipts WHERE assignment_id=?1)",
            [id],
            |r| r.get(0),
        )?;
        if seen {
            return Ok(());
        }
        let (phase,task):(String,String)=tx.query_row("SELECT r.phase,a.task_id FROM reservations r JOIN assignments a USING(assignment_id) WHERE assignment_id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?)))?;
        ensure!(
            phase == "released",
            "failure cannot release uncertain capacity"
        );
        let current = self.store.task(&task)?;
        ensure!(
            current.generation == generation && current.assignment_id.as_deref() == Some(id),
            "stale failure report"
        );
        // A recorded cause decides, never the detail text (FR-018).
        let recorded: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM drain_requests WHERE assignment_id=?1) OR EXISTS(SELECT 1 FROM reservations WHERE assignment_id=?1 AND yield_cause IS NOT NULL)",
            [id],
            |r| r.get(0),
        )?;
        // An out-of-memory kill own work did not cause costs no failure and no attempt (FR-076).
        let not_own_fault = cause == Some(crate::contention::YieldCause::OomNotOwnFault)
            || tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM reservations WHERE assignment_id=?1 AND yield_cause='oom_not_own_fault')",
                [id],
                |r| r.get(0),
            )?;
        // A preparation reached the coordinator and no lease ever went out: it refused the first
        // authorization, so nothing ran. That costs no failure and no attempt (FR-018).
        let refused = !recorded
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM reservations r JOIN preparations p USING(assignment_id) WHERE r.assignment_id=?1 AND r.lease_sequence=0)",
                [id],
                |r| r.get(0),
            )?;
        let yielded = not_own_fault
            || refused
            || kind == FailureKind::Yielded
            || recorded
            || self.should_drain(id)?;
        let previous: u32 = tx
            .query_row(
                "SELECT failures FROM retry_state WHERE task_id=?1",
                [&task],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let failures = if yielded {
            previous
        } else {
            previous.checked_add(1).context("failure count overflow")?
        };
        let prior_yields: u32 = tx
            .query_row(
                "SELECT yield_count FROM retry_state WHERE task_id=?1",
                [&task],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let yield_count = if yielded {
            prior_yields
                .checked_add(1)
                .context("yield count overflow")?
        } else {
            0
        };
        let (base, maximum, exponent) = if yielded {
            (
                self.config.yield_retry_backoff_ms,
                self.config.yield_retry_backoff_max_ms,
                yield_count,
            )
        } else {
            (
                self.config.retry_backoff_ms,
                self.config.retry_backoff_max_ms,
                failures,
            )
        };
        let delay = base
            .saturating_mul(
                1u64.checked_shl(exponent.saturating_sub(1))
                    .unwrap_or(u64::MAX),
            )
            .min(maximum);
        let request = self.assignment_request(id)?;
        // Kills own work did not cause go uncounted up to 3 × max_attempts times, then count as
        // attempts, so others' growth cannot requeue a task forever (R6).
        let before = oom_requeues(&tx, &task)?;
        let oom_uncounted = not_own_fault
            && request
                .max_attempts
                .is_none_or(|limit| before < 3 * u64::from(limit));
        let uncounted = oom_uncounted || refused;
        // This receipt is not written yet.
        let counted =
            counted_attempts(&tx, &task, generation)?.saturating_sub(u64::from(uncounted));
        let attempts_available = request
            .max_attempts
            .is_none_or(|limit| counted < u64::from(limit));
        let cancelled: bool = tx.query_row(
            "SELECT j.cancelled FROM task_specs s JOIN jobs j USING(job_id) WHERE s.task_id=?1",
            [&task],
            |r| r.get(0),
        )?;
        if !matches!(
            current.status,
            TaskStatus::Completed | TaskStatus::Cancelled
        ) {
            // Cancellation is terminal; unsafe work keeps its reconciliation flag.
            let next = if !current.replay_safe {
                "needs_reconciliation"
            } else if cancelled {
                "cancelled"
            } else if failures < self.config.retry_limit && attempts_available {
                "queued"
            } else {
                "needs_reconciliation"
            };
            tx.execute(
                "UPDATE tasks SET status=?2 WHERE task_id=?1",
                params![task, next],
            )?;
            tx.execute("INSERT INTO retry_state(task_id,failures,not_before_ms,yield_count) VALUES (?1,?2,?3,?4) ON CONFLICT(task_id) DO UPDATE SET failures=excluded.failures,not_before_ms=excluded.not_before_ms,yield_count=excluded.yield_count",params![task,failures,db(now.saturating_add(delay))?,yield_count])?;
        }
        tx.execute(
            "INSERT INTO failure_receipts(assignment_id,failure_kind) VALUES (?1,?2)",
            params![
                id,
                if refused {
                    "authorization_refused"
                } else if uncounted {
                    "oom_not_own_fault"
                } else if yielded {
                    "yielded"
                } else {
                    "execution_failure"
                }
            ],
        )?;
        tx.execute(
            "UPDATE reservations SET detail=?2 WHERE assignment_id=?1",
            params![
                id,
                format!(
                    "{detail}{}; execution failures={failures}/{}, consecutive yields={yield_count}, attempt={generation}/{:?}, retry delay={delay}ms",
                    // No lease went out: the coordinator refused, or the gate never asked again.
                    if refused {
                        "; never authorized, so no attempt was used"
                    } else {
                        ""
                    },
                    self.config.retry_limit,
                    request.max_attempts
                )
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
    fn assignment_request(&self, id: &str) -> Result<crate::execution_model::LaunchRequest> {
        let json:String=self.store.connection.query_row("SELECT request_json FROM task_specs JOIN assignments USING(task_id) WHERE assignment_id=?1",[id],|r|r.get(0))?;
        let mut r: crate::execution_model::LaunchRequest = serde_json::from_str(&json)?;
        r.assignment_id = id.to_owned();
        Ok(r)
    }
    fn reservation_rows(&self, node_id: &str) -> Result<Vec<(String, u64, String, String)>> {
        let mut s=self.store.connection.prepare("SELECT assignment_id,generation,phase,task_id FROM reservations JOIN assignments USING(assignment_id) JOIN task_specs USING(task_id) WHERE node_id=?1 ORDER BY task_specs.sequence,assignment_id")?;
        Ok(s.query_map([node_id], |r| {
            Ok((r.get(0)?, row_u64(r, 1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?)
    }
    fn authorize_assignment(&self, p: &Principal, id: &str, generation: u64) -> Result<()> {
        let(owner,g):(String,u64)=self.store.connection.query_row("SELECT node_id,generation FROM reservations JOIN assignments USING(assignment_id) WHERE assignment_id=?1",[id],|r|Ok((r.get(0)?,row_u64(r,1)?)))?;
        ensure!(g == generation, "assignment generation mismatch");
        match p {
            // Launch authorization, renewals, results and uploads are bound to
            // the node that owns the assignment, never to an operator identity.
            Principal::Operator => {
                bail!("assignment-scoped requests require the owning node certificate")
            }
            Principal::Node { node_id } => {
                ensure!(node_id == &owner, "assignment belongs to a different node");
                Ok(())
            }
        }
    }
    fn current_attempt(&self, id: &str, generation: u64) -> Result<String> {
        let task: String = self.store.connection.query_row(
            "SELECT task_id FROM assignments WHERE assignment_id=?1",
            [id],
            |r| r.get(0),
        )?;
        let current = self.store.task(&task)?;
        ensure!(
            current.generation == generation && current.assignment_id.as_deref() == Some(id),
            "stale attempt"
        );
        ensure!(
            matches!(current.status, TaskStatus::Assigned | TaskStatus::Completed),
            "task requires reconciliation or retry"
        );
        Ok(task)
    }
    fn should_drain(&self, id: &str) -> Result<bool> {
        Ok(self.drain_cause(id)?.is_some())
    }
    /// Why the coordinator drains an allocation, if it does.
    fn drain_cause(&self, id: &str) -> Result<Option<&'static str>> {
        let(cancelled,node_drain,pool_json):(bool,bool,String)=self.store.connection.query_row("SELECT j.cancelled,n.drain,p.spec_json FROM reservations r JOIN assignments a USING(assignment_id) JOIN task_specs s USING(task_id) JOIN jobs j USING(job_id) JOIN pools p USING(pool_id) JOIN nodes n ON n.node_id=r.node_id WHERE assignment_id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let pool: PoolSpec = serde_json::from_str(&pool_json)?;
        let owner: String = self.store.connection.query_row(
            "SELECT node_id FROM reservations WHERE assignment_id=?1",
            [id],
            |r| r.get(0),
        )?;
        let preempt: bool = self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM drain_requests WHERE assignment_id=?1)",
            [id],
            |r| r.get(0),
        )?;
        let draining: bool = self.store.connection.query_row(
            "SELECT phase='draining' FROM reservations WHERE assignment_id=?1",
            [id],
            |r| r.get(0),
        )?;
        if cancelled || node_drain {
            return Ok(Some("operator_drain"));
        }
        if preempt || draining || !pool.node_ids.contains(&owner) {
            return Ok(Some("coordinator_drain"));
        }
        // As in the scheduler's count: only tasks' current attempts rank ahead of this one.
        let rank:u32=self.store.connection.query_row("SELECT count(*) FROM reservations r JOIN assignments a USING(assignment_id) JOIN task_specs s USING(task_id) JOIN jobs j USING(job_id) JOIN tasks t USING(task_id) WHERE j.pool_id=?1 AND r.phase!='released' AND (r.assignment_id=?2 OR (t.assignment_id=r.assignment_id AND t.status NOT IN ('completed','cancelled') AND s.sequence<(SELECT sequence FROM task_specs JOIN assignments USING(task_id) WHERE assignment_id=?2)))",params![pool.pool_id,id],|r|r.get(0))?;
        Ok((rank > pool.max_workers).then_some("coordinator_drain"))
    }
    fn grant(
        &self,
        id: &str,
        generation: u64,
        previous: Option<u64>,
        now: u64,
    ) -> Result<Response> {
        self.current_attempt(id, generation)?;
        let(phase,seq,deadline):(String,u64,u64)=self.store.connection.query_row("SELECT phase,lease_sequence,lease_deadline_ms FROM reservations WHERE assignment_id=?1",[id],|r|Ok((r.get(0)?,row_u64(r,1)?,row_u64(r,2)?)))?;
        ensure!(
            !matches!(phase.as_str(), "released" | "uncertain"),
            "allocation needs reconciliation before authorization"
        );
        let drain = self.should_drain(id)?;
        let request = self.assignment_request(id)?;
        let owner: String = self.store.connection.query_row(
            "SELECT node_id FROM reservations WHERE assignment_id=?1",
            [id],
            |r| r.get(0),
        )?;
        ensure!(
            self.replay_node_can_admit(&owner)? && self.replay_request_allowed(&owner, &request)?,
            "replay node authorization requires completed recovery and replay-safe opportunistic work without durable-local requirements"
        );
        let (received, report_json): (u64, String) = self.store.connection.query_row(
            "SELECT n.received_ms,n.report_json FROM reservations r JOIN nodes n ON n.node_id=r.node_id WHERE r.assignment_id=?1",
            [id], |r| Ok((row_u64(r, 0)?, r.get(1)?)),
        )?;
        let report: NodeReport = serde_json::from_str(&report_json)?;
        let ttl = self.config.telemetry_ttl_ms;
        // While the node's last report was stale, nothing is renewed; leases run out (FR-079).
        ensure!(
            seq == 0 || drain || report.fresh_at(received, ttl),
            "report_stale: the node's last report is stale; renewals resume with a fresh one"
        );
        if seq == 0 && !drain {
            ensure!(
                now.saturating_sub(received) <= ttl
                    && report.fresh_at(received, ttl)
                    && (report.sample_age_ms.is_some()
                        || now.saturating_sub(report.observed_at_unix_ms) <= ttl),
                "initial execution authorization requires fresh capacity evidence"
            );
            // This request is already reserved. Never add it twice and never drop
            // uncertain siblings. A deficit on an unrelated UUID cannot authorize
            // this UUID, nor block independently qualified CPU/other-GPU capacity.
            let charge = self.node_charge(&report)?;
            match authorization_placement(&report, &request, &charge) {
                Placement::Fits => {}
                Placement::Closed => bail!(
                    "initial execution authorization requires current per-resource and per-device admission and a compatible allocation class"
                ),
                Placement::Exhausted => bail!(
                    "initial execution authorization exceeds current CPU/RAM or requested GPU budget"
                ),
            }
        }
        if seq > 0 && deadline <= now && request.class == AllocationClass::Opportunistic {
            bail!("allocation lease expired")
        }
        let retry = match previous {
            None => seq > 0,
            Some(p) => {
                ensure!(seq > 0, "allocation was not prepared");
                ensure!(
                    p == seq || p.checked_add(1) == Some(seq),
                    "stale lease sequence"
                );
                p != seq
            }
        };
        let (next_seq, next_deadline) = if retry || drain {
            (seq, deadline)
        } else {
            (
                seq.checked_add(1).context("lease sequence overflow")?,
                now.saturating_add(self.config.lease_ms),
            )
        };
        if !retry && !drain {
            self.store.connection.execute("UPDATE reservations SET phase='authorized',lease_sequence=?2,lease_deadline_ms=?3,epoch=?4 WHERE assignment_id=?1",params![id,db(next_seq)?,db(next_deadline)?,db(self.epoch)?])?;
        }
        Ok(Response::Lease {
            lease: Lease {
                assignment_id: id.to_owned(),
                generation,
                coordinator_epoch: self.epoch,
                sequence: next_seq,
                valid_for_ms: next_deadline.saturating_sub(now).min(self.config.lease_ms),
                drain,
            },
        })
    }
    fn expire(&self, now: u64) -> Result<()> {
        let mut s=self.store.connection.prepare("SELECT r.assignment_id,a.task_id,a.generation,s.request_json FROM reservations r JOIN assignments a USING(assignment_id) JOIN task_specs s USING(task_id) WHERE r.phase NOT IN ('released','uncertain') AND r.lease_deadline_ms<=?1")?;
        let rows = s
            .query_map([db(now)?], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    row_u64(r, 2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(s);
        for (id, task, generation, json) in rows {
            let req: crate::execution_model::LaunchRequest = serde_json::from_str(&json)?;
            if req.class == AllocationClass::Opportunistic {
                // Commit all three writes together. A reservation left uncertain
                // by a failed task update would be skipped by every later sweep.
                let tx = Transaction::new_unchecked(
                    &self.store.connection,
                    TransactionBehavior::Immediate,
                )?;
                tx.execute("UPDATE reservations SET phase='uncertain',detail='authorization expired; capacity retained until release confirmation' WHERE assignment_id=?1",[&id])?;
                tx.execute("INSERT OR IGNORE INTO allocation_fences(assignment_id,reason) VALUES (?1,'lease expired')",[&id])?;
                crate::state::expire_attempt(&tx, &task, generation)?;
                tx.commit()?;
            }
        }
        Ok(())
    }
    fn accept(
        &self,
        p: &Principal,
        submission: ResultSubmission,
        checkpoint: bool,
    ) -> Result<Response> {
        self.authorize_assignment(p, &submission.assignment_id, submission.generation)?;
        let task: String = self.store.connection.query_row(
            "SELECT task_id FROM assignments WHERE assignment_id=?1",
            [&submission.assignment_id],
            |r| r.get(0),
        )?;
        ensure!(task == submission.task_id, "result task mismatch");
        for artifact in &submission.artifacts {
            ensure!(
                self.published_by(&submission.assignment_id, submission.generation, artifact)?,
                "result references unpublished artifact"
            );
            self.verify_artifact(artifact)?;
        }
        let serialized = serde_json::to_string(&submission)?;
        let hash = hex::encode(Sha256::digest(serialized.as_bytes()));
        if checkpoint {
            let committed: Option<(String, String)> = self
                .store
                .connection
                .query_row(
                    "SELECT submission_json,receipt_hash FROM checkpoints WHERE task_id=?1",
                    [&task],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((json, committed_hash)) = committed {
                let committed: ResultSubmission = serde_json::from_str(&json)?;
                if committed.assignment_id == submission.assignment_id
                    && committed.generation == submission.generation
                    && committed_hash == hash
                {
                    // Acknowledges an existing strong commit after local state loss;
                    // it does not publish new progress or revive this fenced attempt.
                    return Ok(Response::Receipt {
                        receipt: Receipt {
                            task_id: task,
                            assignment_id: submission.assignment_id,
                            generation: submission.generation,
                            receipt_hash: committed_hash,
                        },
                    });
                }
            }
        }
        self.current_attempt(&submission.assignment_id, submission.generation)?;
        if self.store.status(&task)? != TaskStatus::Completed {
            let seq: u64 = self.store.connection.query_row(
                "SELECT lease_sequence FROM reservations WHERE assignment_id=?1",
                [&submission.assignment_id],
                |r| row_u64(r, 0),
            )?;
            ensure!(seq > 0, "result requires a verified authorized launch");
        }
        if checkpoint {
            ensure!(
                self.store.status(&task)? == TaskStatus::Assigned,
                "completed task cannot change checkpoint"
            );
            let sequence = submission
                .result
                .get("checkpoint_sequence")
                .and_then(serde_json::Value::as_u64)
                .filter(|v| *v > 0)
                .context("checkpoint requires positive per-attempt checkpoint_sequence")?;
            let old: Option<(String, String)> = self
                .store
                .connection
                .query_row(
                    "SELECT submission_json,receipt_hash FROM checkpoints WHERE task_id=?1",
                    [&task],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((json, old_hash)) = old {
                let old: ResultSubmission = serde_json::from_str(&json)?;
                if old.generation == submission.generation {
                    let old_seq = old
                        .result
                        .get("checkpoint_sequence")
                        .and_then(serde_json::Value::as_u64)
                        .context("stored checkpoint sequence absent")?;
                    ensure!(
                        sequence > old_seq || (sequence == old_seq && old_hash == hash),
                        "checkpoint replay would rewind or replace accepted progress"
                    );
                }
            }
            self.store.connection.execute("INSERT INTO checkpoints(task_id,submission_json,receipt_hash) VALUES (?1,?2,?3) ON CONFLICT(task_id) DO UPDATE SET submission_json=excluded.submission_json,receipt_hash=excluded.receipt_hash",params![task,serialized,hash])?;
        } else {
            // Payload and existing receipt ledger commit together, including exact lost-ACK replay.
            let tx =
                Transaction::new_unchecked(&self.store.connection, TransactionBehavior::Immediate)?;
            let current = self.store.task(&task)?;
            if current.status == TaskStatus::Completed {
                ensure!(
                    current.receipt_hash.as_deref() == Some(&hash),
                    "different result already accepted"
                );
            } else {
                ensure!(
                    current.status == TaskStatus::Assigned,
                    "task cannot accept results"
                );
                tx.execute(
                    "INSERT INTO result_payloads(task_id,submission_json) VALUES (?1,?2)",
                    params![task, serialized],
                )?;
                tx.execute(
                    "UPDATE tasks SET status='completed',receipt_hash=?2 WHERE task_id=?1",
                    params![task, hash],
                )?;
            }
            tx.commit()?;
        }
        Ok(Response::Receipt {
            receipt: Receipt {
                task_id: task,
                assignment_id: submission.assignment_id,
                generation: submission.generation,
                receipt_hash: hash,
            },
        })
    }
    fn authorize_read(&self, p: &Principal, hash: &str) -> Result<()> {
        if matches!(p, Principal::Operator) {
            return Ok(());
        }
        let Principal::Node { node_id } = p else {
            unreachable!()
        };
        let allowed:bool=self.store.connection.query_row("SELECT EXISTS(SELECT 1 FROM publications p JOIN assignments a USING(assignment_id) JOIN reservations r USING(assignment_id) WHERE p.sha256=?1 AND (r.node_id=?2 OR a.task_id IN (SELECT a2.task_id FROM reservations r2 JOIN assignments a2 USING(assignment_id) WHERE r2.node_id=?2 AND r2.phase!='released')))",params![hash,node_id],|r|r.get(0))?;
        let input_allowed:bool=self.store.connection.query_row("SELECT EXISTS(SELECT 1 FROM reservations r JOIN assignments a USING(assignment_id) JOIN task_specs s USING(task_id), json_each(s.request_json,'$.input_artifacts') i WHERE r.node_id=?1 AND r.phase!='released' AND json_extract(i.value,'$.sha256')=?2)",params![node_id,hash],|r|r.get(0))?;
        ensure!(
            allowed || input_allowed,
            "artifact is not assigned to this node"
        );
        Ok(())
    }
    fn status(&self, job_id: Option<&str>) -> Result<Response> {
        use crate::pagination::{Collection, PageQuery};
        let mut total = 0usize;
        let mut load = |collection,
                        node_id: Option<String>,
                        pool_id: Option<String>,
                        scoped: bool|
         -> Result<Vec<serde_json::Value>> {
            let page = crate::pagination::read(
                &self.store.connection,
                &PageQuery {
                    collection,
                    job_id: if scoped {
                        job_id.map(str::to_owned)
                    } else {
                        None
                    },
                    node_id,
                    pool_id,
                    limit: 1000,
                    cursor: None,
                },
                self.epoch,
                self.last_clock_ms,
            )?;
            ensure!(
                page.next_cursor.is_none(),
                "ERR_CEDEGRID_PAGINATION_REQUIRED: use status_page"
            );
            total += serde_json::to_vec(&page.items)?.len();
            ensure!(
                total + 65536 <= crate::pagination::PAGE_BYTES,
                "ERR_CEDEGRID_PAGINATION_REQUIRED: use status_page"
            );
            Ok(page.items)
        };
        let tasks = load(Collection::Tasks, None, None, true)?
            .into_iter()
            .map(serde_json::from_value)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut jobs = load(Collection::Jobs, None, None, true)?;
        for job in &mut jobs {
            let mut stmt = self.store.connection.prepare(
                "SELECT task_id FROM task_specs WHERE job_id=?1 ORDER BY sequence LIMIT 1001",
            )?;
            let ids = stmt
                .query_map(
                    [job["job_id"].as_str().context("job row has no job_id")?],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            ensure!(
                ids.len() <= 1000,
                "ERR_CEDEGRID_PAGINATION_REQUIRED: job tasks"
            );
            job["task_ids"] = serde_json::to_value(ids)?;
        }
        let mut pool_values = load(Collection::Pools, None, None, true)?;
        for pool in &mut pool_values {
            let nodes = load(
                Collection::PoolNodes,
                None,
                Some(
                    pool["pool_id"]
                        .as_str()
                        .context("pool row has no pool_id")?
                        .into(),
                ),
                true,
            )?;
            pool["node_ids"] =
                serde_json::json!(nodes.iter().map(|n| &n["node_id"]).collect::<Vec<_>>());
            pool.as_object_mut()
                .context("pool row is not an object")?
                .remove("node_count");
        }
        let pools = pool_values
            .into_iter()
            .map(serde_json::from_value)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut nodes = load(Collection::Nodes, None, None, true)?;
        for node in &mut nodes {
            let id = node["node_id"]
                .as_str()
                .context("node row has no node_id")?
                .to_owned();
            node["report"]["allocations"] = serde_json::json!(load(
                Collection::ReportedAllocations,
                Some(id.clone()),
                None,
                true
            )?);
            node["unrecognized_allocations"] = if job_id.is_none() {
                serde_json::json!(load(
                    Collection::UnrecognizedAllocations,
                    Some(id),
                    None,
                    false
                )?)
            } else {
                serde_json::json!([])
            };
        }
        let allocations = load(Collection::Allocations, None, None, true)?;
        let response = Response::Status {
            tasks,
            jobs,
            pools,
            nodes,
            allocations,
        };
        ensure!(
            serde_json::to_vec(&response)?.len() <= crate::pagination::PAGE_BYTES,
            "ERR_CEDEGRID_PAGINATION_REQUIRED: response envelope"
        );
        Ok(response)
    }
}
fn operator(p: &Principal) -> Result<()> {
    ensure!(
        matches!(p, Principal::Operator),
        "operator certificate required"
    );
    Ok(())
}
fn node(p: &Principal, id: &str) -> Result<()> {
    ensure!(
        matches!(p,Principal::Node{node_id} if node_id==id),
        "node certificate does not authorize this node ID"
    );
    Ok(())
}
fn valid_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control),
        "invalid runtime ID"
    );
    Ok(())
}
fn phase_name(phase: RemotePhase) -> &'static str {
    match phase {
        RemotePhase::Offered => "offered",
        RemotePhase::Prepared => "prepared",
        RemotePhase::Authorized => "authorized",
        RemotePhase::Running => "running",
        RemotePhase::Draining => "draining",
        RemotePhase::Uncertain => "uncertain",
        RemotePhase::Released => "released",
    }
}
/// What a node's report allows for one request (FR-028).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Fits,
    /// Admitted, but beyond the budget: lower-priority work may be preempted.
    Exhausted,
    /// Not admitted now: the task waits and preempts nothing.
    Closed,
}

/// The one admission predicate that placement and preemption share (audit M10), and
/// that the first authorization of an existing reservation applies through
/// [`authorization_placement`]. `total` is the node's charge including the
/// request. A request with per-job modes needs `contention/1`. With it, every requested resource (CPU, RAM, and each
/// requested GPU's memory and compute) must be open as the node reports it; the
/// node blocks a resource while own work on it is reclaimed, and a step holding at
/// its target does not. A resource the report leaves out is not open. Otherwise the
/// 0.2 fields apply.
fn placement(
    report: &NodeReport,
    request: &crate::execution_model::LaunchRequest,
    total: &Resources,
) -> Placement {
    use crate::contention::{Admission, ResourceKey};
    let resources = &request.resources;
    // A per-job mode needs an agent that negotiated `contention/1` (FR-030).
    if request.contention.is_some() && !report.features.iter().any(|f| f == FEATURE_CONTENTION) {
        return Placement::Closed;
    }
    if !resources.gpu_memory_mib.is_empty()
        && request.class == AllocationClass::Guaranteed
        && !report.gpu_guaranteed_allowed
    {
        return Placement::Closed;
    }
    // A run that takes admit immediately, alone or through unprotected (006 FR-012, FR-015),
    // is placed against the node's admit immediately budget, and a GPU hold for another
    // principal's slice counts as open for it: that budget already leaves out a device held
    // for a protected first-comer. Every other hold, and every other request, is placed as
    // before.
    let granted = request
        .contention
        .as_ref()
        .is_some_and(crate::execution_model::JobContention::admits_immediately);
    let immediate = report
        .contention
        .as_ref()
        .and_then(|contention| contention.admit_immediately_budget.as_ref())
        .filter(|_| granted);
    let admitted = match &report.contention {
        Some(contention) => {
            let open = |key: ResourceKey| {
                contention.resources.get(&key).is_some_and(|state| {
                    state.admission == Admission::Open
                        || (immediate.is_some()
                            && matches!(key, ResourceKey::GpuCompute(_))
                            && state.admission.code() == Some("gpu_time_slice_admission_held"))
                })
            };
            (resources.cpu_millicores == 0 || open(ResourceKey::Cpu))
                && (resources.ram_mib == 0 || open(ResourceKey::Ram))
                && resources.gpu_memory_mib.keys().all(|uuid| {
                    open(ResourceKey::GpuMemory(uuid.clone()))
                        && open(ResourceKey::GpuCompute(uuid.clone()))
                })
        }
        None => {
            report.expansion_allowed
                && (resources.gpu_memory_mib.is_empty()
                    || report.gpu_expansion_allowed
                        && resources.gpu_memory_mib.keys().all(|uuid| {
                            report
                                .managed_budget
                                .gpu_memory_mib
                                .get(uuid)
                                .copied()
                                .unwrap_or(0)
                                > 0
                        }))
        }
    };
    // A granted run gets no less CPU than any other: beside a plain principal the node's budget
    // already holds every task the task limit allows (006 FR-007a), and the agent's launch
    // capacity takes the larger of the two as well.
    let budget = match immediate {
        Some(immediate) => Resources {
            cpu_millicores: immediate
                .cpu_millicores
                .max(report.managed_budget.cpu_millicores),
            ..immediate.clone()
        },
        None => report.managed_budget.clone(),
    };
    if !admitted {
        Placement::Closed
    } else if total.fits(&budget, resources) {
        Placement::Fits
    } else {
        Placement::Exhausted
    }
}

/// [`placement`] for the first authorization of a reservation already placed: a CPU
/// or RAM resource closed only by the node's own allocations without a first
/// measurement, or the cooldown only they restarted, counts as open, so a burst's
/// own launches do not refuse the rest of it (FR-028). So does GPU compute held only by
/// own work already placed there, the time-slice hold that counts this reservation (006);
/// placement still puts at most one new GPU task on a device per pass. Every other cause,
/// GPU memory, a report without the cause, and the budget still apply.
fn authorization_placement(
    report: &NodeReport,
    request: &crate::execution_model::LaunchRequest,
    total: &Resources,
) -> Placement {
    use crate::contention::{Admission, ResourceKey};
    let mut report = report.clone();
    if let Some(contention) = report.contention.as_mut() {
        let devices = request
            .resources
            .gpu_memory_mib
            .keys()
            .map(|uuid| ResourceKey::GpuCompute(uuid.clone()));
        for key in [ResourceKey::Cpu, ResourceKey::Ram]
            .into_iter()
            .chain(devices)
        {
            if let Some(state) = contention.resources.get_mut(&key)
                && state.admission_own_new
            {
                state.admission = Admission::Open;
            }
        }
    }
    placement(&report, request, total)
}

/// One scheduling pass's preemption state: the charge projected once the chosen
/// victims release and their replacements start, and the victims already chosen,
/// so no two waiting tasks claim the same release (audit M9).
#[derive(Default)]
struct PreemptionPass {
    projected: Resources,
    victims: std::collections::BTreeSet<String>,
    pool_victims: std::collections::BTreeMap<String, u32>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// The largest preparation record kept for an attempt.
const MAX_PREPARATION_BYTES: usize = 256 * 1024;

/// The bytes of offers one heartbeat reply carries: the client's limit less room for the
/// reply's lists of drained and uncertain IDs.
const HEARTBEAT_OFFER_BYTES: usize = MAX_RPC_RESPONSE_BYTES - 2 * 1024 * 1024;

/// Connections of allowed client certificates served at once.
const MAX_CONNECTIONS: usize = 64;

/// Connections one client certificate may hold at once, so one certificate never holds them
/// all.
const MAX_CONNECTIONS_PER_CLIENT: usize = 16;

/// TLS handshakes in progress at once. They have a budget of their own: a peer without a
/// certificate never takes a slot an allowed client is served on.
const MAX_HANDSHAKES: usize = 64;

/// Handshakes one source may have in progress at once.
const MAX_HANDSHAKES_PER_SOURCE: usize = 8;

const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long one connection takes new requests.
const CONNECTION_LIFETIME: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a request in flight has to end once its connection's lifetime is over. It covers
/// the longest held wait for work; after it the connection is dropped, whatever it is doing.
const CONNECTION_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// What a waiting handshake counts against: an IPv4 address, or an IPv6 /64, which one host
/// commonly has whole.
fn handshake_source(address: std::net::IpAddr) -> [u8; 16] {
    match address.to_canonical() {
        std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        std::net::IpAddr::V6(v6) => {
            let mut octets = v6.octets();
            octets[8..].fill(0);
            octets
        }
    }
}

/// The TLS handshakes in progress, oldest first. A new one always gets in: where its source
/// already has its share the source's oldest gives way, and where the total is reached the
/// oldest of all does. A peer that opens connections and never finishes a handshake therefore
/// only ever displaces waiting handshakes, its own first, and one that completes in its normal
/// few milliseconds is not the oldest for long.
#[derive(Default)]
struct Handshakes {
    waiting: std::sync::Mutex<HandshakeQueue>,
}

#[derive(Default)]
struct HandshakeQueue {
    next: u64,
    entries: std::collections::VecDeque<(u64, [u8; 16], tokio::sync::oneshot::Sender<()>)>,
}

/// One handshake's place in the queue, given up when dropped.
struct HandshakePlace {
    handshakes: Arc<Handshakes>,
    id: u64,
}

impl Drop for HandshakePlace {
    fn drop(&mut self) {
        let mut waiting = self
            .handshakes
            .waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        waiting.entries.retain(|(id, _, _)| *id != self.id);
    }
}

impl Handshakes {
    /// Takes a place for a handshake from `source`. The receiver fires when a newer handshake
    /// displaces this one.
    fn enter(
        self: &Arc<Self>,
        source: [u8; 16],
    ) -> (HandshakePlace, tokio::sync::oneshot::Receiver<()>) {
        let mut waiting = self
            .waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let own = waiting
            .entries
            .iter()
            .filter(|(_, from, _)| *from == source)
            .count();
        let displaced = if own >= MAX_HANDSHAKES_PER_SOURCE {
            waiting
                .entries
                .iter()
                .position(|(_, from, _)| *from == source)
        } else if waiting.entries.len() >= MAX_HANDSHAKES {
            Some(0)
        } else {
            None
        };
        if let Some((_, _, displace)) = displaced.and_then(|index| waiting.entries.remove(index)) {
            // A handshake that just ended has no receiver left; nothing to do then.
            let _ = displace.send(());
        }
        let id = waiting.next;
        waiting.next = waiting.next.wrapping_add(1);
        let (displace, displaced) = tokio::sync::oneshot::channel();
        waiting.entries.push_back((id, source, displace));
        (
            HandshakePlace {
                handshakes: Arc::clone(self),
                id,
            },
            displaced,
        )
    }
}

/// Connections held per client certificate fingerprint.
#[derive(Default)]
struct ClientShares {
    held: std::sync::Mutex<std::collections::BTreeMap<String, usize>>,
}

/// One connection's share of its client's, given back when dropped.
struct ClientShare {
    shares: Arc<ClientShares>,
    fingerprint: String,
}

impl Drop for ClientShare {
    fn drop(&mut self) {
        let mut held = self
            .shares
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = held.get_mut(&self.fingerprint) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.fingerprint);
            }
        }
    }
}

impl ClientShares {
    /// One more connection for this client, or `None` when it holds its share.
    fn take(self: &Arc<Self>, fingerprint: &str) -> Option<ClientShare> {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = held.entry(fingerprint.to_owned()).or_default();
        if *count >= MAX_CONNECTIONS_PER_CLIENT {
            return None;
        }
        *count += 1;
        Some(ClientShare {
            shares: Arc::clone(self),
            fingerprint: fingerprint.to_owned(),
        })
    }
}

/// Mandatory mTLS before HTTP. The leaf fingerprint binds every request to its role.
pub async fn serve(config: CoordinatorConfig) -> Result<()> {
    use axum::{Extension, Json, Router, body::Bytes, extract::DefaultBodyLimit, routing::post};
    use hyper_util::{
        rt::{TokioExecutor, TokioIo, TokioTimer},
        server::conn::auto::Builder,
        service::TowerToHyperService,
    };
    use rustls::{RootCertStore, server::WebPkiClientVerifier};
    use std::io::BufReader;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut BufReader::new(File::open(&config.tls.ca_cert)?)) {
        roots.add(cert?)?;
    }
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots)).build()?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(&config.tls.certificate)?))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let key =
        rustls_pemfile::private_key(&mut BufReader::new(File::open(&config.tls.private_key)?))?
            .context("TLS private key absent")?;
    let tls = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)?;
    ensure!(
        !config.clients.is_empty(),
        "configure at least one authorized client certificate fingerprint"
    );
    for hash in config.clients.keys() {
        crate::artifacts::validate_hash(hash)?;
    }
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let allow = Arc::new(config.clients.clone());
    let state = Arc::new(Mutex::new(Coordinator::open(config)?));
    let waiters = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let concurrency = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let handshakes = Arc::new(Handshakes::default());
    let clients = Arc::new(ClientShares::default());
    loop {
        let (stream, peer) = accept_retrying(|| listener.accept()).await;
        let (place, displaced) = handshakes.enter(handshake_source(peer.ip()));
        let acceptor = acceptor.clone();
        let allow = allow.clone();
        let state = state.clone();
        let waiters = waiters.clone();
        let concurrency = concurrency.clone();
        let clients = clients.clone();
        tokio::spawn(async move {
            let handshake = async {
                tokio::select! {
                    tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)) => {
                        tls.ok()?.ok()
                    }
                    _ = displaced => None,
                }
            };
            let tls = handshake.await;
            drop(place);
            let Some(tls) = tls else {
                return;
            };
            let Some(cert) = tls.get_ref().1.peer_certificates().and_then(|c| c.first()) else {
                return;
            };
            let fingerprint = hex::encode(Sha256::digest(cert.as_ref()));
            let Some(principal) = allow.get(&fingerprint).cloned() else {
                return;
            };
            // Only an allowed certificate takes one of the served slots, within its share.
            let Some(_share) = clients.take(&fingerprint) else {
                return;
            };
            let Ok(_permit) = concurrency.try_acquire_owned() else {
                return;
            };
            let app = Router::new()
                .route(
                    "/v1/rpc",
                    post(
                        |Extension(state): Extension<Arc<Mutex<Coordinator>>>,
                         Extension(principal): Extension<Principal>,
                         Extension(waiters): Extension<Arc<std::sync::atomic::AtomicUsize>>,
                         body: Bytes| async move {
                            let response = tokio::task::spawn_blocking(move || {
                                let request = crate::numeric::from_slice::<Request>(&body)?;
                                // Subscribed before the answer, so no move between is missed.
                                let wait = await_work_of(&request)
                                    .map(|(seen, wait_ms)| -> Result<_> {
                                        let work = state
                                            .lock()
                                            .map_err(|_| {
                                                anyhow::anyhow!("coordinator state lock poisoned")
                                            })?
                                            .subscribe_work();
                                        Ok((work, seen, wait_ms))
                                    })
                                    .transpose()?;
                                Coordinator::dispatch(&state, &principal, request)
                                    .map(|response| (response, wait))
                            })
                            .await;
                            let response = match response {
                                Ok(Ok((
                                    Response::Work { generation },
                                    Some((work, seen, wait_ms)),
                                ))) if generation == seen => {
                                    let wait = std::time::Duration::from_millis(
                                        wait_ms.min(crate::protocol::MAX_AWAIT_WORK_MS),
                                    );
                                    Ok(Ok(Response::Work {
                                        generation: wait_for_work(work, seen, wait, &waiters).await,
                                    }))
                                }
                                other => other.map(|r| r.map(|(response, _)| response)),
                            };
                            Json(match response {
                                Ok(Ok(response)) => response,
                                Ok(Err(e)) => Response::Error {
                                    message: format!("{e:#}"),
                                },
                                Err(_) => Response::Error {
                                    message: "coordinator request failed".into(),
                                },
                            })
                        },
                    ),
                )
                .layer(Extension(state))
                .layer(Extension(principal))
                .layer(Extension(waiters))
                .layer(DefaultBodyLimit::max(3 * 1024 * 1024));
            let io = TokioIo::new(tls);
            // HTTP/1 only: one request at a time per connection, so the connection limits
            // also bound the requests in flight.
            let mut builder = Builder::new(TokioExecutor::new()).http1_only();
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(std::time::Duration::from_secs(15));
            let connection = builder.serve_connection(io, TowerToHyperService::new(app));
            tokio::pin!(connection);
            tokio::select! {
                _ = &mut connection => {}
                _ = tokio::time::sleep(CONNECTION_LIFETIME) => {
                    connection.as_mut().graceful_shutdown();
                    // A request in flight, or one whose body never comes, ends with the grace.
                    let _ = tokio::time::timeout(CONNECTION_GRACE, connection).await;
                }
            }
        });
    }
}

/// A node's wait for work, unwrapped from its replay session: what it saw and how long it waits.
fn await_work_of(request: &Request) -> Option<(u64, u64)> {
    match request {
        Request::AwaitWork { seen, wait_ms } => Some((*seen, *wait_ms)),
        Request::NodeSession { request, .. } => await_work_of(request),
        _ => None,
    }
}

/// Nodes holding a wait at once. Past this a node is answered at once and polls on its
/// heartbeat interval, so waits never use up the server's connections.
pub const MAX_WORK_WAITERS: usize = 32;

/// Holds a node's wait for work (006 SC-001). Answers at once when the generation already
/// differs from `seen` or `MAX_WORK_WAITERS` nodes already wait, else when it moves or `wait`
/// passes.
pub async fn wait_for_work(
    mut work: tokio::sync::watch::Receiver<u64>,
    seen: u64,
    wait: std::time::Duration,
    waiting: &std::sync::atomic::AtomicUsize,
) -> u64 {
    use std::sync::atomic::Ordering;
    if *work.borrow_and_update() != seen {
        return *work.borrow();
    }
    if waiting.fetch_add(1, Ordering::SeqCst) >= MAX_WORK_WAITERS {
        waiting.fetch_sub(1, Ordering::SeqCst);
        return seen;
    }
    // Given back when this future is dropped too, as when the node disconnects mid-wait.
    struct Held<'a>(&'a std::sync::atomic::AtomicUsize);
    impl Drop for Held<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _held = Held(waiting);
    // A closed channel means the coordinator is going away: answer with what was seen.
    let _ = tokio::time::timeout(wait, work.changed()).await;
    *work.borrow()
}

const ACCEPT_RETRY_MIN: std::time::Duration = std::time::Duration::from_millis(10);
const ACCEPT_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(1);

/// Accept errors such as EMFILE or ECONNABORTED are transient or affect one
/// connection. They must not stop the coordinator, because every node lease
/// depends on it.
async fn accept_retrying<T, F, Fut>(mut accept: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    let mut delay = ACCEPT_RETRY_MIN;
    loop {
        match accept().await {
            Ok(value) => return value,
            Err(error) => {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "coordinator accept failed: {error}; retrying in {}ms",
                    delay.as_millis()
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(ACCEPT_RETRY_MAX);
            }
        }
    }
}

fn db(value: u64) -> Result<i64> {
    i64::try_from(value).context("integer exceeds durable SQLite range")
}
/// Attempts that count against `max_attempts`: every generation but those an
/// out-of-memory kill own work did not cause ended (FR-076) or the coordinator refused at the
/// authorization barrier (FR-018).
fn counted_attempts(connection: &rusqlite::Connection, task: &str, generation: u64) -> Result<u64> {
    Ok(generation.saturating_sub(uncounted_attempts(connection, task)?))
}

/// The task's generations that ended uncounted: an out-of-memory kill own work did not cause, or
/// a refusal at the authorization barrier.
fn uncounted_attempts(connection: &rusqlite::Connection, task: &str) -> Result<u64> {
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM failure_receipts f JOIN assignments a USING(assignment_id) WHERE a.task_id=?1 AND f.failure_kind IN ('oom_not_own_fault','authorization_refused')",
        [task],
        |r| row_u64(r, 0),
    )?)
}

/// The task's generations that an out-of-memory kill own work did not cause ended, uncounted.
fn oom_requeues(connection: &rusqlite::Connection, task: &str) -> Result<u64> {
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM failure_receipts f JOIN assignments a USING(assignment_id) WHERE a.task_id=?1 AND f.failure_kind='oom_not_own_fault'",
        [task],
        |r| row_u64(r, 0),
    )?)
}

fn row_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let n: i64 = row.get(index)?;
    u64::try_from(n).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(e),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::accept_retrying;

    #[tokio::test]
    async fn accept_errors_do_not_stop_the_coordinator() {
        let mut results = vec![
            Err(std::io::Error::other("too many open files")),
            Err(std::io::ErrorKind::ConnectionAborted.into()),
            Ok(7),
        ]
        .into_iter();
        let accepted = accept_retrying(|| {
            let next = results.next().expect("accept retried after success");
            async move { next }
        })
        .await;
        assert_eq!(accepted, 7);
        assert!(results.next().is_none());
    }

    /// A new handshake always gets a place. One source's ninth displaces that source's oldest
    /// and nobody else's; past the total, the oldest of all gives way. A place is given up
    /// when its handshake ends.
    #[test]
    fn a_new_handshake_displaces_only_the_oldest_waiting_one() {
        use super::{Handshakes, MAX_HANDSHAKES, MAX_HANDSHAKES_PER_SOURCE, handshake_source};
        use std::sync::Arc;
        let source = |last: u8| handshake_source(std::net::IpAddr::from([192, 0, 2, last]));
        let handshakes = Arc::new(Handshakes::default());
        let waiting = |handshakes: &Handshakes| handshakes.waiting.lock().unwrap().entries.len();
        let (_other, mut other_displaced) = handshakes.enter(source(1));
        let mut flood: Vec<_> = (0..MAX_HANDSHAKES_PER_SOURCE)
            .map(|_| handshakes.enter(source(2)))
            .collect();
        assert!(
            flood
                .iter_mut()
                .all(|(_, displaced)| displaced.try_recv().is_err())
        );
        // The ninth from the flooding source displaces its own oldest, not the other source.
        let (_ninth, _) = handshakes.enter(source(2));
        assert!(flood[0].1.try_recv().is_ok());
        assert!(flood[1].1.try_recv().is_err());
        assert!(other_displaced.try_recv().is_err());
        assert_eq!(waiting(&handshakes), MAX_HANDSHAKES_PER_SOURCE + 1);
        // Many sources fill the total: the next one displaces the oldest of all.
        let mut many: Vec<_> = (10..)
            .map(|last| handshakes.enter(source(last)))
            .take(MAX_HANDSHAKES - MAX_HANDSHAKES_PER_SOURCE - 1)
            .collect();
        assert_eq!(waiting(&handshakes), MAX_HANDSHAKES);
        assert!(other_displaced.try_recv().is_err());
        let (newest, mut newest_displaced) = handshakes.enter(source(200));
        assert!(other_displaced.try_recv().is_ok());
        assert!(newest_displaced.try_recv().is_err());
        assert_eq!(waiting(&handshakes), MAX_HANDSHAKES);
        // A finished handshake leaves the queue: only the ninth is still waiting, since the
        // first source's was displaced.
        drop(newest);
        many.clear();
        flood.clear();
        assert_eq!(waiting(&handshakes), 1);
        // One host's IPv6 addresses in a /64 count as one source.
        let v6 = |last: u16| {
            handshake_source(std::net::IpAddr::from([0x2001, 0xdb8, 0, 1, 0, 0, 0, last]))
        };
        assert_eq!(v6(1), v6(2));
        assert_ne!(
            v6(1),
            handshake_source(std::net::IpAddr::from([0x2001, 0xdb8, 0, 2, 0, 0, 0, 1]))
        );
    }

    /// One client certificate holds at most its share of connections, and a closed
    /// connection gives its place back.
    #[test]
    fn a_client_holds_at_most_its_share_of_connections() {
        use super::{ClientShares, MAX_CONNECTIONS_PER_CLIENT};
        use std::sync::Arc;
        let shares = Arc::new(ClientShares::default());
        let mut held: Vec<_> = (0..MAX_CONNECTIONS_PER_CLIENT)
            .map(|_| shares.take("aa").unwrap())
            .collect();
        assert!(shares.take("aa").is_none());
        assert!(shares.take("bb").is_some());
        held.pop();
        assert!(shares.take("aa").is_some());
        held.clear();
        assert!(shares.held.lock().unwrap().is_empty());
    }

    /// A node that disconnects in the middle of a held wait gives its place back, so held
    /// waits never run out for good.
    #[tokio::test]
    async fn a_dropped_wait_for_work_gives_its_place_back() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_work, receiver) = tokio::sync::watch::channel(5u64);
        let waiting = Arc::new(AtomicUsize::new(0));
        let held = {
            let waiting = waiting.clone();
            tokio::spawn(async move {
                super::wait_for_work(receiver, 5, std::time::Duration::from_secs(60), &waiting)
                    .await
            })
        };
        for _ in 0..200 {
            if waiting.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(waiting.load(Ordering::SeqCst), 1);
        held.abort();
        assert!(held.await.unwrap_err().is_cancelled());
        assert_eq!(waiting.load(Ordering::SeqCst), 0);
    }
}
