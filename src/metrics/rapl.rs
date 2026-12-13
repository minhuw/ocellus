use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant, SystemTime};

use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use tokio::sync::mpsc;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal;
use crate::metal::msr::Msr;
use crate::metal::topology::{CpuTopology, TopologyLevelKind};
use crate::metrics::common::topology_label;
use crate::metrics::sample::until_next_boundary;
use crate::metrics::{InfoMetadata, MetricEvent, MetricUpdate, SampleWindow};

const ENERGY_STATUS_WIDTH: u32 = 32;
// Budget 2^15 W per domain, rounding up the full 15-bit RAPL power-limit
// field at its coarsest (1 W) unit. This assumes a conservative upper bound
// on average power between reads, independent of configured limits.
const POLLING_POWER_WATTS: f64 = 32_768.0;
pub(super) const MSR_DRAM_ENERGY_STATUS: u64 = 0x619;
pub(super) const MSR_PKG_ENERGY_STATUS: u64 = 0x611;
pub(super) const MSR_RAPL_POWER_UNIT: u64 = 0x606;
// 2^-16 J, as Linux arch/x86/events/rapl.c RAPL_UNIT_QUIRK_INTEL_HSW sets
// for the DRAM domain of the models in has_fixed_dram_energy_unit.
const SERVER_DRAM_ENERGY_UNIT_JOULES: f64 = 1.0 / 65536.0;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RaplDomainKind {
    Package,
    Dram,
}

