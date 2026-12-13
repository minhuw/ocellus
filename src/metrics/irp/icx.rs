use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::controls::StackUnit;
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::msr::Msr;
use crate::metrics::irp::EventMeasurement;
use crate::metrics::irp::registration::{self, StackLabels};
use crate::metrics::irp::sampling::{
    COUNTER_COUNT, EventGroup, EventSpec, Package, Schedule, StackScope,
};
use crate::metrics::irp::stack::{StackEvent, StackGauge, StackGauges, StackMetrics};
use crate::metrics::uncore::config;
pub use crate::metrics::uncore::skx::UncoreScope as IcxUncoreScope;
use crate::metrics::uncore::skx::uncore_leaders;
use crate::pmu_config::types::{BoxType, CountAccumulator, PmuConfig, UncoreCounts};

const ICX_IRP_COUNTER_OFFSET: u64 = 0x0001;
const ICX_IRP_CONTROL_OFFSET: u64 = 0x0003;
const ICX_IRP_UNIT_CONTROL_OFFSETS: [u64; 6] = [0x0a4a, 0x0a6a, 0x0a8a, 0x0ada, 0x0afa, 0x0b1a];

const ICX_IRP_STACKS: [IcxIrpStack; 6] = [
    IcxIrpStack::new(0, "pcie0"),
    IcxIrpStack::new(1, "pcie1"),
    IcxIrpStack::new(2, "mcp"),
    IcxIrpStack::new(3, "pcie2"),
    IcxIrpStack::new(4, "pcie3"),
    IcxIrpStack::new(5, "cbdma_dmi"),
];

const ICX_IRP_EVENT_GROUPS: [IcxIrpEventGroup; 7] = [
    IcxIrpEventGroup {
        events: [
            IcxIrpEventSpec::sum(IcxIrpEventKind::PcieReadCurrent, 0x10, 0x01),
            IcxIrpEventSpec::sum(IcxIrpEventKind::ReadForOwnership, 0x10, 0x08),
        ],
    },
    IcxIrpEventGroup {
        events: [
            IcxIrpEventSpec::sum(IcxIrpEventKind::PciItoM, 0x10, 0x10),
            IcxIrpEventSpec::sum(IcxIrpEventKind::WbMtoI, 0x10, 0x40),
        ],
    },
    IcxIrpEventGroup {
        events: [
            IcxIrpEventSpec::sum(IcxIrpEventKind::ClFlush, 0x10, 0x80),
            IcxIrpEventSpec::sum(IcxIrpEventKind::TotalIrpOccupancy, 0x0f, 0x04),
        ],
    },
    IcxIrpEventGroup {
        events: [
            IcxIrpEventSpec::sum(IcxIrpEventKind::FafOccupancy, 0x19, 0x00),
            IcxIrpEventSpec::sum(IcxIrpEventKind::WriteInserts, 0x11, 0x08),
        ],
    },
    IcxIrpEventGroup {
        events: [
            IcxIrpEventSpec::sum(IcxIrpEventKind::LostFwd, 0x1f, 0x10),
            IcxIrpEventSpec::sum(IcxIrpEventKind::FafInserts, 0x18, 0x00),
        ],
    },
    IcxIrpEventGroup {
        events: [
            IcxIrpEventSpec::sum(IcxIrpEventKind::AllHitM, 0x12, 0x78),
            IcxIrpEventSpec::sum(IcxIrpEventKind::Clockticks, 0x01, 0x00),
        ],
    },
    IcxIrpEventGroup {
        events: [
            IcxIrpEventSpec::sum(IcxIrpEventKind::FafFull, 0x17, 0x00),
            IcxIrpEventSpec::sum(IcxIrpEventKind::Clockticks, 0x01, 0x00),
        ],
    },
];

