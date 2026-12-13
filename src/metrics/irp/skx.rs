use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use super::controls::StackUnit;
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::msr::Msr;
use crate::metrics::irp::registration::StackLabels;
use crate::metrics::irp::sampling::{
    COUNTER_COUNT as IRP_COUNTER_COUNT, EventGroup, EventSpec, Package, Schedule, StackScope,
};
use crate::metrics::irp::{
    EventMeasurement, pcie_inbound_write_latency_seconds, registration, required_measurement,
};
use crate::metrics::uncore::config;
use crate::metrics::uncore::skx::{SkxIioStack, UncoreScope, uncore_leaders};
use crate::pmu_config::types::{BoxType, CountAccumulator, PmuConfig, UncoreCounts};

const IRP_COUNTER_BASE: u64 = 0x0a59;
const IRP_CONTROL_BASE: u64 = 0x0a5b;
const IRP_UNIT_CONTROL_BASE: u64 = 0x0a58;
const IRP_UNIT_STRIDE: u64 = 0x20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IrpEventKind {
    ClFlush,
    Clockticks,
    CoreRead,
    DemandRead,
    FafInserts,
    FafOccupancy,
    LostFwd,
    PciDcaHint,
    PciItoM,
    PcieReadCurrent,
    ReadForOwnership,
    TotalIrpOccupancy,
    WbMtoI,
    WriteInserts,
}

type IrpEventSpec = EventSpec<IrpEventKind>;
type IrpEventGroup = EventGroup<IrpEventKind>;
type IrpStackScope = StackScope<SkxIioStack>;
type IrpUnit = StackUnit<SkxIioStack>;
type IrpPackage = Package<IrpUnit>;
type IrpScopeLabels = StackLabels;

const SKX_IRP_EVENT_GROUPS: [IrpEventGroup; 7] = [
    IrpEventGroup {
        events: [
            IrpEventSpec::sum(IrpEventKind::PcieReadCurrent, 0x10, 0x01),
            IrpEventSpec::sum(IrpEventKind::CoreRead, 0x10, 0x02),
        ],
    },
    IrpEventGroup {
        events: [
            IrpEventSpec::sum(IrpEventKind::DemandRead, 0x10, 0x04),
            IrpEventSpec::sum(IrpEventKind::ReadForOwnership, 0x10, 0x08),
        ],
    },
    IrpEventGroup {
        events: [
            IrpEventSpec::sum(IrpEventKind::PciItoM, 0x10, 0x10),
            IrpEventSpec::sum(IrpEventKind::PciDcaHint, 0x10, 0x20),
        ],
    },
    IrpEventGroup {
        events: [
            IrpEventSpec::sum(IrpEventKind::WbMtoI, 0x10, 0x40),
            IrpEventSpec::sum(IrpEventKind::ClFlush, 0x10, 0x80),
        ],
    },
    IrpEventGroup {
        events: [
            IrpEventSpec::sum(IrpEventKind::TotalIrpOccupancy, 0x0f, 0x04),
            IrpEventSpec::sum(IrpEventKind::FafOccupancy, 0x19, 0x00),
        ],
    },
    IrpEventGroup {
        events: [
            IrpEventSpec::sum(IrpEventKind::WriteInserts, 0x11, 0x08),
            IrpEventSpec::sum(IrpEventKind::LostFwd, 0x1d, 0x10),
        ],
    },
    IrpEventGroup {
        events: [
            IrpEventSpec::sum(IrpEventKind::FafInserts, 0x18, 0x00),
            IrpEventSpec::sum(IrpEventKind::Clockticks, 0x01, 0x00),
        ],
    },
];

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct IrpScopeMetrics {
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub clflush_bytes_per_second: f64,
    pub core_read_bytes_per_second: f64,
    pub demand_read_bytes_per_second: f64,
    pub faf_occupancy_entries: f64,
    pub pcie_inbound_reads_per_second: f64,
    pub frequency_hz: f64,
    pub io_write_conflict_ratio: f64,
    pub pci_dca_hint_bytes_per_second: f64,
    pub pci_itom_bytes_per_second: f64,
    pub pcie_read_current_bytes_per_second: f64,
    pub read_for_ownership_bytes_per_second: f64,
    pub stack: SkxIioStack,
    pub total_irp_occupancy_entries: f64,
    pub wbmtoi_bytes_per_second: f64,
    pub pcie_inbound_writes_per_second: f64,
    pub pcie_inbound_write_latency_seconds: f64,
}