impl RaplDomainKind {
    fn label(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Dram => "dram",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RaplDomainKey {
    domain: RaplDomainKind,
    scope: RaplScope,
}

#[derive(Clone, Copy, Debug)]
struct RaplDomain {
    key: RaplDomainKey,
    cpu: u32,
    energy_unit_joules: f64,
    status_msr: u64,
}

#[derive(Debug)]
struct RaplReading {
    read_start: Instant,
    at: Instant,
    wall_time: SystemTime,
    energy_raw: Vec<u64>,
}

#[derive(Debug)]
struct RaplInterval {
    start: Instant,
    previous: RaplReading,
    consumed_raw: Vec<u64>,
    window: SampleWindow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct RaplScope {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_group_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_id: Option<u32>,
    pub package_id: u32,
}

impl RaplScope {
    fn from_topology(topology: &CpuTopology) -> Result<Self, String> {
        Ok(Self {
            die_group_id: topology.level_id(TopologyLevelKind::DieGroup),
            die_id: topology.level_id(TopologyLevelKind::Die),
            package_id: topology
                .level_id(TopologyLevelKind::Package)
                .ok_or_else(|| "CPU topology is missing package level".to_string())?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct RaplLeader {
    cpu: u32,
    scope: RaplScope,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct RaplDomainMetrics {
    pub domain: RaplDomainKind,
    pub energy_joules_total: f64,
    pub power_watts: f64,
    #[serde(flatten)]
    pub scope: RaplScope,
}

impl RaplDomainMetrics {
    fn from_delta(
        domain: RaplDomain,
        consumed_raw: u64,
        elapsed: f64,
        totals: &mut BTreeMap<RaplDomainKey, f64>,
    ) -> Self {
        let consumed_joules = consumed_raw as f64 * domain.energy_unit_joules;
        let key = domain.key;
        let energy_joules_total = update_total_energy(totals, key, consumed_joules);

        Self {
            domain: key.domain,
            energy_joules_total,
            power_watts: consumed_joules / elapsed,
            scope: key.scope,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct RaplMetrics {
    pub domains: Vec<RaplDomainMetrics>,
}

impl RaplInterval {
    fn new(first: RaplReading) -> Self {
        Self {
            start: first.at,
            consumed_raw: vec![0; first.energy_raw.len()],
            window: SampleWindow {
                start: first.wall_time,
                end: first.wall_time,
            },
            previous: first,
        }
    }

    fn accumulate(&mut self, current: RaplReading, wrap_time: Duration) -> Result<(), String> {
        let elapsed = current
            .at
            .checked_duration_since(self.previous.at)
            .ok_or_else(|| "RAPL sample timestamp moved backwards".to_string())?;
        if elapsed.is_zero() {
            return Err("RAPL sample elapsed time is zero".to_string());
        }

        // Bound every domain's gap even if a sweep stalled between MSR reads.
        let gap = current.at.duration_since(self.previous.read_start);
        if gap >= wrap_time {
            return Err(format!(
                "unsafe RAPL read gap {gap:?} reached the {wrap_time:?} wrap bound; energy may be lost"
            ));
        }
        for ((sum, &previous), &raw) in self
            .consumed_raw
            .iter_mut()
            .zip(&self.previous.energy_raw)
            .zip(&current.energy_raw)
        {
            *sum = sum
                .checked_add(wrapping_delta(previous, raw))
                .ok_or_else(|| "RAPL interval energy overflow".to_string())?;
        }
        self.previous = current;
        Ok(())
    }

    fn finish(
        &mut self,
        specs: &[RaplDomain],
        totals: &mut BTreeMap<RaplDomainKey, f64>,
    ) -> RaplMetrics {
        let elapsed = self.previous.at.duration_since(self.start).as_secs_f64();
        self.start = self.previous.at;
        self.window = SampleWindow {
            start: self.window.end,
            end: self.previous.wall_time,
        };
        let domains = specs
            .iter()
            .zip(&mut self.consumed_raw)
            .map(|(&domain, raw)| {
                RaplDomainMetrics::from_delta(domain, std::mem::take(raw), elapsed, totals)
            })
            .collect();
        RaplMetrics { domains }
    }
}

#[derive(Debug)]
pub struct RaplCollector {
    domains: Vec<RaplDomain>,
    interval: Option<RaplInterval>,
    totals: BTreeMap<RaplDomainKey, f64>,
    wrap_time: Duration,
}

impl RaplCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        Ok(Self::from_domains(discover_domains(
            architecture.intel_server_model(),
        )?))
    }

    fn from_domains(domains: Vec<RaplDomain>) -> Self {
        let wrap_time = domains
            .iter()
            .map(|domain| {
                let joules = (1_u64 << ENERGY_STATUS_WIDTH) as f64 * domain.energy_unit_joules;
                Duration::from_secs_f64(joules / POLLING_POWER_WATTS)
            })
            .min()
            .expect("RAPL discovery requires a readable domain");
        Self {
            totals: BTreeMap::new(),
            domains,
            interval: None,
            wrap_time,
        }
    }

    fn next_read(&self, boundary: Instant) -> Instant {
        // Leave half a revolution for scheduling delays and MSR read time.
        match &self.interval {
            Some(interval) => boundary.min(interval.previous.read_start + self.wrap_time / 2),
            None => boundary,
        }
    }

    fn read(&self) -> Result<RaplReading, String> {
        let read_start = Instant::now();
        let mut energy_raw = Vec::with_capacity(self.domains.len());
        for domain in &self.domains {
            let msr = Msr::open_readonly(domain.cpu)?;
            energy_raw.push(msr.read(domain.status_msr)? & u64::from(u32::MAX));
        }

        Ok(RaplReading {
            read_start,
            at: Instant::now(),
            wall_time: SystemTime::now(),
            energy_raw,
        })
    }

    pub fn sample(&mut self) -> Result<Option<RaplMetrics>, String> {
        self.observe(self.read()?, true)
    }

    fn observe(
        &mut self,
        current: RaplReading,
        publish: bool,
    ) -> Result<Option<RaplMetrics>, String> {
        if current.energy_raw.len() != self.domains.len() {
            return Err("RAPL reading length does not match discovered domain count".to_string());
        }
        let Some(interval) = &mut self.interval else {
            self.interval = Some(RaplInterval::new(current));
            return Ok(None);
        };
        interval.accumulate(current, self.wrap_time)?;
        Ok(publish.then(|| interval.finish(&self.domains, &mut self.totals)))
    }

    fn event(&self, metrics: RaplMetrics) -> MetricEvent {
        let interval = self.interval.as_ref().expect("RAPL sample has a baseline");
        MetricEvent::Update(
            Box::new(MetricUpdate::Rapl(Box::new(metrics))),
            interval.window,
        )
    }
}

#[derive(Debug)]
pub struct RaplTask {
    collector: RaplCollector,
    events: mpsc::Sender<MetricEvent>,
    interval: Duration,
}

impl RaplTask {
    pub fn new(
        collector: RaplCollector,
        interval: Duration,
        events: mpsc::Sender<MetricEvent>,
    ) -> Self {
        Self {
            collector,
            events,
            interval,
        }
    }

    async fn sample_until(&mut self, boundary: Instant) -> Result<Option<RaplMetrics>, String> {
        loop {
            tokio::time::sleep_until(self.collector.next_read(boundary).into()).await;
            if Instant::now() >= boundary {
                return self.collector.sample();
            }
            self.collector.observe(self.collector.read()?, false)?;
        }
    }

    pub async fn run(mut self) {
        loop {
            let boundary = Instant::now() + until_next_boundary(SystemTime::now(), self.interval);
            match self.sample_until(boundary).await {
                Ok(Some(rapl)) => {
                    if self.events.send(self.collector.event(rapl)).await.is_err() {
                        return;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = self.events.send(MetricEvent::Failure(error)).await;
                    return;
                }
            }
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct RaplDomainLabels {
    die: String,
    die_group: String,
    domain: &'static str,
    package: String,
}

#[derive(Debug)]
pub struct RaplPrometheusMetrics {
    energy_joules: Family<RaplDomainLabels, Counter<f64, AtomicU64>>,
    power_watts: Family<RaplDomainLabels, Gauge<f64, AtomicU64>>,
}

impl RaplPrometheusMetrics {
    pub fn register(registry: &mut Registry, metadata: &InfoMetadata) -> Option<Self> {
        match IntelServerCpuModel::from_family_model(
            metadata.processor.family,
            metadata.processor.model,
        ) {
            Some(
                IntelServerCpuModel::SandyBridgeEp
                | IntelServerCpuModel::IvyTown
                | IntelServerCpuModel::HaswellXeon
                | IntelServerCpuModel::BroadwellXeon
                | IntelServerCpuModel::BroadwellDe
                | IntelServerCpuModel::KnightsLanding
                | IntelServerCpuModel::SkylakeXeon
                | IntelServerCpuModel::IceLakeXeon
                | IntelServerCpuModel::SapphireRapids
                | IntelServerCpuModel::EmeraldRapids,
            ) => Some(Self::register_supported(registry)),
            None => None,
        }
    }

    fn register_supported(registry: &mut Registry) -> Self {
        let energy_joules = Family::<RaplDomainLabels, Counter<f64, AtomicU64>>::default();
        let power_watts = Family::<RaplDomainLabels, Gauge<f64, AtomicU64>>::default();

        registry.register(
            "ocellus_rapl_energy_joules",
            "Total RAPL domain energy consumed since exporter start in joules",
            energy_joules.clone(),
        );
        registry.register(
            "ocellus_rapl_power_watts",
            "Interval-derived RAPL domain power in watts",
            power_watts.clone(),
        );

        Self {
            energy_joules,
            power_watts,
        }
    }

    pub fn update(&self, metrics: RaplMetrics) {
        for domain in metrics.domains {
            let labels = RaplDomainLabels {
                die: topology_label(domain.scope.die_id),
                die_group: topology_label(domain.scope.die_group_id),
                domain: domain.domain.label(),
                package: domain.scope.package_id.to_string(),
            };
            let counter = self.energy_joules.get_or_create(&labels);
            let delta = domain.energy_joules_total - counter.get();
            if delta > 0.0 {
                counter.inc_by(delta);
            }
            self.power_watts
                .get_or_create(&labels)
                .set(domain.power_watts);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RaplDomainSpec {
    kind: RaplDomainKind,
    status_msr: u64,
}

fn domain_specs() -> [RaplDomainSpec; 2] {
    [
        RaplDomainSpec {
            kind: RaplDomainKind::Package,
            status_msr: MSR_PKG_ENERGY_STATUS,
        },
        RaplDomainSpec {
            kind: RaplDomainKind::Dram,
            status_msr: MSR_DRAM_ENERGY_STATUS,
        },
    ]
}

fn available_domains(
    model: IntelServerCpuModel,
    leader: RaplLeader,
    package_energy_unit_joules: f64,
    read_msr: &mut impl FnMut(u32, u64) -> Result<u64, String>,
) -> Vec<RaplDomain> {
    domain_specs()
        .into_iter()
        .filter_map(|spec| {
            if let Err(error) = read_msr(leader.cpu, spec.status_msr) {
                eprintln!(
                    "ocellus: leaving out RAPL {} domain of package {}: {error}",
                    spec.kind.label(),
                    leader.scope.package_id
                );
                return None;
            }

            Some(RaplDomain {
                cpu: leader.cpu,
                energy_unit_joules: domain_energy_unit_joules(
                    model,
                    spec.kind,
                    package_energy_unit_joules,
                ),
                key: RaplDomainKey {
                    domain: spec.kind,
                    scope: leader.scope,
                },
                status_msr: spec.status_msr,
            })
        })
        .collect()
}

fn discover_domains(model: IntelServerCpuModel) -> Result<Vec<RaplDomain>, String> {
    discover_domains_with(model, rapl_leaders()?, |cpu, address| {
        Msr::open_readonly(cpu)?.read(address)
    })
}

fn discover_domains_with(
    model: IntelServerCpuModel,
    leaders: Vec<RaplLeader>,
    mut read_msr: impl FnMut(u32, u64) -> Result<u64, String>,
) -> Result<Vec<RaplDomain>, String> {
    let mut domains = Vec::with_capacity(leaders.len());

    for leader in leaders {
        let rapl_power_unit = read_msr(leader.cpu, MSR_RAPL_POWER_UNIT)?;
        let package_energy_unit_joules = energy_unit_joules(rapl_power_unit);
        domains.extend(available_domains(
            model,
            leader,
            package_energy_unit_joules,
            &mut read_msr,
        ));
    }

    if domains.is_empty() {
        return Err("no readable RAPL domain on any CPU package".to_string());
    }

    Ok(domains)
}

fn rapl_leaders() -> Result<Vec<RaplLeader>, String> {
    let mut leaders = BTreeMap::new();

    for topology in metal::topology::cpu_topologies()? {
        leaders
            .entry(RaplScope::from_topology(&topology)?)
            .or_insert(topology.cpu);
    }

    if leaders.is_empty() {
        return Err("failed to discover any RAPL scope leaders".to_string());
    }

    Ok(leaders
        .into_iter()
        .map(|(scope, cpu)| RaplLeader { cpu, scope })
        .collect())
}

fn domain_energy_unit_joules(
    model: IntelServerCpuModel,
    kind: RaplDomainKind,
    package_energy_unit_joules: f64,
) -> f64 {
    match kind {
        RaplDomainKind::Dram if model.has_fixed_dram_energy_unit() => {
            SERVER_DRAM_ENERGY_UNIT_JOULES
        }
        _ => package_energy_unit_joules,
    }
}

fn energy_unit_joules(rapl_power_unit: u64) -> f64 {
    let energy_status_unit = (rapl_power_unit >> 8) & 0x1f;
    1.0 / (1_u64 << energy_status_unit) as f64
}

fn update_total_energy(
    totals: &mut BTreeMap<RaplDomainKey, f64>,
    key: RaplDomainKey,
    consumed_joules: f64,
) -> f64 {
    let total = totals.entry(key).or_default();
    *total += consumed_joules;
    *total
}

fn wrapping_delta(previous: u64, current: u64) -> u64 {
    current.wrapping_sub(previous) & ((1_u64 << ENERGY_STATUS_WIDTH) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_energy_unit_from_rapl_power_unit() {
        let rapl_power_unit = 14_u64 << 8;

        assert_eq!(energy_unit_joules(rapl_power_unit), 1.0 / 16384.0);
    }

    #[test]
    fn uses_the_fixed_dram_energy_unit_on_skx_and_bdx_de() {
        let package_unit = energy_unit_joules(14_u64 << 8);

        for model in [
            IntelServerCpuModel::SkylakeXeon,
            IntelServerCpuModel::BroadwellDe,
        ] {
            assert_eq!(
                domain_energy_unit_joules(model, RaplDomainKind::Dram, package_unit),
                1.0 / 65536.0
            );
            assert_eq!(
                domain_energy_unit_joules(model, RaplDomainKind::Package, package_unit),
                package_unit
            );
        }
        assert_eq!(
            domain_energy_unit_joules(
                IntelServerCpuModel::SapphireRapids,
                RaplDomainKind::Dram,
                package_unit
            ),
            package_unit
        );
    }

    #[test]
    fn defines_package_and_dram_domains() {
        assert_eq!(domain_specs().len(), 2);
    }

    #[test]
    fn leaves_out_domains_whose_status_msr_is_unreadable() {
        let leaders = vec![rapl_leader(0, 0), rapl_leader(24, 1)];
        let domains =
            discover_domains_with(IntelServerCpuModel::SkylakeXeon, leaders, |cpu, address| {
                match address {
                    MSR_RAPL_POWER_UNIT => Ok(14 << 8),
                    MSR_PKG_ENERGY_STATUS => Ok(0),
                    _ => Err(format!("failed to read MSR 0x{address:x} on CPU {cpu}")),
                }
            })
            .expect("PKG domains are readable");

        assert_eq!(
            domains
                .iter()
                .map(|domain| (domain.key, domain.cpu, domain.status_msr))
                .collect::<Vec<_>>(),
            vec![
                (
                    domain_key(RaplDomainKind::Package, 0, 0),
                    0,
                    MSR_PKG_ENERGY_STATUS
                ),
                (
                    domain_key(RaplDomainKind::Package, 1, 0),
                    24,
                    MSR_PKG_ENERGY_STATUS
                ),
            ]
        );
    }

    #[test]
    fn fails_when_no_domain_is_readable() {
        let error = discover_domains_with(
            IntelServerCpuModel::SkylakeXeon,
            vec![rapl_leader(0, 0)],
            |_, address| match address {
                MSR_RAPL_POWER_UNIT => Ok(14 << 8),
                _ => Err(format!("failed to read MSR 0x{address:x}")),
            },
        )
        .expect_err("no RAPL domain is readable");

        assert_eq!(error, "no readable RAPL domain on any CPU package");
    }

    fn test_collector() -> RaplCollector {
        let domains = discover_domains_with(
            IntelServerCpuModel::SkylakeXeon,
            vec![rapl_leader(0, 0)],
            |_, address| match address {
                MSR_RAPL_POWER_UNIT => Ok(14 << 8),
                MSR_PKG_ENERGY_STATUS | MSR_DRAM_ENERGY_STATUS => Ok(0),
                _ => panic!("unexpected MSR {address:#x}"),
            },
        )
        .unwrap();
        RaplCollector::from_domains(domains)
    }

    fn reading(at: Instant, elapsed: Duration, package: u64, dram: u64) -> RaplReading {
        RaplReading {
            read_start: at + elapsed,
            at: at + elapsed,
            wall_time: SystemTime::UNIX_EPOCH + elapsed,
            energy_raw: vec![package & u64::from(u32::MAX), dram & u64::from(u32::MAX)],
        }
    }

    #[test]
    fn polls_through_full_revolutions_without_publishing_early() {
        let mut collector = test_collector();
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let boundary = start + hour;
        assert_eq!(collector.next_read(start), start);
        assert!(
            collector
                .observe(reading(start, Duration::ZERO, 0, 0), true)
                .unwrap()
                .is_none()
        );
        // The fixed DRAM unit gives the shorter bound (2 s vs 8 s for PKG).
        assert_eq!(
            collector.next_read(boundary),
            start + Duration::from_secs(1)
        );
        let metrics = loop {
            let next = collector.next_read(boundary);
            let elapsed = next.duration_since(start);
            let package = elapsed.as_secs() * 100 * (1 << 14);
            let dram = elapsed.as_secs() * 40 * (1 << 16);
            let sample = collector
                .observe(reading(start, elapsed, package, dram), next == boundary)
                .unwrap();
            if next == boundary {
                break sample.unwrap();
            }
            assert!(sample.is_none());
        };
        assert_eq!(metrics.domains[0].energy_joules_total, 360_000.0);
        assert_eq!(metrics.domains[0].power_watts, 100.0);
        assert_eq!(metrics.domains[1].energy_joules_total, 144_000.0);
        assert_eq!(metrics.domains[1].power_watts, 40.0);
        let MetricEvent::Update(_, window) = collector.event(metrics) else {
            panic!("expected a RAPL update");
        };
        assert_eq!(window.start, SystemTime::UNIX_EPOCH);
        assert_eq!(window.end, window.start + hour);
    }

    #[test]
    fn accounts_for_a_single_wrap_and_a_late_but_safe_wake() {
        let mut collector = test_collector();
        let start = Instant::now();
        let baseline = reading(start, Duration::ZERO, (1 << 32) - (1 << 14), 42);
        assert!(collector.observe(baseline, true).unwrap().is_none());
        let elapsed = Duration::from_millis(1250);
        let mut late = reading(start, elapsed, 4 << 14, 42);
        // Wall-clock adjustments affect the event timestamps, not the rate.
        late.wall_time += Duration::from_millis(5);
        let wall_time = late.wall_time;
        let sample = collector.observe(late, true).unwrap().unwrap();
        assert_eq!(sample.domains[0].energy_joules_total, 5.0);
        assert_eq!(sample.domains[0].power_watts, 4.0);

        let end = elapsed + Duration::from_millis(500);
        assert_eq!(collector.next_read(start + end), start + end);
        let sample = collector
            .observe(reading(start, end, 5 << 14, 42), true)
            .unwrap()
            .unwrap();
        assert_eq!(sample.domains[0].energy_joules_total, 6.0);
        assert_eq!(sample.domains[0].power_watts, 2.0);
        assert_eq!(sample.domains[1].energy_joules_total, 0.0);
        let MetricEvent::Update(_, window) = collector.event(sample) else {
            panic!("expected a RAPL update");
        };
        assert_eq!(window.start, wall_time);
        assert_eq!(window.end, SystemTime::UNIX_EPOCH + end);
    }

    #[test]
    fn rejects_unsafe_gaps_on_internal_and_output_reads() {
        let start = Instant::now();
        for publish in [false, true] {
            let mut collector = test_collector();
            let baseline = reading(start, Duration::ZERO, 0, 0);
            assert!(collector.observe(baseline, true).unwrap().is_none());
            let late = reading(start, Duration::from_secs(2), 1, 0);
            let error = collector.observe(late, publish).unwrap_err();
            assert!(error.contains("unsafe RAPL read gap 2s"), "{error}");
            assert!(collector.totals.is_empty());
        }
    }

    #[test]
    fn includes_time_spent_reading_earlier_domains_in_the_gap_bound() {
        let mut collector = test_collector();
        let start = Instant::now();
        let mut baseline = reading(start, Duration::from_millis(750), 0, 0);
        baseline.read_start = start;
        assert!(collector.observe(baseline, true).unwrap().is_none());
        // Only 1.5 s between completions, but the first domain may have
        // gone 2.25 s between reads.
        let next = reading(start, Duration::from_millis(2250), 1, 0);
        let error = collector.observe(next, true).unwrap_err();
        assert!(error.contains("unsafe RAPL read gap"), "{error}");
    }

    #[test]
    fn computes_wrapping_energy_delta() {
        assert_eq!(wrapping_delta(u64::from(u32::MAX) - 4, 10), 15);
    }

    #[test]
    fn accumulates_total_energy_by_scope() {
        let mut totals = BTreeMap::new();

        assert_eq!(
            update_total_energy(&mut totals, domain_key(RaplDomainKind::Package, 0, 0), 1.5),
            1.5
        );
        assert_eq!(
            update_total_energy(&mut totals, domain_key(RaplDomainKind::Package, 0, 0), 2.0),
            3.5
        );
        assert_eq!(
            update_total_energy(&mut totals, domain_key(RaplDomainKind::Dram, 0, 0), 4.0),
            4.0
        );
        assert_eq!(
            update_total_energy(&mut totals, domain_key(RaplDomainKind::Package, 0, 1), 8.0),
            8.0
        );
    }

    #[test]
    fn keeps_die_groups_distinct() {
        let scope = RaplScope {
            die_group_id: Some(2),
            die_id: Some(0),
            package_id: 0,
        };

        assert_ne!(scope, domain_key(RaplDomainKind::Package, 0, 0).scope);
    }

    fn rapl_leader(cpu: u32, package_id: u32) -> RaplLeader {
        RaplLeader {
            cpu,
            scope: domain_key(RaplDomainKind::Package, package_id, 0).scope,
        }
    }

    fn domain_key(domain: RaplDomainKind, package_id: u32, die_id: u32) -> RaplDomainKey {
        RaplDomainKey {
            domain,
            scope: RaplScope {
                die_group_id: None,
                die_id: Some(die_id),
                package_id,
            },
        }
    }
}
