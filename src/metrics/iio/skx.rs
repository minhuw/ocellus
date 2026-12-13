use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::events::{self, IioEventKind, IioEventSpec, record_group, required_measurement};
use super::pcie::{IioFreeRunningCounters, PcieCounters};
use super::registration::{
    CompletionGauges, PcieHelp, PortGauge, ScopeGauge, ScopeLabels, frequency, scope_gauge,
};

use super::{IIO_COUNTER_COUNT, IioEventMeasurement, latency_seconds, sample_groups, schedule};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metrics::common::ratio;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::skx::{SkxIioStack, UncoreScope, uncore_leaders};
use crate::metrics::uncore::{counter_writes, write_msrs};
use crate::pmu_config::types::{
    BoxType, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const IIO_PCIE_PORT_COUNT: usize = 4;

#[cfg(test)]
const IIO_CLOCK_COUNTER_BASE: u64 = 0x0a45;
const IIO_COUNTER_BASE: u64 = 0x0a41;
const IIO_CONTROL_BASE: u64 = 0x0a48;
const IIO_PCIE_READ_COUNTER_BASE: u64 = 0x0b00;
const IIO_PCIE_WRITE_COUNTER_BASE: u64 = 0x0b04;
const IIO_PCIE_COUNTER_STRIDE: u64 = 0x10;
const IIO_UNIT_CONTROL_BASE: u64 = 0x0a40;
const IIO_UNIT_STRIDE: u64 = 0x20;
const PCIE: PcieCounters<SkxIioStack, IioPciePortMetrics, 2> = PcieCounters {
    ports_per_stack: IIO_PCIE_PORT_COUNT,
    width: 36,
    bytes_per_count: 4.0,
    offsets: [iio_pcie_read_counter_offset, iio_pcie_write_counter_offset],
    port: |scope, stack, port_id, [read_bytes_per_second, write_bytes_per_second]| {
        IioPciePortMetrics {
            port_id,
            read_bytes_per_second,
            scope,
            stack,
            write_bytes_per_second,
        }
    },
};

type IioEventGroup = events::IioEventGroup<u8>;

const SKX_IIO_EVENT_GROUPS: [IioEventGroup; 3] = [
    IioEventGroup {
        events: [
            IioEventSpec::sum(IioEventKind::TlbMiss, 0x41, 0x20, 0x00, 0x00),
            IioEventSpec::sum(IioEventKind::L1Miss, 0x41, 0x04, 0x00, 0x00),
            IioEventSpec::sum(IioEventKind::L2Miss, 0x41, 0x08, 0x00, 0x00),
            IioEventSpec::sum(IioEventKind::L3Miss, 0x41, 0x10, 0x00, 0x00),
        ],
    },
    IioEventGroup {
        events: [
            IioEventSpec::sum(IioEventKind::TlbHit, 0x41, 0x01, 0x00, 0x00),
            IioEventSpec::sum(IioEventKind::VtdAccess, 0x41, 0xff, 0x00, 0x00),
            IioEventSpec::sum(IioEventKind::VtdOccupancy, 0x40, 0x00, 0x00, 0x00),
            IioEventSpec::sum(IioEventKind::VtdClockticks, 0x01, 0x00, 0x00, 0x00),
        ],
    },
    IioEventGroup {
        events: [
            IioEventSpec::sum(IioEventKind::Unused, 0, 0, 0, 0),
            IioEventSpec::sum(IioEventKind::CompletionInserts, 0xc2, 0x03, 0x0f, 0x04),
            IioEventSpec::sum(IioEventKind::CompletionOccupancy, 0xd5, 0x0f, 0x00, 0x04),
            IioEventSpec::sum(IioEventKind::Clockticks, 0x01, 0x00, 0x00, 0x00),
        ],
    },
];

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct IioPciePortMetrics {
    pub port_id: u32,
    pub read_bytes_per_second: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub stack: SkxIioStack,
    pub write_bytes_per_second: f64,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct IioScopeMetrics {
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub completion_inserts_per_second: f64,
    pub completion_latency_seconds: f64,
    pub completion_occupancy_entries: f64,
    pub frequency_hz: f64,
    pub l1_misses_per_second: f64,
    pub l2_misses_per_second: f64,
    pub l3_misses_per_second: f64,
    pub stack: SkxIioStack,
    pub tlb_hits_per_second: f64,
    pub tlb_misses_per_second: f64,
    pub vtd_accesses_per_second: f64,
    pub vtd_latency_seconds: f64,
    pub vtd_occupancy_entries: f64,
}

impl IioScopeMetrics {
    fn from_measurements(
        stack_scope: IioStackScope,
        measurements: &BTreeMap<IioEventKind, IioEventMeasurement>,
    ) -> Result<Self, String> {
        let clockticks = required_measurement(measurements, IioEventKind::Clockticks)?;
        let completion_inserts =
            required_measurement(measurements, IioEventKind::CompletionInserts)?;
        let completion_occupancy =
            required_measurement(measurements, IioEventKind::CompletionOccupancy)?;
        let l1_miss = required_measurement(measurements, IioEventKind::L1Miss)?;
        let l2_miss = required_measurement(measurements, IioEventKind::L2Miss)?;
        let l3_miss = required_measurement(measurements, IioEventKind::L3Miss)?;
        let tlb_hit = required_measurement(measurements, IioEventKind::TlbHit)?;
        let tlb_miss = required_measurement(measurements, IioEventKind::TlbMiss)?;
        let vtd_access = required_measurement(measurements, IioEventKind::VtdAccess)?;
        let vtd_clockticks = required_measurement(measurements, IioEventKind::VtdClockticks)?;
        let vtd_occupancy = required_measurement(measurements, IioEventKind::VtdOccupancy)?;

        Ok(Self {
            scope: stack_scope.scope,
            completion_inserts_per_second: completion_inserts.rate(),
            completion_latency_seconds: latency_seconds(
                completion_occupancy,
                completion_inserts,
                clockticks,
            ),
            completion_occupancy_entries: ratio(completion_occupancy.value, clockticks.value),
            frequency_hz: clockticks.rate(),
            l1_misses_per_second: l1_miss.rate(),
            l2_misses_per_second: l2_miss.rate(),
            l3_misses_per_second: l3_miss.rate(),
            stack: stack_scope.stack,
            tlb_hits_per_second: tlb_hit.rate(),
            tlb_misses_per_second: tlb_miss.rate(),
            vtd_accesses_per_second: vtd_access.rate(),
            vtd_latency_seconds: latency_seconds(vtd_occupancy, vtd_access, vtd_clockticks),
            vtd_occupancy_entries: ratio(vtd_occupancy.value, vtd_clockticks.value),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SkxIioMetrics {
    pub ports: Vec<IioPciePortMetrics>,
    pub scopes: Vec<IioScopeMetrics>,
}

impl SkxIioMetrics {
    fn from_measurements(
        measurements: IioMeasurements,
        ports: Vec<IioPciePortMetrics>,
    ) -> Result<Self, String> {
        let scopes = super::collect_scopes(measurements, IioScopeMetrics::from_measurements)?;

        Ok(Self { ports, scopes })
    }
}

#[derive(Debug)]
pub struct SkxIioCollector {
    config: Option<CountAccumulator>,
    next_group: usize,
    packages: Vec<IioPackage>,
    topology: config::ConfigTopology<IioUnit>,
}

impl SkxIioCollector {
    /// The IIO stacks of each package that PMU configs can program.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        self.topology.units()
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    pub fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        self.config =
            self.topology
                .prepare_config(config, BoxType::Iio, IIO_COUNTER_COUNT, "stack")?;
        // The free-running PCIe counters count on: no delta may span a config.
        self.discard_readings();
        Ok(())
    }

    /// Samples the set config for `interval`; `cycle` sets the group temporal
    /// groups start from. Its counts are cumulative since the config was set.
    pub async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        if interval.is_zero() {
            return Err("IIO measure interval must be non-zero".to_string());
        }
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "IIO has no PMU config to sample".to_string())?;
        self.topology.sample(accumulator, interval, cycle).await
    }
}

impl SkxIioCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let collector = Self::from_packages(discover_packages(architecture.intel_server_model())?)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(packages: Vec<IioPackage>) -> Result<Self, String> {
        let topology = config::ConfigTopology::from_units(
            "SKX IIO stack",
            packages.iter().map(|p| (p.scope, p.units.as_slice())),
            |unit| unit.stack.id(),
        )?;
        Ok(Self {
            config: None,
            next_group: 0,
            packages,
            topology,
        })
    }

    #[cfg(test)]
    pub fn is_supported(architecture: &Architecture) -> bool {
        matches!(
            IntelServerCpuModel::from_family_model(architecture.family, architecture.model),
            Some(IntelServerCpuModel::SkylakeXeon)
        )
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SkxIioMetrics, String> {
        if interval.is_zero() {
            return Err("IIO measure interval must be non-zero".to_string());
        }

        let units = self
            .packages
            .iter()
            .flat_map(|package| package.units.iter().map(|&unit| (package.scope, unit)))
            .collect::<Vec<_>>();
        let measurements = sample_groups(
            &units,
            schedule(&SKX_IIO_EVENT_GROUPS, self.next_group, interval),
            IioUnit::freeze_and_reset,
            |unit, group| unit.program(group.controls(pmon::iio_counter_control)),
            |unit| unit.stack,
            |events, group, counters, running| {
                record_group(events, group, counters, running);
                Ok(())
            },
        )
        .await?;
        let ports = read_pcie_ports(&mut self.packages)?;
        let metrics = SkxIioMetrics::from_measurements(measurements, ports)?;
        self.rotate_group();
        Ok(metrics)
    }

    /// Forgets the last PCIe readings, so the next sample reports no PCIe
    /// bandwidth rather than one averaged over a pause.
    pub fn discard_readings(&mut self) {
        for package in &mut self.packages {
            package.free_running.previous = None;
        }
    }

    fn rotate_group(&mut self) {
        self.next_group = (self.next_group + 1) % SKX_IIO_EVENT_GROUPS.len();
    }
}

#[derive(Debug)]
pub struct SkxIioPrometheusMetrics {
    completion: CompletionGauges,
    frequency_hz: ScopeGauge,
    l1_misses_per_second: ScopeGauge,
    l2_misses_per_second: ScopeGauge,
    l3_misses_per_second: ScopeGauge,
    pcie_read_bytes_per_second: PortGauge,
    pcie_write_bytes_per_second: PortGauge,
    tlb_hits_per_second: ScopeGauge,
    tlb_misses_per_second: ScopeGauge,
    vtd_accesses_per_second: ScopeGauge,
    vtd_latency_seconds: ScopeGauge,
    vtd_occupancy_entries: ScopeGauge,
}

impl SkxIioPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            completion: CompletionGauges::register(registry),
            frequency_hz: frequency(registry),
            l1_misses_per_second: scope_gauge(
                registry,
                "ocellus_iio_l1_misses_per_second",
                "Interval-derived IIO L1 misses per second",
            ),
            l2_misses_per_second: scope_gauge(
                registry,
                "ocellus_iio_l2_misses_per_second",
                "Interval-derived IIO L2 misses per second",
            ),
            l3_misses_per_second: scope_gauge(
                registry,
                "ocellus_iio_l3_misses_per_second",
                "Interval-derived IIO L3 misses per second",
            ),
            pcie_read_bytes_per_second: PcieHelp::ReadWrite.register_read(registry),
            pcie_write_bytes_per_second: PcieHelp::ReadWrite.register_write(registry),
            tlb_hits_per_second: scope_gauge(
                registry,
                "ocellus_iio_tlb_hits_per_second",
                "Interval-derived IIO TLB hits per second",
            ),
            tlb_misses_per_second: scope_gauge(
                registry,
                "ocellus_iio_tlb_misses_per_second",
                "Interval-derived IIO TLB misses per second",
            ),
            vtd_accesses_per_second: scope_gauge(
                registry,
                "ocellus_iio_vtd_accesses_per_second",
                "Interval-derived IIO VT-d accesses per second",
            ),
            vtd_latency_seconds: scope_gauge(
                registry,
                "ocellus_iio_vtd_latency_seconds",
                "Interval-derived IIO VT-d access latency in seconds",
            ),
            vtd_occupancy_entries: scope_gauge(
                registry,
                "ocellus_iio_vtd_occupancy_entries",
                "Average IIO VT-d occupancy in entries",
            ),
        }
    }

    pub fn update(&self, metrics: SkxIioMetrics) {
        for scope in metrics.scopes {
            let labels = ScopeLabels::new(scope.scope, scope.stack.label());
            self.completion.update(
                &labels,
                scope.completion_inserts_per_second,
                scope.completion_latency_seconds,
                scope.completion_occupancy_entries,
            );
            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.l1_misses_per_second
                .get_or_create(&labels)
                .set(scope.l1_misses_per_second);
            self.l2_misses_per_second
                .get_or_create(&labels)
                .set(scope.l2_misses_per_second);
            self.l3_misses_per_second
                .get_or_create(&labels)
                .set(scope.l3_misses_per_second);
            self.tlb_hits_per_second
                .get_or_create(&labels)
                .set(scope.tlb_hits_per_second);
            self.tlb_misses_per_second
                .get_or_create(&labels)
                .set(scope.tlb_misses_per_second);
            self.vtd_accesses_per_second
                .get_or_create(&labels)
                .set(scope.vtd_accesses_per_second);
            self.vtd_latency_seconds
                .get_or_create(&labels)
                .set(scope.vtd_latency_seconds);
            self.vtd_occupancy_entries
                .get_or_create(&labels)
                .set(scope.vtd_occupancy_entries);
        }

        if metrics.ports.is_empty() {
            self.pcie_read_bytes_per_second.clear();
            self.pcie_write_bytes_per_second.clear();
        }
        for port in metrics.ports {
            let labels = ScopeLabels::new(port.scope, port.stack.label()).port(port.port_id);

            self.pcie_read_bytes_per_second
                .get_or_create(&labels)
                .set(port.read_bytes_per_second);
            self.pcie_write_bytes_per_second
                .get_or_create(&labels)
                .set(port.write_bytes_per_second);
        }
    }
}

