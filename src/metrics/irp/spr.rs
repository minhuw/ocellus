use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use crate::metal::msr::Msr;
use crate::metrics::irp::registration::StackLabels;
use crate::metrics::irp::sampling::{COUNTER_COUNT, EventGroup, EventSpec, Package, Schedule};
pub use crate::metrics::irp::stack::StackEvent as SprIrpEventKind;
use crate::metrics::irp::stack::{StackGauges, StackMetrics};
use crate::metrics::uncore;
use crate::metrics::uncore::config::{self, ConfigBox};
pub use crate::metrics::uncore::skx::UncoreScope as SprUncoreScope;
use crate::metrics::uncore::skx::uncore_leaders;
use crate::metrics::uncore::spr_pmon::{
    self, FREEZE_AND_RESET_SEQUENCE, UNIT_FREEZE, UNIT_UNFREEZE, counter_control,
};
use crate::pmu_config::types::{
    BoxType, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const SPR_IRP_COUNTER_OFFSET: u64 = 0x0008;
const SPR_IRP_COUNTER_WIDTH: u32 = 48;
const SPR_IRP_CONTROL_OFFSET: u64 = 0x0002;
const SPR_IRP_UNIT_CONTROL_OFFSETS: [u64; 12] = [
    0x3400, 0x3410, 0x3420, 0x3430, 0x3440, 0x3450, 0x3460, 0x3470, 0x3480, 0x3490, 0x34a0, 0x34b0,
];

const SPR_IRP_STACKS: [SprIrpStack; 12] = [
    SprIrpStack::new(0, "m2iosf0"),
    SprIrpStack::new(1, "m2iosf1"),
    SprIrpStack::new(2, "m2iosf2"),
    SprIrpStack::new(3, "m2iosf3"),
    SprIrpStack::new(4, "m2iosf4"),
    SprIrpStack::new(5, "m2iosf5"),
    SprIrpStack::new(6, "m2iosf6"),
    SprIrpStack::new(7, "m2iosf7"),
    SprIrpStack::new(8, "m2iosf8"),
    SprIrpStack::new(9, "m2iosf9"),
    SprIrpStack::new(10, "m2iosf10"),
    SprIrpStack::new(11, "m2iosf11"),
];

const SPR_IRP_EVENT_GROUPS: [SprIrpEventGroup; 5] = [
    SprIrpEventGroup {
        events: [
            SprIrpEventSpec::sum(SprIrpEventKind::TotalIrpOccupancy, 0x0f, 0x04),
            SprIrpEventSpec::sum(SprIrpEventKind::FafOccupancy, 0x19, 0x00),
        ],
    },
    SprIrpEventGroup {
        events: [
            SprIrpEventSpec::sum(SprIrpEventKind::WriteInserts, 0x11, 0x08),
            SprIrpEventSpec::sum(SprIrpEventKind::LostFwd, 0x1f, 0x10),
        ],
    },
    SprIrpEventGroup {
        events: [
            SprIrpEventSpec::sum(SprIrpEventKind::FafInserts, 0x18, 0x00),
            SprIrpEventSpec::sum(SprIrpEventKind::Clockticks, 0x01, 0x00),
        ],
    },
    SprIrpEventGroup {
        events: [
            SprIrpEventSpec::sum(SprIrpEventKind::AllHitM, 0x12, 0x78),
            SprIrpEventSpec::sum(SprIrpEventKind::Clockticks, 0x01, 0x00),
        ],
    },
    SprIrpEventGroup {
        events: [
            SprIrpEventSpec::sum(SprIrpEventKind::FafFull, 0x17, 0x00),
            SprIrpEventSpec::sum(SprIrpEventKind::Clockticks, 0x01, 0x00),
        ],
    },
];

const SPR_EMR_IRP_SPEC: SprIrpSpec = SprIrpSpec {
    counter_offset: SPR_IRP_COUNTER_OFFSET,
    control_offset: SPR_IRP_CONTROL_OFFSET,
    event_groups: &SPR_IRP_EVENT_GROUPS,
    name: "SPR/EMR",
    stacks: &SPR_IRP_STACKS,
    unit_control_offsets: &SPR_IRP_UNIT_CONTROL_OFFSETS,
};

pub type SprIrpEventSpec = EventSpec<SprIrpEventKind>;
pub type SprIrpEventGroup = EventGroup<SprIrpEventKind>;
type SprIrpPackage = Package<SprIrpUnit>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SprIrpStack {
    id: usize,
    label: &'static str,
}

impl SprIrpStack {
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

impl serde::Serialize for SprIrpStack {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.label())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SprIrpSpec {
    pub counter_offset: u64,
    pub control_offset: u64,
    pub event_groups: &'static [SprIrpEventGroup],
    pub name: &'static str,
    pub stacks: &'static [SprIrpStack],
    pub unit_control_offsets: &'static [u64],
}

pub type SprIrpScopeMetrics = StackMetrics<SprIrpStack>;

#[derive(Clone, Debug, serde::Serialize)]
pub struct SprIrpMetrics {
    pub scopes: Vec<SprIrpScopeMetrics>,
}

#[derive(Debug)]
pub struct SprIrpCollector {
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    schedule: Schedule<SprIrpEventGroup>,
    packages: Vec<SprIrpPackage>,
    topology: config::ConfigTopology<SprIrpUnit>,
}

impl SprIrpCollector {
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
                SPR_EMR_IRP_SPEC.name
            ));
        }
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "IRP has no PMU config to sample".to_string())?;
        self.topology.sample(accumulator, interval, cycle).await
    }

    pub fn new() -> Result<Self, String> {
        let collector = Self::from_packages(discover_packages(SPR_EMR_IRP_SPEC)?)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(packages: Vec<SprIrpPackage>) -> Result<Self, String> {
        let topology = config::ConfigTopology::from_units(
            "SPR/EMR IRP stack",
            packages.iter().map(|p| (p.scope, p.units.as_slice())),
            |unit| unit.stack.id(),
        )?;
        Ok(Self {
            config: None,
            schedule: Schedule::new(SPR_EMR_IRP_SPEC.event_groups),
            packages,
            topology,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SprIrpMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} IRP measure interval must be non-zero",
                SPR_EMR_IRP_SPEC.name
            ));
        }
        let scopes = self
            .schedule
            .sample_stacks(
                interval,
                &self.packages,
                |unit| unit.stack,
                SprIrpUnit::freeze_and_reset,
                SprIrpUnit::program,
                SprIrpScopeMetrics::from_measurements,
            )
            .await?;
        Ok(SprIrpMetrics { scopes })
    }
}

