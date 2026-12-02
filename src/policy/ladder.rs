//! The yield ladder phases: who yields on each resource for what, how the other
//! steps hold or reverse, and the steps as actions.
use super::*;

impl<'a> Interval<'a> {
    /// The yield ladder. An operator drain stops all work; otherwise memory, CPU
    /// and GPU compute each step per allocation, every step that went down says
    /// why, and every step becomes an action.
    /// OOM order by fault (FR-023): while own RAM is above its fair share, the allocations
    /// that make up the excess, in the memory victim order, are preferred OOM victims; the
    /// opt-in marks every own allocation. While RAM is unknown the marks hold.
    pub(super) fn oom_order(&mut self) {
        let (config, input) = (self.config, self.input);
        let running = || {
            input
                .allocations
                .iter()
                .filter(|a| a.phase != AllocationPhase::Pending)
        };
        if config.ram.prefer_own_oom_victim {
            self.next.oom_preferred = running().map(|a| a.id.clone()).collect();
            return;
        }
        let Some(fair) = self.memory_fair_share.get(&ResourceKey::Ram).copied() else {
            self.next.oom_preferred = self.prev.oom_preferred.clone();
            return;
        };
        let key = ResourceKey::Ram;
        let total = running()
            .map(|a| judged(input, &self.charges, &key, a))
            .fold(0u64, u64::saturating_add);
        let excess = total.saturating_sub(fair);
        self.next.oom_preferred.clear();
        if excess == 0 {
            return;
        }
        let mut victims: Vec<VictimFacts> = running()
            .map(|a| {
                let amount = judged(input, &self.charges, &key, a);
                let facts = ladder_facts(input, &key, &a.id);
                VictimFacts {
                    id: a.id.clone(),
                    controllable: !facts.uncontrollable,
                    frees: amount > 0,
                    pending: false,
                    mode: self.allocation_modes[&a.id][&ResourceKind::Ram],
                    guaranteed: is_guaranteed(a),
                    progress_lost_ms: facts.progress_lost_ms,
                    amount,
                }
            })
            .collect();
        // Jobs in Performance and Aggressive are never marked, whatever the governing mode, so
        // the kernel chooses among them as it would without CedeGrid (FR-023, FR-030).
        victims.retain(|v| v.mode < ContentionMode::Performance);
        victim_order(&mut victims, excess);
        let mut covered = 0u64;
        for victim in victims {
            if covered >= excess {
                break;
            }
            covered = covered.saturating_add(victim.amount);
            self.next.oom_preferred.insert(victim.id);
        }
    }

    pub(super) fn plan_ladder(&mut self) {
        self.unknown_windows();
        if self.input.explicit_drain {
            self.drain_all();
            return;
        }
        // Memory first because only its holder can release it, then CPU.
        let mut keys = vec![ResourceKey::Ram];
        keys.extend(
            self.charged
                .gpu_memory_mib
                .keys()
                .map(|uuid| ResourceKey::GpuMemory(uuid.clone())),
        );
        keys.push(ResourceKey::Cpu);
        for key in keys {
            self.plan_resource(key);
        }
        self.note_below_fair_share();
        let budgets = std::mem::take(&mut self.gpu_compute_budget);
        for (uuid, budget) in &budgets {
            self.plan_gpu_compute(uuid, budget);
            self.plan_slice_holds(uuid, budget);
        }
        self.hold_unbudgeted_gpu_compute(&budgets);
        self.gpu_compute_budget = budgets;
        self.note_reversals();
        self.collect_actions();
        self.record_sent_caps();
    }

    /// Whether this decision holds own work back on each device, by a GPU compute pause or a CPU
    /// step of cap or more, for the next intervals' demand estimate (FR-021, Q19).
    fn record_sent_caps(&mut self) {
        let input = self.input;
        for (uuid, demand) in self.next.gpu_demand.iter_mut() {
            let compute = ResourceKey::GpuCompute(uuid.clone());
            let capped = self.actions.iter().any(|action| {
                matches!(action.step, YieldStep::Cap | YieldStep::Pause)
                    && (action.resource == ResourceKey::Cpu || action.resource == compute)
                    && input.allocations.iter().any(|a| {
                        a.id == action.allocation_id
                            && a.phase == AllocationPhase::Running
                            && a.requested.gpu_memory_mib.contains_key(uuid)
                    })
            });
            demand.sent_capped = [capped, demand.sent_capped[0]];
        }
    }

    /// Since when each unknown or held resource, a device's memory included, and each
    /// allocation of unknown usage, has been unknown.
    fn unknown_windows(&mut self) {
        let (prev, now) = (self.prev, self.now);
        let gpu_memory: Vec<(ResourceKey, bool)> = self
            .gpu_memory_unknown
            .iter()
            .map(|uuid| (ResourceKey::GpuMemory(uuid.clone()), true))
            .collect();
        for (key, unknown) in [
            (ResourceKey::Cpu, self.cpu_unknown || self.cpu_held),
            (ResourceKey::Ram, self.ram_unknown || self.ram_held),
        ]
        .into_iter()
        .chain(gpu_memory)
        {
            if unknown {
                let start = prev.unknown_since.get(&key).copied().unwrap_or(now);
                self.next.unknown_since.insert(key, start);
            }
        }
        for id in &self.unknown_allocations {
            let start = prev
                .allocation_unknown_since
                .get(id)
                .copied()
                .unwrap_or(now);
            self.next.allocation_unknown_since.insert(id.clone(), start);
        }
    }

    /// A device without a compute budget this interval, its telemetry unknown or the device
    /// missing, keeps each GPU compute step as it was while the allocation is there (FR-008).
    fn hold_unbudgeted_gpu_compute(&mut self, budgets: &BTreeMap<String, GpuComputeBudget>) {
        let (input, prev) = (self.input, self.prev);
        for ((id, key), state) in &prev.ladder {
            let ResourceKey::GpuCompute(uuid) = key else {
                continue;
            };
            if !budgets.contains_key(uuid) && input.allocations.iter().any(|a| &a.id == id) {
                self.next
                    .ladder
                    .insert((id.clone(), key.clone()), state.clone());
            }
        }
    }

    /// Explicit node drain keeps its all-allocation stop semantics.
    fn drain_all(&mut self) {
        let input = self.input;
        let mut candidates: Vec<_> = input
            .allocations
            .iter()
            .filter(|a| a.phase != AllocationPhase::Draining)
            .collect();
        candidates.sort_by_key(|a| (a.phase != AllocationPhase::Pending, a.id.as_str()));
        for allocation in candidates {
            self.actions.push(YieldAction {
                allocation_id: allocation.id.clone(),
                resource: first_charged_resource(&self.charges[&allocation.id]),
                step: YieldStep::Drain,
                target: None,
                cause: YieldCause::OperatorDrain,
                code: "yield_step_drain".into(),
                deadline_ms: None,
                duty: None,
            });
        }
    }

    /// One memory resource or CPU: who yields for the excess, pending
    /// reservations first, and how the other steps on it hold or reverse.
    fn plan_resource(&mut self, key: ResourceKey) {
        let mut frame = self.resource_frame(key);
        if frame.kind == ResourceKind::Cpu {
            // Runs with a core lever give back by cores; what that frees comes off the excess the
            // other tasks' pauses cover (003 FR-043).
            let freed = self.plan_core_grants(&frame);
            frame.usage_excess = frame.usage_excess.saturating_sub(freed);
        }
        // A pause at its bound moves even while own usage over its target waits its dwell.
        let own_hold =
            frame.kind == ResourceKind::Cpu && self.cpu_own_hold && !self.pause_at_bound(&frame);
        let mut planned = BTreeSet::new();
        for pending_pass in [true, false] {
            self.plan_pass(&frame, pending_pass, &mut planned);
        }
        if frame.key == ResourceKey::Ram {
            self.plan_early_hints(&frame);
        }
        if own_hold {
            self.hold_unchanged(&frame, &planned);
        } else {
            self.hold_or_reverse(&frame, &planned);
        }
    }

    /// Own work that gets less than its fair share of a saturated, contended CPU while no step
    /// holds it back says so and why (003 FR-049): the other users' threads get more of the CPU,
    /// and CedeGrid never raises its thread count or priority to win it back.
    fn note_below_fair_share(&mut self) {
        let fair = self.cpu_kept_running;
        let Some((own, _)) = self
            .statuses
            .get(&ResourceKey::Cpu)
            .and_then(|status| status.own)
        else {
            return;
        };
        let thresholds = self.config.contention.thresholds(ResourceKind::Cpu);
        let total = self.cpu_capacity.min(self.cpu_ceiling);
        let saturated = self.cpu_busy.is_some_and(|busy| {
            busy.saturating_mul(100)
                >= total.saturating_mul(u64::from(thresholds.saturation_percent))
        });
        let floor =
            (total.saturating_mul(u64::from(thresholds.principal_min_percent)) / 100).max(1);
        let held = self
            .next
            .ladder
            .iter()
            .any(|((_, key), state)| *key == ResourceKey::Cpu && state.step > YieldStep::None);
        if fair > 0 && saturated && !held && own.saturating_add(floor) < fair {
            note(
                &mut self.statuses,
                ResourceKey::Cpu,
                "below_fair_share",
                format!(
                    "own work uses {own} m of its fair share of {fair} m: the other users' threads get more of the CPU, and CedeGrid does not raise its own thread count or priority to win it back"
                ),
            );
        }
    }

    /// Runs with a core lever give CPU back by the cores they may use, never by a pause
    /// (003 FR-043): each gets an equal part of the running CPU target left after the other
    /// running own work, in whole physical cores, at least one (FR-048); a job in Performance or
    /// Aggressive keeps every core, as plain Linux would run it. Fewer cores apply at once, more
    /// after the mode's scale-up interval, and an unknown measurement keeps the last grant. The
    /// cores kept avoid the contended CPUs first and the CPUs a waiting user may use, where it
    /// may use fewer than the scope's, last (FR-056, FR-057); see `keep_cores`. A Neutral run that
    /// shares its CPU cgroup with other users corrects its count from measured use (FR-051); see
    /// `shared_cgroup_cores`. Returns the CPU the grants take from the runs' current use.
    fn plan_core_grants(&mut self, frame: &Frame) -> u64 {
        let (config, input, prev, now) = (self.config, self.input, self.prev, self.now);
        // A prepared run with a lever gets its grant before it starts, so it starts on those
        // cores (research R5, gate G6).
        let levers: Vec<(&Allocation, &crate::model::CoreLever)> = input
            .allocations
            .iter()
            .filter(|a| matches!(a.phase, AllocationPhase::Running | AllocationPhase::Pending))
            .filter_map(|a| Some((a, core_lever(input, &a.id)?)))
            .collect();
        if levers.is_empty() {
            return 0;
        }
        let others: u64 = input
            .allocations
            .iter()
            .filter(|a| a.phase == AllocationPhase::Running && core_lever(input, &a.id).is_none())
            .map(cpu_usage_of)
            .sum();
        let lever_count = levers.len() as u64;
        let capacity = self.snapshot.cpu_capacity_millicores;
        let floor = (capacity.saturating_mul(u64::from(
            config
                .contention
                .thresholds(ResourceKind::Cpu)
                .principal_min_percent,
        )) / 100)
            .max(1);
        let avoid: BTreeSet<u32> = self
            .snapshot
            .principals
            .iter()
            .flatten()
            .filter(|p| !p.is_owner && p.cpu_wait_millicores.is_some_and(|wait| wait >= floor))
            .filter_map(|p| p.allowed_cpus.as_ref())
            .filter(|cpus| (cpus.len() as u64).saturating_mul(1000) < capacity)
            .flatten()
            .copied()
            .collect();
        // A user waiting for CPUs own work would take: pinned to fewer CPUs than the scope's, or
        // with CPUs or a principal list that cannot be read (FR-056, 001 FR-091).
        let pinned_wait = self.snapshot.principals.as_ref().is_none_or(|principals| {
            principals.iter().any(|p| {
                !p.is_owner
                    && p.cpu_wait_millicores.is_some_and(|wait| wait >= floor)
                    && p.allowed_cpus
                        .as_ref()
                        .is_none_or(|cpus| (cpus.len() as u64).saturating_mul(1000) < capacity)
            })
        });
        // Unknown per-CPU use counts as contended (Principle III).
        let contended: Option<BTreeSet<u32>> = self
            .snapshot
            .contended_cpus
            .as_ref()
            .map(|cpus| cpus.iter().copied().collect());
        let rank = |core: &Vec<u32>| {
            if core.iter().any(|cpu| avoid.contains(cpu)) {
                CoreRank::Waited
            } else if contended
                .as_ref()
                .is_none_or(|set| core.iter().any(|cpu| set.contains(cpu)))
            {
                CoreRank::Contended
            } else {
                CoreRank::Free
            }
        };
        let thresholds = config.contention.thresholds(ResourceKind::Cpu);
        let dwell_ms = u64::from(thresholds.min_step_dwell_intervals)
            .saturating_mul(config.monitor.interval_ms);
        let mut freed = 0u64;
        for (allocation, lever) in levers {
            let id = &allocation.id;
            let mode = self.allocation_modes[id][&ResourceKind::Cpu];
            let total = lever.cores.len();
            // The lever's cores the last grant holds whole, by position.
            let held: Option<BTreeSet<usize>> = prev.granted_cores.get(id).map(|cpus| {
                (0..total)
                    .filter(|i| lever.cores[*i].iter().all(|c| cpus.contains(c)))
                    .collect()
            });
            let before = held.as_ref().map(BTreeSet::len);
            // A job's own mode decides how it gives back, whatever the node's mode: a Yield
            // First or Neutral run keeps at most its own mode's target (Principle II, FR-030).
            let part = self.cpu_target_for(mode).saturating_sub(others) / lever_count;
            let part = self
                .ceiling(&ResourceKey::Cpu, allocation)
                .map_or(part, |limit| part.min(limit));
            let fair = cores_for(part, lever).clamp(1, total);
            let shared = input.facts.get(id).is_some_and(|f| f.cpu_cgroup_shared);
            let wanted = if mode >= ContentionMode::Performance {
                total
            } else if mode == ContentionMode::Neutral
                && shared
                && let Some(held) = held.as_ref().filter(|held| !held.is_empty())
            {
                let used = allocation
                    .observed
                    .as_ref()
                    .filter(|_| allocation.usage_unknown.is_none())
                    .map(|observed| observed.cpu_millicores);
                match used {
                    // Unknown use keeps the count.
                    None => held.len(),
                    Some(used) => {
                        let band = allocation
                            .observed_upper
                            .as_ref()
                            .map_or(0, |upper| upper.cpu_millicores.saturating_sub(used));
                        shared_cgroup_cores(
                            lever,
                            held,
                            part,
                            fair,
                            used,
                            floor.max(band),
                            pinned_wait,
                        )
                    }
                }
            } else {
                fair
            };
            let changed_at = prev.core_changed_at.get(id).copied().unwrap_or(0);
            // A rise waits until the count has been wanted for the step dwell and, once the
            // other users have gone quiet, until contention has ended: an interval that spans a
            // user's stop and the quiet ones after it then give the cores back in one move, not
            // one on the way down and the rest after the scale-up pace (001 SC-009, 003 SC-013).
            let rising = before.is_some_and(|before| wanted > before);
            let grow_since = prev.core_grow_since.get(id).copied().unwrap_or(now);
            if rising {
                self.next.core_grow_since.insert(id.clone(), grow_since);
            }
            let settling = self.next.cpu_quiet_intervals > 0 && !self.cpu_contention_ended;
            // Back up to the first-come floor at once: it is where own work belongs, so no pace
            // holds the return to it (FR-092).
            let floor = match self.cpu_first_come_floor {
                0 => 0,
                floor => cores_for(floor.saturating_sub(others) / lever_count, lever).min(total),
            };
            let count = match before {
                Some(before) if !frame.measurement_known => before,
                Some(before)
                    if rising
                        && (settling
                            || now.saturating_sub(grow_since) < dwell_ms
                            || now.saturating_sub(changed_at)
                                < thresholds
                                    .scale_up_interval_ms(mode, config.monitor.interval_ms)) =>
                {
                    before.max(wanted.min(floor))
                }
                _ => wanted,
            };
            self.next.core_changed_at.insert(
                id.clone(),
                if Some(count) == before {
                    changed_at
                } else {
                    now
                },
            );
            let ranks: Vec<CoreRank> = lever.cores.iter().map(rank).collect();
            let kept = self.keep_cores(id, lever, &ranks, held.as_ref(), count, dwell_ms);
            let mut cpus: Vec<u32> = kept
                .iter()
                .flat_map(|i| lever.cores[*i].iter().copied())
                .collect();
            cpus.sort_unstable();
            freed = freed.saturating_add(
                cpu_usage_of(allocation).saturating_sub((cpus.len() as u64).saturating_mul(1000)),
            );
            note(
                &mut self.statuses,
                ResourceKey::Cpu,
                "cpu_cores_granted",
                format!("allocation {id} may use {count} of {total} cores"),
            );
            self.granted_cores.insert(id.clone(), cpus);
        }
        freed
    }