#[derive(Debug)]
struct IioPackage {
    free_running: IioFreeRunningCounters,
    scope: UncoreScope,
    units: Vec<IioUnit>,
}

impl IioPackage {
    fn new(cpu: u32, scope: UncoreScope) -> Self {
        let units = SkxIioStack::ALL
            .into_iter()
            .map(|stack| IioUnit {
                cpu,
                stack,
                unit_control: iio_unit_control_offset(stack),
                control_base: iio_control_offset(stack, 0),
                counter_base: iio_counter_offset(stack, 0),
            })
            .collect();

        Self {
            free_running: IioFreeRunningCounters::new(cpu),
            scope,
            units,
        }
    }

    fn cpu(&self) -> u32 {
        self.free_running.cpu
    }
}

type IioUnit = StackUnit<SkxIioStack>;

/// SKX and ICX use the same IIO control sequence. Each supplies its own
/// stack addresses and encodes the upper mask fields before programming.
#[derive(Clone, Copy, Debug)]
pub(super) struct StackUnit<S> {
    pub cpu: u32,
    pub stack: S,
    pub unit_control: u64,
    pub control_base: u64,
    pub counter_base: u64,
}

impl<S> StackUnit<S> {
    pub(super) fn reset_write(&self) -> (u64, u64) {
        (self.unit_control, u64::from(pmon::UNIT_FREEZE_AND_RESET))
    }