const ICX_IRP_SPEC: IcxIrpSpec = IcxIrpSpec {
    counter_offset: ICX_IRP_COUNTER_OFFSET,
    control_offset: ICX_IRP_CONTROL_OFFSET,
    event_groups: &ICX_IRP_EVENT_GROUPS,
    name: "Ice Lake",
    stacks: &ICX_IRP_STACKS,
    unit_control_offsets: &ICX_IRP_UNIT_CONTROL_OFFSETS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IcxIrpEventKind {
    AllHitM,
    ClFlush,
    Clockticks,
    FafFull,
    FafInserts,
    FafOccupancy,
    LostFwd,
    PciItoM,
    PcieReadCurrent,
    ReadForOwnership,
    TotalIrpOccupancy,
    WbMtoI,
    WriteInserts,
}

impl From<StackEvent> for IcxIrpEventKind {
    fn from(event: StackEvent) -> Self {
        match event {
            StackEvent::AllHitM => Self::AllHitM,
            StackEvent::Clockticks => Self::Clockticks,
            StackEvent::FafFull => Self::FafFull,
            StackEvent::FafInserts => Self::FafInserts,
            StackEvent::FafOccupancy => Self::FafOccupancy,
            StackEvent::LostFwd => Self::LostFwd,
            StackEvent::TotalIrpOccupancy => Self::TotalIrpOccupancy,
            StackEvent::WriteInserts => Self::WriteInserts,
        }
    }
}

pub type IcxIrpEventSpec = EventSpec<IcxIrpEventKind>;
pub type IcxIrpEventGroup = EventGroup<IcxIrpEventKind>;
type IcxIrpUnit = StackUnit<IcxIrpStack>;
type IcxIrpPackage = Package<IcxIrpUnit>;
type IcxIrpStackScope = StackScope<IcxIrpStack>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IcxIrpStack {
    id: usize,
    label: &'static str,
}

impl IcxIrpStack {
    pub const fn new(id: usize, label: &'static str) -> Self {
        Self { id, label }
    }

    pub const fn id(self) -> usize {
        self.id
    }

    pub const fn label(self) -> &'static str {
        self.label
    }
}