    /// The `count` lever cores a run keeps, by position (003 FR-057, `place_cores`). While the
    /// count holds, the cores it holds stay unless a better choice exists: a move off a waiting
    /// user's CPUs applies at once (FR-056), and one off measured use only once the same cores
    /// have stayed contended for the step dwell, so per-CPU noise does not move the grant every
    /// interval (001 SC-009).
    fn keep_cores(
        &mut self,
        id: &str,
        lever: &crate::model::CoreLever,
        ranks: &[CoreRank],
        held: Option<&BTreeSet<usize>>,
        count: usize,
        dwell_ms: u64,
    ) -> BTreeSet<usize> {
        let best = place_cores(&lever.cores, ranks, held, count);
        let Some(held) = held.filter(|held| held.len() == count && **held != best) else {
            return best;
        };
        let waited = |set: &BTreeSet<usize>| {
            set.iter()
                .filter(|i| ranks[**i] == CoreRank::Waited)
                .count()
        };
        if waited(&best) < waited(held) {
            return best;
        }
        let leaving: BTreeSet<u32> = held
            .difference(&best)
            .flat_map(|i| lever.cores[*i].iter().copied())
            .collect();
        let (since, still) = match self.prev.core_contended.get(id) {
            Some((since, cpus)) if !cpus.is_disjoint(&leaving) => {
                (*since, cpus.intersection(&leaving).copied().collect())
            }
            _ => (self.now, leaving),
        };
        if self.now.saturating_sub(since) >= dwell_ms {
            return best;
        }
        self.next
            .core_contended
            .insert(id.to_string(), (since, still));
        held.clone()
    }

    /// The CPU target running own work is held to: the budget, never below the equal share a
    /// contending principal leaves own work, whatever room it took, within the envelope
    /// (SC-003, FR-057). Admission keeps the budget.
    fn cpu_running_target(&self) -> u64 {
        let kept = self
            .input
            .envelope
            .as_ref()
            .map_or(self.cpu_kept_running, |envelope| {
                self.cpu_kept_running.min(envelope.cpu_millicores)
            });
        self.budget.cpu_millicores.max(kept)
    }

    /// The CPU target running jobs of `mode` yield for: a gentler job's own mode's target where
    /// it yields at that mode's, as on a node of that mode (Principle II); otherwise, and while
    /// CPU is unknown, the running target.
    fn cpu_target_for(&self, mode: ContentionMode) -> u64 {
        match self.mode_targets.get(&ResourceKey::Cpu) {
            Some(targets) if self.cpu_yield.is_some() && mode < ContentionMode::Performance => {
                targets[&mode]
            }
            _ => self.cpu_running_target(),
        }
    }

    /// The CPU target own usage's excess is measured against: the gentlest running job's mode's
    /// where it yields at that mode's, else the running target.
    fn cpu_yield_target(&self) -> u64 {
        self.cpu_target_for(self.cpu_yield.unwrap_or(ContentionMode::Aggressive))
    }

    /// Whether this interval's CPU budget fell beyond its per-interval bound since the last
    /// target, by external growth or contention. Without a last target, external usage beyond
    /// the bound counts as having risen. Where a gentler job yields at its own mode's target,
    /// that target is the budget.
    fn cpu_budget_fell(&self) -> bool {
        let external = self.external_of(&ResourceKey::Cpu);
        let (budget, last) = if self.cpu_yield.is_some() {
            (self.cpu_yield_target(), self.prev.cpu_yield_target)
        } else {
            (self.budget.cpu_millicores, self.prev.cpu_target)
        };
        match last {
            Some((target, before)) => {
                budget.saturating_add(self.cpu_bound) < target
                    || external > before.saturating_add(self.cpu_bound)
            }
            None => external > self.cpu_bound,
        }
    }

    /// During an enforcement hold, every held step on the resource stays exactly as it was.
    fn hold_unchanged(&mut self, frame: &Frame, planned: &BTreeSet<String>) {
        let (input, prev) = (self.input, self.prev);
        for ((id, step_key), state) in &prev.ladder {
            if step_key != &frame.key || planned.contains(id) {
                continue;
            }
            let Some(allocation) = input.allocations.iter().find(|a| &a.id == id) else {
                continue;
            };
            if replanned_pending_drain(
                Some(state),
                frame.kind,
                allocation.phase == AllocationPhase::Pending,
                is_guaranteed(allocation),
            ) {
                continue;
            }
            self.next
                .ladder
                .insert((id.clone(), step_key.clone()), state.clone());
        }
    }

    /// One resource's facts for the ladder: whether its measurement is known,
    /// the cause, timing, and the excess to reclaim.
    fn resource_frame(&mut self, key: ResourceKey) -> Frame {
        let (config, input, now) = (self.config, self.input, self.now);
        let kind = key.kind();
        let held = self.next.unknown_since.contains_key(&key);
        // A gentler running job yields on CPU at its own mode, as on a node of that mode
        // (Principle II).
        let yielding = kind == ResourceKind::Cpu && self.cpu_yield.is_some();
        // On memory it gives way at its own mode's target, as on a node of that mode.
        let memory_yield = self.memory_yield_mode(&key);
        if let Some(mode) = memory_yield {
            self.memory_yield.insert(key.clone(), mode);
        }
        let mode = match (self.cpu_yield, memory_yield) {
            (Some(mode), _) if yielding => mode,
            (_, Some(mode)) => mode,
            _ => governing(config, kind),
        };
        // Performance and Aggressive hold every step while a measurement is unknown and never
        // escalate for it; admission stays closed (FR-008, FR-022).
        let escalates = mode < ContentionMode::Performance;
        let measurement_known = !held
            || escalates
                && self.next.unknown_since.get(&key).is_some_and(|start| {
                    now.saturating_sub(*start) >= unknown_window(config, kind)
                });
        let gpu_unknown = matches!(&key, ResourceKey::GpuMemory(uuid) if self.blocked_gpus.contains(uuid))
            && self
                .statuses
                .get(&key)
                .is_some_and(|s| s.measurement == Some(Measurement::Unknown));
        // Existing drains are planned releases for choosing more victims only.
        let draining_charge = input
            .allocations
            .iter()
            .filter(|a| a.phase == AllocationPhase::Draining)
            .map(|a| amount_of(&key, &self.charges[&a.id]))
            .fold(0u64, u64::saturating_add);
        let held_charge = amount_of(&key, &self.charged).saturating_sub(draining_charge);
        let judged_total = input
            .allocations
            .iter()
            .filter(|a| a.phase != AllocationPhase::Pending && a.phase != AllocationPhase::Draining)
            .map(|a| judged(input, &self.charges, &key, a))
            .fold(0u64, u64::saturating_add);
        let (floor_breach, envelope_breach) = self.breaches(&key, judged_total);
        // A breach episode asks each in-share task once to save its progress, whoever caused
        // it; the episode's record of who was asked lasts while the floor stays breached
        // (FR-075). The memory pass lists them once it knows the over-share tasks.
        let save_progress =
            kind.is_memory() && floor_breach && self.memory_fair_share.contains_key(&key);
        if kind.is_memory()
            && floor_breach
            && let Some(asked) = self.prev.save_progress_decided.get(&key)
        {
            self.next
                .save_progress_decided
                .insert(key.clone(), asked.clone());
        }
        let mut cause = if held || gpu_unknown {
            YieldCause::UnknownMeasurement
        } else if floor_breach {
            YieldCause::FloorBreach
        } else if envelope_breach {
            YieldCause::EnvelopeBreach
        } else {
            YieldCause::ExternalGrowth
        };
        let critical = self.critical_keys.contains(&key);
        let timing = self.resource_timing(&key, critical, mode);
        // Pending reservations are cancelled by their charge. CPU in use is
        // measured by usage against the mode's allowance, since a cap lowers
        // usage but never the request.
        // Performance and Aggressive release no CPU reservation that was admitted: charges over
        // the budget hold admission instead, as plain Linux would start what it was given
        // (006 FR-007a, FR-009).
        let admission_excess = if kind == ResourceKind::Cpu
            && governing(self.config, kind) >= ContentionMode::Performance
        {
            0
        } else {
            held_charge.saturating_sub(amount_of(&key, &self.budget))
        };
        let cpu_usage = input
            .allocations
            .iter()
            .filter(|a| a.phase != AllocationPhase::Pending)
            .map(cpu_usage_of)
            .fold(self.unknown_charge.cpu_millicores, u64::saturating_add);
        // Running work yields for what it holds, not for its charge: a
        // charge-only shortfall blocks admission and steps nothing.
        let mut usage_excess = if kind == ResourceKind::Cpu {
            cpu_usage.saturating_sub(self.cpu_yield_target())
        } else {
            judged_total.saturating_sub(amount_of(&key, &self.budget))
        };
        // Floors by mode (FR-023, FR-030): a floor breach takes no memory of jobs in Performance
        // and Aggressive, whatever the governing mode, as without CedeGrid; the kernel decides at
        // exhaustion. The envelope still applies in full.
        let mut keeps_mode_memory = false;
        let mut floor_bound = u64::MAX;
        if floor_breach {
            let protected = input
                .allocations
                .iter()
                .filter(|a| {
                    a.phase != AllocationPhase::Pending
                        && a.phase != AllocationPhase::Draining
                        && self.allocation_modes[&a.id][&kind] >= ContentionMode::Performance
                })
                .map(|a| judged(input, &self.charges, &key, a))
                .fold(0u64, u64::saturating_add);
            let envelope_excess = input.envelope.as_ref().map_or(0, |envelope| {
                judged_total.saturating_sub(amount_of(&key, envelope))
            });
            keeps_mode_memory = envelope_excess == 0;
            floor_bound = judged_total.saturating_sub(protected).max(envelope_excess);
            usage_excess = usage_excess.min(floor_bound);
        }
        // What own work holds beyond the operator envelope, which steps jobs of every mode except
        // on CPU in Performance and Aggressive (006 FR-007a).
        let envelope_excess = input.envelope.as_ref().map_or(0, |envelope| {
            if kind == ResourceKind::Cpu {
                if governing(config, kind) >= ContentionMode::Performance {
                    0
                } else {
                    cpu_usage.saturating_sub(envelope.cpu_millicores)
                }
            } else {
                judged_total.saturating_sub(amount_of(&key, envelope))
            }
        });
        // Performance and Aggressive take no CPU step for others, for own usage over the
        // admission target or for unknown activity: the budget sets admission only, and only the
        // operator's envelope still steps running work (FR-022). A gentler job beside them
        // yields at its own mode's target, and only jobs below Performance are stepped for it.
        if kind == ResourceKind::Cpu && !yielding && mode >= ContentionMode::Performance {
            usage_excess = envelope_excess;
        }
        // Admission in Performance and Aggressive is as plain Linux would start work, so a
        // gentler job's yield holds none of it (006 FR-007a).
        if usage_excess > 0 && !yielding {
            note_excess(&mut self.over_target, &key, usage_excess);
        }
        // Reclaim episodes, like admission, follow the node's own excess.
        let node_excess = usage_excess;
        // Memory gives way by levels (Principle II, FR-023, FR-030): where a gentler job yields
        // at its own mode's target, each mode's jobs are asked what that mode's target needs over
        // all own memory, the gentlest first, as on a node of that mode; jobs in Performance and
        // Aggressive are asked only for own memory beyond the envelope, whatever the node's mode.
        // A level's gap is how much less than the excess its jobs are asked.
        let mut level_gaps = BTreeMap::new();
        let mut level_targets = BTreeMap::new();
        if kind.is_memory() {
            let need = |target: u64| judged_total.saturating_sub(target).min(floor_bound);
            if let Some(gentlest) = memory_yield {
                for mode in [ContentionMode::YieldFirst, ContentionMode::Neutral] {
                    if mode >= gentlest {
                        level_targets.insert(mode, self.memory_target_for(&key, mode));
                    }
                }
                usage_excess = usage_excess.max(need(level_targets[&gentlest]));
                for (mode, target) in &level_targets {
                    level_gaps.insert(*mode, usage_excess.saturating_sub(need(*target)));
                }
            }
            for mode in [ContentionMode::Performance, ContentionMode::Aggressive] {
                level_gaps.insert(mode, usage_excess.saturating_sub(envelope_excess));
            }
        }
        // Own usage over its target while the budget did not fall is enforced first: no step is
        // entered until usage has stayed over the target for the dwell; then it steps with its
        // own cause (FR-011).
        if kind == ResourceKind::Cpu
            && cause == YieldCause::ExternalGrowth
            && usage_excess > 0
            && !self.cpu_budget_fell()
        {
            cause = YieldCause::OwnOverTarget;
            let since = self.prev.cpu_over_since.unwrap_or(now);
            self.next.cpu_over_since = Some(since);
            self.cpu_own_hold = now.saturating_sub(since) < timing.dwell_ms;
        }
        // The gentler mode's target is carried through held intervals, as the budget is.
        if yielding {
            self.next.cpu_yield_target = if self.floor_available.contains_key(&key) {
                Some((self.cpu_yield_target(), self.external_of(&key)))
            } else {
                self.prev.cpu_yield_target
            };
        }
        // Opportunistic work nobody can act on cannot be released first. Where all own
        // memory gives way, work that holds none of the memory is not work left (FR-024).
        let by_holding = kind != ResourceKind::Cpu && mode <= ContentionMode::Neutral;
        let opportunistic_left = input.allocations.iter().any(|a| {
            !is_guaranteed(a)
                && amount_of(&key, &self.charges[&a.id]) > 0
                && !input.facts.get(&a.id).is_some_and(|f| f.uncontrollable)
                && (!by_holding || holds(input, &self.charges, &key, a) > 0)
        });
        // Guaranteed memory is drained last (FR-024): after its hint deadline
        // when it can take a hint and, for RAM, the breach window. The critical
        // path uses the critical hint deadline and skips the window (FR-063).
        let breached_for = self
            .next
            .floor_breach_since
            .get(&key)
            .map_or(0, |start| now.saturating_sub(*start));
        let guaranteed_drain = guaranteed_may_drain(
            kind,
            cause,
            opportunistic_left,
            breached_for,
            if critical {
                0
            } else {
                config
                    .contention
                    .thresholds(kind)
                    .guaranteed_breach_window_s
                    .saturating_mul(1000)
            },
        );
        let guaranteed_waits = guaranteed_may_drain(kind, cause, opportunistic_left, u64::MAX, 0);
        // What the mode allows beyond current usage, shared by the caps,
        // pauses and hints on this resource so they can rise again while calm.
        let held_back = self
            .prev
            .ladder
            .iter()
            .filter(|((_, k), state)| {
                k == &key
                    && matches!(
                        state.step,
                        YieldStep::Cap | YieldStep::Pause | YieldStep::Hint
                    )
            })
            .count() as u64;
        let spare_share = if held_back == 0 {
            0
        } else if kind == ResourceKind::Cpu {
            self.cpu_yield_target().saturating_sub(cpu_usage) / held_back
        } else {
            amount_of(&key, &self.budget).saturating_sub(judged_total) / held_back
        };
        // A gentler job's held step rises only toward its own level's target.
        let level_spare = level_targets
            .iter()
            .map(|(mode, target)| {
                let spare = target.saturating_sub(judged_total);
                (*mode, spare.checked_div(held_back).unwrap_or(0))
            })
            .collect();
        if kind.is_memory() && (floor_breach || node_excess > 0) {
            self.next.reclaiming.insert(key.clone());
        }
        Frame {
            external: self.external_of(&key),
            key,
            kind,
            measurement_known,
            measured: !held,
            cause,
            critical,
            timing,
            admission_excess,
            usage_excess,
            guaranteed_drain,
            guaranteed_waits,
            spare_share,
            own_usage: if kind == ResourceKind::Cpu {
                cpu_usage
            } else {
                judged_total
            },
            contention_ended: kind == ResourceKind::Cpu && self.cpu_contention_ended,
            save_progress,
            keeps_mode_memory,
            envelope_excess,
            level_gaps,
            level_spare,
        }
    }

