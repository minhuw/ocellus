use super::*;

#[derive(Debug)]
struct MbmTiming {
    poll_interval: Duration,
    unsafe_gap: Duration,
}

// Assume at most 100 GiB/s per domain. Keep the SNC divisor exact until
// rounding down the half-revolution target and up to the first unsafe ns.
fn mbm_timing(capabilities: RdtCapabilities, domain: &RdtDomain) -> MbmTiming {
    const BYTES_PER_SECOND: u128 = 100 << 30;
    const MAX_SPAN_NS: u128 = 2_000_000_000;
    let counts = u128::from(capabilities.mbm_counter_mask) + 1;
    // CPUID supplies a 32-bit conversion factor, so the product fits u128.
    let numerator = counts * u128::from(capabilities.conversion_factor_bytes) * 1_000_000_000;
    let denominator = BYTES_PER_SECOND * u128::from(domain.snc_nodes_per_l3_cache.max(1));
    let span = numerator.min(MAX_SPAN_NS * denominator);
    MbmTiming {
        poll_interval: Duration::from_nanos((span / denominator / 2) as u64),
        unsafe_gap: Duration::from_nanos(span.div_ceil(denominator) as u64),
    }
}

const RECOVERY: &str = "check for a running RDT monitor or kernel owner before retrying; have the owner release assignments and recover only confirmed abandoned state";

pub(super) trait RegisterIo {
    fn ensure_unmounted(&self) -> Result<(), String>;
    fn read(&self, cpu: u32, address: u64) -> Result<u64, String>;
    fn write(&self, cpu: u32, address: u64, value: u64) -> Result<(), String>;
}

#[derive(Debug)]
pub(super) struct CpuMsrs(BTreeMap<u32, Result<Msr, String>>);