impl IrpScopeMetrics {
    fn from_measurements(
        stack_scope: IrpStackScope,
        measurements: &BTreeMap<IrpEventKind, EventMeasurement>,
    ) -> Result<Self, String> {
        let clflush = required_measurement(measurements, IrpEventKind::ClFlush)?;
        let clockticks = required_measurement(measurements, IrpEventKind::Clockticks)?;
        let core_read = required_measurement(measurements, IrpEventKind::CoreRead)?;
        let demand_read = required_measurement(measurements, IrpEventKind::DemandRead)?;
        let faf_inserts = required_measurement(measurements, IrpEventKind::FafInserts)?;
        let faf_occupancy = required_measurement(measurements, IrpEventKind::FafOccupancy)?;
        let lost_fwd = required_measurement(measurements, IrpEventKind::LostFwd)?;
        let pci_dca_hint = required_measurement(measurements, IrpEventKind::PciDcaHint)?;
        let pci_itom = required_measurement(measurements, IrpEventKind::PciItoM)?;
        let pcie_read_current = required_measurement(measurements, IrpEventKind::PcieReadCurrent)?;
        let read_for_ownership =
            required_measurement(measurements, IrpEventKind::ReadForOwnership)?;
        let total_irp_occupancy =
            required_measurement(measurements, IrpEventKind::TotalIrpOccupancy)?;
        let wbmtoi = required_measurement(measurements, IrpEventKind::WbMtoI)?;
        let write_inserts = required_measurement(measurements, IrpEventKind::WriteInserts)?;

        Ok(Self {
            scope: stack_scope.scope,
            clflush_bytes_per_second: clflush.bytes_per_second(),
            core_read_bytes_per_second: core_read.bytes_per_second(),
            demand_read_bytes_per_second: demand_read.bytes_per_second(),
            faf_occupancy_entries: faf_occupancy.ratio_to(clockticks),
            pcie_inbound_reads_per_second: faf_inserts.rate(),
            frequency_hz: clockticks.rate(),
            io_write_conflict_ratio: lost_fwd.ratio_to(write_inserts),
            pci_dca_hint_bytes_per_second: pci_dca_hint.bytes_per_second(),
            pci_itom_bytes_per_second: pci_itom.bytes_per_second(),
            pcie_read_current_bytes_per_second: pcie_read_current.bytes_per_second(),
            read_for_ownership_bytes_per_second: read_for_ownership.bytes_per_second(),
            stack: stack_scope.stack,
            total_irp_occupancy_entries: total_irp_occupancy.ratio_to(clockticks),
            wbmtoi_bytes_per_second: wbmtoi.bytes_per_second(),
            pcie_inbound_writes_per_second: write_inserts.rate(),
            pcie_inbound_write_latency_seconds: pcie_inbound_write_latency_seconds(
                total_irp_occupancy,
                faf_occupancy,
                write_inserts,
                clockticks,
            ),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SkxIrpMetrics {
    pub scopes: Vec<IrpScopeMetrics>,
}

#[derive(Debug)]
pub struct SkxIrpCollector {
    config: Option<CountAccumulator>,
    schedule: Schedule<IrpEventGroup>,
    packages: Vec<IrpPackage>,
    topology: config::ConfigTopology<IrpUnit>,
}

impl SkxIrpCollector {
    /// The IRP stacks of each package that PMU configs can program.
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
                .prepare_config(config, BoxType::Irp, IRP_COUNTER_COUNT, "stack")?;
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
            return Err("IRP measure interval must be non-zero".to_string());
        }
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "IRP has no PMU config to sample".to_string())?;
        self.topology.sample(accumulator, interval, cycle).await
    }
}

impl SkxIrpCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let collector = Self::from_packages(discover_packages(architecture.intel_server_model())?)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(packages: Vec<IrpPackage>) -> Result<Self, String> {
        let topology = config::ConfigTopology::from_units(
            "SKX IRP stack",
            packages.iter().map(|p| (p.scope, p.units.as_slice())),
            |unit| unit.stack.id(),
        )?;
        Ok(Self {
            config: None,
            schedule: Schedule::new(&SKX_IRP_EVENT_GROUPS),
            packages,
            topology,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SkxIrpMetrics, String> {
        if interval.is_zero() {
            return Err("IRP measure interval must be non-zero".to_string());
        }

        let scopes = self
            .schedule
            .sample_stacks(
                interval,
                &self.packages,
                |unit| unit.stack,
                IrpUnit::freeze_and_reset,
                IrpUnit::program,
                IrpScopeMetrics::from_measurements,
            )
            .await?;
        Ok(SkxIrpMetrics { scopes })
    }
}

#[derive(Debug)]
pub struct SkxIrpPrometheusMetrics {
    clflush_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    core_read_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    demand_read_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    faf_occupancy_entries: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_inbound_reads_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    frequency_hz: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    io_write_conflict_ratio: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    pci_dca_hint_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    pci_itom_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_read_current_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    read_for_ownership_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    total_irp_occupancy_entries: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    wbmtoi_bytes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_inbound_writes_per_second: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_inbound_write_latency_seconds: Family<IrpScopeLabels, Gauge<f64, AtomicU64>>,
}

impl SkxIrpPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            clflush_bytes_per_second: registration::CLFLUSH.register(registry),
            core_read_bytes_per_second: registration::CORE_READ.register(registry),
            demand_read_bytes_per_second: registration::DEMAND_READ.register(registry),
            faf_occupancy_entries: registration::FAF_OCCUPANCY.register(registry),
            pcie_inbound_reads_per_second: registration::INBOUND_READS.register(registry),
            frequency_hz: registration::FREQUENCY.register(registry),
            io_write_conflict_ratio: registration::LOST_FORWARDS.register(registry),
            pci_dca_hint_bytes_per_second: registration::PCI_DCA_HINT.register(registry),
            pci_itom_bytes_per_second: registration::PCI_ITOM.register(registry),
            pcie_read_current_bytes_per_second: registration::PCIE_READ_CURRENT.register(registry),
            read_for_ownership_bytes_per_second: registration::READ_FOR_OWNERSHIP
                .register(registry),
            total_irp_occupancy_entries: registration::TOTAL_OCCUPANCY.register(registry),
            wbmtoi_bytes_per_second: registration::WBMTOI.register(registry),
            pcie_inbound_writes_per_second: registration::INBOUND_WRITES.register(registry),
            pcie_inbound_write_latency_seconds: registration::WRITE_LATENCY.register(registry),
        }
    }