    /// The gentlest running job's mode on a memory resource, where it is below Performance and
    /// the node's mode there is Performance or Aggressive (Principle II).
    fn memory_yield_mode(&self, key: &ResourceKey) -> Option<ContentionMode> {
        let kind = key.kind();
        if !kind.is_memory() || governing(self.config, kind) < ContentionMode::Performance {
            return None;
        }
        self.input
            .allocations
            .iter()
            .filter(|a| {
                a.phase == AllocationPhase::Running
                    && match key {
                        ResourceKey::GpuMemory(uuid) => {
                            self.charges[&a.id].gpu_memory_mib.contains_key(uuid)
                        }
                        _ => true,
                    }
            })
            .map(|a| self.allocation_modes[&a.id][&kind])
            .min()
            .filter(|mode| *mode < ContentionMode::Performance)
    }

    /// The target own memory gives way to for jobs of `mode`: a gentler job's own mode's where
    /// it yields at that mode's, as a node of that mode computes it (Principle II); otherwise,
    /// and while the resource is unknown, the node's budget.
    fn memory_target_for(&self, key: &ResourceKey, mode: ContentionMode) -> u64 {
        match self.mode_targets.get(key) {
            Some(targets)
                if self.memory_yield.contains_key(key) && mode < ContentionMode::Performance =>
            {
                targets[&mode]
            }
            _ => amount_of(key, &self.budget),
        }
    }

    /// A floor breach or own work beyond the operator envelope on a resource,
    /// noted and timed from when it began. Returns both.
    fn breaches(&mut self, key: &ResourceKey, judged_total: u64) -> (bool, bool) {
        let (input, prev, now) = (self.input, self.prev, self.now);
        let floor_breach = self.floor_breaches.get(key).copied();
        if let Some((free, floor)) = floor_breach {
            self.breached.insert(key.clone());
            self.next.floor_breach_since.insert(
                key.clone(),
                prev.floor_breach_since.get(key).copied().unwrap_or(now),
            );
            note(
                &mut self.statuses,
                key.clone(),
                "floor_breach",
                format!("free memory {free} MiB is below the {floor} MiB floor"),
            );
        }
        let floor_breach = floor_breach.is_some();
        // Own work beyond the operator envelope, judged like a floor breach. Performance and
        // Aggressive leave own CPU over it alone, as plain Linux would run it (006 FR-007a).
        let cpu_exempt = key.kind() == ResourceKind::Cpu
            && governing(self.config, ResourceKind::Cpu) >= ContentionMode::Performance;
        let envelope_breach = !cpu_exempt
            && input.envelope.as_ref().is_some_and(|envelope| {
                let held = if key.kind() == ResourceKind::Cpu {
                    input
                        .allocations
                        .iter()
                        .filter(|a| a.phase != AllocationPhase::Pending)
                        .map(cpu_usage_of)
                        .fold(self.unknown_charge.cpu_millicores, u64::saturating_add)
                } else {
                    judged_total
                };
                held > amount_of(key, envelope)
            });
        if envelope_breach {
            note(
                &mut self.statuses,
                key.clone(),
                "envelope_breach",
                format!(
                    "own work exceeds the operator envelope of {}",
                    amount_of(
                        key,
                        input.envelope.as_ref().unwrap_or(&Resources::default())
                    )
                ),
            );
            if !floor_breach {
                self.next.floor_breach_since.insert(
                    key.clone(),
                    prev.floor_breach_since.get(key).copied().unwrap_or(now),
                );
            }
        }
        (floor_breach, envelope_breach)
    }

    /// A resource's ladder timing: `mode`'s, with the critical hint deadline on
    /// the critical path (FR-063). Each recent reclaim episode doubles what a
    /// floor-breach step's reversal also waits (FR-013, FR-061).
    fn resource_timing(
        &self,
        key: &ResourceKey,
        critical: bool,
        mode: ContentionMode,
    ) -> LadderTiming {
        let (config, now) = (self.config, self.now);
        let kind = key.kind();
        let mut timing = LadderTiming::new(
            &config.contention.thresholds(kind),
            mode,
            config.monitor.interval_ms,
        );
        if critical {
            timing.hint_deadline_ms = config
                .contention
                .critical_hint_deadline_s
                .saturating_mul(1000);
            timing.dwell_ms = timing.dwell_ms.min(timing.hint_deadline_ms);
        }
        if kind.is_memory() {
            let thresholds = config.contention.thresholds(kind);
            let window_ms = thresholds.memory_peak_window_s.saturating_mul(1000);
            let episodes = self.prev.reclaim_episodes.get(key).map_or(0, |starts| {
                starts
                    .iter()
                    .filter(|start| now.saturating_sub(**start) < window_ms)
                    .count()
            }) as u32;
            if episodes > 0 {
                timing.breach_backoff_ms = reclaim_backoff_ms(&thresholds, episodes);
            }
        }
        timing
    }