#[derive(Debug)]
pub struct SprIrpPrometheusMetrics {
    gauges: StackGauges,
}

impl SprIrpPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            gauges: StackGauges::register(registry),
        }
    }

    pub fn update(&self, metrics: SprIrpMetrics) {
        for scope in metrics.scopes {
            let labels = StackLabels::from_scope(scope.scope, scope.stack.label());
            self.gauges.update(&labels, scope);
        }
    }
}

impl SprIrpPackage {
    fn new(cpu: u32, scope: SprUncoreScope, spec: SprIrpSpec) -> Self {
        let units = spec
            .stacks
            .iter()
            .copied()
            .map(|stack| SprIrpUnit { cpu, spec, stack })
            .collect();

        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug)]
struct SprIrpUnit {
    cpu: u32,
    spec: SprIrpSpec,
    stack: SprIrpStack,
}

impl SprIrpUnit {
    fn freeze_and_reset(self) -> Result<(), String> {
        spr_pmon::write_sequence(&FREEZE_AND_RESET_SEQUENCE, |word| {
            self.write_unit_control(word)
        })
    }

    fn program(self, group: SprIrpEventGroup) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.event_writes(group))
    }

    fn event_writes(self, group: SprIrpEventGroup) -> impl Iterator<Item = (u64, u64)> {
        uncore::counter_writes(
            irp_control_offset(self.spec, self.stack, 0),
            group
                .events
                .map(|event| u64::from(counter_control(event.event, event.umask))),
        )
    }

    fn write_unit_control(self, value: u32) -> Result<(), String> {
        Msr::open(self.cpu)?.write(
            irp_unit_control_offset(self.spec, self.stack),
            u64::from(value),
        )
    }
}