impl serde::Serialize for IcxIrpStack {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.label())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IcxIrpSpec {
    pub counter_offset: u64,
    pub control_offset: u64,
    pub event_groups: &'static [IcxIrpEventGroup],
    pub name: &'static str,
    pub stacks: &'static [IcxIrpStack],
    pub unit_control_offsets: &'static [u64],
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct IcxIrpScopeMetrics {
    #[serde(flatten)]
    pub scope: IcxUncoreScope,
    pub all_hit_m_snoop_responses_per_second: f64,
    pub clflush_bytes_per_second: f64,
    pub faf_full_ratio: f64,
    pub faf_occupancy_entries: f64,
    pub pcie_inbound_reads_per_second: f64,
    pub frequency_hz: f64,
    pub io_write_conflict_ratio: f64,
    pub pci_itom_bytes_per_second: f64,
    pub pcie_read_current_bytes_per_second: f64,
    pub read_for_ownership_bytes_per_second: f64,
    pub stack: IcxIrpStack,
    pub total_irp_occupancy_entries: f64,
    pub wbmtoi_bytes_per_second: f64,
    pub pcie_inbound_writes_per_second: f64,
    pub pcie_inbound_write_latency_seconds: f64,
}

impl IcxIrpScopeMetrics {
    fn from_measurements(
        stack_scope: IcxIrpStackScope,
        measurements: &BTreeMap<IcxIrpEventKind, EventMeasurement>,
    ) -> Result<Self, String> {
        let common = StackMetrics::from_measurements(stack_scope, measurements)?;
        let bandwidth = |kind| {
            measurements
                .get(&kind)
                .copied()
                .unwrap_or_default()
                .bytes_per_second()
        };
        Ok(Self {
            scope: common.scope,
            stack: common.stack,
            all_hit_m_snoop_responses_per_second: common.all_hit_m_snoop_responses_per_second,
            faf_full_ratio: common.faf_full_ratio,
            faf_occupancy_entries: common.faf_occupancy_entries,
            pcie_inbound_reads_per_second: common.pcie_inbound_reads_per_second,
            frequency_hz: common.frequency_hz,
            io_write_conflict_ratio: common.io_write_conflict_ratio,
            total_irp_occupancy_entries: common.total_irp_occupancy_entries,
            pcie_inbound_writes_per_second: common.pcie_inbound_writes_per_second,
            pcie_inbound_write_latency_seconds: common.pcie_inbound_write_latency_seconds,
            clflush_bytes_per_second: bandwidth(IcxIrpEventKind::ClFlush),
            pci_itom_bytes_per_second: bandwidth(IcxIrpEventKind::PciItoM),
            pcie_read_current_bytes_per_second: bandwidth(IcxIrpEventKind::PcieReadCurrent),
            read_for_ownership_bytes_per_second: bandwidth(IcxIrpEventKind::ReadForOwnership),
            wbmtoi_bytes_per_second: bandwidth(IcxIrpEventKind::WbMtoI),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct IcxIrpMetrics {
    pub scopes: Vec<IcxIrpScopeMetrics>,
}

impl From<IcxIrpScopeMetrics> for StackMetrics<IcxIrpStack> {
    fn from(scope: IcxIrpScopeMetrics) -> Self {
        Self {
            scope: scope.scope,
            stack: scope.stack,
            all_hit_m_snoop_responses_per_second: scope.all_hit_m_snoop_responses_per_second,
            faf_full_ratio: scope.faf_full_ratio,
            faf_occupancy_entries: scope.faf_occupancy_entries,
            pcie_inbound_reads_per_second: scope.pcie_inbound_reads_per_second,
            frequency_hz: scope.frequency_hz,
            io_write_conflict_ratio: scope.io_write_conflict_ratio,
            total_irp_occupancy_entries: scope.total_irp_occupancy_entries,
            pcie_inbound_writes_per_second: scope.pcie_inbound_writes_per_second,
            pcie_inbound_write_latency_seconds: scope.pcie_inbound_write_latency_seconds,
        }
    }
}

#[derive(Debug)]
pub struct IcxIrpCollector {
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    schedule: Schedule<IcxIrpEventGroup>,
    packages: Vec<IcxIrpPackage>,
    topology: config::ConfigTopology<IcxIrpUnit>,
}

impl IcxIrpCollector {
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
        self.config = self
            .topology
            .prepare_config(config, BoxType::Irp, COUNTER_COUNT, "stack")?;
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
            return Err(format!(
                "{} IRP measure interval must be non-zero",
                ICX_IRP_SPEC.name
            ));
        }
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "IRP has no PMU config to sample".to_string())?;
        self.topology.sample(accumulator, interval, cycle).await
    }

    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        if !matches!(model, IntelServerCpuModel::IceLakeXeon) {
            return Err(format!(
                "Ice Lake IRP collection is not supported for {model:?}"
            ));
        }

        let collector = Self::from_packages(discover_packages(ICX_IRP_SPEC)?)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(packages: Vec<IcxIrpPackage>) -> Result<Self, String> {
        let topology = config::ConfigTopology::from_units(
            "Ice Lake IRP stack",
            packages.iter().map(|p| (p.scope, p.units.as_slice())),
            |unit| unit.stack.id(),
        )?;
        Ok(Self {
            config: None,
            schedule: Schedule::new(ICX_IRP_SPEC.event_groups),
            packages,
            topology,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<IcxIrpMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} IRP measure interval must be non-zero",
                ICX_IRP_SPEC.name
            ));
        }
        let scopes = self
            .schedule
            .sample_stacks(
                interval,
                &self.packages,
                |unit| unit.stack,
                IcxIrpUnit::freeze_and_reset,
                IcxIrpUnit::program,
                IcxIrpScopeMetrics::from_measurements,
            )
            .await?;
        Ok(IcxIrpMetrics { scopes })
    }
}

#[derive(Debug)]
pub struct IcxIrpPrometheusMetrics {
    common: StackGauges,
    clflush_bytes_per_second: StackGauge,
    pci_itom_bytes_per_second: StackGauge,
    pcie_read_current_bytes_per_second: StackGauge,
    read_for_ownership_bytes_per_second: StackGauge,
    wbmtoi_bytes_per_second: StackGauge,
}