    pub(super) fn freeze_and_reset(self) -> Result<(), String> {
        write_msrs(self.cpu, [self.reset_write()])
    }

    pub(super) fn program(self, controls: [u64; IIO_COUNTER_COUNT]) -> Result<(), String> {
        write_msrs(self.cpu, self.event_writes(controls))
    }

    pub(super) fn event_writes(
        self,
        controls: [u64; IIO_COUNTER_COUNT],
    ) -> impl Iterator<Item = (u64, u64)> {
        counter_writes(self.control_base, controls)
    }

    pub(super) fn config_writes(&self, group: &ProgrammedGroup) -> Vec<(u64, u64)> {
        events::config_writes(
            group,
            self.unit_control,
            self.control_base,
            &[pmon::UNIT_FREEZE_AND_RESET],
            pmon::COUNTER_RESET,
        )
    }
}

impl<S> ConfigBox for StackUnit<S> {
    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        write_msrs(self.cpu, self.config_writes(group))
    }

    fn freeze_box(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(self.unit_control, u64::from(pmon::UNIT_FREEZE))
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(self.unit_control, u64::from(pmon::UNIT_UNFREEZE))
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let index = config::counter_index(slot, IIO_COUNTER_COUNT, false)?
            .expect("IIO stacks have no fixed counter");
        Msr::open_readonly(self.cpu)?.read(self.counter_base + index as u64)
    }
}

type IioStackScope = super::StackScope<SkxIioStack>;
type IioMeasurements = super::StackMeasurements<SkxIioStack>;

fn discover_packages(model: IntelServerCpuModel) -> Result<Vec<IioPackage>, String> {
    if !matches!(model, IntelServerCpuModel::SkylakeXeon) {
        return Err(format!("IIO collection is not supported for {model:?}"));
    }

    let leaders = uncore_leaders()?;
    let packages = leaders
        .into_iter()
        .map(|leader| IioPackage::new(leader.cpu, leader.scope))
        .collect::<Vec<_>>();

    if packages.is_empty() {
        return Err("failed to discover any IIO packages".to_string());
    }

    Ok(packages)
}

#[cfg(test)]
fn iio_clock_counter_offset(stack: SkxIioStack) -> u64 {
    iio_unit_offset(IIO_CLOCK_COUNTER_BASE, stack)
}

fn iio_control_offset(stack: SkxIioStack, counter_index: usize) -> u64 {
    iio_unit_offset(IIO_CONTROL_BASE, stack) + counter_index as u64
}

fn iio_counter_offset(stack: SkxIioStack, counter_index: usize) -> u64 {
    iio_unit_offset(IIO_COUNTER_BASE, stack) + counter_index as u64
}