    /// One pass of victims on a resource: pending reservations for the
    /// admission excess, or running work for the usage excess.
    fn plan_pass(&mut self, frame: &Frame, pending_pass: bool, planned: &mut BTreeSet<String>) {
        let (config, input, now) = (self.config, self.input, self.now);
        let (key, kind) = (&frame.key, frame.kind);
        let needed = if pending_pass {
            frame.admission_excess
        } else {
            frame.usage_excess
        };
        let mut victims: Vec<VictimFacts> = input
            .allocations
            .iter()
            .filter(|a| {
                a.phase != AllocationPhase::Draining
                    && self
                        .next
                        .allocation_unknown_since
                        .get(&a.id)
                        .is_none_or(|start| {
                            now.saturating_sub(*start) >= unknown_window(config, kind)
                        })
            })
            .filter(|a| (a.phase == AllocationPhase::Pending) == pending_pass)
            // A run with a core lever is never paused for CPU (003 FR-043).
            .filter(|a| kind != ResourceKind::Cpu || core_lever(input, &a.id).is_none())
            .map(|a| {
                let amount = match (kind, pending_pass) {
                    (_, true) => amount_of(key, &self.charges[&a.id]),
                    (ResourceKind::Cpu, false) => cpu_usage_of(a).saturating_sub(kept_cpu(kind, a)),
                    (_, false) => judged(input, &self.charges, key, a),
                };
                let facts = ladder_facts(input, key, &a.id);
                VictimFacts {
                    id: a.id.clone(),
                    controllable: !facts.uncontrollable,
                    frees: amount > 0,
                    pending: pending_pass,
                    mode: self.allocation_modes[&a.id][&kind],
                    guaranteed: is_guaranteed(a),
                    progress_lost_ms: facts.progress_lost_ms,
                    amount,
                }
            })
            .collect();
        // A job in Performance or Aggressive yields no CPU, running or reserved, not even for the
        // operator envelope; its running memory yields only for the envelope, and at a floor
        // breach its reservation keeps its memory too, whatever the governing mode (FR-023,
        // FR-030, 006 FR-007a).
        if kind == ResourceKind::Cpu
            || frame.keeps_mode_memory
            || !pending_pass && frame.envelope_excess == 0
        {
            victims.retain(|v| v.mode < ContentionMode::Performance);
        }
        victim_order(&mut victims, needed);
        if !pending_pass
            && kind == ResourceKind::Cpu
            && self.cpu_own_hold
            && !self.pause_at_bound(frame)
        {
            // While own usage over its target is enforced, only a job above its own mode's
            // target yields, that difference; the other steps stay as they are (FR-011).
            for victim in victims {
                let above_own_target = input.allocations.iter().any(|a| {
                    a.id == victim.id
                        && self
                            .ceiling(key, a)
                            .is_some_and(|limit| victim.amount + kept_cpu(kind, a) > limit)
                });
                if above_own_target {
                    planned.insert(victim.id.clone());
                    self.plan_victim(frame, victim, pending_pass, false, 0, &mut 0);
                }
            }
            return;
        }
        // Where no rate cap applies, running CPU work yields whole tasks: in victim order, each
        // only while the excess left is at least its usage, so the own work left running stays at
        // or above its target; a paused task frees nothing more and keeps its step (FR-089).
        if !pending_pass && kind == ResourceKind::Cpu {
            // The operator envelope is own work's hard limit, not a yield: what own work holds
            // beyond it pauses a task even where that goes below the target, whatever else the
            // resource waits on (FR-057).
            let mut hard = if frame.cause == YieldCause::EnvelopeBreach {
                needed
            } else {
                frame.envelope_excess.min(needed)
            };
            // A draining task is leaving: its usage makes no other task hold (FR-089).
            let draining: u64 = input
                .allocations
                .iter()
                .filter(|a| a.phase == AllocationPhase::Draining)
                .map(cpu_usage_of)
                .fold(0, u64::saturating_add);
            // A pause still answering its demand at its bound moves to another task: it resumes,
            // and other tasks cover what it used, as far as own work with it running would be over
            // its target, so the hold stays without growing and no task is drained for CPU
            // (FR-014, FR-089). The envelope's pauses drain.
            let bound = frame.timing.pause_bound_ms;
            let mut rotated = BTreeSet::new();
            let mut resumed: BTreeMap<String, u64> = BTreeMap::new();
            for victim in &victims {
                if let Some(state) = self.prev.ladder.get(&(victim.id.clone(), key.clone()))
                    && state.step == YieldStep::Pause
                    && state.cause != YieldCause::EnvelopeBreach
                    && now.saturating_sub(state.entered_at_ms) >= bound
                {
                    rotated.insert(victim.id.clone());
                    resumed.insert(victim.id.clone(), state.paused_usage.unwrap_or(0));
                }
            }
            // Where a gentler job yields at its own mode's target, each mode's jobs yield for that
            // mode's target, the gentlest first, as on a node of that mode (Principle II); otherwise
            // one target holds every task. `needed` is measured against the gentlest.
            let levels: Vec<(ContentionMode, u64)> = if self.cpu_yield.is_some() {
                victims
                    .iter()
                    .map(|v| v.mode)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|mode| (mode, self.cpu_target_for(mode)))
                    .collect()
            } else {
                vec![(ContentionMode::Aggressive, self.cpu_running_target())]
            };
            let base = self.cpu_yield_target();
            let mode_of: BTreeMap<String, ContentionMode> =
                victims.iter().map(|v| (v.id.clone(), v.mode)).collect();
            let over = |target: u64, own: u64| own.saturating_sub(draining).saturating_sub(target);
            // While own usage over its target waits its dwell, only the moved pauses are covered.
            let fresh = |target: u64| {
                if self.cpu_own_hold {
                    0
                } else {
                    needed
                        .saturating_sub(target.saturating_sub(base))
                        .min(over(target, frame.own_usage))
                }
            };
            // A pause already held covers what its task still shows; the others that can be paused
            // now are chosen for the rest, a task whose step changed within the dwell waiting.
            let dwell = frame.timing.dwell_ms;
            let state_of = |id: &String| self.prev.ladder.get(&(id.clone(), key.clone()));
            let held: BTreeSet<String> = victims
                .iter()
                .filter(|v| {
                    !rotated.contains(&v.id)
                        && state_of(&v.id).is_some_and(|s| s.step == YieldStep::Pause)
                })
                .map(|v| v.id.clone())
                .collect();
            let candidates: Vec<(String, u64)> = victims
                .iter()
                .filter(|v| {
                    v.amount > 0
                        && !v.guaranteed
                        && !rotated.contains(&v.id)
                        && !held.contains(&v.id)
                        && state_of(&v.id)
                            .is_none_or(|s| now.saturating_sub(s.entered_at_ms) >= dwell)
                })
                .map(|v| (v.id.clone(), v.amount))
                .collect();
            let victims_left: Vec<u64> = victims
                .iter()
                .filter(|v| {
                    v.amount > 0
                        && !v.guaranteed
                        && !rotated.contains(&v.id)
                        && !held.contains(&v.id)
                })
                .map(|v| v.amount)
                .collect();
            let sum_of = |set: &BTreeSet<String>| -> u64 {
                candidates
                    .iter()
                    .filter(|(id, _)| set.contains(id))
                    .map(|(_, amount)| *amount)
                    .sum()
            };
            let mut chosen = BTreeSet::new();
            let mut covering = BTreeSet::new();
            let mut cover = 0u64;
            for pass in [false, true] {
                for (level, target) in &levels {
                    let within = |id: &String| mode_of[id] <= *level;
                    let at: Vec<(String, u64)> = candidates
                        .iter()
                        .filter(|(id, _)| within(id))
                        .cloned()
                        .collect();
                    if pass {
                        let resumed_at: u64 = resumed
                            .iter()
                            .filter(|(id, _)| within(id))
                            .map(|(_, usage)| *usage)
                            .sum();
                        let cover_at = resumed_at
                            .min(over(*target, frame.own_usage.saturating_add(resumed_at)));
                        let taken: BTreeSet<String> = chosen.union(&covering).cloned().collect();
                        let more = nearest(&at, cover_at.saturating_sub(sum_of(&covering)), &taken);
                        covering.extend(more);
                        cover = cover.max(cover_at);
                    } else {
                        let held_at: u64 = victims
                            .iter()
                            .filter(|v| held.contains(&v.id) && within(&v.id))
                            .map(|v| v.amount)
                            .sum();
                        let need = fresh(*target)
                            .saturating_sub(held_at)
                            .saturating_sub(sum_of(&chosen));
                        let more = nearest(&at, need, &chosen);
                        chosen.extend(more);
                    }
                }
            }
            let covered = sum_of(&covering);
            let moved_cause = rotated
                .iter()
                .next()
                .and_then(|id| state_of(id).map(|state| (state.cause, state.trigger_external)));
            let mut moved = Vec::new();
            for victim in victims {
                if rotated.contains(&victim.id) {
                    moved.push((victim.id.clone(), victim.amount));
                    planned.insert(victim.id.clone());
                    let mut resumed = self.prev.ladder[&(victim.id.clone(), key.clone())].clone();
                    resumed.step = YieldStep::None;
                    resumed.entered_at_ms = now;
                    resumed.paused_usage = None;
                    self.next
                        .ladder
                        .insert((victim.id.clone(), key.clone()), resumed);
                    continue;
                }
                let fits = held.contains(&victim.id)
                    || chosen.contains(&victim.id)
                    || covering.contains(&victim.id)
                    || hard > 0;
                let asked = if victim.amount > 0 && fits {
                    victim.amount
                } else {
                    0
                };
                let mut share = asked;
                let id = (victim.id.clone(), key.clone());
                planned.insert(victim.id.clone());
                self.plan_victim(frame, victim, pending_pass, false, 0, &mut share);
                let paused = self
                    .next
                    .ladder
                    .get(&id)
                    .is_some_and(|state| state.step >= YieldStep::Pause);
                hard = hard.saturating_sub(if paused { asked } else { asked - share });
                // A task that takes a moved pause's place holds for what that pause answered, its
                // cause and the demand that started it, so it ends as that pause would have.
                if covering.contains(&id.0)
                    && let Some((cause, trigger)) = moved_cause
                    && let Some(state) = self.next.ladder.get_mut(&id)
                    && state.step == YieldStep::Pause
                    && state.entered_at_ms == now
                {
                    state.cause = cause;
                    state.trigger_external = trigger;
                }
            }
            // Where too few running tasks are left to take their place, as when Yield First pauses
            // every task, the moved pauses take turns: the first resumes and the others hold
            // again from now as far as the cover needs them, so own work keeps one task running
            // instead of all at once (FR-014, FR-089).
            // Only where the running tasks could not cover it, whatever their dwell: a cover that
            // waits a dwell is taken up in a later interval.
            let running: u64 = victims_left
                .iter()
                .fold(0u64, |sum, amount| sum.saturating_add(*amount));
            let left = cover.saturating_sub(covered.max(running));
            let turns: Vec<(String, u64)> = moved
                .iter()
                .skip(1)
                .map(|(id, _)| {
                    let usage = self.prev.ladder[&(id.clone(), key.clone())]
                        .paused_usage
                        .unwrap_or(0);
                    (id.clone(), usage)
                })
                .collect();
            for id in nearest(&turns, left, &BTreeSet::new()) {
                let mut held = self.prev.ladder[&(id.clone(), key.clone())].clone();
                held.entered_at_ms = now;
                self.next.ladder.insert((id, key.clone()), held);
            }
            return;
        }
        // Over-share tasks give memory back first (FR-016, FR-023): they are asked together for
        // own memory above its fair share and no more, and what the floor or the mode's target
        // needs beyond it is asked in the same interval by the cost order.
        let over = if pending_pass {
            Vec::new()
        } else {
            self.over_share(key, &victims, frame.own_usage)
        };
        if !pending_pass && frame.save_progress {
            self.list_save_progress(key, &over);
        }
        // Running work is asked by its mode's level (Principle II); reservations by the node's.
        let gap = |mode: ContentionMode| if pending_pass { 0 } else { frame.gap(mode) };
        if over.is_empty() {
            let mut remaining = needed;
            for victim in victims {
                planned.insert(victim.id.clone());
                let gap = gap(victim.mode);
                self.plan_victim(frame, victim, pending_pass, false, gap, &mut remaining);
            }
            return;
        }
        let excess = self
            .memory_fair_share
            .get(key)
            .map_or(0, |fair| frame.own_usage.saturating_sub(*fair));
        let mut first = needed.min(excess);
        let mut rest = needed - first;
        // A level's over-share part is the part of its own need above the fair share: the gap
        // its part leaves, the rest of its gap falling on what it is asked beyond.
        let first_gap = |mode: ContentionMode| {
            needed
                .min(excess)
                .saturating_sub(needed.saturating_sub(gap(mode)).min(excess))
        };
        // The over-share part, in their order, as built: each task's ask and what it counts.
        let mut parts: BTreeMap<String, OverSharePart> = BTreeMap::new();
        for id in &over {
            let Some(victim) = victims.iter().find(|v| &v.id == id).cloned() else {
                continue;
            };
            let at_turn = first;
            let at_gap = first_gap(victim.mode);
            let (counted, step) = self.dry_plan(frame, victim.clone(), at_gap, first);
            let asked = victim.amount.min(at_turn.saturating_sub(at_gap));
            let settled = step.is_some_and(|step| step >= YieldStep::Drain);
            if settled {
                // A decided drain frees all the task holds, the rest of it for the remainder.
                rest = rest.saturating_sub(victim.amount.saturating_sub(asked));
            }
            first = first.saturating_sub(counted);
            parts.insert(
                id.clone(),
                OverSharePart {
                    at_turn,
                    asked,
                    counted,
                    settled,
                    passed: 0,
                },
            );
        }
        // What no over-share task counted passes on once its wait is over (FR-024's class
        // rule): to the tasks after it in the cost order, never back to the task asked for it.
        let passed = first;
        for part in parts.values_mut() {
            part.passed = part.asked.saturating_sub(part.counted).min(passed);
        }
        rest = rest.saturating_add(passed);
        let open = rest;
        // The remainder by the cost order as before over-share tasks led it: each over-share
        // task counted at what it holds less what it was asked, and a drained one at nothing.
        let mut left: Vec<VictimFacts> = victims
            .iter()
            .map(|victim| {
                let mut view = victim.clone();
                if let Some(part) = parts.get(&victim.id) {
                    view.amount = if part.settled {
                        0
                    } else {
                        view.amount.saturating_sub(part.asked)
                    };
                    view.frees = view.amount > 0;
                }
                view
            })
            .collect();
        victim_order(&mut left, rest);
        for view in left {
            let Some(victim) = victims.iter().find(|v| v.id == view.id).cloned() else {
                continue;
            };
            planned.insert(victim.id.clone());
            let Some(part) = parts.get(&victim.id).copied() else {
                let gap = gap(victim.mode);
                self.plan_victim(frame, victim, false, false, gap, &mut rest);
                continue;
            };
            // Beyond its part it is asked what the cost order asks of it, less its own part.
            let beyond = rest.min(open.saturating_sub(part.passed));
            let at_gap = first_gap(victim.mode);
            if part.settled || beyond == 0 || view.amount == 0 {
                let mut at_turn = part.at_turn;
                self.plan_victim(frame, victim, false, true, at_gap, &mut at_turn);
                continue;
            }
            let beyond_gap = beyond.min(gap(victim.mode).saturating_sub(at_gap));
            // One step for both parts: its share of the excess and what it is asked beyond it.
            let before = self
                .prev
                .ladder
                .get(&(victim.id.clone(), key.clone()))
                .map_or(YieldStep::None, |s| s.step);
            let mut both = part.at_turn.saturating_add(beyond);
            let both_gap = at_gap.saturating_add(beyond_gap);
            self.plan_victim(frame, victim.clone(), false, true, both_gap, &mut both);
            let freed = match self.next.ladder.get(&(victim.id.clone(), key.clone())) {
                Some(next) if next.step == YieldStep::Cap => victim
                    .amount
                    .saturating_sub(next.target.unwrap_or(victim.amount))
                    .saturating_sub(part.counted),
                Some(next) if next.step <= before => 0,
                Some(next)
                    if matches!(
                        next.step,
                        YieldStep::Pause | YieldStep::Drain | YieldStep::Terminate
                    ) =>
                {
                    view.amount
                }
                Some(_) => view.amount.min(beyond - beyond_gap),
                None => 0,
            };
            rest = rest.saturating_sub(freed);
        }
    }

    /// The in-share own tasks on a breached memory resource not yet asked in the episode: they
    /// get the save-progress signal, each once (FR-075). Over-share tasks get their hint instead.
    fn list_save_progress(&mut self, key: &ResourceKey, over: &[String]) {
        let input = self.input;
        let population: Vec<String> = input
            .allocations
            .iter()
            .filter(|a| {
                a.phase != AllocationPhase::Pending
                    && a.phase != AllocationPhase::Draining
                    && !over.contains(&a.id)
                    && judged(input, &self.charges, key, a) > 0
            })
            .map(|a| a.id.clone())
            .collect();
        let asked = self
            .next
            .save_progress_decided
            .entry(key.clone())
            .or_default();
        for id in population {
            if asked.insert(id.clone()) {
                self.save_progress.insert(id);
            }
        }
    }

    /// Each running Tracked task's RAM lead (003 FR-052): its growth over the last hint deadline,
    /// that is its reading now less its lowest reading within the deadline. The readings are kept
    /// for that one deadline; a task without a reading this interval has no lead.
    fn ram_leads(&mut self) -> BTreeMap<String, u64> {
        let (config, input, prev, now) = (self.config, self.input, self.prev, self.now);
        let mut leads = BTreeMap::new();
        for allocation in &input.allocations {
            if allocation.phase != AllocationPhase::Running
                || !input.facts.get(&allocation.id).is_some_and(|f| f.tracked)
            {
                continue;
            }
            let window = hint_deadline_ms(config, ResourceKind::Ram, is_guaranteed(allocation));
            let mut readings = prev
                .ram_readings
                .get(&allocation.id)
                .cloned()
                .unwrap_or_default();
            readings.retain(|(at, _)| now.saturating_sub(*at) <= window);
            if let Some(observed) = allocation
                .observed
                .as_ref()
                .filter(|_| !self.unknown_allocations.contains(&allocation.id))
            {
                readings.push_back((now, observed.ram_mib));
                let lowest = readings.iter().map(|(_, mib)| *mib).min().unwrap_or(0);
                leads.insert(
                    allocation.id.clone(),
                    observed.ram_mib.saturating_sub(lowest),
                );
            }
            if !readings.is_empty() {
                self.next
                    .ram_readings
                    .insert(allocation.id.clone(), readings);
            }
        }
        leads
    }

    /// At the Tracked level RAM has no cap, so in Yield First and Neutral a task's hint starts
    /// one hint deadline earlier than at Full (003 FR-052, research R9). Full's first RAM step,
    /// a `memory.high` cap or the hint, comes when own RAM is over its budget. A Tracked task is
    /// judged here at its usage plus its lead, its growth over the last hint deadline: where own
    /// RAM so projected is over the budget while own RAM itself is not, the growing tasks are
    /// hinted for the projected excess, in victim order, each for at most its lead, toward what
    /// keeps own RAM within the budget. Under steady growth the hint comes one hint deadline
    /// before the excess. It never drains by itself: its deadline runs from its start, and a
    /// drain or TERM waits for the excess, which FR-037's compliance then judges.
    fn plan_early_hints(&mut self, frame: &Frame) {
        let leads = self.ram_leads();
        if !frame.measurement_known
            || frame.cause != YieldCause::ExternalGrowth
            || frame.usage_excess > 0
        {
            return;
        }
        let (input, key) = (self.input, &frame.key);
        let mut projected = frame.own_usage;
        let mut victims = Vec::new();
        for allocation in &input.allocations {
            let Some(lead) = leads.get(&allocation.id).copied() else {
                continue;
            };
            let mode = self.allocation_modes[&allocation.id][&ResourceKind::Ram];
            if mode >= ContentionMode::Performance {
                continue;
            }
            projected = projected.saturating_add(lead);
            let facts = ladder_facts(input, key, &allocation.id);
            let hint = !facts
                .unavailable
                .get(key)
                .is_some_and(|steps| steps.contains(&YieldStep::Hint));
            // A task over its own mode's target already yields for it in the ladder.
            let within = self
                .ceiling(key, allocation)
                .is_none_or(|limit| judged(input, &self.charges, key, allocation) <= limit);
            if lead > 0 && hint && within {
                victims.push(VictimFacts {
                    id: allocation.id.clone(),
                    controllable: !facts.uncontrollable,
                    frees: true,
                    pending: false,
                    mode,
                    guaranteed: is_guaranteed(allocation),
                    progress_lost_ms: facts.progress_lost_ms,
                    amount: lead,
                });
            }
        }
        // Each mode's tasks are hinted toward their own mode's target where a gentler job yields
        // at it, as the ladder asks them (Principle II).
        let gentlest = self.memory_yield.get(key).copied();
        let base = self.memory_target_for(key, gentlest.unwrap_or(ContentionMode::Aggressive));
        let mut remaining = projected.saturating_sub(base);
        victim_order(&mut victims, remaining);
        for victim in victims {
            let gap = self
                .memory_target_for(key, victim.mode)
                .saturating_sub(base);
            let part = victim.amount.min(remaining.saturating_sub(gap));
            if part == 0 {
                continue;
            }
            remaining -= part;
            self.plan_early_hint(frame, victim, part);
        }
    }

    /// One Tracked task's early hint for `part` of the projected excess: its target is its usage
    /// plus the rest of its lead, within its own mode's target, and the step never drains.
    fn plan_early_hint(&mut self, frame: &Frame, victim: VictimFacts, part: u64) {
        let (input, now) = (self.input, self.now);
        let key = &frame.key;
        let Some(allocation) = input.allocations.iter().find(|a| a.id == victim.id) else {
            return;
        };
        let usage = judged(input, &self.charges, key, allocation);
        let target = usage
            .saturating_add(victim.amount - part)
            .min(self.ceiling(key, allocation).unwrap_or(u64::MAX));
        let timing = self.victim_timing(frame, victim.mode, victim.guaranteed);
        let id = (victim.id.clone(), key.clone());
        let decision = plan_step(
            self.prev.ladder.get(&id),
            &LadderInput {
                kind: frame.kind,
                guaranteed: victim.guaranteed,
                // The excess is only projected: drain and TERM wait for the excess itself.
                allow_drain: false,
                unavailable: ladder_facts(input, key, &victim.id)
                    .unavailable
                    .get(key)
                    .cloned()
                    .unwrap_or_default(),
                excess: part,
                external: frame.external,
                measurement_known: frame.measurement_known,
                cause: frame.cause,
                target: Some(target),
                usage: None,
                memory_usage: Some(usage),
                room: self.floor_room.get(key).copied(),
            },
            &timing,
            now,
        );
        if !decision.skipped.is_empty() {
            note(
                &mut self.statuses,
                key.clone(),
                "step_skipped_unavailable",
                format!(
                    "allocation {}: unavailable steps {:?} were skipped",
                    victim.id, decision.skipped
                ),
            );
        }
        let Some(next) = decision.state else {
            return;
        };
        if next.step == YieldStep::Hint {
            self.hint_deadlines
                .insert(id.clone(), timing.hint_deadline_ms);
        }
        self.next.ladder.insert(id, next);
    }

    /// One over-share task's step and what it counts against `remaining`, without recording
    /// anything: its effects are taken back.
    fn dry_plan(
        &mut self,
        frame: &Frame,
        victim: VictimFacts,
        gap: u64,
        remaining: u64,
    ) -> (u64, Option<YieldStep>) {
        let id = (victim.id.clone(), frame.key.clone());
        let saved = (
            self.statuses.clone(),
            self.over_target.clone(),
            self.hint_deadlines.clone(),
            self.next.ladder.get(&id).cloned(),
        );
        let mut left = remaining;
        self.plan_victim(frame, victim, false, true, gap, &mut left);
        let step = self.next.ladder.get(&id).map(|next| next.step);
        (self.statuses, self.over_target, self.hint_deadlines) = (saved.0, saved.1, saved.2);
        match saved.3 {
            Some(state) => self.next.ladder.insert(id, state),
            None => self.next.ladder.remove(&id),
        };
        (remaining.saturating_sub(left), step)
    }

    /// The over-share tasks on a memory resource: the shortest prefix of the victims, in victim
    /// order, whose memory covers own memory above its fair share, as the OOM mark picks them,
    /// which never picks a job in Performance or Aggressive (FR-023, FR-030). None while the share
    /// is unknown or own memory is within it.
    fn over_share(&self, key: &ResourceKey, victims: &[VictimFacts], own: u64) -> Vec<String> {
        let Some(excess) = key
            .kind()
            .is_memory()
            .then(|| self.memory_fair_share.get(key))
            .flatten()
            .map(|fair| own.saturating_sub(*fair))
            .filter(|excess| *excess > 0)
        else {
            return Vec::new();
        };
        let mut ordered: Vec<VictimFacts> = victims
            .iter()
            .filter(|v| v.mode < ContentionMode::Performance)
            .cloned()
            .collect();
        victim_order(&mut ordered, excess);
        let mut covered = 0u64;
        let mut over = Vec::new();
        for victim in ordered {
            if covered >= excess {
                break;
            }
            covered = covered.saturating_add(victim.amount);
            over.push(victim.id);
        }
        over
    }

    /// What a job's own mode allows it on a resource; Guaranteed keeps its CPU
    /// request, and memory in Performance and Aggressive its fair share (FR-023).
    fn ceiling(&self, key: &ResourceKey, allocation: &Allocation) -> Option<u64> {
        let kind = key.kind();
        let mode = self.allocation_modes[&allocation.id][&kind];
        // A job in Performance or Aggressive is not capped back to its target on compute, whatever
        // the governing mode (FR-022, FR-030).
        if !kind.is_memory() && mode >= ContentionMode::Performance {
            return None;
        }
        let fair = self
            .memory_fair_share
            .get(key)
            .filter(|_| mode >= ContentionMode::Performance)
            .copied()
            .unwrap_or(0);
        self.mode_targets
            .get(key)
            .map(|targets| targets[&mode].max(kept_cpu(kind, allocation)).max(fair))
    }

    /// One victim's next step on a resource, asked `remaining` less `gap`, and what it frees of
    /// `remaining`.
    fn plan_victim(
        &mut self,
        frame: &Frame,
        victim: VictimFacts,
        pending_pass: bool,
        over_share: bool,
        gap: u64,
        remaining: &mut u64,
    ) {
        let (input, prev, now) = (self.input, self.prev, self.now);
        let (key, kind) = (&frame.key, frame.kind);
        let allocation = input.allocations.iter().find(|a| a.id == victim.id);
        let kept = allocation.map_or(0, |a| kept_cpu(kind, a));
        // A running job above its own mode's target yields the difference even
        // while the aggregate has room.
        let limit = allocation
            .and_then(|a| self.ceiling(key, a))
            .filter(|_| !pending_pass);
        let own_excess = limit.map_or(0, |limit| (victim.amount + kept).saturating_sub(limit));
        // Memory of a job in Performance or Aggressive yields only for the envelope (FR-030).
        let own_excess = if kind.is_memory() && victim.mode >= ContentionMode::Performance {
            own_excess.min(frame.envelope_excess)
        } else {
            own_excess
        };
        // A gentler job's yield beside a node in Performance or Aggressive holds no admission
        // there, which is as plain Linux would start work (006 FR-007a).
        if own_excess > 0 && !self.gentle_step(&victim.id, key) {
            note_excess(&mut self.over_target, key, own_excess);
        }
        // CPU takes no rate cap, so running CPU work is held back by whole tasks (FR-089): a job
        // above its own mode's target is paused for it only when that target leaves it nothing
        // to run.
        let whole = kind == ResourceKind::Cpu && !pending_pass;
        let own_excess = if whole && own_excess < victim.amount {
            0
        } else {
            own_excess
        };
        let asked = remaining.saturating_sub(gap);
        let excess = asked.max(own_excess);
        let mut state = prev.ladder.get(&(victim.id.clone(), key.clone()));
        // A CPU drain planned while the allocation was pending cancelled its reservation; if
        // it runs anyway, it is re-planned as running work, which CPU contention alone never
        // drains (FR-012).
        if replanned_pending_drain(state, kind, pending_pass, victim.guaranteed) {
            state = None;
        }
        let mut victim_timing = self.victim_timing(frame, victim.mode, victim.guaranteed);
        let facts = ladder_facts(input, key, &victim.id);
        let mut unavailable = facts.unavailable.get(key).cloned().unwrap_or_default();
        if pending_pass {
            // Nothing runs yet: cancelling the reservation is the only step.
            unavailable.extend([
                YieldStep::LowerShare,
                YieldStep::Cap,
                YieldStep::Pause,
                YieldStep::Hint,
            ]);
        }
        let contended = excess > 0 && victim.frees;
        // When contention has ended, a whole-task pause returns in one move, without the dwell
        // (R44, FR-089).
        victim_timing.returning = whole && frame.contention_ended && frame.usage_excess == 0;
        // A pause held for own usage over its target is not ended because one task's usage fell
        // while own work is not below its target by the contention floor (FR-013, FR-089).
        if whole
            && !contended
            && let Some(held) = state.filter(|s| self.holds_own_pause(s, frame, victim.mode))
        {
            self.next
                .ladder
                .insert((victim.id.clone(), key.clone()), held.clone());
            return;
        }
        // Whole tasks take no CPU hint and drain only for the envelope, at the pause bound
        // (FR-014, FR-057, FR-089).
        let escalates = whole
            && !victim.guaranteed
            && state.is_some_and(|s| {
                s.step == YieldStep::Pause && s.cause == YieldCause::EnvelopeBreach
            });
        if whole {
            unavailable.insert(YieldStep::Hint);
        }
        // A whole-task pause for the envelope holds to its bound: that the breach cleared with the
        // task paused does not show it would stay clear with the task running again.
        if whole
            && let Some(held) = state.filter(|s| {
                s.step == YieldStep::Pause
                    && s.cause == YieldCause::EnvelopeBreach
                    && now.saturating_sub(s.entered_at_ms) < victim_timing.pause_bound_ms
            })
        {
            self.next
                .ladder
                .insert((victim.id.clone(), key.clone()), held.clone());
            return;
        }
        let mut decision = plan_step(
            state,
            &LadderInput {
                room: if kind.is_memory() {
                    self.floor_room.get(key).copied()
                } else {
                    None
                },
                kind,
                guaranteed: victim.guaranteed,
                // Running work is never drained for CPU alone (SC-002);
                // pause frees it completely.
                allow_drain: if victim.guaranteed {
                    frame.guaranteed_drain
                } else {
                    pending_pass || kind != ResourceKind::Cpu || escalates
                },
                unavailable,
                excess: if contended { excess } else { 0 },
                external: frame.external,
                measurement_known: frame.known_for(victim.mode),
                cause: frame.cause,
                usage: (kind == ResourceKind::Cpu && !pending_pass)
                    .then(|| victim.amount.saturating_add(kept)),
                memory_usage: kind.is_memory().then_some(victim.amount),
                // What the allocation may use: while contended, a cap
                // or hint target; while calm, its usage plus its share
                // of the spare, toward which a held cap rises; never
                // above its own mode's target.
                target: Some(
                    if contended {
                        victim.amount.saturating_sub(excess).saturating_add(kept)
                    } else {
                        victim
                            .amount
                            .saturating_add(frame.spare_for(victim.mode))
                            .saturating_add(kept)
                    }
                    .min(limit.unwrap_or(u64::MAX)),
                ),
            },
            &victim_timing,
            now,
        );
        if !decision.skipped.is_empty() {
            note(
                &mut self.statuses,
                key.clone(),
                "step_skipped_unavailable",
                format!(
                    "allocation {}: unavailable steps {:?} were skipped",
                    victim.id, decision.skipped
                ),
            );
        }
        let before = state.map_or(YieldStep::None, |s| s.step);
        // On the critical path, a worker that does not poll the drain
        // file is sent TERM without the drain-file wait (FR-063).
        if let Some(next) = decision.state.as_mut()
            && frame.critical
            && next.step == YieldStep::Drain
            && next.cause == YieldCause::FloorBreach
            && !facts.observes_drain
        {
            next.step = YieldStep::Terminate;
        }
        // A Guaranteed RAM cap never goes below the request, as on
        // CPU (FR-024).
        if let Some(next) = decision.state.as_mut()
            && kind == ResourceKind::Ram
            && next.step == YieldStep::Cap
            && let Some(allocation) = allocation.filter(|a| is_guaranteed(a))
        {
            next.target = next
                .target
                .map(|target| target.max(allocation.requested.ram_mib));
        }
        if whole
            && let Some(next) = decision.state.as_mut()
            && next.step == YieldStep::Pause
            && state.is_none_or(|s| s.step != YieldStep::Pause)
        {
            next.paused_usage = Some(victim.amount.saturating_add(kept));
        }
        if let Some(next) = &decision.state
            && next.step == YieldStep::Hint
        {
            self.hint_deadlines.insert(
                (victim.id.clone(), key.clone()),
                victim_timing.hint_deadline_ms,
            );
        }
        if pending_pass && let Some(next) = decision.state.as_mut() {
            next.pending = true;
        }
        // An over-share task keeps counting toward the excess while it is being handled, so
        // the excess is not passed to in-share tasks (FR-023, FR-037): a drain decided counts
        // in full, also while the task still runs, and a hint within its deadline, or a
        // Guaranteed task whose drain only waits for the breach window, counts what was asked.
        let step = decision.state.as_ref().map(|next| next.step);
        let waiting = over_share
            && kind.is_memory()
            && match &decision.state {
                Some(next) if next.step >= YieldStep::Drain => false,
                Some(next) if next.step == YieldStep::Hint => {
                    !hint_wait_over(next, &victim_timing, now)
                        || (victim.guaranteed && frame.guaranteed_waits)
                }
                _ => victim.guaranteed && frame.guaranteed_waits,
            };
        if over_share && kind.is_memory() && step.is_some_and(|step| step >= YieldStep::Drain) {
            *remaining = remaining.saturating_sub(victim.amount);
        } else if waiting {
            *remaining = remaining.saturating_sub(victim.amount.min(asked));
        } else if let Some(next) = &decision.state {
            // A newly applied step, or a cap lowered below usage, is expected to release its
            // share; the next observation shows whether it did. Without counting a lowered
            // cap, every held cap would be lowered by the whole excess.
            let freed = match next.step {
                YieldStep::Cap => (victim.amount + kept)
                    .saturating_sub(next.target.unwrap_or(victim.amount + kept)),
                _ if next.step <= before => 0,
                YieldStep::Pause | YieldStep::Drain | YieldStep::Terminate => victim.amount,
                _ => victim.amount.min(asked),
            };
            *remaining = remaining.saturating_sub(freed);
        }
        if let Some(next) = &decision.state {
            self.next
                .ladder
                .insert((victim.id.clone(), key.clone()), next.clone());
        }
    }

    /// A victim's timing on the frame's resource: its own mode's pace, and on memory off the
    /// critical path the hint deadline of its class (FR-024, FR-063).
    fn victim_timing(&self, frame: &Frame, mode: ContentionMode, guaranteed: bool) -> LadderTiming {
        let mut timing = frame.timing_for(self.config, mode);
        if guaranteed && frame.kind.is_memory() && !frame.critical {
            timing.hint_deadline_ms = hint_deadline_ms(self.config, frame.kind, guaranteed);
        }
        timing
    }

    /// Whether a whole-task CPU pause on the frame's resource has reached its bound, so it moves
    /// to another task whatever else holds (FR-014, FR-089).
    fn pause_at_bound(&self, frame: &Frame) -> bool {
        frame.kind == ResourceKind::Cpu
            && self.prev.ladder.iter().any(|((_, key), state)| {
                *key == frame.key
                    && state.step == YieldStep::Pause
                    && state.cause != YieldCause::EnvelopeBreach
                    && self.now.saturating_sub(state.entered_at_ms) >= frame.timing.pause_bound_ms
            })
    }

    /// Hysteresis for `own_over_target` pauses (FR-013, FR-089): while own work is not below its
    /// target by the contention floor or half the paused task, a held pause holds, so own work
    /// stays at its target, the job's own mode's where a gentler job yields at it, and does not
    /// pause and resume a task by turns. At its bound the pause moves as any does.
    fn holds_own_pause(&self, state: &StepState, frame: &Frame, mode: ContentionMode) -> bool {
        let floor = (self.cpu_capacity.saturating_mul(u64::from(
            self.config
                .contention
                .thresholds(ResourceKind::Cpu)
                .principal_min_percent,
        )) / 100)
            .max(1);
        // Resuming it would leave own work further over its target than the pause leaves it
        // below, as FR-089's nearest choice would pause it again.
        let half = state.paused_usage.unwrap_or(0) / 2;
        state.step == YieldStep::Pause
            && state.cause == YieldCause::OwnOverTarget
            && frame.own_usage.saturating_add(floor.max(half)) > self.cpu_target_for(mode)
    }

    /// Steps of allocations that are no longer candidates hold or reverse.
    fn hold_or_reverse(&mut self, frame: &Frame, planned: &BTreeSet<String>) {
        let (config, input, prev, now) = (self.config, self.input, self.prev, self.now);
        let (key, kind) = (&frame.key, frame.kind);
        for ((id, step_key), state) in &prev.ladder {
            if step_key != key || planned.contains(id) {
                continue;
            }
            let Some(allocation) = input.allocations.iter().find(|a| &a.id == id) else {
                continue;
            };
            if replanned_pending_drain(
                Some(state),
                kind,
                allocation.phase == AllocationPhase::Pending,
                is_guaranteed(allocation),
            ) {
                continue;
            }
            let mode = self.allocation_modes[&allocation.id][&kind];
            let decision = plan_step(
                Some(state),
                &LadderInput {
                    memory_usage: None,
                    room: if kind.is_memory() {
                        self.floor_room.get(key).copied()
                    } else {
                        None
                    },
                    kind,
                    guaranteed: is_guaranteed(allocation),
                    allow_drain: false,
                    unavailable: ladder_facts(input, key, id)
                        .unavailable
                        .get(key)
                        .cloned()
                        .unwrap_or_default(),
                    excess: 0,
                    external: frame.external,
                    measurement_known: frame.known_for(mode)
                        && !self.unknown_allocations.contains(id),
                    cause: frame.cause,
                    target: None,
                    usage: None,
                },
                &frame.timing_for(config, mode),
                now,
            );
            if let Some(next) = decision.state {
                self.next.ladder.insert((id.clone(), key.clone()), next);
            }
        }
    }

    /// GPU compute on one device shares by pause duty cycle (FR-021, FR-022):
    /// own work on the device shares it equally, and each allocation's cap
    /// target is its share minus what the device has to free. Compute is
    /// reclaimed within an interval, so it is never drained for GPU compute
    /// alone.
    fn plan_gpu_compute(&mut self, uuid: &str, budget: &GpuComputeBudget) {
        let Some(frame) = self.compute_frame(uuid, budget) else {
            return;
        };
        let planned = self.plan_compute_victims(&frame, budget);
        self.hold_compute(&frame, &planned);
    }

    /// One device's GPU compute facts for the ladder, or None when no own work
    /// runs on it.
    fn compute_frame(&mut self, uuid: &str, budget: &GpuComputeBudget) -> Option<ComputeFrame<'a>> {
        let (config, input, prev, now) = (self.config, self.input, self.prev, self.now);
        let key = ResourceKey::GpuCompute(uuid.to_string());
        let running: Vec<&'a Allocation> = input
            .allocations
            .iter()
            .filter(|a| {
                a.phase == AllocationPhase::Running
                    && a.requested.gpu_memory_mib.contains_key(uuid)
                    && !self.time_slice_exempt(&a.id, uuid)
            })
            .collect();
        if running.is_empty() {
            return None;
        }
        // Activity of unknown amount first holds the steps, as any unknown
        // measurement does, and escalates after the unknown window (FR-008).
        let unknown = budget.own.is_none() && self.gpu_activity_unknown.contains(uuid);
        // Own work on a device shares what it holds equally: its measured
        // usage, else the whole device, but at most a duty its supervisor
        // reports applied, since the duty cycle is own actuation, under activity of
        // unknown amount too. Unreported duties keep the whole device (FR-008).
        let assumed = GPU_COMPUTE_CAPACITY / running.len() as u64;
        let duties: Vec<u64> = running
            .iter()
            .map(|a| applied_duty(prev, input, &key, assumed, a))
            .collect();
        let held = budget.own.unwrap_or_else(|| duties.iter().sum());
        if budget.own.is_none() {
            self.statuses.entry(key.clone()).or_default().own = Some((held, held));
            if duties.iter().any(|duty| *duty < assumed) {
                note(
                    &mut self.statuses,
                    key.clone(),
                    "applied_duty_credit",
                    format!("own work is credited at the applied duty, {held} in total"),
                );
            }
        }
        let share = held / running.len() as u64;
        // Performance and Aggressive take no GPU compute step for others; jobs in Yield First
        // and Neutral are still held to their own mode's share (FR-016, FR-022). A job's mode
        // decides how it gives back (Principle II): beside them, a gentler running job yields for
        // its own mode's share of the device, as on a node of that mode.
        let node = governing(config, ResourceKind::GpuCompute);
        let gentle = running
            .iter()
            .map(|a| self.allocation_modes[&a.id][&ResourceKind::GpuCompute])
            .min()
            .filter(|mode| {
                *mode < ContentionMode::Performance && node >= ContentionMode::Performance
            });
        let share_of =
            |mode: ContentionMode| budget.targets.get(&mode).copied().unwrap_or(budget.share);
        let excess = match gentle {
            Some(mode) => held.saturating_sub(share_of(mode)),
            None if node < ContentionMode::Performance => held.saturating_sub(budget.share),
            None => 0,
        };
        // Each gentler mode's jobs yield only what their own mode's share needs beyond the
        // gentlest's: how much less that is.
        let level_gaps: BTreeMap<ContentionMode, u64> = gentle.map_or_else(BTreeMap::new, |_| {
            running
                .iter()
                .map(|a| self.allocation_modes[&a.id][&ResourceKind::GpuCompute])
                .filter(|mode| *mode < ContentionMode::Performance)
                .map(|mode| {
                    (
                        mode,
                        excess.saturating_sub(held.saturating_sub(share_of(mode))),
                    )
                })
                .collect()
        });
        // Admission beside Performance and Aggressive is as plain Linux would start work, so a
        // gentler job's yield holds none of it (006 FR-007a).
        if excess > 0 && gentle.is_none() {
            note_excess(&mut self.over_target, &key, excess);
        }
        if let (Some(mode), ResourceKey::GpuCompute(uuid)) = (gentle, &key) {
            self.gpu_yield.insert(uuid.clone(), mode);
        }
        // While calm, a held cap rises toward its usage plus its part of
        // what the mode allows beyond own usage.
        let spare_share =
            gentle.map_or(budget.share, share_of).saturating_sub(held) / running.len() as u64;
        if unknown {
            let since = prev.unknown_since.get(&key).copied().unwrap_or(now);
            self.next.unknown_since.insert(key.clone(), since);
        }
        let measurement_known = !unknown
            || self.next.unknown_since.get(&key).is_some_and(|since| {
                now.saturating_sub(*since) >= unknown_window(config, ResourceKind::GpuCompute)
            });
        Some(ComputeFrame {
            key,
            running,
            share,
            excess,
            level_gaps,
            spare_share,
            external: budget.external,
            measurement_known,
            cause: if unknown {
                YieldCause::UnknownMeasurement
            } else {
                YieldCause::ExternalGrowth
            },
        })
    }

    /// Who yields GPU compute on a device: a job above its own mode's share
    /// yields the difference, and jobs in victim order yield what the device has
    /// to free. Returns the jobs planned.
    fn plan_compute_victims(
        &mut self,
        frame: &ComputeFrame<'a>,
        budget: &GpuComputeBudget,
    ) -> BTreeSet<String> {
        let (config, input, prev, now) = (self.config, self.input, self.prev, self.now);
        let kind = ResourceKind::GpuCompute;
        let key = &frame.key;
        let mut victims: Vec<VictimFacts> = frame
            .running
            .iter()
            .filter(|a| {
                self.next
                    .allocation_unknown_since
                    .get(&a.id)
                    .is_none_or(|start| now.saturating_sub(*start) >= unknown_window(config, kind))
            })
            .map(|a| VictimFacts {
                id: a.id.clone(),
                controllable: !input.facts.get(&a.id).is_some_and(|f| f.uncontrollable),
                frees: true,
                pending: false,
                mode: self.allocation_modes[&a.id][&kind],
                guaranteed: is_guaranteed(a),
                progress_lost_ms: input.facts.get(&a.id).map_or(0, |f| f.progress_lost_ms),
                amount: frame.share,
            })
            .collect();
        // Jobs in Performance and Aggressive take no GPU compute step for others, whatever the
        // governing mode (FR-022, FR-030).
        victims.retain(|v| v.mode < ContentionMode::Performance);
        victim_order(&mut victims, frame.excess);
        // Whole tasks (FR-089): pausing one more running task frees own work's part on the device
        // divided among the tasks still running.
        let paused = |id: &str| {
            prev.ladder
                .get(&(id.to_string(), key.clone()))
                .is_some_and(|s| s.step >= YieldStep::Pause)
        };
        let unpaused = frame
            .running
            .iter()
            .filter(|a| !paused(&a.id))
            .count()
            .max(1) as u64;
        let part = frame.share.saturating_mul(frame.running.len() as u64) / unpaused;
        // On a time-sliced device whose counts are known, what own work keeps after one more
        // pause is its running tasks' part of the busy contexts, each task one context; elsewhere
        // its measured amount less one task's part (FR-021, FR-089).
        let sliced_external = self
            .statuses
            .get(key)
            .and_then(|status| status.time_slice.as_ref())
            .and_then(|slice| slice.external)
            .map(u64::from);
        let mut running = unpaused;
        let mut own_now = frame.share.saturating_mul(frame.running.len() as u64);
        let target = own_now.saturating_sub(frame.excess);
        let mut remaining = frame.excess;
        // A pause at its bound moves to another task: it resumes, and its part is to be held back
        // by the next task in the order, so no task is drained for GPU compute (FR-014, FR-089).
        let bound = config
            .contention
            .thresholds(kind)
            .pause_bound_s
            .saturating_mul(1000);
        let mut rotated = BTreeSet::new();
        for victim in &victims {
            if let Some(state) = prev.ladder.get(&(victim.id.clone(), key.clone()))
                && state.step == YieldStep::Pause
                && now.saturating_sub(state.entered_at_ms) >= bound
            {
                rotated.insert(victim.id.clone());
                let usage = state.paused_usage.unwrap_or(part);
                running = running.saturating_add(1);
                own_now = own_now.saturating_add(usage);
                remaining = remaining.saturating_add(usage);
            }
        }
        let mut planned = BTreeSet::new();
        for victim in victims {
            planned.insert(victim.id.clone());
            let state = prev.ladder.get(&(victim.id.clone(), key.clone()));
            if rotated.contains(&victim.id)
                && let Some(state) = state
            {
                let mut resumed = state.clone();
                resumed.step = YieldStep::None;
                resumed.entered_at_ms = now;
                resumed.paused_usage = None;
                self.next
                    .ladder
                    .insert((victim.id.clone(), key.clone()), resumed);
                continue;
            }
            let held = paused(&victim.id);
            // A job above its own mode's share yields the difference even
            // while the aggregate has room.
            let limit = (victim.mode < ContentionMode::Performance
                || governing(self.config, ResourceKind::GpuCompute) < ContentionMode::Performance)
                .then(|| budget.targets.get(&victim.mode).copied())
                .flatten();
            let own_excess = limit.map_or(0, |limit| frame.share.saturating_sub(limit));
            if own_excess > 0 && frame.level_gaps.is_empty() {
                note_excess(&mut self.over_target, key, own_excess);
            }
            // A running task is paused only while the others keep at least the target, and for
            // its own mode's target only when that leaves it nothing; a paused one frees nothing
            // more and keeps its step to its bound.
            let own_excess = if own_excess >= frame.share {
                own_excess
            } else {
                0
            };
            let left = match sliced_external {
                Some(external) if running > 0 => {
                    GPU_COMPUTE_CAPACITY * (running - 1) / (running - 1 + external).max(1)
                }
                _ => own_now.saturating_sub(part),
            };
            // A job gentler than the node yields only as far as its own mode's share needs.
            let gap = frame.level_gaps.get(&victim.mode).copied().unwrap_or(0);
            let (asked, kept) = (remaining.saturating_sub(gap), target.saturating_add(gap));
            let excess = if held {
                0
            } else if asked > 0 && left >= kept {
                asked.max(own_excess)
            } else {
                own_excess
            };
            let contended_victim = excess > 0;
            let decision = plan_step(
                state,
                &LadderInput {
                    memory_usage: None,
                    room: None,
                    kind,
                    guaranteed: victim.guaranteed,
                    allow_drain: false,
                    unavailable: compute_unavailable(
                        input,
                        key,
                        &victim.id,
                        self.no_gpu_pause(&victim.id, key),
                    ),
                    excess: if contended_victim { excess } else { 0 },
                    external: frame.external,
                    measurement_known: frame.measurement_known,
                    cause: frame.cause,
                    // Measured, or under activity of unknown amount credited at the applied
                    // duties, as the frame holds it.
                    usage: (budget.own.is_some() || frame.cause == YieldCause::UnknownMeasurement)
                        .then_some(frame.share),
                    target: Some(
                        if contended_victim {
                            frame.share.saturating_sub(excess)
                        } else {
                            frame.share.saturating_add(frame.spare_share)
                        }
                        .min(limit.unwrap_or(u64::MAX)),
                    ),
                },
                // Each job yields and rises at its own mode's pace.
                &LadderTiming::new(
                    &config.contention.thresholds(kind),
                    victim.mode,
                    config.monitor.interval_ms,
                ),
                now,
            );
            if !decision.skipped.is_empty() {
                note(
                    &mut self.statuses,
                    key.clone(),
                    "step_skipped_unavailable",
                    format!(
                        "allocation {}: unavailable steps {:?} were skipped",
                        victim.id, decision.skipped
                    ),
                );
            }
            let before = state.map_or(YieldStep::None, |s| s.step);
            if let Some(mut next) = decision.state {
                if next.step > before {
                    let freed = match next.step {
                        YieldStep::Cap => frame
                            .share
                            .saturating_sub(next.target.unwrap_or(frame.share)),
                        YieldStep::Pause => part,
                        _ => 0,
                    };
                    remaining = remaining.saturating_sub(freed);
                    if next.step == YieldStep::Pause {
                        running = running.saturating_sub(1);
                        own_now = left;
                        next.paused_usage = Some(part);
                    }
                }
                self.next
                    .ladder
                    .insert((victim.id.clone(), key.clone()), next);
            }
        }
        planned
    }

    /// GPU compute steps of jobs that are no longer victims hold or reverse.
    fn hold_compute(&mut self, frame: &ComputeFrame<'a>, planned: &BTreeSet<String>) {
        let (config, input, prev, now) = (self.config, self.input, self.prev, self.now);
        let kind = ResourceKind::GpuCompute;
        let ResourceKey::GpuCompute(uuid) = &frame.key else {
            return;
        };
        for ((id, step_key), state) in &prev.ladder {
            if step_key != &frame.key || planned.contains(id) || self.time_slice_exempt(id, uuid) {
                continue;
            }
            let Some(allocation) = input.allocations.iter().find(|a| &a.id == id) else {
                continue;
            };
            let decision = plan_step(
                Some(state),
                &LadderInput {
                    memory_usage: None,
                    room: None,
                    kind,
                    guaranteed: is_guaranteed(allocation),
                    allow_drain: false,
                    unavailable: compute_unavailable(
                        input,
                        &frame.key,
                        id,
                        self.no_gpu_pause(id, &frame.key),
                    ),
                    excess: 0,
                    external: frame.external,
                    measurement_known: frame.measurement_known
                        && !self.unknown_allocations.contains(id),
                    cause: frame.cause,
                    target: None,
                    usage: None,
                },
                &LadderTiming::new(
                    &config.contention.thresholds(kind),
                    self.allocation_modes[&allocation.id][&kind],
                    config.monitor.interval_ms,
                ),
                now,
            );
            if let Some(next) = decision.state {
                self.next
                    .ladder
                    .insert((id.clone(), frame.key.clone()), next);
            }
        }
    }

    /// A step that went down, or a cap or hint whose target rose, says why: its
    /// cause no longer holds as it did.
    fn note_reversals(&mut self) {
        let (input, prev) = (self.input, self.prev);
        for ((id, key), before) in &prev.ladder {
            let next = self.next.ladder.get(&(id.clone(), key.clone()));
            let after = next.map(|s| s.step);
            let raised = next.is_some_and(|next| {
                next.step == before.step
                    && matches!(next.step, YieldStep::Cap | YieldStep::Hint)
                    && next.target > before.target
            });
            if before.step == YieldStep::None
                || (after.is_some_and(|step| step >= before.step) && !raised)
                || !input.allocations.iter().any(|a| &a.id == id)
            {
                continue;
            }
            let code = match before.cause {
                YieldCause::ExternalGrowth => "step_reversed_contention_ended",
                YieldCause::OwnOverTarget => "step_reversed_own_usage_fell",
                YieldCause::FloorBreach | YieldCause::OomNotOwnFault => {
                    "step_reversed_floor_restored"
                }
                YieldCause::UnknownMeasurement => "step_reversed_measurement_known",
                YieldCause::EnvelopeBreach => "step_reversed_envelope_restored",
                YieldCause::OperatorDrain
                | YieldCause::CoordinatorDrain
                | YieldCause::LeaseExpired => "step_reversed_drain_lifted",
            };
            note(
                &mut self.statuses,
                key.clone(),
                code,
                match (raised, next.and_then(|next| next.target)) {
                    (true, Some(target)) => format!(
                        "allocation {id}: {} target raised from {} to {target}",
                        step_name(before.step),
                        before.target.unwrap_or(0)
                    ),
                    _ => format!(
                        "allocation {id}: {} relaxed to {}",
                        step_name(before.step),
                        step_name(after.unwrap_or(YieldStep::None))
                    ),
                },
            );
        }
    }

    /// Every step above none becomes an action, a hint with its deadline.
    fn collect_actions(&mut self) {
        for ((id, key), state) in &self.next.ladder {
            if state.step == YieldStep::None {
                continue;
            }
            // No duty cycle runs: GPU compute takes whole-task pauses only (FR-089).
            let duty = None;
            self.actions.push(YieldAction {
                allocation_id: id.clone(),
                resource: key.clone(),
                step: state.step,
                target: state.target,
                cause: state.cause,
                code: format!("yield_step_{}", step_name(state.step)),
                deadline_ms: self.hint_deadlines.get(&(id.clone(), key.clone())).copied(),
                duty,
            });
        }
    }

    /// The time-slice hold (FR-021, FR-089): on a device where the rule fails beside a slice-bound
    /// principal, own tasks in Yield First and Neutral are paused in victim order while the own
    /// tasks left running, each counted as one context, stay at or above the hold count. A held
    /// pause stays while the hold lasts and drains at its bound; Guaranteed work is never paused.
    fn plan_slice_holds(&mut self, uuid: &str, budget: &GpuComputeBudget) {
        let Some(hold) = self.slice_hold.get(uuid).copied() else {
            return;
        };
        let (config, input, prev, now) = (self.config, self.input, self.prev, self.now);
        let kind = ResourceKind::GpuCompute;
        let key = ResourceKey::GpuCompute(uuid.to_string());
        let on_device: Vec<&Allocation> = input
            .allocations
            .iter()
            .filter(|a| {
                a.phase == AllocationPhase::Running && a.requested.gpu_memory_mib.contains_key(uuid)
            })
            .collect();
        let paused = |id: &str| {
            prev.ladder
                .get(&(id.to_string(), key.clone()))
                .is_some_and(|state| state.step >= YieldStep::Pause)
        };
        let mut running = on_device.iter().filter(|a| !paused(&a.id)).count() as u32;
        let mut victims: Vec<VictimFacts> = on_device
            .iter()
            .filter(|a| {
                self.time_slice_exempt(&a.id, uuid)
                    && self.allocation_modes[&a.id][&kind] < ContentionMode::Performance
            })
            .map(|a| VictimFacts {
                id: a.id.clone(),
                controllable: !input.facts.get(&a.id).is_some_and(|f| f.uncontrollable),
                frees: true,
                pending: false,
                mode: self.allocation_modes[&a.id][&kind],
                guaranteed: is_guaranteed(a),
                progress_lost_ms: input.facts.get(&a.id).map_or(0, |f| f.progress_lost_ms),
                amount: 1,
            })
            .collect();
        victim_order(&mut victims, u64::from(running.saturating_sub(hold)));
        let pause_bound_ms = config
            .contention
            .thresholds(kind)
            .pause_bound_s
            .saturating_mul(1000);
        // A held pause stays while the hold lasts; at its bound it moves to the next task in the
        // order, and the paused task resumes (FR-014, FR-089).
        let at_bound = |id: &str| {
            prev.ladder
                .get(&(id.to_string(), key.clone()))
                .is_some_and(|s| {
                    s.step == YieldStep::Pause
                        && now.saturating_sub(s.entered_at_ms) >= pause_bound_ms
                })
        };
        running = running.saturating_add(victims.iter().filter(|v| at_bound(&v.id)).count() as u32);
        for victim in victims {
            let id = (victim.id.clone(), key.clone());
            if let Some(state) = prev.ladder.get(&id).filter(|s| s.step >= YieldStep::Pause) {
                let mut next = state.clone();
                if at_bound(&victim.id) {
                    next.step = YieldStep::None;
                    next.entered_at_ms = now;
                }
                self.next.ladder.insert(id, next);
                continue;
            }
            let pausable = !victim.guaranteed
                && victim.controllable
                && !self.no_gpu_pause(&victim.id, &key)
                && !compute_unavailable(input, &key, &victim.id, false).contains(&YieldStep::Pause);
            if running > hold && pausable {
                running -= 1;
                self.next.ladder.insert(
                    id,
                    StepState {
                        step: YieldStep::Pause,
                        entered_at_ms: now,
                        cause: YieldCause::ExternalGrowth,
                        target: None,
                        trigger_external: budget.external,
                        calm_since_ms: None,
                        contended_since_ms: Some(now),
                        after_pause: false,
                        to_free: None,
                        pending: false,
                        asked_target: None,
                        paused_usage: None,
                    },
                );
            }
        }
    }

    /// Whether a Neutral, Performance or Aggressive allocation takes no GPU compute pause: its
    /// device was last read as time-sliced and its listing is now unknown (FR-021, Q29).
    fn no_gpu_pause(&self, id: &str, key: &ResourceKey) -> bool {
        let ResourceKey::GpuCompute(uuid) = key else {
            return false;
        };
        self.no_gpu_pause.contains(uuid)
            && self
                .allocation_modes
                .get(id)
                .and_then(|modes| modes.get(&ResourceKind::GpuCompute))
                .is_some_and(|mode| *mode != ContentionMode::YieldFirst)
    }

    /// Whether the ladder plans no GPU compute step for an allocation on a device: the time-slice
    /// rule holds there or the time-slice duty sets its cap, and the allocation runs in Neutral,
    /// Performance or Aggressive (FR-021, Q22, Q27).
    fn time_slice_exempt(&self, id: &str, uuid: &str) -> bool {
        (self.time_slice_holds.contains(uuid) || self.slice_hold.contains_key(uuid))
            && self
                .allocation_modes
                .get(id)
                .and_then(|modes| modes.get(&ResourceKind::GpuCompute))
                .is_some_and(|mode| *mode != ContentionMode::YieldFirst)
    }

    /// The allocations a step would drain, each once, and charges beyond the
    /// budget.
    pub(super) fn drains(&mut self) {
        self.would_drain.extend(
            self.actions
                .iter()
                .filter(|action| action.step >= YieldStep::Drain)
                .map(|action| action.allocation_id.clone()),
        );
        let mut seen = BTreeSet::new();
        self.would_drain.retain(|id| seen.insert(id.clone()));
        if self
            .charged
            .cpu_millicores
            .saturating_sub(self.held_back_cpu)
            > self.budget.cpu_millicores
        {
            self.reasons.push(ReasonCode::new(
                "cpu_charges_exceed_budget",
                "managed CPU charges exceed scheduling budget",
            ));
        }
        if self.charged.ram_mib > self.budget.ram_mib {
            self.reasons.push(ReasonCode::new(
                "ram_charges_exceed_budget",
                "managed RAM charges exceed scheduling budget",
            ));
        }
    }
}