impl IcxIrpPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            common: StackGauges::register(registry),
            clflush_bytes_per_second: registration::CLFLUSH.register(registry),
            pci_itom_bytes_per_second: registration::PCI_ITOM.register(registry),
            pcie_read_current_bytes_per_second: registration::PCIE_READ_CURRENT.register(registry),
            read_for_ownership_bytes_per_second: registration::READ_FOR_OWNERSHIP
                .register(registry),
            wbmtoi_bytes_per_second: registration::WBMTOI.register(registry),
        }
    }

    pub fn update(&self, metrics: IcxIrpMetrics) {
        for scope in metrics.scopes {
            let labels = StackLabels::from_scope(scope.scope, scope.stack.label());
            self.common.update(&labels, StackMetrics::from(scope));
            self.clflush_bytes_per_second
                .get_or_create(&labels)
                .set(scope.clflush_bytes_per_second);
            self.pci_itom_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pci_itom_bytes_per_second);
            self.pcie_read_current_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pcie_read_current_bytes_per_second);
            self.read_for_ownership_bytes_per_second
                .get_or_create(&labels)
                .set(scope.read_for_ownership_bytes_per_second);
            self.wbmtoi_bytes_per_second
                .get_or_create(&labels)
                .set(scope.wbmtoi_bytes_per_second);
        }
    }
}