impl SprIrpUnit {
    /// The MSR writes, as (address, value), that program config `group`:
    /// freeze the stack, reset its controls and then its counters, then set
    /// each counter control, 0 for unused counters. The controls take no
    /// reset bit: the unit resets the counters.
    fn config_writes(self, group: &ProgrammedGroup) -> Vec<(u64, u64)> {
        let unit_control = irp_unit_control_offset(self.spec, self.stack);
        let mut writes = FREEZE_AND_RESET_SEQUENCE
            .map(|word| (unit_control, u64::from(word)))
            .to_vec();
        writes.extend(
            config::general_controls(group, COUNTER_COUNT, 0)
                .into_iter()
                .enumerate()
                .map(|(index, control)| {
                    (irp_control_offset(self.spec, self.stack, index), control)
                }),
        );

        writes
    }
}

impl ConfigBox for SprIrpUnit {
    const WIDTH: u32 = SPR_IRP_COUNTER_WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.config_writes(group))
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.write_unit_control(UNIT_FREEZE)
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.write_unit_control(UNIT_UNFREEZE)
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let index = config::counter_index(slot, COUNTER_COUNT, false)?
            .expect("IRP stacks have no fixed counter");
        Msr::open_readonly(self.cpu)?.read(irp_counter_offset(self.spec, self.stack, index))
    }
}

fn discover_packages(spec: SprIrpSpec) -> Result<Vec<SprIrpPackage>, String> {
    let leaders = uncore_leaders()?;
    let packages = leaders
        .into_iter()
        .map(|leader| SprIrpPackage::new(leader.cpu, leader.scope, spec))
        .collect::<Vec<_>>();

    if packages.is_empty() {
        return Err(format!("failed to discover any {} IRP packages", spec.name));
    }

    Ok(packages)
}

pub fn irp_control_offset(spec: SprIrpSpec, stack: SprIrpStack, counter_index: usize) -> u64 {
    irp_unit_control_offset(spec, stack) + spec.control_offset + counter_index as u64
}

pub fn irp_counter_offset(spec: SprIrpSpec, stack: SprIrpStack, counter_index: usize) -> u64 {
    irp_unit_control_offset(spec, stack) + spec.counter_offset + counter_index as u64
}

pub fn irp_unit_control_offset(spec: SprIrpSpec, stack: SprIrpStack) -> u64 {
    spec.unit_control_offsets[stack.id()]
}