/// One memory resource's or the CPU's facts for the yield ladder.
struct Frame {
    key: ResourceKey,
    kind: ResourceKind,
    measurement_known: bool,
    /// The measurement is known this interval, without the unknown window's escalation.
    measured: bool,
    cause: YieldCause,
    external: u64,
    critical: bool,
    timing: LadderTiming,
    admission_excess: u64,
    usage_excess: u64,
    guaranteed_drain: bool,
    /// A Guaranteed victim's drain is allowed for this cause and only waits for the breach
    /// window, so an over-share one keeps counting toward the excess meanwhile (FR-024).
    guaranteed_waits: bool,
    spare_share: u64,
    /// Own usage on the resource: CPU in use, or memory as judged.
    own_usage: u64,
    /// CPU contention has fully ended: held steps rise without the mode's interval.
    contention_ended: bool,
    /// A memory floor is breached with a known fair share: in-share tasks not yet asked in the
    /// episode get the save-progress signal (FR-075).
    save_progress: bool,
    /// A floor breach where work in Performance or Aggressive keeps its memory (FR-023): it is
    /// no victim, gets the save-progress signal and no OOM mark.
    keeps_mode_memory: bool,
    /// Own work beyond the operator envelope, the only excess jobs in Performance and
    /// Aggressive pay (FR-030, FR-057).
    envelope_excess: u64,
    /// On memory, by job mode: how much less than `usage_excess` that mode's running jobs are
    /// asked. Empty on CPU (Principle II, FR-030).
    level_gaps: BTreeMap<ContentionMode, u64>,
    /// Where gentler jobs yield memory at their own modes' targets: each such mode's part of
    /// what its target allows beyond own memory, toward which its held steps rise.
    level_spare: BTreeMap<ContentionMode, u64>,
}