impl IcxIrpPackage {
    fn new(cpu: u32, scope: IcxUncoreScope, spec: IcxIrpSpec) -> Self {
        let units = spec
            .stacks
            .iter()
            .copied()
            .map(|stack| IcxIrpUnit {
                cpu,
                stack,
                unit_control: irp_unit_control_offset(spec, stack),
                controls: std::array::from_fn(|i| irp_control_offset(spec, stack, i)),
                counters: std::array::from_fn(|i| irp_counter_offset(spec, stack, i)),
            })
            .collect();

        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

fn discover_packages(spec: IcxIrpSpec) -> Result<Vec<IcxIrpPackage>, String> {
    let leaders = uncore_leaders()?;
    let packages = leaders
        .into_iter()
        .map(|leader| IcxIrpPackage::new(leader.cpu, leader.scope, spec))
        .collect::<Vec<_>>();

    if packages.is_empty() {
        return Err(format!("failed to discover any {} IRP packages", spec.name));
    }

    Ok(packages)
}

pub fn irp_control_offset(spec: IcxIrpSpec, stack: IcxIrpStack, counter_index: usize) -> u64 {
    irp_unit_control_offset(spec, stack) + spec.control_offset + counter_index as u64
}

pub fn irp_counter_offset(spec: IcxIrpSpec, stack: IcxIrpStack, counter_index: usize) -> u64 {
    irp_unit_control_offset(spec, stack) + spec.counter_offset + counter_index as u64
}

pub fn irp_unit_control_offset(spec: IcxIrpSpec, stack: IcxIrpStack) -> u64 {
    spec.unit_control_offsets[stack.id()]
}

fn probe_writable_msrs(packages: &[IcxIrpPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::uncore::config::ConfigBox;
    use crate::pmu_config::types::CounterSlot;

    #[test]
    fn rotates_all_seven_groups_together_across_rounds() {
        let mut schedule = config_collector().schedule;
        let ms = Duration::from_millis;
        let mut expected = ICX_IRP_EVENT_GROUPS;
        for _ in 0..7 {
            assert_eq!(schedule.scheduled_groups(ms(700)), expected);
            assert_eq!(schedule.scheduled_groups(ms(840)), expected.repeat(2));
            assert!(
                schedule
                    .slices(ms(840))
                    .all(|(_, duration)| duration == ms(60))
            );
            schedule.rotate();
            expected.rotate_left(1);
        }
        assert_eq!(schedule.scheduled_groups(ms(700)), ICX_IRP_EVENT_GROUPS);
    }

    #[test]
    fn normalizes_different_groups_and_repeated_clockticks_before_subtraction() {
        let mut measurements = BTreeMap::new();
        let ms = Duration::from_millis;
        let readings = [
            ([1, 0], 2), // PCIe read current
            ([0, 0], 2),
            ([0, 1], 2), // Total occupancy
            ([1, 2], 4), // FAF occupancy, write inserts
            ([1, 0], 3), // Lost forwards
            ([0, 1], 2), // First clockticks slice
            ([1, 3], 6), // FAF full, second clockticks slice
        ];
        let collector = config_collector();
        for ((group, _), (counters, running)) in collector.schedule.slices(ms(1)).zip(readings) {
            group.record(&mut measurements, counters, ms(1), ms(running));
        }
        let stack = IcxIrpStackScope {
            scope: collector.packages[0].scope,
            stack: ICX_IRP_STACKS[0],
        };
        let metrics = IcxIrpScopeMetrics::from_measurements(stack, &measurements).unwrap();
        assert_eq!(metrics.pcie_read_current_bytes_per_second, 32_000.0);
        assert_eq!(metrics.frequency_hz, 500.0);
        assert_eq!(metrics.io_write_conflict_ratio, 2.0 / 3.0);
        assert_eq!(metrics.faf_full_ratio, 1.0 / 3.0);
        assert_eq!(metrics.faf_occupancy_entries, 0.5);
        assert_eq!(metrics.total_irp_occupancy_entries, 1.0);
        assert_eq!(metrics.pcie_inbound_write_latency_seconds, 0.001);

        let mut registry = Registry::default();
        IcxIrpPrometheusMetrics::register(&mut registry).update(IcxIrpMetrics {
            scopes: vec![metrics],
        });
        let mut output = String::new();
        prometheus_client::encoding::text::encode(&mut output, &registry).unwrap();
        let labels = r#"{die="unknown",die_group="unknown",package="0",stack="pcie0"}"#;
        assert!(output.contains(&format!("ocellus_irp_frequency_hz{labels} 500.0")));
        assert!(output.contains(&format!(
            "ocellus_irp_pcie_read_current_bytes_per_second{labels} 32000.0"
        )));
    }

    #[test]
    fn uses_icx_irp_stack_address_map() {
        assert_eq!(
            irp_unit_control_offset(ICX_IRP_SPEC, ICX_IRP_STACKS[0]),
            0x0a4a
        );
        assert_eq!(
            irp_counter_offset(ICX_IRP_SPEC, ICX_IRP_STACKS[0], 0),
            0x0a4b
        );
        assert_eq!(
            irp_control_offset(ICX_IRP_SPEC, ICX_IRP_STACKS[0], 0),
            0x0a4d
        );
        assert_eq!(
            irp_unit_control_offset(ICX_IRP_SPEC, ICX_IRP_STACKS[5]),
            0x0b1a
        );
        assert_eq!(
            irp_counter_offset(ICX_IRP_SPEC, ICX_IRP_STACKS[5], 1),
            0x0b1c
        );
        assert_eq!(
            irp_control_offset(ICX_IRP_SPEC, ICX_IRP_STACKS[5], 1),
            0x0b1e
        );
    }

    #[test]
    fn uses_icx_irp_stack_labels() {
        assert_eq!(ICX_IRP_STACKS[0].label(), "pcie0");
        assert_eq!(ICX_IRP_STACKS[1].label(), "pcie1");
        assert_eq!(ICX_IRP_STACKS[2].label(), "mcp");
        assert_eq!(ICX_IRP_STACKS[3].label(), "pcie2");
        assert_eq!(ICX_IRP_STACKS[4].label(), "pcie3");
        assert_eq!(ICX_IRP_STACKS[5].label(), "cbdma_dmi");
    }

    #[test]
    fn uses_icx_irp_event_encodings() {
        assert_event(IcxIrpEventKind::PcieReadCurrent, 0x10, 0x01);
        assert_event(IcxIrpEventKind::ReadForOwnership, 0x10, 0x08);
        assert_event(IcxIrpEventKind::PciItoM, 0x10, 0x10);
        assert_event(IcxIrpEventKind::WbMtoI, 0x10, 0x40);
        assert_event(IcxIrpEventKind::ClFlush, 0x10, 0x80);
        assert_event(IcxIrpEventKind::TotalIrpOccupancy, 0x0f, 0x04);
        assert_event(IcxIrpEventKind::WriteInserts, 0x11, 0x08);
        assert_event(IcxIrpEventKind::LostFwd, 0x1f, 0x10);
        assert_event(IcxIrpEventKind::FafInserts, 0x18, 0x00);
        assert_event(IcxIrpEventKind::Clockticks, 0x01, 0x00);
        assert_event(IcxIrpEventKind::AllHitM, 0x12, 0x78);
        assert_event(IcxIrpEventKind::FafFull, 0x17, 0x00);
    }

    fn assert_event(kind: IcxIrpEventKind, event: u8, umask: u8) {
        let event_spec = ICX_IRP_EVENT_GROUPS
            .iter()
            .flat_map(|group| group.events)
            .find(|event_spec| event_spec.kind == kind)
            .unwrap();

        assert_eq!(event_spec.event, event);
        assert_eq!(event_spec.umask, umask);
    }

    fn config_collector() -> IcxIrpCollector {
        let scope = |package_id| IcxUncoreScope {
            die_group_id: None,
            die_id: None,
            package_id,
        };
        IcxIrpCollector::from_packages(vec![
            IcxIrpPackage::new(0, scope(0), ICX_IRP_SPEC),
            IcxIrpPackage::new(32, scope(1), ICX_IRP_SPEC),
        ])
        .unwrap()
    }

    #[test]
    fn checks_physical_stack_ids_before_programming() {
        config::fixtures::assert_stack_topology(
            |a, b| {
                IcxIrpCollector::from_packages(vec![
                    IcxIrpPackage::new(4, a, ICX_IRP_SPEC),
                    IcxIrpPackage::new(9, b, ICX_IRP_SPEC),
                ])
                .map(|collector| collector.topology)
            },
            |unit| unit.cpu,
        );
    }

    #[test]
    fn programs_default_groups_after_reset_on_stack_3() {
        let unit = config_collector().topology.get(0, 3).unwrap();
        assert_eq!(IcxIrpUnit::WIDTH, 48);
        assert_eq!(unit.counters, [0x0adb, 0x0adc]);
        assert_eq!(unit.reset_write(), (0x0ada, 0x30103));
        assert_eq!(
            ICX_IRP_EVENT_GROUPS.map(|group| unit.program_writes(group).collect::<Vec<_>>()),
            [
                [(0x0add, 0x52_0110), (0x0ade, 0x52_0810)],
                [(0x0add, 0x52_1010), (0x0ade, 0x52_4010)],
                [(0x0add, 0x52_8010), (0x0ade, 0x52_040f)],
                [(0x0add, 0x52_0019), (0x0ade, 0x52_0811)],
                [(0x0add, 0x52_101f), (0x0ade, 0x52_0018)],
                [(0x0add, 0x52_7812), (0x0ade, 0x52_0001)],
                [(0x0add, 0x52_0017), (0x0ade, 0x52_0001)],
            ]
        );
    }

    #[test]
    fn programs_a_config_group_on_one_stack() {
        // UNC_I_COHERENT_OPS.PCITOM as the spec programs it.
        let group = config::fixtures::group(0, 0, &[3], &[(CounterSlot::General(1), 0x0050_1010)]);
        let unit = config_collector().topology.get(0, 3).unwrap();

        assert_eq!(
            unit.config_writes(&group).collect::<Vec<_>>(),
            [(0x0ada, 0x30103), (0x0add, 0), (0x0ade, 0x0052_1010)]
        );
    }

    #[test]
    fn runs_irp_configs_on_all_stacks() {
        config::fixtures::assert_runs_configs(
            &mut crate::metrics::irp::IrpCollector::Icx(config_collector()),
            BoxType::Irp,
            (0..2).map(|package| (package, (0..6).collect())).collect(),
            COUNTER_COUNT,
            false,
        );
    }

    #[test]
    fn schedules_irp_config_groups() {
        config::fixtures::assert_config_schedule(BoxType::Irp);
    }
}