fn iio_pcie_read_counter_offset(stack: SkxIioStack, port_index: usize) -> u64 {
    iio_pcie_counter_offset(IIO_PCIE_READ_COUNTER_BASE, stack, port_index)
}

fn iio_pcie_write_counter_offset(stack: SkxIioStack, port_index: usize) -> u64 {
    iio_pcie_counter_offset(IIO_PCIE_WRITE_COUNTER_BASE, stack, port_index)
}

fn iio_unit_control_offset(stack: SkxIioStack) -> u64 {
    iio_unit_offset(IIO_UNIT_CONTROL_BASE, stack)
}

fn iio_pcie_counter_offset(base: u64, stack: SkxIioStack, port_index: usize) -> u64 {
    base + IIO_PCIE_COUNTER_STRIDE * stack.id() as u64 + port_index as u64
}

fn iio_unit_offset(base: u64, stack: SkxIioStack) -> u64 {
    base + IIO_UNIT_STRIDE * stack.id() as u64
}

fn read_pcie_ports(packages: &mut [IioPackage]) -> Result<Vec<IioPciePortMetrics>, String> {
    let mut ports = Vec::new();

    for package in packages {
        ports.extend(PCIE.sample(&mut package.free_running, package.scope, &SkxIioStack::ALL)?);
    }

    Ok(ports)
}