impl Frame {
    /// How much less than the running excess a job of `mode` is asked.
    fn gap(&self, mode: ContentionMode) -> u64 {
        self.level_gaps.get(&mode).copied().unwrap_or(0)
    }

    /// A job of `mode`'s part of the room toward which its held step rises.
    fn spare_for(&self, mode: ContentionMode) -> u64 {
        self.level_spare
            .get(&mode)
            .copied()
            .unwrap_or(self.spare_share)
    }

    /// Whether a job of `mode` acts on the measurement: memory steps of jobs in Performance and
    /// Aggressive hold while it is unknown and never escalate for it, whatever the node's mode
    /// (FR-008, FR-022, FR-030).
    fn known_for(&self, mode: ContentionMode) -> bool {
        if self.kind.is_memory() && mode >= ContentionMode::Performance {
            self.measured
        } else {
            self.measurement_known
        }
    }

    /// The resource's timing at a job's own mode's pace: each job yields and
    /// rises at its own mode's pace, and once CPU contention has fully ended
    /// it rises after the dwell alone (FR-034).
    fn timing_for(&self, config: &Config, mode: ContentionMode) -> LadderTiming {
        let paced = LadderTiming::new(
            &config.contention.thresholds(self.kind),
            mode,
            config.monitor.interval_ms,
        );
        LadderTiming {
            response_ms: paced.response_ms,
            scale_up_ms: if self.contention_ended {
                0
            } else {
                paced.scale_up_ms
            },
            ..self.timing.clone()
        }
    }
}

