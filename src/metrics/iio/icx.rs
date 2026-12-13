use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::events::{
    self, CLOCKTICKS, IioEventGroup, IioEventKind, IioEventSpec, InboundRates, UNUSED,
    required_measurement,
};
use super::pcie::{self, IioFreeRunningCounters, PcieCounters};
use super::registration::{
    CompletionGauges, InboundGauges, PcieGauges, PcieHelp, ScopeGauge, ScopeLabels, frequency,
};

use super::{IIO_COUNTER_COUNT, IioEventMeasurement, latency_seconds, sample_groups, schedule};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metrics::common::ratio;
use crate::metrics::uncore::config;
use crate::metrics::uncore::skx::{UncoreScope, uncore_leaders};
use crate::metrics::uncore::spr_pmon;
use crate::pmu_config::types::{CountAccumulator, PmuConfig, UncoreCounts};

const IIO_PCIE_PORT_COUNT: usize = 8;
const IIO_UNIT_COUNT: usize = 6;
const PCIE: PcieCounters<IcxIioStack, IcxIioPciePortMetrics, 1> = PcieCounters {
    ports_per_stack: IIO_PCIE_PORT_COUNT,
    width: 48,
    bytes_per_count: 32.0,
    offsets: [iio_pcie_read_counter_offset],
    port: |scope, stack, port_id, [read_bytes_per_second]| IcxIioPciePortMetrics {
        port_id,
        read_bytes_per_second,
        scope,
        stack,
    },
};

const ICX_IIO_STACKS: [IcxIioStack; IIO_UNIT_COUNT] = [
    IcxIioStack::new(0, "pcie0", 0x0a50, 0x0a51, 0x0a58, 0x0aa0),
    IcxIioStack::new(1, "pcie1", 0x0a70, 0x0a71, 0x0a78, 0x0ab0),
    IcxIioStack::new(2, "mcp", 0x0a90, 0x0a91, 0x0a98, 0x0ac0),
    IcxIioStack::new(3, "pcie2", 0x0ae0, 0x0ae1, 0x0ae8, 0x0b30),
    IcxIioStack::new(4, "pcie3", 0x0b00, 0x0b01, 0x0b08, 0x0b40),
    IcxIioStack::new(5, "cbdma_dmi", 0x0b20, 0x0b21, 0x0b28, 0x0b50),
];