fn probe_writable_msrs(packages: &[IioPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::metrics::uncore::skx::{SKX_IIO_STACK_COUNT as IIO_UNIT_COUNT, mask_counter};
    use std::time::{Instant, SystemTime};

    use super::*;
    use crate::metrics::iio::IioMetrics;
    use crate::metrics::uncore::config::{
        ConfigSlice, ConfigTarget, UnitReading, config_schedule, config_targets,
        fold_timed_readings,
    };
    use crate::pmu_config::types::{
        Aggregate, ChaFilters, CountUnit, EventLabels, GroupRunning, Grouping, ProgrammedBoxType,
        ProgrammedCounter, TemporalStart, UnitCount,
    };

    const CONTROL: u64 = 0x50_0001;

    fn scope_sample() -> SkxIioMetrics {
        let scope = test_scope();
        SkxIioMetrics::from_measurements(
            BTreeMap::from([(
                test_stack_scope(scope, SkxIioStack::Pcie0),
                BTreeMap::from([
                    measurement(IioEventKind::Clockticks, 1_000, 100),
                    measurement(IioEventKind::CompletionInserts, 200, 100),
                    measurement(IioEventKind::CompletionOccupancy, 400, 100),
                    measurement(IioEventKind::L1Miss, 20, 100),
                    measurement(IioEventKind::L2Miss, 30, 100),
                    measurement(IioEventKind::L3Miss, 40, 100),
                    measurement(IioEventKind::TlbHit, 70, 100),
                    measurement(IioEventKind::TlbMiss, 80, 100),
                    measurement(IioEventKind::VtdAccess, 100, 100),
                    measurement(IioEventKind::VtdClockticks, 1_000, 100),
                    measurement(IioEventKind::VtdOccupancy, 250, 100),
                ]),
            )]),
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn computes_iio_scope_metrics() {
        let metrics = scope_sample();
        let scope_metrics = metrics.scopes[0];
        assert_eq!(scope_metrics.completion_inserts_per_second, 2_000.0);
        assert_eq!(scope_metrics.completion_latency_seconds, 0.0002);
        assert_eq!(scope_metrics.completion_occupancy_entries, 0.4);
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(scope_metrics.l1_misses_per_second, 200.0);
        assert_eq!(scope_metrics.l2_misses_per_second, 300.0);
        assert_eq!(scope_metrics.l3_misses_per_second, 400.0);
        assert_eq!(scope_metrics.stack, SkxIioStack::Pcie0);
        assert_eq!(scope_metrics.tlb_hits_per_second, 700.0);
        assert_eq!(scope_metrics.tlb_misses_per_second, 800.0);
        assert_eq!(scope_metrics.vtd_accesses_per_second, 1_000.0);
        assert_eq!(scope_metrics.vtd_latency_seconds, 0.00025);
        assert_eq!(scope_metrics.vtd_occupancy_entries, 0.25);
    }

    #[test]
    fn exports_skx_iio_gauges() {
        use crate::metrics::iio::tests;

        let mut metrics = scope_sample();
        metrics.ports.push(IioPciePortMetrics {
            scope: tests::PORT_SCOPE,
            stack: SkxIioStack::Pcie0,
            port_id: 2,
            read_bytes_per_second: 101.0,
            write_bytes_per_second: 202.0,
        });
        tests::assert_registry_output(0x55, IioMetrics::Skx(metrics), "pcie0");
    }

    #[test]
    fn fractional_scaled_events_survive_rates_ratios_and_latency() {
        let mut events = BTreeMap::new();
        for (group, _) in schedule(&SKX_IIO_EVENT_GROUPS, 0, Duration::from_millis(1)) {
            record_group(&mut events, group, [1, 1, 1, 2], Duration::from_millis(2));
        }
        assert!(!events.contains_key(&IioEventKind::Unused));
        let scope = test_stack_scope(test_scope(), SkxIioStack::Pcie0);
        let metrics = IioScopeMetrics::from_measurements(scope, &events).unwrap();
        assert_eq!(metrics.completion_inserts_per_second, 500.0);
        assert_eq!(metrics.completion_occupancy_entries, 0.5);
        assert_eq!(metrics.completion_latency_seconds, 0.001);
        assert_eq!(metrics.vtd_accesses_per_second, 500.0);
        assert_eq!(metrics.vtd_occupancy_entries, 0.5);
        assert_eq!(metrics.vtd_latency_seconds, 0.001);
    }

    pub(crate) fn pcie_samples_across_config(config: PmuConfig) -> [IioMetrics; 3] {
        let scope = test_scope();
        let mut collector = test_collector();
        let start = Instant::now();
        let sample = |collector: &mut SkxIioCollector, second, count| {
            let mut values = vec![0; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT * 2];
            values[0] = count;
            values[IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT] = (count * 2) & ((1 << 36) - 1);
            let ports = PCIE
                .advance(
                    &mut collector.packages[0].free_running,
                    scope,
                    &SkxIioStack::ALL,
                    (start + Duration::from_secs(second), values),
                )
                .unwrap();
            let mut events = BTreeMap::new();
            for group in SKX_IIO_EVENT_GROUPS {
                record_group(
                    &mut events,
                    group,
                    [1, 1, 1, second],
                    Duration::from_millis(1),
                );
            }
            let key = test_stack_scope(scope, SkxIioStack::CbdmaDmi);
            IioMetrics::Skx(
                SkxIioMetrics::from_measurements(BTreeMap::from([(key, events)]), ports).unwrap(),
            )
        };
        // Both counters wrap at 36 bits with four bytes per increment.
        let before_wrap = (1_u64 << 36) - 128;
        sample(&mut collector, 0, before_wrap);
        let initial = sample(&mut collector, 1, 128);
        collector.set_config(Some(config)).unwrap();
        collector.set_config(None).unwrap();
        let baseline = sample(&mut collector, 2, 10_000);
        let fresh = sample(&mut collector, 3, 10_768);
        [initial, baseline, fresh]
    }

    #[test]
    fn restores_pcie_only_after_a_fresh_delta() {
        let config = crate::metrics::testing::pmu_config(BoxType::Iio, 7, 1000);
        crate::metrics::iio::tests::assert_pcie_restore(0x55, pcie_samples_across_config(config));
    }

    #[test]
    fn masks_skx_pcie_reads_and_wraps_both_directions_at_36_bits() {
        let stacks = [SkxIioStack::Mcp1];
        let start = Instant::now();
        let mut addresses = Vec::new();
        let before = PCIE
            .read(&stacks, |address| {
                addresses.push(address);
                Ok(u64::MAX - 1)
            })
            .unwrap();
        assert_eq!(addresses, (0x0b50..=0x0b57).collect::<Vec<_>>());
        assert_eq!(before, [(1 << 36) - 2; 8]);
        let after = PCIE
            .read(&stacks, |address| Ok((1 << 36) | (address - 0x0b50)))
            .unwrap();
        let ports = PCIE
            .metrics(
                test_scope(),
                &stacks,
                &(start, before),
                &(start + Duration::from_millis(500), after),
            )
            .unwrap();
        assert_eq!(ports.len(), 4);
        assert_eq!(ports[3].read_bytes_per_second, 40.0);
        assert_eq!(ports[3].write_bytes_per_second, 72.0);
    }

    #[test]
    fn computes_pcie_port_metrics() {
        let scope = test_scope();
        let previous = (
            Instant::now(),
            vec![0; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT * 2],
        );
        let mut current_values = vec![0; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT * 2];
        current_values[0] = 100;
        current_values[IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT] = 200;
        let current = (previous.0 + Duration::from_millis(100), current_values);
        let ports = PCIE
            .metrics(scope, &SkxIioStack::ALL, &previous, &current)
            .unwrap();

        assert_eq!(ports[0].read_bytes_per_second, 4_000.0);
        assert_eq!(ports[0].stack, SkxIioStack::CbdmaDmi);
        assert_eq!(ports[0].write_bytes_per_second, 8_000.0);
    }

    #[test]
    fn computes_no_pcie_bandwidth_from_readings_before_a_pause() {
        let scope = test_scope();
        let mut collector = test_collector();
        let start = Instant::now();
        let reading = |milliseconds, read_count| {
            let mut values = vec![0; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT * 2];
            values[0] = read_count;
            (start + Duration::from_millis(milliseconds), values)
        };
        PCIE.advance(
            &mut collector.packages[0].free_running,
            scope,
            &SkxIioStack::ALL,
            reading(0, 0),
        )
        .unwrap();

        collector.discard_readings();

        // The window ran for a second in between.
        let resumed = PCIE
            .advance(
                &mut collector.packages[0].free_running,
                scope,
                &SkxIioStack::ALL,
                reading(1_000, 1_000_000),
            )
            .unwrap();
        assert!(resumed.is_empty());
        let ports = PCIE
            .advance(
                &mut collector.packages[0].free_running,
                scope,
                &SkxIioStack::ALL,
                reading(1_100, 1_000_100),
            )
            .unwrap();
        assert_eq!(ports[0].read_bytes_per_second, 4_000.0);
    }

    #[test]
    fn uses_full_skx_iio_stack_address_map() {
        assert_eq!(iio_unit_control_offset(SkxIioStack::CbdmaDmi), 0x0a40);
        assert_eq!(iio_counter_offset(SkxIioStack::CbdmaDmi, 0), 0x0a41);
        assert_eq!(iio_clock_counter_offset(SkxIioStack::CbdmaDmi), 0x0a45);
        assert_eq!(iio_control_offset(SkxIioStack::CbdmaDmi, 0), 0x0a48);

        assert_eq!(iio_unit_control_offset(SkxIioStack::Pcie0), 0x0a60);
        assert_eq!(iio_unit_control_offset(SkxIioStack::Mcp1), 0x0ae0);
        assert_eq!(
            iio_pcie_read_counter_offset(SkxIioStack::CbdmaDmi, 0),
            0x0b00
        );
        assert_eq!(iio_pcie_read_counter_offset(SkxIioStack::Mcp1, 3), 0x0b53);
        assert_eq!(iio_pcie_write_counter_offset(SkxIioStack::Mcp1, 3), 0x0b57);
    }

    #[test]
    fn uses_documented_completion_buffer_events() {
        let completion_group = SKX_IIO_EVENT_GROUPS[2];
        let unit = test_collector().topology.get(0, 2).unwrap();
        assert_eq!(unit.reset_write(), (0x0a80, 0x30103));
        assert_eq!(unit.counter_base, 0x0a81);
        assert_eq!(unit.control_base, 0x0a88);
        assert_eq!(
            SKX_IIO_EVENT_GROUPS.map(|group| group.controls(pmon::iio_counter_control)),
            [
                [0x52_2041, 0x52_0441, 0x52_0841, 0x52_1041],
                [0x52_0141, 0x52_ff41, 0x52_0040, 0x52_0001],
                [0, 0x40f0_0052_03c2, 0x4000_0052_0fd5, 0x0052_0001],
            ]
        );

        assert_eq!(
            unit.event_writes(completion_group.controls(pmon::iio_counter_control))
                .collect::<Vec<_>>(),
            [
                (0x0a88, 0),
                (0x0a89, 0x40f0_0052_03c2),
                (0x0a8a, 0x4000_0052_0fd5),
                (0x0a8b, 0x0052_0001),
            ]
        );
        assert_eq!(
            completion_group.events[1],
            IioEventSpec::sum(IioEventKind::CompletionInserts, 0xc2, 0x03, 0x0f, 0x04)
        );
        assert_eq!(
            completion_group.events[2],
            IioEventSpec::sum(IioEventKind::CompletionOccupancy, 0xd5, 0x0f, 0x00, 0x04)
        );
    }

    #[test]
    fn uses_documented_vtd_events() {
        let miss_group = SKX_IIO_EVENT_GROUPS[0];
        let vtd_group = SKX_IIO_EVENT_GROUPS[1];

        assert_eq!(
            miss_group.events[0],
            IioEventSpec::sum(IioEventKind::TlbMiss, 0x41, 0x20, 0x00, 0x00)
        );
        assert_eq!(
            miss_group.events[1],
            IioEventSpec::sum(IioEventKind::L1Miss, 0x41, 0x04, 0x00, 0x00)
        );
        assert_eq!(
            miss_group.events[2],
            IioEventSpec::sum(IioEventKind::L2Miss, 0x41, 0x08, 0x00, 0x00)
        );
        assert_eq!(
            miss_group.events[3],
            IioEventSpec::sum(IioEventKind::L3Miss, 0x41, 0x10, 0x00, 0x00)
        );
        assert_eq!(
            vtd_group.events[0],
            IioEventSpec::sum(IioEventKind::TlbHit, 0x41, 0x01, 0x00, 0x00)
        );
        assert_eq!(
            vtd_group.events[1],
            IioEventSpec::sum(IioEventKind::VtdAccess, 0x41, 0xff, 0x00, 0x00)
        );
        assert_eq!(
            vtd_group.events[2],
            IioEventSpec::sum(IioEventKind::VtdOccupancy, 0x40, 0x00, 0x00, 0x00)
        );
        assert_eq!(
            vtd_group.events[3],
            IioEventSpec::sum(IioEventKind::VtdClockticks, 0x01, 0x00, 0x00, 0x00)
        );
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector();
        let groups = |first| {
            schedule(&SKX_IIO_EVENT_GROUPS, first, Duration::from_millis(100))
                .map(|(group, _)| group)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            groups(collector.next_group),
            vec![
                SKX_IIO_EVENT_GROUPS[0],
                SKX_IIO_EVENT_GROUPS[1],
                SKX_IIO_EVENT_GROUPS[2],
            ]
        );

        collector.rotate_group();
        assert_eq!(
            groups(collector.next_group),
            vec![
                SKX_IIO_EVENT_GROUPS[1],
                SKX_IIO_EVENT_GROUPS[2],
                SKX_IIO_EVENT_GROUPS[0],
            ]
        );
    }

    #[test]
    fn supports_only_skylake_xeon_uncore_spec() {
        assert!(SkxIioCollector::is_supported(&test_architecture(0x55)));
        assert!(!SkxIioCollector::is_supported(&test_architecture(0xcf)));
    }

    #[test]
    fn addresses_config_units_by_package_and_stack_id() {
        let collector = SkxIioCollector::from_packages(vec![
            IioPackage::new(0, test_scope()),
            IioPackage::new(
                28,
                UncoreScope {
                    package_id: 1,
                    ..test_scope()
                },
            ),
        ])
        .unwrap();

        let stacks = BTreeSet::from([0, 1, 2, 3, 4, 5]);
        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(0, stacks.clone()), (1, stacks)])
        );
        let unit = collector.topology.get(1, 2).unwrap();
        assert_eq!((unit.cpu, unit.stack), (28, SkxIioStack::Pcie1));
    }

    #[test]
    fn checks_physical_stack_ids_before_programming() {
        config::fixtures::assert_stack_topology(
            |a, b| {
                SkxIioCollector::from_packages(vec![IioPackage::new(4, a), IioPackage::new(9, b)])
                    .map(|collector| collector.topology)
            },
            |unit| unit.cpu,
        );
    }

    #[test]
    fn writes_config_group_on_stack_2() {
        // Event 0xc2, umask 0x03, ch_mask 0x0f at bit 36, fc_mask 0x04 at bit 44.
        let control = pmon::iio_counter_control_without_reset(0xc2, 0x03, 0x0f, 0x04, true);
        assert_eq!(control, 0x40f0_0050_03c2);
        let group = test_group(0, &[(0, control), (2, CONTROL)], &[0], &[2]);

        let unit = test_collector().topology.get(0, 2).unwrap();
        assert_eq!(
            unit.config_writes(&group),
            vec![
                (0x0a80, 0x3_0103),
                (0x0a88, 0x40f0_0052_03c2),
                (0x0a89, 0),
                (0x0a8a, 0x52_0001),
                (0x0a8b, 0),
            ]
        );
    }

    #[test]
    fn schedules_config_slices() {
        let interval = Duration::from_secs(1);
        let fixed = test_config(
            Grouping::Fixed,
            Aggregate::Sum,
            vec![test_group(0, &[(0, CONTROL)], &[0, 1], &[0, 2])],
        );
        assert_eq!(
            config_schedule(&fixed.program, interval, 0),
            vec![slice(1_000, &[0])]
        );

        let spatial = test_config(
            Grouping::Spatial,
            Aggregate::Sum,
            vec![
                test_group(0, &[(0, CONTROL)], &[0], &[1]),
                test_group(1, &[(0, CONTROL)], &[0], &[2, 3]),
            ],
        );
        assert_eq!(
            config_schedule(&spatial.program, interval, 0),
            vec![slice(1_000, &[0, 1])]
        );

        let temporal = test_config(
            Grouping::Temporal,
            Aggregate::Sum,
            vec![
                test_group(0, &[(0, CONTROL)], &[0], &[2]),
                test_group(1, &[(0, CONTROL)], &[0], &[2]),
            ],
        );
        assert_eq!(
            config_schedule(&temporal.program, interval, 0),
            [0, 1]
                .repeat(5)
                .into_iter()
                .map(|group| slice(100, &[group]))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            config_schedule(&temporal.program, Duration::from_millis(50), 0),
            vec![slice(25, &[0]), slice(25, &[1])]
        );
    }

    #[test]
    fn temporal_schedules_balance_the_groups_over_windows() {
        config::fixtures::assert_config_schedule(BoxType::Iio);
    }

    #[test]
    fn lists_the_units_of_a_slice() {
        let config = test_config(
            Grouping::Spatial,
            Aggregate::Sum,
            vec![
                test_group(0, &[(0, CONTROL)], &[0, 1], &[1]),
                test_group(1, &[(0, CONTROL)], &[0, 1], &[2, 3]),
            ],
        );
        let groups = &config.program.groups;

        let targets = config_targets(&config.program, &slice(1_000, &[0, 1]))
            .into_iter()
            .map(|target| (target.package, target.unit, target.group.index))
            .collect::<Vec<_>>();
        assert_eq!(
            targets,
            vec![
                (0, 1, 0),
                (1, 1, 0),
                (0, 2, 1),
                (0, 3, 1),
                (1, 2, 1),
                (1, 3, 1),
            ]
        );
        assert_eq!(
            config_targets(&config.program, &slice(1_000, &[1]))[0],
            ConfigTarget {
                package: 0,
                unit: 2,
                group: &groups[1],
            }
        );
    }

    #[test]
    fn folds_config_readings_into_cumulative_counts() {
        for aggregate in [Aggregate::Box, Aggregate::Sum] {
            let mut accumulator = CountAccumulator::new(test_config(
                Grouping::Spatial,
                aggregate,
                vec![
                    test_group(0, &[(0, CONTROL), (3, CONTROL)], &[0], &[1, 2]),
                    test_group(1, &[(1, CONTROL)], &[0], &[4]),
                ],
            ));
            let readings = [
                reading(1, 0, &[(0, 10), (3, 7)]),
                // Bits above the 48-bit counter are dropped.
                reading(2, 0, &[(0, (1 << 48) | 5), (3, 0)]),
                reading(4, 1, &[(1, 100)]),
            ];

            // Two samples of one slice each.
            let times = [125, 375, 250].map(Duration::from_millis);
            for _ in 0..2 {
                fold_timed_readings(&mut accumulator, &readings, &times, |raw| {
                    mask_counter(raw, IioUnit::WIDTH)
                })
                .unwrap();
            }
            let counts = accumulator.counts();

            let expected = match aggregate {
                Aggregate::Box => vec![
                    count(CountUnit::Box(1), 0, 0, 20),
                    count(CountUnit::Box(1), 0, 3, 14),
                    count(CountUnit::Box(2), 0, 0, 10),
                    count(CountUnit::Box(2), 0, 3, 0),
                    count(CountUnit::Box(4), 1, 1, 200),
                ],
                Aggregate::Sum => vec![
                    count(CountUnit::Sum, 0, 0, 30),
                    count(CountUnit::Sum, 0, 3, 14),
                    count(CountUnit::Sum, 1, 1, 200),
                ],
            };
            assert_eq!(counts.counts, expected);
            assert_eq!(counts.running, vec![running(0, 0.5), running(1, 0.5)]);
        }
    }

    #[test]
    fn folds_temporal_running_time_per_group() {
        let mut accumulator = CountAccumulator::new(test_config(
            Grouping::Temporal,
            Aggregate::Sum,
            vec![
                test_group(0, &[(0, CONTROL)], &[0], &[2]),
                test_group(1, &[(0, CONTROL)], &[0], &[2]),
            ],
        ));

        for _ in 0..2 {
            for (group, value, ms) in [(0, 3, 250), (1, 4, 500)] {
                fold_timed_readings(
                    &mut accumulator,
                    &[reading(2, group, &[(0, value)])],
                    &[Duration::from_millis(ms)],
                    |raw| mask_counter(raw, IioUnit::WIDTH),
                )
                .unwrap();
            }
        }
        let counts = accumulator.counts();

        assert_eq!(
            counts.counts,
            vec![
                count(CountUnit::Sum, 0, 0, 6),
                count(CountUnit::Sum, 1, 0, 8)
            ]
        );
        assert_eq!(counts.running, vec![running(0, 0.5), running(1, 1.0)]);
    }

    #[test]
    fn rejects_configs_iio_cannot_run() {
        let mut collector = test_collector();
        let valid = || {
            test_config(
                Grouping::Fixed,
                Aggregate::Box,
                vec![test_group(0, &[(3, CONTROL)], &[0], &[2, 5])],
            )
        };
        collector.set_config(Some(valid())).unwrap();

        let mut other_box = valid();
        other_box.program.box_type = BoxType::Irp;
        let mut other_package = valid();
        other_package.program.groups[0].units = BTreeMap::from([(1, BTreeSet::from([2]))]);
        let mut other_unit = valid();
        other_unit.program.groups[0].units = BTreeMap::from([(0, BTreeSet::from([2, 6]))]);
        let mut fifth_counter = valid();
        fifth_counter.program.groups[0].counters[0].slot = CounterSlot::General(4);
        let mut fixed_counter = valid();
        fixed_counter.program.groups[0].counters[0].slot = CounterSlot::Fixed;
        let mut filters = valid();
        filters.program.groups[0].filters = Some(ChaFilters {
            filter0: 0,
            filter1: 0,
        });

        for (config, error) in [
            (other_box, "the iio collector cannot run a config for irp"),
            (
                other_package,
                "iio config 7 group 0: package 1 has no iio boxes",
            ),
            (
                other_unit,
                "iio config 7 group 0: unit 6 does not exist in package 0",
            ),
            (
                fifth_counter,
                "iio config 7 group 0: slot 4 is not one of the 4 general counters",
            ),
            (
                fixed_counter,
                "iio config 7 group 0: slot fixed is not one of the 4 general counters",
            ),
            (filters, "iio config 7 group 0: iio groups take no filters"),
        ] {
            assert_eq!(collector.set_config(Some(config)), Err(error.to_string()));
            // The config set before stays.
            assert_eq!(collector.config.as_ref().unwrap().config(), &valid());
        }
    }

    #[test]
    fn rejects_ambiguous_groups_before_switching_configs() {
        let mut collector = test_collector();
        let temporal = test_config(
            Grouping::Temporal,
            Aggregate::Box,
            vec![
                test_group(0, &[(0, CONTROL)], &[0], &[2]),
                test_group(1, &[(1, CONTROL)], &[0], &[2]),
            ],
        );
        collector.set_config(Some(temporal.clone())).unwrap();
        let mut overlapping = temporal.clone();
        overlapping.program.grouping = Grouping::Spatial;
        let mut duplicate = temporal.clone();
        duplicate.program.groups[1].index = 0;
        let mut repeated = temporal.clone();
        repeated.program.groups[1] = test_group(1, &[(1, CONTROL), (1, CONTROL + 1)], &[0], &[2]);
        for (config, reason) in [
            (overlapping, "package 0 stack 2 assigned twice"),
            (duplicate, "repeats group 0"),
            (repeated, "repeats slot 1"),
        ] {
            let error = collector.set_config(Some(config)).unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert_eq!(collector.config.as_ref().unwrap().config(), &temporal);
        }
    }

    #[test]
    fn setting_a_config_restarts_counts_and_discards_pcie_readings() {
        let scope = test_scope();
        let mut collector = test_collector();
        let config = test_config(
            Grouping::Fixed,
            Aggregate::Box,
            vec![test_group(0, &[(0, CONTROL)], &[0], &[2])],
        );
        let read_pcie = |collector: &mut SkxIioCollector| {
            PCIE.advance(
                &mut collector.packages[0].free_running,
                scope,
                &SkxIioStack::ALL,
                (
                    Instant::now(),
                    vec![0; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT * 2],
                ),
            )
            .unwrap();
        };

        read_pcie(&mut collector);
        collector.set_config(Some(config.clone())).unwrap();
        assert!(collector.has_config());
        assert!(collector.packages[0].free_running.previous.is_none());

        let accumulator = collector.config.as_mut().unwrap();
        accumulator
            .add_count(0, 2, 0, CounterSlot::General(0), 5)
            .unwrap();
        accumulator
            .add_unit_running([(0, 0, 2, Duration::from_secs(1))])
            .unwrap();
        collector.set_config(Some(config)).unwrap();
        let counts = collector.config.as_ref().unwrap().counts();
        assert_eq!(counts.counts, vec![count(CountUnit::Box(2), 0, 0, 0)]);
        assert_eq!(counts.running, vec![running(0, 0.0)]);
        assert_eq!(counts.unit_running.len(), 1);
        assert_eq!(counts.unit_running[0].seconds, 0.0);

        read_pcie(&mut collector);
        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
        assert!(collector.packages[0].free_running.previous.is_none());
    }

    #[test]
    fn samples_no_config_unless_one_is_set() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut collector = test_collector();

        assert_eq!(
            runtime.block_on(collector.sample_config(Duration::from_millis(1), 0)),
            Err("IIO has no PMU config to sample".to_string())
        );
    }

    fn count(unit: CountUnit, group: u8, slot: u8, value: u64) -> UnitCount {
        UnitCount {
            package: 0,
            unit,
            group,
            slot: CounterSlot::General(slot),
            value,
        }
    }

    fn reading(unit: u16, group: u8, slots: &[(u8, u64)]) -> UnitReading {
        UnitReading {
            package: 0,
            unit,
            group,
            counters: slots
                .iter()
                .map(|&(slot, raw)| (CounterSlot::General(slot), raw))
                .collect(),
        }
    }

    fn running(group: u8, seconds: f64) -> GroupRunning {
        GroupRunning {
            package: 0,
            group,
            seconds,
        }
    }

    fn slice(milliseconds: u64, groups: &[usize]) -> ConfigSlice {
        ConfigSlice {
            duration: Duration::from_millis(milliseconds),
            groups: groups.to_vec(),
        }
    }

    fn test_config(
        grouping: Grouping,
        aggregate: Aggregate,
        groups: Vec<ProgrammedGroup>,
    ) -> PmuConfig {
        PmuConfig {
            config_id: 7,
            started_at: SystemTime::UNIX_EPOCH,
            program: ProgrammedBoxType {
                box_type: BoxType::Iio,
                grouping,
                temporal_start: TemporalStart::Precession,
                aggregate,
                groups,
            },
        }
    }

    fn test_group(
        index: u8,
        counters: &[(u8, u64)],
        packages: &[u16],
        units: &[u16],
    ) -> ProgrammedGroup {
        ProgrammedGroup {
            index,
            counters: counters
                .iter()
                .map(|&(slot, control)| ProgrammedCounter {
                    slot: CounterSlot::General(slot),
                    control,
                    labels: EventLabels::new(),
                })
                .collect(),
            filters: None,
            units: packages
                .iter()
                .map(|&package| (package, units.iter().copied().collect()))
                .collect(),
        }
    }

    fn measurement(
        kind: IioEventKind,
        value: u64,
        milliseconds: u64,
    ) -> (IioEventKind, IioEventMeasurement) {
        (
            kind,
            IioEventMeasurement {
                running: Duration::from_millis(milliseconds),
                value,
            },
        )
    }

    fn test_architecture(model: u8) -> Architecture {
        Architecture {
            brand: "test".to_string(),
            family: 6,
            features: crate::arch::ArchitectureFeatures::default(),
            model,
            vendor: "GenuineIntel".to_string(),
        }
    }

    fn test_collector() -> SkxIioCollector {
        SkxIioCollector::from_packages(vec![IioPackage::new(0, test_scope())]).unwrap()
    }

    fn test_scope() -> UncoreScope {
        UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        }
    }

    fn test_stack_scope(scope: UncoreScope, stack: SkxIioStack) -> IioStackScope {
        IioStackScope { scope, stack }
    }
}