impl CpuMsrs {
    fn get(&self, cpu: u32) -> Result<&Msr, String> {
        self.0
            .get(&cpu)
            .ok_or_else(|| format!("CPU {cpu} is missing from its RDT domain"))?
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl RegisterIo for CpuMsrs {
    fn ensure_unmounted(&self) -> Result<(), String> {
        ensure_resctrl_unmounted()
    }

    fn read(&self, cpu: u32, address: u64) -> Result<u64, String> {
        self.get(cpu)?.read(address)
    }

    fn write(&self, cpu: u32, address: u64, value: u64) -> Result<(), String> {
        self.get(cpu)?.write(address, value)
    }
}

#[derive(Debug)]
struct Change {
    cpu: u32,
    address: u64,
    original: u64,
    written: u64,
    resource: String,
}

fn restore_if_unchanged(
    io: &impl RegisterIo,
    cpu: u32,
    address: u64,
    original: u64,
    written: u64,
) -> Result<(), String> {
    let current = io.read(cpu, address)?;
    if current == original {
        return Ok(());
    }
    if current != written {
        return Err(format!(
            "register changed from {written:#x} to {current:#x}; leaving it untouched"
        ));
    }
    io.write(cpu, address, original)
}

#[derive(Debug)]
pub(super) struct MsrRdtCollector<R: RegisterIo = CpuMsrs> {
    capabilities: RdtCapabilities,
    domains: Vec<RdtDomain>,
    io: R,
    changes: Vec<Change>,
    window: Option<MbmWindow>,
}

impl MsrRdtCollector {
    pub(super) fn new(capabilities: RdtCapabilities) -> Result<Self, String> {
        ensure_resctrl_unmounted()?;
        let domains = rdt_domains(capabilities.max_l3_rmid)?;
        // Reuse handles across internal polls. Opening every CPU also checks
        // access before changing any package or CPU state.
        let mut msrs = BTreeMap::new();
        for domain in &domains {
            for &cpu in &domain.cpus {
                // Report open errors alongside RMID conflicts on other CPUs.
                msrs.insert(cpu, Msr::open(cpu));
            }
        }
        Self::initialize(capabilities, domains, CpuMsrs(msrs))
    }
}

impl<R: RegisterIo> MsrRdtCollector<R> {
    pub(super) fn initialize(
        capabilities: RdtCapabilities,
        domains: Vec<RdtDomain>,
        io: R,
    ) -> Result<Self, String> {
        let mut collector = Self {
            capabilities,
            domains,
            io,
            changes: Vec::new(),
            window: None,
        };
        if let Err(mut error) = collector.assign() {
            if let Err(cleanup) = collector.restore() {
                error.push_str(&format!("; {cleanup}"));
            }
            return Err(error);
        }
        Ok(collector)
    }

    // Scan the entire topology before touching even the package SNC mode.
    // A nonzero RMID matching our planned assignment is still a conflict.
    fn check_assignments(&self, assigned: bool) -> Result<(), String> {
        let mut conflicts = Vec::new();
        for domain in &self.domains {
            let expected = if assigned { u64::from(domain.rmid) } else { 0 };
            for &cpu in &domain.cpus {
                match self.io.read(cpu, IA32_PQR_ASSOC) {
                    Ok(value) => {
                        let rmid = pqr_assoc_rmid(value, self.capabilities.association_mask);
                        if rmid != expected {
                            conflicts.push(format!(
                                "package {} CPU {cpu} has RMID {rmid} (expected {expected})",
                                domain.scope.package_id
                            ));
                        }
                    }
                    Err(error) => conflicts.push(format!("CPU {cpu} RMID read failed: {error}")),
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(format!(
                "refusing to overwrite RDT assignments: {}; {RECOVERY}",
                conflicts.join(", ")
            ));
        }
        Ok(())
    }

    fn assign(&mut self) -> Result<(), String> {
        self.io.ensure_unmounted()?;
        self.check_assignments(false)?;
        let mut packages = BTreeMap::new();
        for domain in &self.domains {
            if domain.snc_nodes_per_l3_cache > 1 {
                let cpu = domain.scope.cpu;
                packages
                    .entry(domain.scope.package_id)
                    .and_modify(|first: &mut u32| *first = (*first).min(cpu))
                    .or_insert(cpu);
            }
        }
        self.io.ensure_unmounted()?;
        for (package, cpu) in packages {
            let resource = format!("SNC RMID mode for package {package} CPU {cpu}");
            let original = self
                .io
                .read(cpu, MSR_RMID_SNC_CONFIG)
                .map_err(|error| format!("failed to read {resource}: {error}"))?;
            let written = rmid_snc_sharing_mode_value(original);
            if written != original {
                self.io
                    .write(cpu, MSR_RMID_SNC_CONFIG, written)
                    .map_err(|error| format!("failed to set {resource}: {error}"))?;
                self.changes.push(Change {
                    cpu,
                    address: MSR_RMID_SNC_CONFIG,
                    original,
                    written,
                    resource,
                });
            }
        }
        for domain in &self.domains {
            for &cpu in &domain.cpus {
                let resource = format!("CPU {cpu} RMID {}", domain.rmid);
                let original = self
                    .io
                    .read(cpu, IA32_PQR_ASSOC)
                    .map_err(|error| format!("failed to check {resource}: {error}"))?;
                let current = pqr_assoc_rmid(original, self.capabilities.association_mask);
                if current != 0 {
                    return Err(format!(
                        "cannot assign {resource}: found RMID {current}; {RECOVERY}"
                    ));
                }
                let written = original | u64::from(domain.rmid);
                self.io
                    .write(cpu, IA32_PQR_ASSOC, written)
                    .map_err(|error| format!("failed to assign {resource}: {error}"))?;
                self.changes.push(Change {
                    cpu,
                    address: IA32_PQR_ASSOC,
                    original,
                    written,
                    resource,
                });
            }
        }
        Ok(())
    }

    fn restore(&mut self) -> Result<(), String> {
        if self.changes.is_empty() {
            return Ok(());
        }
        let guard = self.io.ensure_unmounted();
        self.restore_with_guard(guard)
    }

    fn restore_with_guard(&mut self, guard: Result<(), String>) -> Result<(), String> {
        let mut errors = Vec::new();
        for change in self.changes.drain(..).rev() {
            if guard.is_err() {
                errors.push(change.resource);
            } else if let Err(error) = restore_if_unchanged(
                &self.io,
                change.cpu,
                change.address,
                change.original,
                change.written,
            ) {
                errors.push(format!("{}: {error}", change.resource));
            }
        }
        if let Err(error) = guard {
            return Err(format!(
                "{error}; skipped RDT cleanup for {}; {RECOVERY}",
                errors.join(", ")
            ));
        }
        if !errors.is_empty() {
            return Err(format!(
                "RDT cleanup failed for {}; {RECOVERY}",
                errors.join("; ")
            ));
        }
        Ok(())
    }

    fn read_scope(&self, domain: &RdtDomain, output: bool) -> Result<RdtScopeReading, String> {
        let cpu = domain.scope.cpu;
        let rmid = domain.physical_rmid;
        let original = self.io.read(cpu, IA32_QM_EVTSEL)?;
        let mut written = original;
        let mut capabilities = self.capabilities;
        capabilities.occupancy &= output;
        let reading = read_domain(domain, capabilities, |event| {
            let selector = event_select_value(rmid, event);
            self.io.write(cpu, IA32_QM_EVTSEL, selector)?;
            written = selector;
            parse_monitoring_counter(self.io.read(cpu, IA32_QM_CTR)?, event, rmid)
        });
        if written != original
            && let Err(error) =
                restore_if_unchanged(&self.io, cpu, IA32_QM_EVTSEL, original, written)
        {
            let cause = reading.err().map(|e| format!("{e}; ")).unwrap_or_default();
            return Err(format!(
                "{cause}failed to restore CPU {cpu} RMID {rmid} event selector: {error}; {RECOVERY}"
            ));
        }
        reading
    }

    pub(super) fn window_start(&self) -> Option<SystemTime> {
        self.window.as_ref().map(|window| window.wall_start)
    }

    pub(super) fn next_poll_before(&self, boundary: Instant) -> Option<Instant> {
        let window = self.window.as_ref()?;
        // Tokio timers have millisecond granularity. Floor only the wakeup,
        // never the gap guard, even for a sub-millisecond counter span.
        let interval = window.timing.as_ref()?.poll_interval;
        let next = window.previous.at + interval.max(Duration::from_millis(1));
        (next < boundary).then_some(next)
    }

    pub(super) fn poll(&mut self, output: bool) -> Result<Option<RdtMetrics>, String> {
        self.poll_with_clock(output, Instant::now, SystemTime::now)
    }

    pub(super) fn poll_with_clock(
        &mut self,
        output: bool,
        mut now: impl FnMut() -> Instant,
        wall_clock: impl FnOnce() -> SystemTime,
    ) -> Result<Option<RdtMetrics>, String> {
        if let Err(error) = self.io.ensure_unmounted() {
            // Permanently relinquish ownership even if the mount disappears
            // again before drop.
            self.restore_with_guard(Err(error))?;
        }
        self.check_assignments(true)?;
        let sweep_start = now();
        let scopes = self
            .domains
            .iter()
            .map(|domain| self.read_scope(domain, output))
            .collect::<Result<_, _>>()?;
        let current = RdtReading {
            at: now(),
            wall_time: wall_clock(),
            scopes,
            unavailable_scopes: Vec::new(),
        };
        let Some(window) = &mut self.window else {
            self.window = Some(MbmWindow::new(
                sweep_start,
                current,
                self.capabilities,
                &self.domains,
            ));
            return Ok(None);
        };
        window.observe(
            sweep_start,
            current,
            output,
            self.capabilities,
            &self.domains,
        )
    }
}

impl<R: RegisterIo> Drop for MsrRdtCollector<R> {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            eprintln!("ocellus: {error}");
        }
    }
}

#[derive(Debug)]
struct MbmWindow {
    start: Instant,
    wall_start: SystemTime,
    previous_start: Instant,
    previous: RdtReading,
    // Missing either endpoint invalidates only that field for the window.
    // Never bridge a missing read, or divide a partial sum by a full window.
    deltas: Vec<(Option<u128>, Option<u128>)>,
    timing: Option<MbmTiming>,
    max_gap: Duration,
}

impl MbmWindow {
    fn new(
        sweep_start: Instant,
        reading: RdtReading,
        capabilities: RdtCapabilities,
        domains: &[RdtDomain],
    ) -> Self {
        // The largest SNC divisor gives the shortest span in the shared sweep.
        let timing = if capabilities.total_bandwidth || capabilities.local_bandwidth {
            domains
                .iter()
                .max_by_key(|domain| domain.snc_nodes_per_l3_cache)
                .map(|domain| mbm_timing(capabilities, domain))
        } else {
            None
        };
        Self {
            start: reading.at,
            wall_start: reading.wall_time,
            previous_start: sweep_start,
            deltas: vec![(Some(0), Some(0)); reading.scopes.len()],
            previous: reading,
            timing,
            max_gap: Duration::ZERO,
        }
    }

    fn observe(
        &mut self,
        sweep_start: Instant,
        current: RdtReading,
        output: bool,
        capabilities: RdtCapabilities,
        domains: &[RdtDomain],
    ) -> Result<Option<RdtMetrics>, String> {
        if current.at <= self.previous.at {
            return Err("RDT sample timestamp did not advance".into());
        }
        // From the start of the last sweep to the end of this one bounds
        // the gap for every domain, including a stall partway through a read.
        if let Some(timing) = &self.timing {
            let gap = current.at.duration_since(self.previous_start);
            let limit = timing.unsafe_gap;
            if self.max_gap < limit && gap >= limit {
                eprintln!(
                    "ocellus: unsafe direct MSR MBM poll gap {gap:?} reached the shortest domain bound {limit:?}; whole wraps may be lost, omitting affected domains' bandwidth for this window"
                );
            }
            self.max_gap = self.max_gap.max(gap);
        }
        let add = |sum: Option<u128>, before, after| {
            Some(sum? + u128::from(counter_delta(before, after, capabilities.mbm_counter_mask)?))
        };
        // Direct domains are fixed at setup and always read in the same order.
        for ((total, local), (before, after)) in self
            .deltas
            .iter_mut()
            .zip(self.previous.scopes.iter().zip(&current.scopes))
        {
            *total = add(
                *total,
                before.counters.total_memory_bandwidth,
                after.counters.total_memory_bandwidth,
            );
            *local = add(
                *local,
                before.counters.local_memory_bandwidth,
                after.counters.local_memory_bandwidth,
            );
        }
        if !output {
            self.previous_start = sweep_start;
            self.previous = current;
            return Ok(None);
        }
        let elapsed = current.at.duration_since(self.start).as_secs_f64();
        let scopes = current
            .scopes
            .iter()
            .zip(&self.deltas)
            .zip(domains)
            .map(|((scope, &(total, local)), domain)| {
                if self.timing.is_some()
                    && self.max_gap >= mbm_timing(capabilities, domain).unsafe_gap
                {
                    return RdtScopeMetrics::from_rates(scope, None, None);
                }
                let rate = |delta: Option<u128>| {
                    delta.map(|n| n as f64 * scope.conversion_factor_bytes / elapsed)
                };
                RdtScopeMetrics::from_rates(scope, rate(total), rate(local))
            })
            .collect();
        *self = Self::new(sweep_start, current, capabilities, domains);
        Ok(Some(RdtMetrics {
            scopes,
            unavailable_scopes: Vec::new(),
        }))
    }
}