const ICX_IIO_EVENT_GROUPS: [IioEventGroup; 3] = [
    IioEventGroup::inbound_dwords(IioEventSpec::sum(
        IioEventKind::CompletionOccupancy,
        0xd5,
        0xff,
        0x0000,
        0x04,
    )),
    IioEventGroup::inbound_transactions(IioEventSpec::sum(
        IioEventKind::CompletionInserts,
        0xc2,
        0x03,
        0x00ff,
        0x04,
    )),
    IioEventGroup {
        events: [UNUSED, UNUSED, UNUSED, CLOCKTICKS],
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IcxIioStack {
    id: usize,
    label: &'static str,
    unit_control: u64,
    counter_base: u64,
    control_base: u64,
    pcie_read_base: u64,
}

impl IcxIioStack {
    const fn new(
        id: usize,
        label: &'static str,
        unit_control: u64,
        counter_base: u64,
        control_base: u64,
        pcie_read_base: u64,
    ) -> Self {
        Self {
            id,
            label,
            unit_control,
            counter_base,
            control_base,
            pcie_read_base,
        }
    }

    pub const fn id(self) -> usize {
        self.id
    }

    pub const fn label(self) -> &'static str {
        self.label
    }
}

impl serde::Serialize for IcxIioStack {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.label())
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct IcxIioPciePortMetrics {
    pub port_id: u32,
    pub read_bytes_per_second: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub stack: IcxIioStack,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct IcxIioScopeMetrics {
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub completion_inserts_per_second: f64,
    pub completion_latency_seconds: f64,
    pub completion_occupancy_entries: f64,
    pub frequency_hz: f64,
    pub stack: IcxIioStack,
    pub inbound_read_bytes_per_second: f64,
    pub inbound_reads_per_second: f64,
    pub inbound_write_bytes_per_second: f64,
    pub inbound_writes_per_second: f64,
}

impl IcxIioScopeMetrics {
    fn from_measurements(
        stack_scope: IioStackScope,
        measurements: &BTreeMap<IioEventKind, IioEventMeasurement>,
    ) -> Result<Self, String> {
        let clockticks = required_measurement(measurements, IioEventKind::Clockticks)?;
        let completion_ticks =
            required_measurement(measurements, IioEventKind::CompletionClockticks)?;
        let completion_inserts =
            required_measurement(measurements, IioEventKind::CompletionInserts)?;
        let completion_occupancy =
            required_measurement(measurements, IioEventKind::CompletionOccupancy)?;
        let inbound = InboundRates::from_measurements(measurements)?;

        Ok(Self {
            scope: stack_scope.scope,
            completion_inserts_per_second: completion_inserts.rate(),
            completion_latency_seconds: latency_seconds(
                completion_occupancy,
                completion_inserts,
                clockticks,
            ),
            completion_occupancy_entries: ratio(completion_occupancy.value, completion_ticks.value),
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
pub struct IcxIioMetrics {
    pub ports: Vec<IcxIioPciePortMetrics>,
    pub scopes: Vec<IcxIioScopeMetrics>,
}

impl IcxIioMetrics {
    fn from_measurements(
        measurements: IioMeasurements,
        ports: Vec<IcxIioPciePortMetrics>,
    ) -> Result<Self, String> {
        let scopes = super::collect_scopes(measurements, IcxIioScopeMetrics::from_measurements)?;

        Ok(Self { ports, scopes })
    }
}

#[derive(Debug)]
pub struct IcxIioCollector {
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    next_group: usize,
    packages: Vec<IioPackage>,
    topology: config::ConfigTopology<IioUnit>,
}

impl IcxIioCollector {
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

    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let collector = Self::from_packages(discover_packages(architecture.intel_server_model())?)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(packages: Vec<IioPackage>) -> Result<Self, String> {
        let topology = config::ConfigTopology::from_units(
            "Ice Lake IIO stack",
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
            Some(IntelServerCpuModel::IceLakeXeon)
        )
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<IcxIioMetrics, String> {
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
            schedule(&ICX_IIO_EVENT_GROUPS, self.next_group, interval),
            IioUnit::freeze_and_reset,
            |unit, group| unit.program(group.controls(iio_counter_control)),
            |unit| unit.stack,
            record_group,
        )
        .await?;
        let ports = read_pcie_ports(&mut self.packages)?;
        let metrics = IcxIioMetrics::from_measurements(measurements, ports)?;
        self.next_group = (self.next_group + 1) % ICX_IIO_EVENT_GROUPS.len();
        Ok(metrics)
    }
}

#[derive(Debug)]
pub struct IcxIioPrometheusMetrics {
    completion: CompletionGauges,
    frequency_hz: ScopeGauge,
    inbound: InboundGauges,
    pcie: PcieGauges<1>,
}

impl IcxIioPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            completion: CompletionGauges::register(registry),
            frequency_hz: frequency(registry),
            inbound: InboundGauges::register(registry),
            pcie: PcieHelp::InboundOutbound.register_read_only(registry),
        }
    }

    pub fn update(&self, metrics: IcxIioMetrics) {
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
                [port.read_bytes_per_second],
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
    fn new(cpu: u32, scope: UncoreScope) -> Self {
        let units = ICX_IIO_STACKS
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

type IioUnit = super::skx::StackUnit<IcxIioStack>;

type IioStackScope = super::StackScope<IcxIioStack>;
type IioMeasurements = super::StackMeasurements<IcxIioStack>;

fn iio_counter_control(
    event: u8,
    umask: u8,
    channel_mask: u16,
    function_class_mask: u8,
    overflow_enabled: bool,
) -> u64 {
    let select = pmon::counter_control(event, umask, overflow_enabled);
    spr_pmon::iio_counter_control(select, channel_mask, function_class_mask)
}

fn discover_packages(model: IntelServerCpuModel) -> Result<Vec<IioPackage>, String> {
    if !matches!(model, IntelServerCpuModel::IceLakeXeon) {
        return Err(format!(
            "Ice Lake IIO collection is not supported for {model:?}"
        ));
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

fn iio_control_offset(stack: IcxIioStack, counter_index: usize) -> u64 {
    stack.control_base + counter_index as u64
}

fn iio_counter_offset(stack: IcxIioStack, counter_index: usize) -> u64 {
    stack.counter_base + counter_index as u64
}

fn iio_pcie_read_counter_offset(stack: IcxIioStack, port_index: usize) -> u64 {
    stack.pcie_read_base + port_index as u64
}

fn iio_unit_control_offset(stack: IcxIioStack) -> u64 {
    stack.unit_control
}

fn record_group(
    measurements: &mut BTreeMap<IioEventKind, IioEventMeasurement>,
    group: IioEventGroup,
    counters: [u64; IIO_COUNTER_COUNT],
    running: Duration,
) -> Result<(), String> {
    let ticks = group_ticks(group, counters)?;
    for event in group.events {
        if event.kind == IioEventKind::CompletionOccupancy {
            measurements
                .entry(IioEventKind::CompletionClockticks)
                .or_default()
                .add(ticks, running);
        }
    }
    events::record_group(measurements, group, counters, running);
    Ok(())
}

fn group_ticks(group: IioEventGroup, counters: [u64; IIO_COUNTER_COUNT]) -> Result<u64, String> {
    group
        .events
        .into_iter()
        .enumerate()
        .find_map(|(counter_index, event)| {
            (event.kind == IioEventKind::Clockticks).then_some(counters[counter_index])
        })
        .ok_or_else(|| "IIO event group is missing interval clockticks".to_string())
}

fn read_pcie_ports(packages: &mut [IioPackage]) -> Result<Vec<IcxIioPciePortMetrics>, String> {
    let mut ports = Vec::new();

    for package in packages {
        ports.extend(PCIE.sample(&mut package.free_running, package.scope, &ICX_IIO_STACKS)?);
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
    use crate::pmu_config::types::{BoxType, CounterSlot};

    fn scope_sample() -> IcxIioMetrics {
        let scope = test_scope();
        IcxIioMetrics::from_measurements(
            BTreeMap::from([(
                test_stack_scope(scope, ICX_IIO_STACKS[0]),
                BTreeMap::from([
                    measurement(IioEventKind::Clockticks, 1_000),
                    measurement(IioEventKind::CompletionClockticks, 1_000),
                    measurement(IioEventKind::CompletionInserts, 200),
                    measurement(IioEventKind::CompletionOccupancy, 400),
                    measurement(IioEventKind::InboundReadDwords, 300),
                    measurement(IioEventKind::InboundReadTransactions, 30),
                    measurement(IioEventKind::InboundWriteDwords, 500),
                    measurement(IioEventKind::InboundWriteTransactions, 50),
                ]),
            )]),
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn computes_icx_iio_scope_metrics() {
        let metrics = scope_sample();
        let scope_metrics = metrics.scopes[0];
        assert_eq!(scope_metrics.completion_inserts_per_second, 2_000.0);
        assert_eq!(scope_metrics.completion_latency_seconds, 0.0002);
        assert_eq!(scope_metrics.completion_occupancy_entries, 0.4);
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(scope_metrics.inbound_read_bytes_per_second, 12_000.0);
        assert_eq!(scope_metrics.inbound_reads_per_second, 300.0);
        assert_eq!(scope_metrics.inbound_write_bytes_per_second, 20_000.0);
        assert_eq!(scope_metrics.inbound_writes_per_second, 500.0);
        assert_eq!(scope_metrics.stack, ICX_IIO_STACKS[0]);
    }

    #[test]
    fn exports_icx_iio_gauges() {
        use crate::metrics::iio::{IioMetrics, tests};

        let mut metrics = scope_sample();
        metrics.ports.push(IcxIioPciePortMetrics {
            scope: tests::PORT_SCOPE,
            stack: ICX_IIO_STACKS[0],
            port_id: 2,
            read_bytes_per_second: 101.0,
        });
        tests::assert_registry_output(0x6a, IioMetrics::Icx(metrics), "pcie0");
    }

    #[test]
    fn computes_icx_completion_occupancy_from_matching_ticks() {
        let scope = test_scope();
        let mut events = BTreeMap::new();
        let counters = [[500, 300, 400, 1000], [50, 30, 200, 1000], [0, 0, 0, 1000]];
        for (group, values) in ICX_IIO_EVENT_GROUPS.into_iter().zip(counters) {
            record_group(&mut events, group, values, Duration::from_millis(100)).unwrap();
        }
        let key = test_stack_scope(scope, ICX_IIO_STACKS[0]);
        let metrics =
            IcxIioMetrics::from_measurements(BTreeMap::from([(key, events)]), Vec::new()).unwrap();

        assert_eq!(metrics.scopes[0].completion_occupancy_entries, 0.4);
    }

    #[test]
    fn unequal_group_windows_keep_fractional_rates_and_latency() {
        let mut events = BTreeMap::new();
        for (group, ms) in ICX_IIO_EVENT_GROUPS.into_iter().zip([2, 4, 1]) {
            record_group(&mut events, group, [3, 1, 1, 2], Duration::from_millis(ms)).unwrap();
        }
        let key = test_stack_scope(test_scope(), ICX_IIO_STACKS[0]);
        let metrics = IcxIioScopeMetrics::from_measurements(key, &events).unwrap();
        assert_eq!(metrics.inbound_read_bytes_per_second, 2000.0);
        assert_eq!(metrics.inbound_reads_per_second, 250.0);
        assert_eq!(metrics.completion_inserts_per_second, 250.0);
        assert_eq!(metrics.completion_occupancy_entries, 0.5);
        assert!((metrics.completion_latency_seconds - 2.0 * 0.007 / 6.0).abs() < 1e-12);
    }

    fn sample_pcie(
        package: &mut IioPackage,
        time: Instant,
        count: u64,
    ) -> Vec<IcxIioPciePortMetrics> {
        PCIE.advance(
            &mut package.free_running,
            package.scope,
            &ICX_IIO_STACKS,
            (time, vec![count; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT]),
        )
        .unwrap()
    }

    #[test]
    fn restores_only_fresh_pcie_reads() {
        use crate::metrics::iio::{IioMetrics, tests::assert_pcie_restore};

        let mut collector = config_collector();
        let scope = test_scope();
        let start = Instant::now();
        let sample = |collector: &mut IcxIioCollector, ticks, count| {
            let mut events = BTreeMap::new();
            for group in ICX_IIO_EVENT_GROUPS {
                record_group(
                    &mut events,
                    group,
                    [1, 1, 1, ticks],
                    Duration::from_millis(1),
                )
                .unwrap();
            }
            let time = start + Duration::from_secs(ticks);
            let ports = sample_pcie(&mut collector.packages[0], time, count);
            let key = test_stack_scope(scope, ICX_IIO_STACKS[0]);
            IioMetrics::Icx(
                IcxIioMetrics::from_measurements(BTreeMap::from([(key, events)]), ports).unwrap(),
            )
        };
        sample(&mut collector, 0, 0);
        let initial = sample(&mut collector, 1, 32);
        let config = crate::metrics::testing::pmu_config(BoxType::Iio, 7, 1000);
        collector.set_config(Some(config)).unwrap();
        collector.set_config(None).unwrap();
        let baseline = sample(&mut collector, 2, 1000);
        let fresh = sample(&mut collector, 3, 1096);
        assert_pcie_restore(0x6a, [initial, baseline, fresh]);
    }

    #[test]
    fn reads_only_icx_inbound_ports_and_wraps_at_48_bits() {
        let start = Instant::now();
        let mut addresses = Vec::new();
        let before = PCIE
            .read(&ICX_IIO_STACKS, |address| {
                addresses.push(address);
                Ok(u64::MAX)
            })
            .unwrap();
        let expected = [0x0aa0, 0x0ab0, 0x0ac0, 0x0b30, 0x0b40, 0x0b50]
            .into_iter()
            .flat_map(|base| base..base + 8)
            .collect::<Vec<_>>();
        assert_eq!(addresses, expected);
        assert_eq!(before, [(1 << 48) - 1; 48]);
        let after = PCIE
            .read(&ICX_IIO_STACKS, |address| Ok((1 << 48) | (address & 7)))
            .unwrap();
        let ports = PCIE
            .metrics(
                test_scope(),
                &ICX_IIO_STACKS,
                &(start, before),
                &(start + Duration::from_millis(250), after),
            )
            .unwrap();
        assert_eq!(ports.len(), 48);
        assert_eq!(ports[47].stack, ICX_IIO_STACKS[5]);
        assert_eq!(ports[47].port_id, 7);
        assert_eq!(ports[47].read_bytes_per_second, 1024.0);
    }

    #[test]
    fn computes_icx_pcie_port_metrics() {
        let scope = test_scope();
        let previous = (
            Instant::now(),
            vec![0; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT],
        );
        let mut current_values = vec![0; IIO_UNIT_COUNT * IIO_PCIE_PORT_COUNT];
        current_values[0] = 100;
        current_values[1] = 1 << 47;
        let current = (previous.0 + Duration::from_millis(100), current_values);
        let ports = PCIE
            .metrics(scope, &ICX_IIO_STACKS, &previous, &current)
            .unwrap();

        assert_eq!(ports[0].read_bytes_per_second, 32_000.0);
        assert_eq!(ports[0].stack, ICX_IIO_STACKS[0]);
        assert_eq!(ports[1].read_bytes_per_second, (1_u64 << 47) as f64 * 320.0);
    }

    #[test]
    fn uses_documented_icx_iio_address_map() {
        assert_eq!(iio_unit_control_offset(ICX_IIO_STACKS[0]), 0x0a50);
        assert_eq!(iio_counter_offset(ICX_IIO_STACKS[0], 0), 0x0a51);
        assert_eq!(iio_control_offset(ICX_IIO_STACKS[0], 0), 0x0a58);
        assert_eq!(iio_unit_control_offset(ICX_IIO_STACKS[5]), 0x0b20);
        assert_eq!(iio_pcie_read_counter_offset(ICX_IIO_STACKS[5], 7), 0x0b57);
        assert_eq!(
            ICX_IIO_EVENT_GROUPS[0].events[3],
            IioEventSpec::sum(IioEventKind::Clockticks, 0x01, 0x00, 0x0000, 0x00)
        );
        assert_eq!(
            ICX_IIO_EVENT_GROUPS[1].events[3],
            IioEventSpec::sum(IioEventKind::Clockticks, 0x01, 0x00, 0x0000, 0x00)
        );
        assert_eq!(
            ICX_IIO_EVENT_GROUPS[2].events[3],
            IioEventSpec::sum(IioEventKind::Clockticks, 0x01, 0x00, 0x0000, 0x00)
        );
    }

    #[test]
    fn encodes_icx_iio_counter_control() {
        let unit = config_collector().topology.get(0, 3).unwrap();
        assert_eq!(unit.reset_write(), (0x0ae0, 0x30103));
        assert_eq!(unit.counter_base, 0x0ae1);
        assert_eq!(unit.control_base, 0x0ae8);
        assert_eq!(
            ICX_IIO_EVENT_GROUPS[0].controls(iio_counter_control),
            [
                0x0007_0ff0_0052_0183,
                0x0007_0ff0_0052_0483,
                0x0004_0000_0052_ffd5,
                0x0052_0001
            ]
        );
        assert_eq!(
            ICX_IIO_EVENT_GROUPS[1].controls(iio_counter_control),
            [
                0x0007_0ff0_0052_0184,
                0x0007_0ff0_0052_0484,
                0x0004_0ff0_0052_03c2,
                0x0052_0001
            ]
        );
        assert_eq!(
            iio_counter_control(0x83, 0x01, 0x00ff, 0x07, true),
            0x0007_0ff0_0052_0183
        );
        assert_eq!(
            iio_counter_control(0xab, 0xcd, 0xabc, 0x05, false),
            0x0005_abc0_0042_cdab
        );
        assert_eq!(
            ICX_IIO_EVENT_GROUPS[2].controls(iio_counter_control),
            [0, 0, 0, 0x0052_0001]
        );
    }

    #[test]
    fn clears_unused_icx_controls_when_switching_to_clockticks() {
        let unit = config_collector().topology.get(0, 3).unwrap();
        let writes = [ICX_IIO_EVENT_GROUPS[1], ICX_IIO_EVENT_GROUPS[2]]
            .into_iter()
            .flat_map(|group| unit.event_writes(group.controls(iio_counter_control)))
            .collect::<Vec<_>>();
        assert_eq!(
            writes,
            [
                (0x0ae8, 0x0007_0ff0_0052_0184),
                (0x0ae9, 0x0007_0ff0_0052_0484),
                (0x0aea, 0x0004_0ff0_0052_03c2),
                (0x0aeb, 0x0052_0001),
                (0x0ae8, 0),
                (0x0ae9, 0),
                (0x0aea, 0),
                (0x0aeb, 0x0052_0001),
            ]
        );
    }

    #[test]
    fn configured_and_default_icx_iio_controls_differ_only_by_reset_on_used_slots() {
        let mut group = ICX_IIO_EVENT_GROUPS[0];
        group.events[0].channel_mask = 0xfff;
        group.events[2] = UNUSED;
        assert_eq!(
            group.controls(iio_counter_control),
            [0x0007_fff0_0052_0183, 0x0007_0ff0_0052_0483, 0, 0x0052_0001]
        );
        assert_eq!(
            spr_pmon::fixtures::iio_controls(IntelServerCpuModel::IceLakeXeon),
            [0x0007_fff0_0050_0183, 0x0007_0ff0_0050_0483, 0, 0x0050_0001]
        );
    }

    #[test]
    fn encodes_icx_unit_control() {
        assert_eq!(pmon::UNIT_FREEZE, 0x30100);
        assert_eq!(pmon::UNIT_FREEZE_AND_RESET, 0x30103);
        assert_eq!(pmon::UNIT_UNFREEZE, 0x30000);
    }

    #[test]
    fn uses_programmed_clockticks_counter_for_group_ticks() {
        let reading = [11, 22, 33, 44];

        assert_eq!(group_ticks(ICX_IIO_EVENT_GROUPS[0], reading).unwrap(), 44);
    }

    #[test]
    fn supports_only_ice_lake_xeon_iio() {
        assert!(IcxIioCollector::is_supported(&test_architecture(0x6a)));
        assert!(!IcxIioCollector::is_supported(&test_architecture(0x55)));
    }

    fn measurement(kind: IioEventKind, value: u64) -> (IioEventKind, IioEventMeasurement) {
        (
            kind,
            IioEventMeasurement {
                running: Duration::from_millis(100),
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

    fn test_scope() -> UncoreScope {
        UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        }
    }

    fn test_stack_scope(scope: UncoreScope, stack: IcxIioStack) -> IioStackScope {
        IioStackScope { scope, stack }
    }

    fn config_collector() -> IcxIioCollector {
        IcxIioCollector::from_packages(vec![
            IioPackage::new(0, test_scope()),
            IioPackage::new(
                32,
                UncoreScope {
                    package_id: 1,
                    ..test_scope()
                },
            ),
        ])
        .unwrap()
    }

    #[test]
    fn checks_physical_stack_ids_before_programming() {
        config::fixtures::assert_stack_topology(
            |a, b| {
                IcxIioCollector::from_packages(vec![IioPackage::new(4, a), IioPackage::new(9, b)])
                    .map(|collector| collector.topology)
            },
            |unit| unit.cpu,
        );
    }

    #[test]
    fn programs_a_config_group_on_one_stack() {
        // UNC_IIO_DATA_REQ_OF_CPU.MEM_READ.PART0 as the spec programs it.
        let group = config::fixtures::group(
            0,
            0,
            &[2],
            &[(CounterSlot::General(1), 0x0007_0010_0050_0483)],
        );
        let unit = config_collector().topology.get(0, 2).unwrap();

        assert_eq!(
            unit.config_writes(&group),
            [
                (0x0a90, 0x30103),
                (0x0a98, 0),
                (0x0a99, 0x0007_0010_0052_0483),
                (0x0a9a, 0),
                (0x0a9b, 0),
            ]
        );
    }

    #[test]
    fn runs_iio_configs_on_present_stacks() {
        config::fixtures::assert_runs_configs(
            &mut crate::metrics::iio::IioCollector::Icx(config_collector()),
            BoxType::Iio,
            (0..2).map(|package| (package, (0..6).collect())).collect(),
            IIO_COUNTER_COUNT,
            false,
        );
    }

    #[test]
    fn rejected_config_preserves_pcie_baselines_across_packages() {
        let mut collector = config_collector();
        let start = Instant::now();
        for (package, count) in collector.packages.iter_mut().zip([10, 20]) {
            assert!(sample_pcie(package, start, count).is_empty());
        }

        let mut invalid = crate::metrics::testing::pmu_config(BoxType::Iio, 7, 1000);
        invalid.program.groups[0]
            .units
            .insert(1, BTreeSet::from([6]));
        assert!(collector.set_config(Some(invalid)).is_err());
        assert!(!collector.has_config());

        let mut metrics = scope_sample();
        for package in &mut collector.packages {
            metrics
                .ports
                .extend(sample_pcie(package, start + Duration::from_secs(2), 20));
        }
        let mut registry = Registry::default();
        IcxIioPrometheusMetrics::register(&mut registry).update(metrics);
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
        // An unchanged counter still has a valid delta of zero.
        for (package, rate) in [(0, 160), (1, 0)] {
            let labels = format!(
                r#"die="unknown",die_group="unknown",package="{package}",port="0",stack="pcie0""#
            );
            let expected = format!("ocellus_iio_pcie_read_bytes_per_second{{{labels}}} {rate}.0");
            assert!(
                text.lines().any(|line| line == expected),
                "missing {expected}"
            );
        }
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