/// One device's GPU compute facts for the yield ladder.
struct ComputeFrame<'a> {
    key: ResourceKey,
    running: Vec<&'a Allocation>,
    /// Each running job's part of what own work holds on the device.
    share: u64,
    excess: u64,
    /// Where gentler jobs yield beside a node in Performance or Aggressive, by mode: how much
    /// less than `excess` that mode's share needs. Empty otherwise (Principle II).
    level_gaps: BTreeMap<ContentionMode, u64>,
    spare_share: u64,
    external: u64,
    measurement_known: bool,
    cause: YieldCause,
}

/// The hint deadline off the critical path (FR-037): the Guaranteed hint deadline for
/// Guaranteed memory, else the resource's (FR-024).
fn hint_deadline_ms(config: &Config, kind: ResourceKind, guaranteed: bool) -> u64 {
    if guaranteed && kind.is_memory() {
        config.contention.guaranteed_hint_deadline_s
    } else {
        config.contention.thresholds(kind).hint_deadline_s
    }
    .saturating_mul(1000)
}

/// An unknown or held resource first holds; after this bounded unknown window
/// the ladder may escalate with cause unknown_measurement (FR-008, R10).
fn unknown_window(config: &Config, kind: ResourceKind) -> u64 {
    u64::from(config.contention.thresholds(kind).unknown_window_intervals)
        .saturating_mul(config.monitor.interval_ms)
}