pub(crate) fn check_fixed_msrs(
    mut check: impl FnMut(u64, std::fmt::Arguments<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let spec = SPR_EMR_IRP_SPEC;
    for &stack in spec.stacks {
        let id = stack.id();
        check(
            irp_unit_control_offset(spec, stack),
            format_args!("IRP stack {id} unit control"),
        )?;
        for index in 0..COUNTER_COUNT {
            check(
                irp_control_offset(spec, stack, index),
                format_args!("IRP stack {id} control {index}"),
            )?;
            check(
                irp_counter_offset(spec, stack, index),
                format_args!("IRP stack {id} counter {index}"),
            )?;
        }
    }
    Ok(())
}

fn probe_writable_msrs(packages: &[SprIrpPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_all_five_groups_together_across_rounds() {
        let mut schedule = config_collector().schedule;
        let ms = Duration::from_millis;
        assert_eq!(schedule.scheduled_groups(ms(500)), SPR_IRP_EVENT_GROUPS);
        schedule.rotate();
        let mut rotated = SPR_IRP_EVENT_GROUPS;
        rotated.rotate_left(1);
        assert_eq!(schedule.scheduled_groups(ms(600)), rotated.repeat(2));
    }

    #[test]
    fn accumulates_clockticks_across_groups_and_rounds_for_one_stack() {
        let collector = config_collector();
        let stack = crate::metrics::irp::sampling::StackScope {
            scope: collector.packages[0].scope,
            stack: SPR_IRP_STACKS[0],
        };
        let mut measurements = BTreeMap::new();
        let interval = Duration::from_secs(1);
        for (group, duration) in collector.schedule.slices(interval) {
            assert_eq!(duration, Duration::from_millis(100));
            let (counters, running) = match group.events[0].kind {
                SprIrpEventKind::TotalIrpOccupancy => ([2, 1], 120),
                SprIrpEventKind::WriteInserts => ([2, 1], 110),
                SprIrpEventKind::FafFull => ([1, 2], 150),
                _ => ([0, 1], 125),
            };
            group.record(
                &mut measurements,
                counters,
                interval,
                Duration::from_millis(running),
            );
        }
        let ticks = measurements[&SprIrpEventKind::Clockticks];
        assert_eq!(
            (ticks.value, ticks.running),
            (8, Duration::from_millis(800))
        );
        let metrics = SprIrpScopeMetrics::from_measurements(stack, &measurements).unwrap();
        assert_eq!(metrics.frequency_hz, 10.0);
        assert!((metrics.faf_full_ratio - 2.0 / 3.0).abs() < 1e-12);
        assert_eq!(metrics.io_write_conflict_ratio, 0.5);

        let mut registry = Registry::default();
        SprIrpPrometheusMetrics::register(&mut registry).update(SprIrpMetrics {
            scopes: vec![metrics],
        });
        let mut output = String::new();
        prometheus_client::encoding::text::encode(&mut output, &registry).unwrap();
        assert!(output.contains(r#"ocellus_irp_frequency_hz{die="unknown",die_group="unknown",package="0",stack="m2iosf0"} 10.0"#));
        assert!(!output.contains("bytes_per_second"));

        measurements
            .get_mut(&SprIrpEventKind::WriteInserts)
            .unwrap()
            .value = 0;
        let metrics = SprIrpScopeMetrics::from_measurements(stack, &measurements).unwrap();
        assert_eq!(metrics.io_write_conflict_ratio, 0.0);
        assert_eq!(metrics.pcie_inbound_write_latency_seconds, 0.0);
    }

    #[test]
    fn uses_spr_irp_stack_address_map() {
        assert_eq!(
            irp_unit_control_offset(SPR_EMR_IRP_SPEC, SPR_IRP_STACKS[0]),
            0x3400
        );
        assert_eq!(
            irp_counter_offset(SPR_EMR_IRP_SPEC, SPR_IRP_STACKS[0], 0),
            0x3408
        );
        assert_eq!(
            irp_control_offset(SPR_EMR_IRP_SPEC, SPR_IRP_STACKS[0], 0),
            0x3402
        );
        assert_eq!(
            irp_unit_control_offset(SPR_EMR_IRP_SPEC, SPR_IRP_STACKS[11]),
            0x34b0
        );
        assert_eq!(
            irp_counter_offset(SPR_EMR_IRP_SPEC, SPR_IRP_STACKS[11], 1),
            0x34b9
        );
        assert_eq!(
            irp_control_offset(SPR_EMR_IRP_SPEC, SPR_IRP_STACKS[11], 1),
            0x34b3
        );
    }

    #[test]
    fn uses_spr_irp_event_encodings() {
        assert_event(SprIrpEventKind::TotalIrpOccupancy, 0x0f, 0x04);
        assert_event(SprIrpEventKind::FafOccupancy, 0x19, 0x00);
        assert_event(SprIrpEventKind::WriteInserts, 0x11, 0x08);
        assert_event(SprIrpEventKind::LostFwd, 0x1f, 0x10);
        assert_event(SprIrpEventKind::FafInserts, 0x18, 0x00);
        assert_event(SprIrpEventKind::Clockticks, 0x01, 0x00);
        assert_event(SprIrpEventKind::AllHitM, 0x12, 0x78);
        assert_event(SprIrpEventKind::FafFull, 0x17, 0x00);
    }

    #[test]
    fn uses_spr_event_control_bits() {
        assert_eq!(counter_control(0x0f, 0x04), 0x040f);
        assert_eq!(counter_control(0x11, 0x08), 0x0811);
    }

    #[test]
    fn uses_spr_unit_control_bits() {
        assert_eq!(UNIT_FREEZE, 0x001);
        assert_eq!(FREEZE_AND_RESET_SEQUENCE, [0x001, 0x101, 0x201]);
        assert_eq!(UNIT_UNFREEZE, 0x000);
    }

    fn assert_event(kind: SprIrpEventKind, event: u8, umask: u8) {
        let event_spec = SPR_IRP_EVENT_GROUPS
            .iter()
            .flat_map(|group| group.events)
            .find(|event_spec| event_spec.kind == kind)
            .unwrap();

        assert_eq!(event_spec.event, event);
        assert_eq!(event_spec.umask, umask);
    }

    fn config_collector() -> SprIrpCollector {
        let scope = |package_id| SprUncoreScope {
            die_group_id: None,
            die_id: None,
            package_id,
        };
        SprIrpCollector::from_packages(vec![
            SprIrpPackage::new(0, scope(0), SPR_EMR_IRP_SPEC),
            SprIrpPackage::new(56, scope(1), SPR_EMR_IRP_SPEC),
        ])
        .unwrap()
    }

    #[test]
    fn checks_physical_stack_ids_before_programming() {
        config::fixtures::assert_stack_topology(
            |a, b| {
                SprIrpCollector::from_packages(vec![
                    SprIrpPackage::new(4, a, SPR_EMR_IRP_SPEC),
                    SprIrpPackage::new(9, b, SPR_EMR_IRP_SPEC),
                ])
                .map(|collector| collector.topology)
            },
            |unit| unit.cpu,
        );
    }

    #[test]
    fn programs_a_config_group_on_one_stack() {
        // UNC_I_FAF_INSERTS as the spec programs it.
        let group = config::fixtures::group(0, 0, &[11], &[(CounterSlot::General(0), 0x18)]);
        let unit = SprIrpUnit {
            cpu: 0,
            spec: SPR_EMR_IRP_SPEC,
            stack: SPR_IRP_STACKS[11],
        };

        for (group, [first, second]) in SPR_IRP_EVENT_GROUPS.into_iter().zip([
            [0x040f, 0x19],
            [0x0811, 0x101f],
            [0x18, 1],
            [0x7812, 1],
            [0x17, 1],
        ]) {
            assert_eq!(
                unit.event_writes(group).collect::<Vec<_>>(),
                [(0x34b2, first), (0x34b3, second)]
            );
        }
        assert_eq!(
            unit.config_writes(&group),
            [
                (0x34b0, 0x001),
                (0x34b0, 0x101),
                (0x34b0, 0x201),
                (0x34b2, 0x18),
                (0x34b3, 0),
            ]
        );
    }

    #[test]
    fn runs_irp_configs_on_all_stacks() {
        for mut collector in [
            crate::metrics::irp::IrpCollector::Spr(config_collector()),
            crate::metrics::irp::IrpCollector::Emr(config_collector()),
        ] {
            config::fixtures::assert_runs_configs(
                &mut collector,
                BoxType::Irp,
                (0..2).map(|package| (package, (0..12).collect())).collect(),
                COUNTER_COUNT,
                false,
            );
        }
    }

    #[test]
    fn schedules_irp_config_groups() {
        config::fixtures::assert_config_schedule(BoxType::Irp);
    }
}