    pub fn update(&self, metrics: SkxIrpMetrics) {
        for scope in metrics.scopes {
            let labels = IrpScopeLabels::from_scope(scope.scope, scope.stack.label());

            self.clflush_bytes_per_second
                .get_or_create(&labels)
                .set(scope.clflush_bytes_per_second);
            self.core_read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.core_read_bytes_per_second);
            self.demand_read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.demand_read_bytes_per_second);
            self.faf_occupancy_entries
                .get_or_create(&labels)
                .set(scope.faf_occupancy_entries);
            self.pcie_inbound_reads_per_second
                .get_or_create(&labels)
                .set(scope.pcie_inbound_reads_per_second);
            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.io_write_conflict_ratio
                .get_or_create(&labels)
                .set(scope.io_write_conflict_ratio);
            self.pci_dca_hint_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pci_dca_hint_bytes_per_second);
            self.pci_itom_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pci_itom_bytes_per_second);
            self.pcie_read_current_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pcie_read_current_bytes_per_second);
            self.read_for_ownership_bytes_per_second
                .get_or_create(&labels)
                .set(scope.read_for_ownership_bytes_per_second);
            self.total_irp_occupancy_entries
                .get_or_create(&labels)
                .set(scope.total_irp_occupancy_entries);
            self.wbmtoi_bytes_per_second
                .get_or_create(&labels)
                .set(scope.wbmtoi_bytes_per_second);
            self.pcie_inbound_writes_per_second
                .get_or_create(&labels)
                .set(scope.pcie_inbound_writes_per_second);
            self.pcie_inbound_write_latency_seconds
                .get_or_create(&labels)
                .set(scope.pcie_inbound_write_latency_seconds);
        }
    }
}