/// An allocation's facts for the ladder on a resource. The supervisor reports
/// the steps, the hint among them, that it cannot apply. Only a worker that
/// acknowledged its target file takes a hint (FR-062); recordings without facts
/// have no target channel. A RAM cap needs a backend that reports it can apply
/// one, and a Tracked run never takes one: it has no leaf (003 FR-052).
fn ladder_facts(input: &PolicyInput, key: &ResourceKey, id: &str) -> AllocationFacts {
    let mut facts = input.facts.get(id).cloned().unwrap_or_default();
    // CPU work has no rate cap at either level: it is held back by whole tasks (FR-089).
    if *key == ResourceKey::Cpu {
        facts
            .unavailable
            .entry(key.clone())
            .or_default()
            .insert(YieldStep::Cap);
    }
    if !facts.hint_ready {
        facts
            .unavailable
            .entry(key.clone())
            .or_default()
            .insert(YieldStep::Hint);
    }
    if *key == ResourceKey::Ram && (!facts.ram_cap || facts.tracked) {
        facts
            .unavailable
            .entry(key.clone())
            .or_default()
            .insert(YieldStep::Cap);
    }
    facts
}

/// What running memory work holds as yielding judges it: its usage. On GPU
/// memory, work that cannot take a hint keeps its charge, since its growth is
/// unbounded.
fn judged(
    input: &PolicyInput,
    charges: &BTreeMap<String, Resources>,
    key: &ResourceKey,
    allocation: &Allocation,
) -> u64 {
    match (key, &allocation.observed) {
        (ResourceKey::Ram, Some(observed)) => observed.ram_mib,
        (ResourceKey::GpuMemory(uuid), Some(observed))
            if input
                .facts
                .get(&allocation.id)
                .is_some_and(|f| f.hint_ready) =>
        {
            observed.gpu_memory_mib.get(uuid).copied().unwrap_or(0)
        }
        _ => amount_of(key, &charges[&allocation.id]),
    }
}

/// What an allocation holds of a memory resource, as `judged` reads it, except that a device
/// entry missing from a hint-ready allocation's reading counts by its charge: a missing
/// reading is not "holds none" (FR-024).
fn holds(
    input: &PolicyInput,
    charges: &BTreeMap<String, Resources>,
    key: &ResourceKey,
    allocation: &Allocation,
) -> u64 {
    match (key, &allocation.observed) {
        (ResourceKey::GpuMemory(uuid), Some(observed))
            if !observed.gpu_memory_mib.contains_key(uuid) =>
        {
            amount_of(key, &charges[&allocation.id])
        }
        _ => judged(input, charges, key, allocation),
    }
}

/// A Guaranteed allocation keeps its CPU request: only usage above it can be
/// capped (FR-024).
fn kept_cpu(kind: ResourceKind, allocation: &Allocation) -> u64 {
    if kind == ResourceKind::Cpu && is_guaranteed(allocation) {
        allocation.requested.cpu_millicores
    } else {
        0
    }
}

/// Record the largest amount own work holds above its target on a resource.
fn note_excess(over_target: &mut BTreeMap<ResourceKey, u64>, key: &ResourceKey, excess: u64) {
    let largest = over_target.entry(key.clone()).or_default();
    *largest = (*largest).max(excess);
}

/// What an allocation is credited with on a device: nothing while its pause is applied, else its
/// assumed part (FR-021, FR-089).
fn applied_duty(
    prev: &PolicyEngine,
    input: &PolicyInput,
    key: &ResourceKey,
    assumed: u64,
    allocation: &Allocation,
) -> u64 {
    let state = prev.ladder.get(&(allocation.id.clone(), key.clone()));
    let facts = input.facts.get(&allocation.id);
    let applied = facts.and_then(|facts| facts.applied.get(key));
    match (state, applied) {
        (Some(state), Some(step)) if *step == state.step && state.step == YieldStep::Pause => 0,
        _ => assumed,
    }
}

/// Steps unavailable on GPU compute: no backend lowers a GPU compute share, and
/// a worker's resource targets carry no GPU compute amount; nor a pause where
/// `no_pause` says so.
fn compute_unavailable(
    input: &PolicyInput,
    key: &ResourceKey,
    id: &str,
    no_pause: bool,
) -> BTreeSet<YieldStep> {
    let mut steps = input
        .facts
        .get(id)
        .and_then(|f| f.unavailable.get(key))
        .cloned()
        .unwrap_or_default();
    // No rate cap: GPU compute is held back by whole tasks (FR-089).
    steps.extend([YieldStep::LowerShare, YieldStep::Cap, YieldStep::Hint]);
    if no_pause {
        steps.insert(YieldStep::Pause);
    }
    steps
}

/// Whether a held step is a CPU drain the pending pass planned for opportunistic work that now
/// runs: it no longer applies, and the allocation is planned as running work (FR-012).
fn replanned_pending_drain(
    state: Option<&StepState>,
    kind: ResourceKind,
    still_pending: bool,
    guaranteed: bool,
) -> bool {
    !still_pending
        && !guaranteed
        && kind == ResourceKind::Cpu
        && state.is_some_and(|state| state.pending && state.step >= YieldStep::Drain)
}

/// The tasks to pause for `need`, from `candidates` in victim order: each that fits what is left,
/// so own work stays at or above its target; then, if a part is left, the smallest other task
/// whose pause leaves own work less below its target than running leaves it above. Neither own
/// work nor the others then lose more than half a task, and with equal tasks the choice does not
/// change while `need` moves by less than half of one (FR-089).
fn nearest(candidates: &[(String, u64)], need: u64, taken: &BTreeSet<String>) -> BTreeSet<String> {
    let mut left = need;
    let mut chosen = BTreeSet::new();
    for (id, amount) in candidates {
        if left > 0 && *amount > 0 && *amount <= left && !taken.contains(id) {
            chosen.insert(id.clone());
            left -= amount;
        }
    }
    if left > 0
        && let Some((id, _)) = candidates
            .iter()
            .filter(|(id, amount)| {
                *amount > 0
                    && *amount < left.saturating_mul(2)
                    && !taken.contains(id)
                    && !chosen.contains(id)
            })
            .min_by_key(|(_, amount)| *amount)
    {
        chosen.insert(id.clone());
    }
    chosen
}

/// A run's core lever, where the agent reports one with cores (003 FR-043).
fn core_lever<'a>(input: &'a PolicyInput, id: &str) -> Option<&'a crate::model::CoreLever> {
    input
        .facts
        .get(id)?
        .cpu_cores
        .as_ref()
        .filter(|lever| !lever.cores.is_empty())
}

/// How much a lever core is wanted elsewhere, least first (003 FR-056, FR-057).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CoreRank {
    /// No other user is measured on it and no waiting user may use it.
    Free,
    /// Other users use it, or its use is unknown.
    Contended,
    /// A waiting user that may use fewer CPUs than the scope's may use it.
    Waited,
}

/// The `count` cores, by position, a run keeps (003 FR-057): the least wanted first, among
/// equals those `held` already, then the lever's order. A core is passed over when taking it
/// would leave fewer logical CPUs than the lever's first `count` cores have, so own work never
/// falls below the fair share those cores were counted for.
fn place_cores(
    cores: &[Vec<u32>],
    ranks: &[CoreRank],
    held: Option<&BTreeSet<usize>>,
    count: usize,
) -> BTreeSet<usize> {
    let mut order: Vec<usize> = (0..cores.len()).collect();
    order.sort_by_key(|i| (ranks[*i], held.is_none_or(|held| !held.contains(i)), *i));
    let need: usize = cores.iter().take(count).map(Vec::len).sum();
    let uniform = cores.windows(2).all(|pair| pair[0].len() == pair[1].len());
    let mut chosen = BTreeSet::new();
    let mut have = 0usize;
    for (at, i) in order.iter().enumerate() {
        if chosen.len() == count {
            break;
        }
        // The largest cores after this one must still make up what the others need.
        let fits = uniform || {
            let mut rest: Vec<usize> = order[at + 1..].iter().map(|j| cores[*j].len()).collect();
            rest.sort_unstable_by(|a, b| b.cmp(a));
            let slots = count - chosen.len() - 1;
            have + cores[*i].len() + rest.iter().take(slots).sum::<usize>() >= need
        };
        if fits {
            chosen.insert(*i);
            have += cores[*i].len();
        }
    }
    chosen
}

/// A Neutral run's core count where other users share its CPU cgroup (003 FR-051, research R8):
/// CPU is split per thread there, so `held` cores may give the run more or less than `part`. At
/// its measured rate per held CPU it needs `cores_for(part × held CPUs × 1000 / used)` cores.
/// While it uses more than `part` beyond `tolerance`, the larger of the principal floor and its
/// measurement band, the count falls to that; while it uses less, it rises to that unless a user
/// waits for CPUs own work would take (`pinned_wait`); otherwise it holds. Never below `fair`,
/// the cores `part` needs at full rate, so own work never yields below its fair share, and never
/// above the lever; no thread count or priority is ever raised.
fn shared_cgroup_cores(
    lever: &crate::model::CoreLever,
    held: &BTreeSet<usize>,
    part: u64,
    fair: usize,
    used: u64,
    tolerance: u64,
    pinned_wait: bool,
) -> usize {
    let total = lever.cores.len();
    let before = held.len();
    let cpus: u64 = held.iter().map(|i| lever.cores[*i].len() as u64).sum();
    let at_rate = if used == 0 {
        total
    } else {
        cores_for(
            part.saturating_mul(cpus.saturating_mul(1000))
                .div_ceil(used),
            lever,
        )
    };
    let count = if used > part.saturating_add(tolerance) {
        before.min(at_rate)
    } else if used.saturating_add(tolerance) < part && !pinned_wait {
        before.max(at_rate)
    } else {
        before
    };
    count.clamp(fair, total)
}

/// The fewest of a lever's cores, in its order, whose logical CPUs reach `part` millicores.
fn cores_for(part: u64, lever: &crate::model::CoreLever) -> usize {
    let mut reach = 0u64;
    for (count, core) in lever.cores.iter().enumerate() {
        if reach >= part {
            return count;
        }
        reach = reach.saturating_add((core.len() as u64).saturating_mul(1000));
    }
    lever.cores.len()
}

fn cpu_usage_of(allocation: &Allocation) -> u64 {
    allocation.observed.as_ref().map_or(0, |o| o.cpu_millicores)
}

/// An over-share task's part of the excess in one memory pass (FR-016, FR-023): the excess left
/// at its turn, what it was asked, what it counts as built, and whether its drain is decided.
#[derive(Debug, Clone, Copy)]
struct OverSharePart {
    at_turn: u64,
    asked: u64,
    counted: u64,
    settled: bool,
    /// What it was asked and did not count, which passes on once its wait is over (FR-024's
    /// class rule) and is never asked of it again.
    passed: u64,
}

#[cfg(test)]
mod tests {
    use super::nearest;
    use std::collections::BTreeSet;

    fn pick(amounts: &[u64], need: u64) -> Vec<String> {
        let candidates: Vec<(String, u64)> = amounts
            .iter()
            .enumerate()
            .map(|(i, amount)| (format!("t{i}"), *amount))
            .collect();
        nearest(&candidates, need, &BTreeSet::new())
            .into_iter()
            .collect()
    }

    /// The paused total lands nearest the excess, each side within half the smallest task, and
    /// equal tasks keep their choice while the excess moves by less than half of one (FR-089).
    #[test]
    fn whole_tasks_are_chosen_nearest_the_excess() {
        // 230 m over with two 1000 m tasks: pausing one leaves 770 m under, so none is paused.
        assert!(pick(&[1000, 1000], 230).is_empty());
        // 600 m over: pausing one leaves 400 m under, nearer than 600 m over.
        assert_eq!(pick(&[1000, 1000], 600), ["t0"]);
        // Fits in victim order first, then the smallest that overshoots less than it leaves.
        assert_eq!(pick(&[1000, 300, 250], 1225), ["t0", "t2"]);
        // Equal tasks: 200 m over pauses one 250 m task; 100 m over pauses none.
        assert_eq!(pick(&[250; 4], 200), ["t0"]);
        assert!(pick(&[250; 4], 100).is_empty());
        assert_eq!(pick(&[250; 4], 230), pick(&[250; 4], 200));
        assert!(pick(&[250; 4], 0).is_empty());
    }
}
