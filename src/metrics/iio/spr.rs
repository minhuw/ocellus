use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::events::{
    self, IioEventGroup, IioEventKind, InboundRates, UNUSED, record_group, required_measurement,
};
use super::pcie::{self, IioFreeRunningCounters, PcieCounters};
use super::registration::{
    InboundGauges, PcieGauges, PcieHelp, ScopeGauge, ScopeLabels, frequency,
};

use super::{IIO_COUNTER_COUNT, IioEventMeasurement, sample_groups, schedule};
use crate::metal::msr::Msr;
use crate::metrics::uncore;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::skx::{UncoreLeader, UncoreScope, uncore_leaders};
use crate::metrics::uncore::spr::{
    IIO_BOX_TYPE, UncoreBoxDiscovery, UncoreDiscoverySocketBoxes, discover_uncore_boxes,
    msr_boxes_by_leader,
};
use crate::metrics::uncore::spr_pmon::{
    self, FREEZE_AND_RESET_SEQUENCE, UNIT_FREEZE, UNIT_UNFREEZE,
};
use crate::pmu_config::types::{
    CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const IIO_PCIE_PORT_COUNT: usize = 8;
const IIO_UNIT_COUNT: usize = 12;
const PCIE: PcieCounters<SprIioStack, SprIioPciePortMetrics, 2> = PcieCounters {
    ports_per_stack: IIO_PCIE_PORT_COUNT,
    width: 48,
    bytes_per_count: 32.0,
    offsets: [iio_pcie_read_counter_offset, iio_pcie_write_counter_offset],
    port: |scope, stack, port_id, [read_bytes_per_second, write_bytes_per_second]| {
        SprIioPciePortMetrics {
            port_id,
            read_bytes_per_second,
            scope,
            stack,
            write_bytes_per_second,
        }
    },
};

pub const SPR_IIO_STACKS: [SprIioStack; IIO_UNIT_COUNT] = [
    SprIioStack::new(0, "m2iosf0", 0x3000, 0x3008, 0x3002, 0x340e, 0x3800, 0x3808),
    SprIioStack::new(1, "m2iosf1", 0x3010, 0x3018, 0x3012, 0x341e, 0x3810, 0x3818),
    SprIioStack::new(2, "m2iosf2", 0x3020, 0x3028, 0x3022, 0x342e, 0x3820, 0x3828),
    SprIioStack::new(3, "m2iosf3", 0x3030, 0x3038, 0x3032, 0x343e, 0x3830, 0x3838),
    SprIioStack::new(4, "m2iosf4", 0x3040, 0x3048, 0x3042, 0x344e, 0x3840, 0x3848),
    SprIioStack::new(5, "m2iosf5", 0x3050, 0x3058, 0x3052, 0x345e, 0x3850, 0x3858),
    SprIioStack::new(6, "m2iosf6", 0x3060, 0x3068, 0x3062, 0x346e, 0x3860, 0x3868),
    SprIioStack::new(7, "m2iosf7", 0x3070, 0x3078, 0x3072, 0x347e, 0x3870, 0x3878),
    SprIioStack::new(8, "m2iosf8", 0x3080, 0x3088, 0x3082, 0x348e, 0x3880, 0x3888),
    SprIioStack::new(9, "m2iosf9", 0x3090, 0x3098, 0x3092, 0x349e, 0x3890, 0x3898),
    SprIioStack::new(
        10, "m2iosf10", 0x30a0, 0x30a8, 0x30a2, 0x34ae, 0x38a0, 0x38a8,
    ),
    SprIioStack::new(
        11, "m2iosf11", 0x30b0, 0x30b8, 0x30b2, 0x34be, 0x38b0, 0x38b8,
    ),
];

const SPR_IIO_EVENT_GROUPS: [IioEventGroup; 2] = [
    IioEventGroup::inbound_dwords(UNUSED),
    IioEventGroup::inbound_transactions(UNUSED),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SprIioStack {
    id: usize,
    label: &'static str,
    unit_control: u64,
    counter_base: u64,
    control_base: u64,
    clock_counter: u64,
    pcie_read_base: u64,
    pcie_write_base: u64,
}

impl SprIioStack {
    #[allow(clippy::too_many_arguments)]
    const fn new(
        id: usize,
        label: &'static str,
        unit_control: u64,
        counter_base: u64,
        control_base: u64,
        clock_counter: u64,
        pcie_read_base: u64,
        pcie_write_base: u64,
    ) -> Self {
        Self {
            id,
            label,
            unit_control,
            counter_base,
            control_base,
            clock_counter,
            pcie_read_base,
            pcie_write_base,
        }
    }

    pub const fn label(self) -> &'static str {
        self.label
    }

    pub(crate) fn from_box_id(box_id: u16) -> Option<Self> {
        SPR_IIO_STACKS
            .iter()
            .copied()
            .find(|stack| stack.id == usize::from(box_id))
    }

    pub(crate) fn from_discovery(
        unit: UncoreBoxDiscovery,
        scope: UncoreScope,
    ) -> Result<Option<Self>, String> {
        if unit.box_type != IIO_BOX_TYPE || unit.access_type != 0 {
            return Ok(None);
        }
        let Some(stack) = Self::from_box_id(unit.box_id) else {
            return Ok(None);
        };
        let context = || format!("SPR/EMR IIO stack ID {} in {scope:?}", unit.box_id);
        // Check the full MSR number before adding any offsets to it. Both
        // sampling paths address consecutive slots from the same two bases.
        let base = iio_unit_control_offset(stack);
        if unit.box_control != base {
            return Err(format!(
                "{}: unit control 0x{:x}, expected 0x{base:x}",
                context(),
                unit.box_control
            ));
        }
        for (name, offset, expected) in [
            ("control", unit.control_offset, iio_control_offset(stack, 0)),
            ("counter", unit.counter_offset, iio_counter_offset(stack, 0)),
        ] {
            let actual = base + u64::from(offset);
            if actual != expected {
                return Err(format!(
                    "{}: {name} MSR 0x{actual:x} (offset 0x{offset:x}), expected 0x{expected:x}",
                    context()
                ));
            }
        }
        if u32::from(unit.bit_width) != IioUnit::WIDTH {
            return Err(format!(
                "{}: counter width {}, expected {}",
                context(),
                unit.bit_width,
                IioUnit::WIDTH
            ));
        }
        if usize::from(unit.num_registers) < IIO_COUNTER_COUNT {
            return Err(format!(
                "{}: {} counters, expected at least {IIO_COUNTER_COUNT}",
                context(),
                unit.num_registers
            ));
        }
        Ok(Some(stack))
    }

    pub(crate) fn validate_registers(
        self,
        mut claim: impl FnMut(&'static str, u64, u64) -> Result<(), String>,
    ) -> Result<(), String> {
        let base = iio_unit_control_offset(self);
        claim("unit control", 0, 1)?;
        for index in 0..IIO_COUNTER_COUNT {
            claim("control", iio_control_offset(self, index) - base, 1)?;
            claim("counter", iio_counter_offset(self, index) - base, 1)?;
        }
        // Clockticks use a programmable slot. Only the PCIe counters are
        // sampled from the free-running MSRs.
        for offset in PCIE.offsets {
            for port in 0..PCIE.ports_per_stack {
                claim("PCIe counter", offset(self, port) - base, 1)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn check_fixed_msrs(
    mut check: impl FnMut(u64, std::fmt::Arguments<'_>) -> Result<(), String>,
) -> Result<(), String> {
    for stack in SPR_IIO_STACKS {
        let base = iio_unit_control_offset(stack);
        stack.validate_registers(|role, offset, _| {
            check(
                base + offset,
                format_args!("IIO box ID {} {role}", stack.id),
            )
        })?;
    }
    Ok(())
}

impl serde::Serialize for SprIioStack {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.label())
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct SprIioPciePortMetrics {
    pub port_id: u32,
    pub read_bytes_per_second: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub stack: SprIioStack,
    pub write_bytes_per_second: f64,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct SprIioScopeMetrics {
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub frequency_hz: f64,
    pub stack: SprIioStack,
    pub inbound_read_bytes_per_second: f64,
    pub inbound_reads_per_second: f64,
    pub inbound_write_bytes_per_second: f64,
    pub inbound_writes_per_second: f64,
}

impl SprIioScopeMetrics {
    fn from_measurements(
        stack_scope: IioStackScope,
        measurements: &BTreeMap<IioEventKind, IioEventMeasurement>,
    ) -> Result<Self, String> {
        let clockticks = required_measurement(measurements, IioEventKind::Clockticks)?;
        let inbound = InboundRates::from_measurements(measurements)?;

        Ok(Self {
            scope: stack_scope.scope,
            frequency_hz: clockticks.rate(),
            inbound_read_bytes_per_second: inbound.read_bytes_per_second,
            inbound_reads_per_second: inbound.reads_per_second,
            inbound_write_bytes_per_second: inbound.write_bytes_per_second,
            inbound_writes_per_second: inbound.writes_per_second,
            stack: stack_scope.stack,
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SprIioMetrics {
    pub ports: Vec<SprIioPciePortMetrics>,
    pub scopes: Vec<SprIioScopeMetrics>,
}

impl SprIioMetrics {
    fn from_measurements(
        measurements: IioMeasurements,
        ports: Vec<SprIioPciePortMetrics>,
    ) -> Result<Self, String> {
        let scopes = super::collect_scopes(measurements, SprIioScopeMetrics::from_measurements)?;

        Ok(Self { ports, scopes })
    }
}

#[derive(Debug)]
pub struct SprIioCollector {
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    next_group: usize,
    packages: Vec<IioPackage>,
    topology: config::ConfigTopology<IioUnit>,
}

impl SprIioCollector {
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
        pcie::set_config(
            &self.topology,
            &mut self.config,
            config,
            self.packages.iter_mut().map(|p| &mut p.free_running),
        )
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

    pub fn new() -> Result<Self, String> {
        let sockets = discover_uncore_boxes(IIO_BOX_TYPE)?;
        let collector = Self::from_discovery(uncore_leaders()?, sockets)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_discovery(
        leaders: Vec<UncoreLeader>,
        sockets: Vec<UncoreDiscoverySocketBoxes>,
    ) -> Result<Self, String> {
        let mut packages = Vec::new();
        for (UncoreLeader { cpu, scope }, boxes) in msr_boxes_by_leader("IIO", leaders, sockets)? {
            let mut stacks = boxes
                .into_iter()
                .filter_map(|unit| SprIioStack::from_discovery(unit, scope).transpose())
                .collect::<Result<Vec<_>, _>>()?;
            if stacks.is_empty() {
                return Err(format!("no supported SPR/EMR IIO stacks for {scope:?}"));
            }
            stacks.sort_by_key(|stack| stack.id);
            packages.push(IioPackage::new(cpu, scope, stacks));
        }
        let topology = config::ConfigTopology::from_units(
            "SPR/EMR IIO stack",
            packages.iter().map(|p| (p.scope, p.units.as_slice())),
            |unit| unit.stack.id,
        )?;
        Ok(Self {
            config: None,
            next_group: 0,
            packages,
            topology,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SprIioMetrics, String> {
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
            schedule(&SPR_IIO_EVENT_GROUPS, self.next_group, interval),
            IioUnit::freeze_and_reset,
            IioUnit::program,
            IioUnit::stack,
            |events, group, counters, running| {
                record_group(events, group, counters, running);
                Ok(())
            },
        )
        .await?;
        let ports = read_pcie_ports(&mut self.packages)?;
        let metrics = SprIioMetrics::from_measurements(measurements, ports)?;
        self.next_group = (self.next_group + 1) % SPR_IIO_EVENT_GROUPS.len();
        Ok(metrics)
    }
}

#[derive(Debug)]
pub struct SprIioPrometheusMetrics {
    frequency_hz: ScopeGauge,
    inbound: InboundGauges,
    pcie: PcieGauges<2>,
}

impl SprIioPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            frequency_hz: frequency(registry),
            inbound: InboundGauges::register(registry),
            pcie: PcieHelp::InboundOutbound.register_both(registry),
        }
    }

    pub fn update(&self, metrics: SprIioMetrics) {
        for scope in metrics.scopes {
            let labels = ScopeLabels::new(scope.scope, scope.stack.label());

            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.inbound.update(
                &labels,
                scope.inbound_read_bytes_per_second,
                scope.inbound_reads_per_second,
                scope.inbound_write_bytes_per_second,
                scope.inbound_writes_per_second,
            );
        }

        self.pcie.update(metrics.ports, |port| {
            (
                port.scope,
                port.stack.label(),
                port.port_id,
                [port.read_bytes_per_second, port.write_bytes_per_second],
            )
        });
    }
}

#[derive(Debug)]
struct IioPackage {
    free_running: IioFreeRunningCounters,
    scope: UncoreScope,
    units: Vec<IioUnit>,
}

impl IioPackage {
    fn new(cpu: u32, scope: UncoreScope, stacks: Vec<SprIioStack>) -> Self {
        Self {
            free_running: IioFreeRunningCounters::new(cpu),
            scope,
            units: stacks
                .into_iter()
                .map(|stack| IioUnit { cpu, stack })
                .collect(),
        }
    }

    fn cpu(&self) -> u32 {
        self.free_running.cpu
    }
}

#[derive(Clone, Copy, Debug)]
struct IioUnit {
    cpu: u32,
    stack: SprIioStack,
}

impl IioUnit {
    fn freeze_and_reset(self) -> Result<(), String> {
        spr_pmon::write_sequence(&FREEZE_AND_RESET_SEQUENCE, |word| {
            self.write_unit_control(word)
        })
    }

    fn freeze(self) -> Result<(), String> {
        self.write_unit_control(UNIT_FREEZE)
    }

    fn program(self, group: IioEventGroup) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.event_writes(group))
    }

    fn event_writes(self, group: IioEventGroup) -> impl Iterator<Item = (u64, u64)> {
        uncore::counter_writes(
            iio_control_offset(self.stack, 0),
            group.controls(iio_counter_control),
        )
    }

    fn stack(self) -> SprIioStack {
        self.stack
    }

    fn unfreeze(self) -> Result<(), String> {
        self.write_unit_control(UNIT_UNFREEZE)
    }

    fn read_counter(self, counter_index: usize) -> Result<u64, String> {
        Msr::open_readonly(self.cpu)?.read(iio_counter_offset(self.stack, counter_index))
    }

    fn write_unit_control(self, value: u32) -> Result<(), String> {
        Msr::open(self.cpu)?.write(iio_unit_control_offset(self.stack), u64::from(value))
    }
}

impl IioUnit {
    /// The MSR writes, as (address, value), that program config `group`:
    /// freeze the stack, reset its controls and then its counters, then set
    /// each counter control, 0 for unused counters. The controls take no
    /// reset bit: the unit resets the counters.
    fn config_writes(self, group: &ProgrammedGroup) -> Vec<(u64, u64)> {
        events::config_writes(
            group,
            iio_unit_control_offset(self.stack),
            iio_control_offset(self.stack, 0),
            &FREEZE_AND_RESET_SEQUENCE,
            0,
        )
    }
}

impl ConfigBox for IioUnit {
    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.config_writes(group))
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.freeze()
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.unfreeze()
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let index = config::counter_index(slot, IIO_COUNTER_COUNT, false)?
            .expect("IIO stacks have no fixed counter");
        self.read_counter(index)
    }
}

type IioStackScope = super::StackScope<SprIioStack>;
type IioMeasurements = super::StackMeasurements<SprIioStack>;

fn iio_counter_control(
    event: u8,
    umask: u8,
    channel_mask: u16,
    function_class_mask: u8,
    _overflow_enabled: bool,
) -> u64 {
    let select = spr_pmon::counter_control(event, umask);
    spr_pmon::iio_counter_control(select, channel_mask, function_class_mask)
}

fn iio_control_offset(stack: SprIioStack, counter_index: usize) -> u64 {
    stack.control_base + counter_index as u64
}

fn iio_counter_offset(stack: SprIioStack, counter_index: usize) -> u64 {
    stack.counter_base + counter_index as u64
}

fn iio_pcie_read_counter_offset(stack: SprIioStack, port_index: usize) -> u64 {
    stack.pcie_read_base + port_index as u64
}

fn iio_pcie_write_counter_offset(stack: SprIioStack, port_index: usize) -> u64 {
    stack.pcie_write_base + port_index as u64
}

fn iio_unit_control_offset(stack: SprIioStack) -> u64 {
    stack.unit_control
}

fn read_pcie_ports(packages: &mut [IioPackage]) -> Result<Vec<SprIioPciePortMetrics>, String> {
    let mut ports = Vec::new();

    for package in packages {
        let stacks = package
            .units
            .iter()
            .map(|unit| unit.stack())
            .collect::<Vec<_>>();
        ports.extend(PCIE.sample(&mut package.free_running, package.scope, &stacks)?);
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
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::pmu_config::types::BoxType;

    fn scope_sample() -> SprIioMetrics {
        let scope = test_scope();
        SprIioMetrics::from_measurements(
            BTreeMap::from([(
                test_stack_scope(scope, SPR_IIO_STACKS[0]),
                BTreeMap::from([
                    measurement(IioEventKind::Clockticks, 1_000, 100),
                    measurement(IioEventKind::InboundReadDwords, 300, 100),
                    measurement(IioEventKind::InboundReadTransactions, 30, 100),
                    measurement(IioEventKind::InboundWriteDwords, 500, 100),
                    measurement(IioEventKind::InboundWriteTransactions, 50, 100),
                ]),
            )]),
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn computes_spr_iio_scope_metrics() {
        let metrics = scope_sample();
        let scope_metrics = metrics.scopes[0];
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(scope_metrics.inbound_read_bytes_per_second, 12_000.0);
        assert_eq!(scope_metrics.inbound_reads_per_second, 300.0);
        assert_eq!(scope_metrics.inbound_write_bytes_per_second, 20_000.0);
        assert_eq!(scope_metrics.inbound_writes_per_second, 500.0);
        assert_eq!(scope_metrics.stack, SPR_IIO_STACKS[0]);
    }

    #[test]
    fn exports_spr_and_emr_iio_gauges() {
        use crate::metrics::iio::{IioMetrics, tests};

        let mut metrics = scope_sample();
        metrics.ports.push(SprIioPciePortMetrics {
            scope: tests::PORT_SCOPE,
            stack: SPR_IIO_STACKS[0],
            port_id: 2,
            read_bytes_per_second: 101.0,
            write_bytes_per_second: 202.0,
        });
        tests::assert_registry_output(0x8f, IioMetrics::Spr(metrics.clone()), "m2iosf0");
        tests::assert_registry_output(0xcf, IioMetrics::Emr(metrics), "m2iosf0");
    }

    #[test]
    fn unequal_stack_windows_and_repeated_groups_keep_their_own_rates() {
        let mut measurements = IioMeasurements::new();
        for (stack, ms) in [(SPR_IIO_STACKS[3], 125), (SPR_IIO_STACKS[11], 250)] {
            let key = test_stack_scope(test_scope(), stack);
            let events = measurements.entry(key).or_default();
            for (group, duration) in schedule(&SPR_IIO_EVENT_GROUPS, 1, Duration::from_millis(400))
            {
                assert_eq!(duration, Duration::from_millis(100));
                record_group(events, group, [3, 1, 99, 2], Duration::from_millis(ms));
            }
            assert!(!events.contains_key(&IioEventKind::Unused));
            assert_eq!(events[&IioEventKind::Clockticks].value, 8);
        }
        let metrics = SprIioMetrics::from_measurements(measurements, Vec::new()).unwrap();
        assert_eq!(metrics.scopes.len(), 2);
        for (scope, rate) in metrics.scopes.iter().zip([8.0, 4.0]) {
            assert_eq!(scope.frequency_hz, 2.0 * rate);
            assert_eq!(scope.inbound_read_bytes_per_second, 4.0 * rate);
            assert_eq!(scope.inbound_reads_per_second, rate);
            assert_eq!(scope.inbound_write_bytes_per_second, 12.0 * rate);
            assert_eq!(scope.inbound_writes_per_second, 3.0 * rate);
        }
    }

    #[test]
    fn restores_only_fresh_spr_and_emr_pcie_deltas() {
        use crate::metrics::iio::{IioMetrics, tests::assert_pcie_restore};

        let scope = test_scope();
        let stacks = [SPR_IIO_STACKS[3]];
        let mut collector = SprIioCollector::from_discovery(
            vec![UncoreLeader { cpu: 0, scope }],
            vec![iio_socket(scope, &[3])],
        )
        .unwrap();
        let start = Instant::now();
        let sample = |collector: &mut SprIioCollector, ticks, count| {
            let mut events = BTreeMap::new();
            for group in SPR_IIO_EVENT_GROUPS {
                record_group(
                    &mut events,
                    group,
                    [1, 1, 1, ticks],
                    Duration::from_millis(1),
                );
            }
            let mut values = vec![count; 2 * IIO_PCIE_PORT_COUNT];
            values[IIO_PCIE_PORT_COUNT..].fill(2 * count);
            let ports = PCIE
                .advance(
                    &mut collector.packages[0].free_running,
                    scope,
                    &stacks,
                    (start + Duration::from_secs(ticks), values),
                )
                .unwrap();
            let key = test_stack_scope(scope, stacks[0]);
            SprIioMetrics::from_measurements(BTreeMap::from([(key, events)]), ports).unwrap()
        };
        sample(&mut collector, 0, 0);
        let initial = sample(&mut collector, 1, 32);
        let mut config = crate::metrics::testing::pmu_config(BoxType::Iio, 7, 1000);
        config.program.groups[0].units = BTreeMap::from([(0, BTreeSet::from([3]))]);
        collector.set_config(Some(config)).unwrap();
        collector.set_config(None).unwrap();
        let baseline = sample(&mut collector, 2, 1000);
        let fresh = sample(&mut collector, 3, 1096);
        let samples = [initial, baseline, fresh];
        assert_pcie_restore(0x8f, samples.clone().map(IioMetrics::Spr));
        assert_pcie_restore(0xcf, samples.map(IioMetrics::Emr));
    }

    #[test]
    fn computes_spr_pcie_port_metrics() {
        let scope = test_scope();
        let previous = (
            Instant::now(),
            vec![0; SPR_IIO_STACKS.len() * IIO_PCIE_PORT_COUNT * 2],
        );
        let mut current_values = vec![0; SPR_IIO_STACKS.len() * IIO_PCIE_PORT_COUNT * 2];
        current_values[0] = 100;
        current_values[1] = 1 << 47;
        current_values[SPR_IIO_STACKS.len() * IIO_PCIE_PORT_COUNT] = 200;
        let current = (previous.0 + Duration::from_millis(100), current_values);
        let ports = PCIE
            .metrics(scope, &SPR_IIO_STACKS, &previous, &current)
            .unwrap();

        assert_eq!(ports[0].read_bytes_per_second, 32_000.0);
        assert_eq!(ports[0].stack, SPR_IIO_STACKS[0]);
        assert_eq!(ports[1].read_bytes_per_second, (1_u64 << 47) as f64 * 320.0);
        assert_eq!(ports[0].write_bytes_per_second, 64_000.0);
    }

    #[test]
    fn wraps_sparse_spr_pcie_reads_and_writes_in_stack_order() {
        let stacks = [SPR_IIO_STACKS[3], SPR_IIO_STACKS[11]];
        let start = Instant::now();
        let mut addresses = Vec::new();
        let before = PCIE
            .read(&stacks, |address| {
                addresses.push(address);
                Ok(u64::MAX)
            })
            .unwrap();
        let expected = [0x3830, 0x38b0, 0x3838, 0x38b8]
            .into_iter()
            .flat_map(|base| base..base + 8)
            .collect::<Vec<_>>();
        assert_eq!(addresses, expected);
        assert_eq!(before, [(1 << 48) - 1; 32]);
        let after = PCIE
            .read(&stacks, |address| Ok((1 << 48) | (address & 0xff)))
            .unwrap();
        let ports = PCIE
            .metrics(
                test_scope(),
                &stacks,
                &(start, before),
                &(start + Duration::from_secs(1), after),
            )
            .unwrap();
        assert_eq!(ports.len(), 16);
        assert_eq!(ports[9].stack, stacks[1]);
        assert_eq!(ports[9].port_id, 1);
        assert_eq!(ports[9].read_bytes_per_second, 178.0 * 32.0);
        assert_eq!(ports[9].write_bytes_per_second, 186.0 * 32.0);
    }

    #[test]
    fn rejects_invalid_pcie_windows() {
        let stacks = [SPR_IIO_STACKS[3]];
        let start = Instant::now();
        let end = start + Duration::from_secs(1);
        let baseline = (start, vec![0; 16]);
        let current = (end, vec![0; 16]);
        let short = (end, vec![0; 15]);
        for (before, after, reason) in [
            (&short, &current, "length"),
            (&baseline, &short, "length"),
            (&baseline, &baseline, "zero"),
            (&current, &baseline, "backwards"),
        ] {
            let error = PCIE
                .metrics(test_scope(), &stacks, before, after)
                .unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn reads_spr_pcie_ports_for_selected_stacks() {
        let scope = test_scope();
        let stacks = [SPR_IIO_STACKS[10]];
        let previous = (
            Instant::now(),
            vec![0; stacks.len() * IIO_PCIE_PORT_COUNT * 2],
        );
        let mut current_values = vec![0; stacks.len() * IIO_PCIE_PORT_COUNT * 2];
        current_values[0] = 100;
        current_values[stacks.len() * IIO_PCIE_PORT_COUNT] = 200;
        let current = (previous.0 + Duration::from_millis(100), current_values);
        let ports = PCIE.metrics(scope, &stacks, &previous, &current).unwrap();

        assert_eq!(ports.len(), IIO_PCIE_PORT_COUNT);
        assert_eq!(ports[0].read_bytes_per_second, 32_000.0);
        assert_eq!(ports[0].stack, SPR_IIO_STACKS[10]);
        assert_eq!(ports[0].write_bytes_per_second, 64_000.0);
    }

    #[test]
    fn maps_discovered_spr_iio_box_ids_to_stacks() {
        assert_eq!(SprIioStack::from_box_id(0), Some(SPR_IIO_STACKS[0]));
        assert_eq!(SprIioStack::from_box_id(10), Some(SPR_IIO_STACKS[10]));
        assert_eq!(SprIioStack::from_box_id(12), None);
    }

    fn iio_socket(scope: UncoreScope, ids: &[u16]) -> UncoreDiscoverySocketBoxes {
        UncoreDiscoverySocketBoxes {
            scope,
            boxes: ids
                .iter()
                .map(|&id| {
                    UncoreBoxDiscovery::from_words([
                        4 | (2 << 8) | (48 << 16) | (8 << 24),
                        0x3000 + u64::from(id) * 0x10,
                        1 | (u64::from(id) << 16),
                    ])
                })
                .collect(),
        }
    }

    #[test]
    fn assigns_all_supported_stacks_by_scope_and_preserves_package_config_ids() {
        let a = UncoreScope {
            die_id: Some(0),
            ..test_scope()
        };
        let b = UncoreScope {
            die_id: Some(1),
            ..a
        };
        let c = UncoreScope { package_id: 3, ..a };
        let leaders = [(4, a), (8, b), (12, c)].map(|(cpu, scope)| UncoreLeader { cpu, scope });
        let mut sockets = vec![
            iio_socket(a, &[11, 1, 12, 2]),
            iio_socket(b, &[4]),
            iio_socket(c, &[1]),
        ];
        sockets[0].boxes[3].access_type = 1;
        for _ in 0..2 {
            sockets.reverse();
            let collector =
                SprIioCollector::from_discovery(leaders.to_vec(), sockets.clone()).unwrap();
            assert_eq!(
                collector
                    .packages
                    .iter()
                    .flat_map(|p| p.units.iter().map(|unit| (unit.cpu, unit.stack.id)))
                    .collect::<Vec<_>>(),
                [(4, 1), (4, 11), (8, 4), (12, 1)]
            );
            assert_eq!(collector.topology.get(0, 11).unwrap().cpu, 4);
            assert_eq!(collector.topology.get(0, 4).unwrap().cpu, 8);
            assert_eq!(collector.topology.get(3, 1).unwrap().cpu, 12);
            for (package, id, base) in [(0, 1, 0x3010), (0, 11, 0x30b0), (3, 1, 0x3010)] {
                let unit = collector.topology.get(package, id).unwrap();
                let group =
                    config::fixtures::group(0, package, &[id], &[(CounterSlot::General(0), 1)]);
                let addresses = unit
                    .config_writes(&group)
                    .into_iter()
                    .map(|(address, _)| address)
                    .collect::<Vec<_>>();
                assert_eq!(
                    addresses,
                    [base, base, base, base + 2, base + 3, base + 4, base + 5]
                );
                assert_eq!(iio_counter_offset(unit.stack, 0), base + 8);
                assert_eq!(iio_counter_offset(unit.stack, 3), base + 11);
            }
            assert_eq!(
                collector.config_units(),
                BTreeMap::from([(0, BTreeSet::from([1, 4, 11])), (3, BTreeSet::from([1]))])
            );
        }
    }

    #[test]
    fn rejects_inconsistent_iio_registers_before_building_config_targets() {
        let scope = UncoreScope {
            package_id: 3,
            ..test_scope()
        };
        let leader = UncoreLeader { cpu: 8, scope };
        let check = |change: fn(&mut UncoreBoxDiscovery), actual: &str, expected: &str| {
            let mut socket = iio_socket(scope, &[11, 0]);
            change(&mut socket.boxes[1]);
            let error = SprIioCollector::from_discovery(vec![leader], vec![socket]).unwrap_err();
            for detail in ["IIO", "ID 0", "package_id: 3", actual, expected] {
                assert!(error.contains(detail), "{error}");
            }
        };
        check(|u| u.box_control = 0x3010, "0x3010", "expected 0x3000");
        check(
            |u| u.box_control = u64::MAX,
            "0xffffffffffffffff",
            "expected 0x3000",
        );
        check(|u| u.control_offset = 3, "0x3003", "expected 0x3002");
        check(|u| u.counter_offset = 7, "0x3007", "expected 0x3008");
        check(|u| u.bit_width = 44, "width 44", "expected 48");
        check(|u| u.num_registers = 3, "3 counters", "expected at least 4");
    }

    #[test]
    fn rejects_missing_ambiguous_and_unaddressable_iio_stacks() {
        let a = UncoreLeader {
            cpu: 0,
            scope: test_scope(),
        };
        let b = UncoreLeader {
            cpu: 8,
            scope: UncoreScope {
                die_group_id: Some(1),
                ..test_scope()
            },
        };
        let first = iio_socket(a.scope, &[0]);
        let second = iio_socket(b.scope, &[1]);
        let mut mmio = second.clone();
        mmio.boxes[0].access_type = 1;
        for (other, reason) in [
            (first.clone(), "duplicate"),
            (iio_socket(b.scope, &[0]), "duplicate SPR/EMR IIO stack 0"),
            (
                iio_socket(b.scope, &[1, 1]),
                "duplicate SPR/EMR IIO stack 1",
            ),
            (iio_socket(b.scope, &[12]), "no supported"),
            (iio_socket(b.scope, &[]), "no SPR/EMR IIO MSR boxes"),
            (mmio, "no SPR/EMR IIO MSR boxes"),
        ] {
            let error = SprIioCollector::from_discovery(vec![a, b], vec![first.clone(), other])
                .unwrap_err();
            assert!(
                error.contains(reason) && error.contains("UncoreScope"),
                "{error}"
            );
        }
        assert!(
            SprIioCollector::from_discovery(vec![a, b], vec![first.clone()])
                .unwrap_err()
                .contains("CPU 8")
        );
        assert!(
            SprIioCollector::from_discovery(vec![a], vec![first.clone(), second])
                .unwrap_err()
                .contains("no CPU leader")
        );
        assert!(SprIioCollector::from_discovery(vec![a, a], vec![first]).is_err());
        let large = UncoreScope {
            package_id: 65536,
            ..test_scope()
        };
        assert!(
            SprIioCollector::from_discovery(
                vec![UncoreLeader { scope: large, ..a }],
                vec![iio_socket(large, &[1])]
            )
            .unwrap_err()
            .contains("65536")
        );
    }

    #[test]
    fn uses_spr_iio_address_map() {
        assert_eq!(iio_unit_control_offset(SPR_IIO_STACKS[0]), 0x3000);
        assert_eq!(iio_counter_offset(SPR_IIO_STACKS[0], 0), 0x3008);
        assert_eq!(SPR_IIO_STACKS[0].clock_counter, 0x340e);
        assert_eq!(iio_control_offset(SPR_IIO_STACKS[0], 0), 0x3002);
        assert_eq!(iio_unit_control_offset(SPR_IIO_STACKS[11]), 0x30b0);
        assert_eq!(iio_pcie_read_counter_offset(SPR_IIO_STACKS[9], 7), 0x3897);
        assert_eq!(iio_pcie_write_counter_offset(SPR_IIO_STACKS[9], 7), 0x389f);
    }

    #[test]
    fn schedules_only_public_perfmon_spr_iio_events() {
        // Event and umask of UNC_IIO_CLOCKTICKS,
        // DATA_REQ_OF_CPU.MEM_WRITE/MEM_READ.ALL_PARTS and
        // TXN_REQ_OF_CPU.MEM_WRITE/MEM_READ in sapphirerapids_uncore.json and
        // emeraldrapids_uncore.json. Those files list TXN_REQ_OF_CPU only per
        // part (channel masks 0x01 to 0x80); the default counts all parts
        // (0xff). COMP_BUF_INSERTS (0xc2) and COMP_BUF_OCCUPANCY (0xd5) are
        // only in the experimental files.
        let public = [
            (0x01, 0x00),
            (0x83, 0x01),
            (0x83, 0x04),
            (0x84, 0x01),
            (0x84, 0x04),
        ];

        for group in SPR_IIO_EVENT_GROUPS {
            for event in group.events {
                assert!(
                    event.kind == IioEventKind::Unused
                        || public.contains(&(event.event, event.umask)),
                    "{event:?}"
                );
            }
        }
    }

    #[test]
    fn encodes_spr_unit_control() {
        assert_eq!(UNIT_FREEZE, 0x001);
        assert_eq!(FREEZE_AND_RESET_SEQUENCE, [0x001, 0x101, 0x201]);
        assert_eq!(UNIT_UNFREEZE, 0x000);
    }

    #[test]
    fn encodes_spr_iio_counter_control() {
        assert_eq!(
            iio_counter_control(0x83, 0x01, 0x00ff, 0x07, true),
            0x0007_0ff0_0000_0183
        );
        assert_eq!(
            iio_counter_control(0xc0, 0x84, 0x0800, 0x02, false),
            0x0002_8000_0000_84c0
        );
        assert_eq!(
            SPR_IIO_EVENT_GROUPS[1].controls(iio_counter_control),
            [0x0007_0ff0_0000_0184, 0x0007_0ff0_0000_0484, 0, 1]
        );
    }

    #[test]
    fn configured_and_default_iio_controls_match_on_spr_and_emr() {
        use crate::arch::IntelServerCpuModel::{EmeraldRapids, SapphireRapids};

        let mut group = SPR_IIO_EVENT_GROUPS[0];
        group.events[0].channel_mask = 0xfff;
        let expected = [0x0007_fff0_0000_0183, 0x0007_0ff0_0000_0483, 0, 1];
        assert_eq!(group.controls(iio_counter_control), expected);
        for model in [SapphireRapids, EmeraldRapids] {
            assert_eq!(spr_pmon::fixtures::iio_controls(model), expected);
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

    fn test_scope() -> UncoreScope {
        UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        }
    }

    fn test_stack_scope(scope: UncoreScope, stack: SprIioStack) -> IioStackScope {
        IioStackScope { scope, stack }
    }

    fn config_collector() -> SprIioCollector {
        let a = test_scope();
        let b = UncoreScope { package_id: 1, ..a };
        SprIioCollector::from_discovery(
            vec![
                UncoreLeader { cpu: 0, scope: a },
                UncoreLeader { cpu: 56, scope: b },
            ],
            vec![iio_socket(a, &[0, 3, 11]), iio_socket(b, &[0, 3, 11])],
        )
        .unwrap()
    }

    #[test]
    fn programs_a_config_group_on_one_stack() {
        // UNC_IIO_DATA_REQ_BY_CPU.MEM_READ.PART0 as the spec programs it.
        let group = config::fixtures::group(
            0,
            0,
            &[3],
            &[(CounterSlot::General(2), 0x0007_0010_0000_04c0)],
        );
        let unit = IioUnit {
            cpu: 0,
            stack: SPR_IIO_STACKS[3],
        };

        assert_eq!(
            unit.event_writes(SPR_IIO_EVENT_GROUPS[1])
                .collect::<Vec<_>>(),
            [
                (0x3032, 0x0007_0ff0_0000_0184),
                (0x3033, 0x0007_0ff0_0000_0484),
                (0x3034, 0),
                (0x3035, 1),
            ]
        );
        assert_eq!(
            unit.config_writes(&group),
            [
                (0x3030, 0x001),
                (0x3030, 0x101),
                (0x3030, 0x201),
                (0x3032, 0),
                (0x3033, 0),
                (0x3034, 0x0007_0010_0000_04c0),
                (0x3035, 0),
            ]
        );
    }

    #[test]
    fn runs_iio_configs_on_emerald_rapids_stacks() {
        config::fixtures::assert_runs_configs(
            &mut crate::metrics::iio::IioCollector::Emr(config_collector()),
            BoxType::Iio,
            (0..2)
                .map(|package| (package, BTreeSet::from([0, 3, 11])))
                .collect(),
            IIO_COUNTER_COUNT,
            false,
        );
    }

    #[test]
    fn runs_iio_configs_on_present_stacks() {
        config::fixtures::assert_runs_configs(
            &mut crate::metrics::iio::IioCollector::Spr(config_collector()),
            BoxType::Iio,
            (0..2)
                .map(|package| (package, BTreeSet::from([0, 3, 11])))
                .collect(),
            IIO_COUNTER_COUNT,
            false,
        );
    }

    #[test]
    fn setting_a_config_discards_free_running_readings() {
        let mut collector = config_collector();
        for package in &mut collector.packages {
            package.free_running.previous = Some((Instant::now(), vec![1]));
        }

        collector.set_config(None).unwrap();

        assert!(
            collector
                .packages
                .iter()
                .all(|package| package.free_running.previous.is_none())
        );
    }

    #[test]
    fn schedules_iio_config_groups() {
        config::fixtures::assert_config_schedule(BoxType::Iio);
    }
}