impl IrpPackage {
    fn new(cpu: u32, scope: UncoreScope) -> Self {
        let units = SkxIioStack::ALL
            .into_iter()
            .map(|stack| IrpUnit {
                cpu,
                stack,
                unit_control: irp_unit_control_offset(stack),
                controls: std::array::from_fn(|i| irp_control_offset(stack, i)),
                counters: std::array::from_fn(|i| irp_counter_offset(stack, i)),
            })
            .collect();

        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

fn discover_packages(model: IntelServerCpuModel) -> Result<Vec<IrpPackage>, String> {
    if !matches!(model, IntelServerCpuModel::SkylakeXeon) {
        return Err(format!("IRP collection is not supported for {model:?}"));
    }

    let leaders = uncore_leaders()?;
    let packages = leaders
        .into_iter()
        .map(|leader| IrpPackage::new(leader.cpu, leader.scope))
        .collect::<Vec<_>>();

    if packages.is_empty() {
        return Err("failed to discover any IRP packages".to_string());
    }

    Ok(packages)
}

fn irp_control_offset(stack: SkxIioStack, counter_index: usize) -> u64 {
    irp_unit_offset(IRP_CONTROL_BASE, stack) + counter_index as u64
}

fn irp_counter_offset(stack: SkxIioStack, counter_index: usize) -> u64 {
    irp_unit_offset(IRP_COUNTER_BASE, stack) + counter_index as u64
}

fn irp_unit_control_offset(stack: SkxIioStack) -> u64 {
    irp_unit_offset(IRP_UNIT_CONTROL_BASE, stack)
}

fn irp_unit_offset(base: u64, stack: SkxIioStack) -> u64 {
    base + IRP_UNIT_STRIDE * stack.id() as u64
}

fn probe_writable_msrs(packages: &[IrpPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::metal::arch::skx::pmon;
    use crate::metrics::uncore::config::{
        ConfigBox, ConfigSlice, UnitReading, config_schedule, fold_timed_readings,
    };
    use crate::pmu_config::types::{
        Aggregate, ChaFilters, CountUnit, CounterSlot, EventLabels, GroupRunning, Grouping,
        ProgrammedBoxType, ProgrammedCounter, ProgrammedGroup, TemporalStart, UnitCount,
    };

    const CONTROL: u64 = 0x50_0001;

    #[test]
    fn computes_irp_metrics() {
        let scope = test_scope();
        let scope_metrics = IrpScopeMetrics::from_measurements(
            test_stack_scope(scope, SkxIioStack::Pcie0),
            &BTreeMap::from([
                measurement(IrpEventKind::ClFlush, 100, 100),
                measurement(IrpEventKind::Clockticks, 1_000, 100),
                measurement(IrpEventKind::CoreRead, 200, 100),
                measurement(IrpEventKind::DemandRead, 300, 100),
                measurement(IrpEventKind::FafInserts, 250, 100),
                measurement(IrpEventKind::FafOccupancy, 200, 100),
                measurement(IrpEventKind::LostFwd, 150, 100),
                measurement(IrpEventKind::PciDcaHint, 400, 100),
                measurement(IrpEventKind::PciItoM, 200, 100),
                measurement(IrpEventKind::PcieReadCurrent, 300, 100),
                measurement(IrpEventKind::ReadForOwnership, 400, 100),
                measurement(IrpEventKind::TotalIrpOccupancy, 500, 100),
                measurement(IrpEventKind::WbMtoI, 500, 100),
                measurement(IrpEventKind::WriteInserts, 600, 100),
            ]),
        )
        .unwrap();

        assert_eq!(scope_metrics.clflush_bytes_per_second, 64_000.0);
        assert_eq!(scope_metrics.core_read_bytes_per_second, 128_000.0);
        assert_eq!(scope_metrics.demand_read_bytes_per_second, 192_000.0);
        assert_eq!(scope_metrics.faf_occupancy_entries, 0.2);
        assert_eq!(scope_metrics.pcie_inbound_reads_per_second, 2_500.0);
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(scope_metrics.io_write_conflict_ratio, 0.25);
        assert_eq!(scope_metrics.pci_dca_hint_bytes_per_second, 256_000.0);
        assert_eq!(scope_metrics.pci_itom_bytes_per_second, 128_000.0);
        assert_eq!(scope_metrics.pcie_read_current_bytes_per_second, 192_000.0);
        assert_eq!(scope_metrics.read_for_ownership_bytes_per_second, 256_000.0);
        assert_eq!(scope_metrics.stack, SkxIioStack::Pcie0);
        assert_eq!(scope_metrics.total_irp_occupancy_entries, 0.5);
        assert_eq!(scope_metrics.wbmtoi_bytes_per_second, 320_000.0);
        assert_eq!(scope_metrics.pcie_inbound_writes_per_second, 6_000.0);
        assert_eq!(scope_metrics.pcie_inbound_write_latency_seconds, 0.00005);
    }

    #[test]
    fn keeps_fractional_counts_for_conflicts_occupancy_and_write_latency() {
        let ms = Duration::from_millis;
        let stack = test_stack_scope(test_scope(), SkxIioStack::Pcie0);
        let mut measurements = BTreeMap::new();
        for (group, _) in test_collector().schedule.slices(ms(100)) {
            let (counters, running) = match group.events[0].kind {
                IrpEventKind::WriteInserts => ([2, 1], ms(15)),
                IrpEventKind::TotalIrpOccupancy => ([2, 1], ms(30)),
                IrpEventKind::FafInserts => ([1, 4], ms(20)),
                _ => ([3, 0], ms(400)),
            };
            group.record(&mut measurements, counters, ms(100), running);
        }
        let metrics = IrpScopeMetrics::from_measurements(stack, &measurements).unwrap();
        assert_eq!(metrics.io_write_conflict_ratio, 0.5);
        assert_eq!(metrics.pcie_read_current_bytes_per_second, 480.0);
        assert!((metrics.total_irp_occupancy_entries - 1.0 / 3.0).abs() < 1e-12);
        assert!((metrics.pcie_inbound_write_latency_seconds - 0.00125).abs() < 1e-12);

        measurements
            .get_mut(&IrpEventKind::FafOccupancy)
            .unwrap()
            .value = 3;
        let metrics = IrpScopeMetrics::from_measurements(stack, &measurements).unwrap();
        assert_eq!(metrics.pcie_inbound_write_latency_seconds, 0.0);
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector();

        assert_eq!(
            collector.schedule.scheduled_groups(Duration::from_secs(1)),
            SKX_IRP_EVENT_GROUPS
                .into_iter()
                .chain(SKX_IRP_EVENT_GROUPS)
                .collect::<Vec<_>>()
        );

        collector.schedule.rotate();
        let mut expected = SKX_IRP_EVENT_GROUPS.to_vec();
        expected.rotate_left(1);
        assert_eq!(
            collector
                .schedule
                .scheduled_groups(Duration::from_millis(100)),
            expected
        );
    }

    #[test]
    fn uses_full_skx_irp_stack_address_map() {
        assert_eq!(irp_unit_control_offset(SkxIioStack::CbdmaDmi), 0x0a58);
        assert_eq!(irp_counter_offset(SkxIioStack::CbdmaDmi, 0), 0x0a59);
        assert_eq!(irp_control_offset(SkxIioStack::CbdmaDmi, 0), 0x0a5b);

        assert_eq!(irp_unit_control_offset(SkxIioStack::Pcie0), 0x0a78);
        assert_eq!(irp_unit_control_offset(SkxIioStack::Mcp1), 0x0af8);
        assert_eq!(irp_counter_offset(SkxIioStack::Mcp1, 1), 0x0afa);
        assert_eq!(irp_control_offset(SkxIioStack::Mcp1, 1), 0x0afc);
    }

    #[test]
    fn uses_skx_irp_event_encodings() {
        assert_event(IrpEventKind::PcieReadCurrent, 0x10, 0x01);
        assert_event(IrpEventKind::CoreRead, 0x10, 0x02);
        assert_event(IrpEventKind::DemandRead, 0x10, 0x04);
        assert_event(IrpEventKind::ReadForOwnership, 0x10, 0x08);
        assert_event(IrpEventKind::PciItoM, 0x10, 0x10);
        assert_event(IrpEventKind::PciDcaHint, 0x10, 0x20);
        assert_event(IrpEventKind::WbMtoI, 0x10, 0x40);
        assert_event(IrpEventKind::ClFlush, 0x10, 0x80);
        assert_event(IrpEventKind::TotalIrpOccupancy, 0x0f, 0x04);
        assert_event(IrpEventKind::FafOccupancy, 0x19, 0x00);
        assert_event(IrpEventKind::WriteInserts, 0x11, 0x08);
        assert_event(IrpEventKind::LostFwd, 0x1d, 0x10);
        assert_event(IrpEventKind::FafInserts, 0x18, 0x00);
        assert_event(IrpEventKind::Clockticks, 0x01, 0x00);
    }

    #[test]
    fn addresses_config_units_by_package_and_stack_id() {
        let collector = SkxIrpCollector::from_packages(vec![
            IrpPackage::new(0, test_scope()),
            IrpPackage::new(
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
                SkxIrpCollector::from_packages(vec![IrpPackage::new(4, a), IrpPackage::new(9, b)])
                    .map(|collector| collector.topology)
            },
            |unit| unit.cpu,
        );
    }

    #[test]
    fn programs_default_groups_after_reset_on_stack_2() {
        let unit = test_collector().topology.get(0, 2).unwrap();
        assert_eq!(IrpUnit::WIDTH, 48);
        assert_eq!(unit.counters, [0x0a99, 0x0a9a]);
        assert_eq!(unit.reset_write(), (0x0a98, 0x30103));
        assert_eq!(
            SKX_IRP_EVENT_GROUPS.map(|group| unit.program_writes(group).collect::<Vec<_>>()),
            [
                [(0x0a9b, 0x52_0110), (0x0a9c, 0x52_0210)],
                [(0x0a9b, 0x52_0410), (0x0a9c, 0x52_0810)],
                [(0x0a9b, 0x52_1010), (0x0a9c, 0x52_2010)],
                [(0x0a9b, 0x52_4010), (0x0a9c, 0x52_8010)],
                [(0x0a9b, 0x52_040f), (0x0a9c, 0x52_0019)],
                [(0x0a9b, 0x52_0811), (0x0a9c, 0x52_101d)],
                [(0x0a9b, 0x52_0018), (0x0a9c, 0x52_0001)],
            ]
        );
    }

    #[test]
    fn writes_config_group_on_stack_2() {
        // Write inserts: event 0x11, umask 0x08.
        let control = u64::from(pmon::counter_control_without_reset(0x11, 0x08, true));
        assert_eq!(control, 0x50_0811);
        let group = test_group(0, &[(1, control)], &[0], &[2]);

        let unit = test_collector().topology.get(0, 2).unwrap();
        assert_eq!(
            unit.config_writes(&group).collect::<Vec<_>>(),
            vec![(0x0a98, 0x3_0103), (0x0a9b, 0), (0x0a9c, 0x52_0811)]
        );
    }

    #[test]
    fn schedules_irp_config_slices() {
        let interval = Duration::from_millis(1_500);
        let fixed = test_config(
            Grouping::Fixed,
            Aggregate::Sum,
            vec![test_group(0, &[(0, CONTROL), (1, CONTROL)], &[0], &[0, 5])],
        );
        assert_eq!(
            config_schedule(&fixed.program, interval, 0),
            vec![slice(1_500, &[0])]
        );

        let spatial = test_config(
            Grouping::Spatial,
            Aggregate::Sum,
            vec![
                test_group(0, &[(0, CONTROL)], &[0], &[1]),
                test_group(1, &[(1, CONTROL)], &[0], &[2]),
                test_group(2, &[(0, CONTROL)], &[0], &[3, 4]),
            ],
        );
        assert_eq!(
            config_schedule(&spatial.program, interval, 0),
            vec![slice(1_500, &[0, 1, 2])]
        );

        let mut temporal = spatial;
        temporal.program.grouping = Grouping::Temporal;
        for group in &mut temporal.program.groups {
            group.units = BTreeMap::from([(0, BTreeSet::from([2]))]);
        }
        // At most 100 ms per slice: 5 rounds of the 3 groups.
        assert_eq!(
            config_schedule(&temporal.program, interval, 0),
            [0, 1, 2]
                .repeat(5)
                .into_iter()
                .map(|group| slice(100, &[group]))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn folds_irp_config_readings_into_cumulative_counts() {
        let max = (1 << 48) - 1;
        for aggregate in [Aggregate::Box, Aggregate::Sum] {
            let mut accumulator = CountAccumulator::new(test_config(
                Grouping::Fixed,
                aggregate,
                vec![test_group(
                    0,
                    &[(0, CONTROL), (1, CONTROL)],
                    &[0, 1],
                    &[1, 2],
                )],
            ));
            let readings = [
                reading(0, 1, 0, &[(0, 10), (1, 1)]),
                // Bits above the 48-bit counter are dropped.
                reading(0, 2, 0, &[(0, (1 << 48) | 5), (1, 2)]),
                reading(1, 1, 0, &[(0, 100), (1, u64::MAX)]),
                reading(1, 2, 0, &[(0, 0), (1, 0)]),
            ];

            // Two samples of one slice each.
            let times = [125, 375, 250, 250].map(Duration::from_millis);
            for _ in 0..2 {
                fold_timed_readings(&mut accumulator, &readings, &times, mask_irp_counter).unwrap();
            }
            let counts = accumulator.counts();

            let expected = match aggregate {
                Aggregate::Box => vec![
                    count(0, CountUnit::Box(1), 0, 20),
                    count(0, CountUnit::Box(1), 1, 2),
                    count(0, CountUnit::Box(2), 0, 10),
                    count(0, CountUnit::Box(2), 1, 4),
                    count(1, CountUnit::Box(1), 0, 200),
                    count(1, CountUnit::Box(1), 1, 2 * max),
                    count(1, CountUnit::Box(2), 0, 0),
                    count(1, CountUnit::Box(2), 1, 0),
                ],
                Aggregate::Sum => vec![
                    count(0, CountUnit::Sum, 0, 30),
                    count(0, CountUnit::Sum, 1, 6),
                    count(1, CountUnit::Sum, 0, 200),
                    count(1, CountUnit::Sum, 1, 2 * max),
                ],
            };
            assert_eq!(counts.counts, expected);
            assert_eq!(counts.running, vec![running(0, 0, 0.5), running(1, 0, 0.5)]);
            if aggregate == Aggregate::Box {
                assert_eq!(
                    counts
                        .unit_running
                        .iter()
                        .map(|t| (t.package, t.unit, t.seconds))
                        .collect::<Vec<_>>(),
                    [(0, 1, 0.25), (0, 2, 0.75), (1, 1, 0.5), (1, 2, 0.5)]
                );
            } else {
                assert!(counts.unit_running.is_empty());
            }
        }
    }

    #[test]
    fn folds_irp_temporal_running_time_per_group() {
        let mut accumulator = CountAccumulator::new(test_config(
            Grouping::Temporal,
            Aggregate::Box,
            vec![
                test_group(0, &[(0, CONTROL)], &[0, 1], &[2]),
                test_group(1, &[(1, CONTROL)], &[0, 1], &[2]),
            ],
        ));

        for _ in 0..2 {
            fold_timed_readings(
                &mut accumulator,
                &[reading(0, 2, 0, &[(0, 3)]), reading(1, 2, 0, &[(0, 1)])],
                &[Duration::from_millis(250); 2],
                mask_irp_counter,
            )
            .unwrap();
            fold_timed_readings(
                &mut accumulator,
                &[reading(0, 2, 1, &[(1, 4)]), reading(1, 2, 1, &[(1, 0)])],
                &[Duration::from_millis(500); 2],
                mask_irp_counter,
            )
            .unwrap();
        }
        let counts = accumulator.counts();

        assert_eq!(
            counts
                .counts
                .iter()
                .map(|count| (count.package, count.group, count.value))
                .collect::<Vec<_>>(),
            vec![(0, 0, 6), (0, 1, 8), (1, 0, 2), (1, 1, 0)]
        );
        assert_eq!(
            counts.running,
            vec![
                running(0, 0, 0.5),
                running(0, 1, 1.0),
                running(1, 0, 0.5),
                running(1, 1, 1.0),
            ]
        );
    }

    #[test]
    fn rejects_configs_irp_cannot_run() {
        let mut collector = test_collector();
        let valid = || {
            test_config(
                Grouping::Fixed,
                Aggregate::Box,
                vec![test_group(0, &[(1, CONTROL)], &[0], &[2, 5])],
            )
        };
        collector.set_config(Some(valid())).unwrap();

        let empty = test_config(Grouping::Temporal, Aggregate::Box, Vec::new());
        let mut other_box = valid();
        other_box.program.box_type = BoxType::Iio;
        let mut other_package = valid();
        other_package.program.groups[0].units = BTreeMap::from([(1, BTreeSet::from([2]))]);
        let mut other_unit = valid();
        other_unit.program.groups[0].units = BTreeMap::from([(0, BTreeSet::from([2, 6]))]);
        let mut third_counter = valid();
        third_counter.program.groups[0].counters[0].slot = CounterSlot::General(2);
        let mut fixed_counter = valid();
        fixed_counter.program.groups[0].counters[0].slot = CounterSlot::Fixed;
        let mut filters = valid();
        filters.program.groups[0].filters = Some(ChaFilters {
            filter0: 0,
            filter1: 0,
        });

        for (config, error) in [
            (empty, "IRP config has no groups"),
            (other_box, "the irp collector cannot run a config for iio"),
            (
                other_package,
                "irp config 7 group 0: package 1 has no irp boxes",
            ),
            (
                other_unit,
                "irp config 7 group 0: unit 6 does not exist in package 0",
            ),
            (
                third_counter,
                "irp config 7 group 0: slot 2 is not one of the 2 general counters",
            ),
            (
                fixed_counter,
                "irp config 7 group 0: slot fixed is not one of the 2 general counters",
            ),
            (filters, "irp config 7 group 0: irp groups take no filters"),
        ] {
            assert_eq!(collector.set_config(Some(config)), Err(error.to_string()));
            // The config set before stays.
            assert_eq!(collector.config.as_ref().unwrap().config(), &valid());
        }
    }

    #[test]
    fn rejects_reused_stacks_and_slots_in_one_slice_before_replacing_counts() {
        let mut collector = test_collector();
        let mut program = test_config(
            Grouping::Temporal,
            Aggregate::Box,
            vec![
                test_group(0, &[(0, CONTROL)], &[0], &[2]),
                test_group(1, &[(1, CONTROL)], &[0], &[2]),
            ],
        );
        // Reusing the same stack in different slices is valid.
        collector.set_config(Some(program.clone())).unwrap();
        let accumulator = collector.config.as_mut().unwrap();
        fold_timed_readings(
            accumulator,
            &[reading(0, 2, 1, &[(1, 7)])],
            &[Duration::from_millis(15)],
            mask_irp_counter,
        )
        .unwrap();
        let previous = accumulator.counts();

        for (empty, reason) in [
            (Vec::new(), "no groups"),
            (vec![test_group(0, &[], &[0], &[2])], "no counters"),
            (
                vec![test_group(0, &[(0, CONTROL)], &[], &[2])],
                "no packages",
            ),
            (vec![test_group(0, &[(0, CONTROL)], &[0], &[])], "no stacks"),
        ] {
            let invalid = test_config(Grouping::Fixed, Aggregate::Box, empty);
            let error = collector.set_config(Some(invalid)).unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert_eq!(collector.config.as_ref().unwrap().counts(), previous);
        }

        let mut overlapping = program.clone();
        overlapping.program.grouping = Grouping::Spatial;
        let error = collector.set_config(Some(overlapping)).unwrap_err();
        assert!(error.contains("package 0 stack 2"), "{error}");
        assert_eq!(collector.config.as_ref().unwrap().counts(), previous);

        program.program.groups[1] = test_group(1, &[(1, CONTROL), (1, CONTROL)], &[0], &[2]);
        let error = collector.set_config(Some(program)).unwrap_err();
        assert!(
            error.contains("package 0 group 1 unit 2 repeats slot 1"),
            "{error}"
        );
        assert_eq!(collector.config.as_ref().unwrap().counts(), previous);
    }

    #[test]
    fn setting_a_config_restarts_counts() {
        let mut collector = test_collector();
        let config = test_config(
            Grouping::Fixed,
            Aggregate::Box,
            vec![test_group(0, &[(0, CONTROL)], &[0], &[2])],
        );

        collector.set_config(Some(config.clone())).unwrap();
        assert!(collector.has_config());
        let accumulator = collector.config.as_mut().unwrap();
        accumulator
            .add_count(0, 2, 0, CounterSlot::General(0), 5)
            .unwrap();
        accumulator
            .add_unit_running([(0, 0, 2, Duration::from_secs(1))])
            .unwrap();

        collector.set_config(Some(config)).unwrap();
        let counts = collector.config.as_ref().unwrap().counts();
        assert_eq!(counts.counts, vec![count(0, CountUnit::Box(2), 0, 0)]);
        assert_eq!(counts.running, vec![running(0, 0, 0.0)]);
        assert_eq!(counts.unit_running[0].seconds, 0.0);

        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
    }

    #[test]
    fn samples_no_config_unless_one_is_set() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut collector = test_collector();

        assert_eq!(
            runtime.block_on(collector.sample_config(Duration::from_millis(1), 0)),
            Err("IRP has no PMU config to sample".to_string())
        );
    }

    fn assert_event(kind: IrpEventKind, event: u8, umask: u8) {
        let event_spec = SKX_IRP_EVENT_GROUPS
            .iter()
            .flat_map(|group| group.events)
            .find(|event_spec| event_spec.kind == kind)
            .unwrap();

        assert_eq!(event_spec.event, event);
        assert_eq!(event_spec.umask, umask);
    }

    fn measurement(
        kind: IrpEventKind,
        value: u64,
        milliseconds: u64,
    ) -> (IrpEventKind, EventMeasurement) {
        (
            kind,
            EventMeasurement {
                enabled: Duration::from_millis(milliseconds),
                running: Duration::from_millis(milliseconds),
                value,
            },
        )
    }

    fn mask_irp_counter(counter: u64) -> u64 {
        crate::metrics::uncore::skx::mask_counter(counter, IrpUnit::WIDTH)
    }

    fn count(package: u16, unit: CountUnit, slot: u8, value: u64) -> UnitCount {
        UnitCount {
            package,
            unit,
            group: 0,
            slot: CounterSlot::General(slot),
            value,
        }
    }

    fn reading(package: u16, unit: u16, group: u8, slots: &[(u8, u64)]) -> UnitReading {
        UnitReading {
            package,
            unit,
            group,
            counters: slots
                .iter()
                .map(|&(slot, raw)| (CounterSlot::General(slot), raw))
                .collect(),
        }
    }

    fn running(package: u16, group: u8, seconds: f64) -> GroupRunning {
        GroupRunning {
            package,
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
                box_type: BoxType::Irp,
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

    fn test_collector() -> SkxIrpCollector {
        SkxIrpCollector::from_packages(vec![IrpPackage::new(0, test_scope())]).unwrap()
    }

    fn test_scope() -> UncoreScope {
        UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        }
    }

    fn test_stack_scope(scope: UncoreScope, stack: SkxIioStack) -> IrpStackScope {
        IrpStackScope { scope, stack }
    }
}
