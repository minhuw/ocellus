use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use super::control::{IMC_CONFIG_BOX, PciEventGroup, PciEventSpec};
use super::measurement::{ChannelReading, EventMeasurement, record_channel, required_measurement};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal;
use crate::metal::arch::skx::pmon;
use crate::metal::pci::{PciBus, PciDeviceSpec, PciLocation};
use crate::metrics::common::measurement_schedule;
use crate::metrics::uncore;
use crate::metrics::uncore::hsx::{self, HsxUncoreScope, HsxUncoreSpec, HsxUncoreUnit};
use crate::metrics::uncore::timing::measure_units;
use crate::pmu_config::types::{CountAccumulator, PmuConfig, UncoreCounts};
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

const IMC_EVENT_GROUPS: [HsxImcEventGroup; 2] = [
    HsxImcEventGroup::commands(
        HsxImcEventKind::ReadCas,
        HsxImcEventKind::WriteCas,
        HsxImcEventKind::Activate,
        HsxImcEventKind::PageMissPrecharge,
    ),
    HsxImcEventGroup {
        events: [
            HsxImcEventSpec::average(HsxImcEventKind::RpqNonEmpty, 0x11, 0x00),
            HsxImcEventSpec::average(HsxImcEventKind::WpqNonEmpty, 0x21, 0x00),
            HsxImcEventSpec::average(HsxImcEventKind::WpqFull, 0x22, 0x00),
            HsxImcEventSpec::disabled(),
        ],
    },
];

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct HsxImcMetricsByScope {
    pub activate_commands_per_second: f64,
    pub frequency_hz: f64,
    pub page_miss_precharge_commands_per_second: f64,
    pub read_cas_commands_per_second: f64,
    pub read_bytes_per_second: f64,
    pub rpq_non_empty_ratio: f64,
    #[serde(flatten)]
    pub scope: HsxUncoreScope,
    pub write_cas_commands_per_second: f64,
    pub write_bytes_per_second: f64,
    pub wpq_full_ratio: f64,
    pub wpq_non_empty_ratio: f64,
}

impl HsxImcMetricsByScope {
    fn from_measurements(
        scope: HsxUncoreScope,
        imc_measurements: &BTreeMap<HsxImcEventKind, EventMeasurement>,
    ) -> Result<Self, String> {
        let activate = required_measurement(imc_measurements, HsxImcEventKind::Activate)?;
        let page_miss_precharge =
            required_measurement(imc_measurements, HsxImcEventKind::PageMissPrecharge)?;
        let read_cas = required_measurement(imc_measurements, HsxImcEventKind::ReadCas)?;
        let read_queue = required_measurement(imc_measurements, HsxImcEventKind::RpqNonEmpty)?;
        let write_cas = required_measurement(imc_measurements, HsxImcEventKind::WriteCas)?;
        let write_queue = required_measurement(imc_measurements, HsxImcEventKind::WpqNonEmpty)?;
        let write_queue_full = required_measurement(imc_measurements, HsxImcEventKind::WpqFull)?;

        Ok(Self {
            activate_commands_per_second: activate.rate(),
            frequency_hz: read_cas.frequency_hz(),
            page_miss_precharge_commands_per_second: page_miss_precharge.rate(),
            read_cas_commands_per_second: read_cas.rate(),
            read_bytes_per_second: read_cas.bytes_per_second(),
            rpq_non_empty_ratio: read_queue.per_cycle(),
            scope,
            write_cas_commands_per_second: write_cas.rate(),
            write_bytes_per_second: write_cas.bytes_per_second(),
            wpq_full_ratio: write_queue_full.per_cycle(),
            wpq_non_empty_ratio: write_queue.per_cycle(),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct HsxImcMetrics {
    pub scopes: Vec<HsxImcMetricsByScope>,
}

impl HsxImcMetrics {
    fn from_measurements(
        imc_measurements: BTreeMap<HsxUncoreScope, BTreeMap<HsxImcEventKind, EventMeasurement>>,
    ) -> Result<Self, String> {
        let mut scopes = Vec::with_capacity(imc_measurements.len());

        for (scope, scope_measurements) in imc_measurements {
            scopes.push(HsxImcMetricsByScope::from_measurements(
                scope,
                &scope_measurements,
            )?);
        }

        Ok(Self { scopes })
    }
}

#[derive(Debug)]
pub struct HsxImcCollector {
    channels: Vec<HsxImcChannel>,
    config: Option<CountAccumulator>,
    next_group: usize,
}

impl HsxImcCollector {
    /// The IMC channels of each package that PMU configs can program.
    /// Unit id: the channel's index in the model's IMC channel table, 0..=7 from D20:F0 to D24:F1.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        hsx::unit_map(self.channels.iter().map(HsxImcChannel::config_unit))
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    pub fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        // The default sample resets every channel, which clears its controls,
        // and programs its group and DCLK, on every slice.
        let Some(config) = config else {
            self.config = None;
            return Ok(());
        };
        IMC_CONFIG_BOX.check_config(&config.program, &self.config_units())?;
        self.config = Some(CountAccumulator::new(config));

        Ok(())
    }

    /// Samples the set config for `interval`; `cycle` sets the group temporal
    /// groups start from. Its counts are cumulative since the config was set.
    pub async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "no PMU config is set for HSX IMC".to_string())?;
        let units = self
            .channels
            .iter()
            .map(|channel| (channel.config_unit(), &channel.unit))
            .collect::<Vec<_>>();

        IMC_CONFIG_BOX
            .sample_config(&units, accumulator, interval, cycle)
            .await
    }
}

impl HsxImcCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        Ok(Self {
            channels: discover_channels(model)?,
            config: None,
            next_group: 0,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<HsxImcMetrics, String> {
        if interval.is_zero() {
            return Err("HSX IMC measure interval must be non-zero".to_string());
        }

        let mut measurements = BTreeMap::new();
        let channels = &self.channels;

        for (group, duration) in self.schedule(interval) {
            program_channels(channels, group)?;
            let running = measure_units(
                channels,
                duration,
                |channel| channel.unit.unfreeze(),
                |channel| channel.unit.freeze(),
            )
            .await?;
            for (index, (channel, time)) in channels.iter().zip(running).enumerate() {
                record_channel(
                    measurements.entry(channel.scope).or_default(),
                    index,
                    group.events.map(|event| (event.kind, event.aggregate)),
                    channel.read()?,
                    time,
                );
            }
        }

        self.rotate_group();

        HsxImcMetrics::from_measurements(measurements)
    }

    fn rotate_group(&mut self) {
        self.next_group = (self.next_group + 1) % IMC_EVENT_GROUPS.len();
    }

    fn schedule(
        &self,
        interval: Duration,
    ) -> impl ExactSizeIterator<Item = (HsxImcEventGroup, Duration)> {
        measurement_schedule(&IMC_EVENT_GROUPS, self.next_group, interval)
    }
}

#[derive(Debug)]
pub struct HsxImcPrometheusMetrics {
    activate_commands_per_second: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    frequency_hz: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    page_miss_precharge_commands_per_second: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    read_cas_commands_per_second: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    read_bytes_per_second: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    rpq_non_empty_ratio: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    write_cas_commands_per_second: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    write_bytes_per_second: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    wpq_full_ratio: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
    wpq_non_empty_ratio: Family<HsxImcScopeLabels, Gauge<f64, AtomicU64>>,
}

impl HsxImcPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        let metrics = Self {
            activate_commands_per_second:
                Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            frequency_hz: Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            page_miss_precharge_commands_per_second: Family::<
                HsxImcScopeLabels,
                Gauge<f64, AtomicU64>,
            >::default(),
            read_cas_commands_per_second:
                Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            read_bytes_per_second: Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            rpq_non_empty_ratio: Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            write_cas_commands_per_second:
                Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            write_bytes_per_second: Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            wpq_full_ratio: Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
            wpq_non_empty_ratio: Family::<HsxImcScopeLabels, Gauge<f64, AtomicU64>>::default(),
        };

        registry.register(
            "ocellus_haswell_imc_activate_commands_per_second",
            "Interval-derived Haswell IMC activate commands per second",
            metrics.activate_commands_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_frequency_hz",
            "Mean Haswell IMC DCLK frequency across channels in the package, in hertz",
            metrics.frequency_hz.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_page_miss_precharge_commands_per_second",
            "Interval-derived Haswell IMC page-miss precharge commands per second",
            metrics.page_miss_precharge_commands_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_read_cas_commands_per_second",
            "Interval-derived Haswell IMC read CAS commands per second",
            metrics.read_cas_commands_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_read_bytes_per_second",
            "Interval-derived Haswell IMC read bandwidth in bytes per second",
            metrics.read_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_rpq_non_empty_ratio",
            "Haswell IMC read pending queue non-empty cycle ratio, mean non-empty cycle rate divided by mean DCLK across channels in the package",
            metrics.rpq_non_empty_ratio.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_write_cas_commands_per_second",
            "Interval-derived Haswell IMC write CAS commands per second",
            metrics.write_cas_commands_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_write_bytes_per_second",
            "Interval-derived Haswell IMC write bandwidth in bytes per second",
            metrics.write_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_wpq_full_ratio",
            "Haswell IMC write pending queue full cycle ratio, mean full cycle rate divided by mean DCLK across channels in the package",
            metrics.wpq_full_ratio.clone(),
        );
        registry.register(
            "ocellus_haswell_imc_wpq_non_empty_ratio",
            "Haswell IMC write pending queue non-empty cycle ratio, mean non-empty cycle rate divided by mean DCLK across channels in the package",
            metrics.wpq_non_empty_ratio.clone(),
        );
        metrics
    }

    pub fn update(&self, metrics: HsxImcMetrics) {
        for scope in metrics.scopes {
            let labels = HsxImcScopeLabels::from_scope(scope.scope);

            self.activate_commands_per_second
                .get_or_create(&labels)
                .set(scope.activate_commands_per_second);
            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.page_miss_precharge_commands_per_second
                .get_or_create(&labels)
                .set(scope.page_miss_precharge_commands_per_second);
            self.read_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.read_cas_commands_per_second);
            self.read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.read_bytes_per_second);
            self.rpq_non_empty_ratio
                .get_or_create(&labels)
                .set(scope.rpq_non_empty_ratio);
            self.write_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.write_cas_commands_per_second);
            self.write_bytes_per_second
                .get_or_create(&labels)
                .set(scope.write_bytes_per_second);
            self.wpq_full_ratio
                .get_or_create(&labels)
                .set(scope.wpq_full_ratio);
            self.wpq_non_empty_ratio
                .get_or_create(&labels)
                .set(scope.wpq_non_empty_ratio);
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct HsxImcScopeLabels {
    package: String,
}

impl HsxImcScopeLabels {
    fn from_scope(scope: HsxUncoreScope) -> Self {
        Self {
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Debug)]
struct HsxImcChannel {
    /// Index in the model's IMC channel table, kept when other channels
    /// are absent.
    id: u16,
    scope: HsxUncoreScope,
    unit: HsxUncoreUnit,
}

impl HsxImcChannel {
    fn new(
        id: u16,
        location: metal::pci::PciLocation,
        scope: HsxUncoreScope,
    ) -> Result<Self, String> {
        Ok(Self {
            id,
            scope,
            unit: HsxUncoreUnit::new(location)?,
        })
    }

    /// The channel's package and unit id in PMU configs.
    fn config_unit(&self) -> (u16, u16) {
        (self.scope.package_id as u16, self.id)
    }

    fn read(&self) -> Result<ChannelReading, String> {
        Ok(ChannelReading {
            counters: [
                self.unit.read_counter(0)?,
                self.unit.read_counter(1)?,
                self.unit.read_counter(2)?,
                self.unit.read_counter(3)?,
            ],
            ticks: self.unit.read_fixed_counter()?,
        })
    }
}

type HsxImcEventGroup = PciEventGroup<HsxImcEventKind>;
type HsxImcEventSpec = PciEventSpec<HsxImcEventKind>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HsxImcEventKind {
    Activate,
    PageMissPrecharge,
    ReadCas,
    RpqNonEmpty,
    WpqFull,
    WpqNonEmpty,
    WriteCas,
}

fn discover_channels(model: IntelServerCpuModel) -> Result<Vec<HsxImcChannel>, String> {
    let spec = HsxUncoreSpec::from_model(model)
        .ok_or_else(|| format!("HSX IMC collection is not supported for {model:?}"))?;
    let bus_scopes = hsx::bus_scopes(spec)?;
    let mut channels = Vec::new();

    for bus_scope in bus_scopes {
        for (id, location) in present_channels(
            spec,
            bus_scope,
            metal::pci::probe_intel_device_matching_spec_on_bus,
        )? {
            channels.push(HsxImcChannel::new(id, location, bus_scope.scope)?);
        }
    }

    if channels.is_empty() {
        return Err(format!("failed to discover any {} IMC channels", spec.name));
    }

    Ok(channels)
}

fn present_channels(
    spec: HsxUncoreSpec,
    bus_scope: hsx::HsxSocketBusScope,
    mut probe: impl FnMut(PciDeviceSpec, PciBus) -> Result<Option<PciLocation>, String>,
) -> Result<Vec<(u16, PciLocation)>, String> {
    let package = bus_scope.scope.package_id;
    let bus = bus_scope.bus;
    let locations = spec
        .imc_channels
        .iter()
        .map(|&channel| {
            probe(channel, bus).map_err(|error| {
                format!(
                    "{} IMC on package {package} at PCI {}: {error}",
                    spec.name,
                    channel.location(bus)
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let channels = hsx::present_units(&locations, std::convert::identity);
    if channels.is_empty() {
        return Err(format!(
            "no {} IMC channels on package {package} (PCI bus {bus})",
            spec.name
        ));
    }
    Ok(channels)
}

fn program_channels(channels: &[HsxImcChannel], group: HsxImcEventGroup) -> Result<(), String> {
    uncore::program_pci_units(
        channels
            .iter()
            .map(|channel| (&channel.unit.device, pmon::UNIT_FREEZE_AND_RESET)),
        group.writes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::uncore::config::{ConfigTarget, config_schedule, config_targets};
    use crate::metrics::uncore::hsx::config_fixtures::*;
    use crate::pmu_config::types::{BoxType, ChaFilters, CountUnit, CounterSlot, Grouping};

    #[test]
    fn computes_hsx_imc_metrics() {
        let scope = test_scope();
        let metrics = HsxImcMetrics::from_measurements(BTreeMap::from([(
            scope,
            BTreeMap::from([
                measurement(HsxImcEventKind::Activate, 1_000, 1_000, 100),
                measurement(HsxImcEventKind::PageMissPrecharge, 700, 1_000, 100),
                measurement(HsxImcEventKind::ReadCas, 2_000, 1_000, 100),
                measurement(HsxImcEventKind::WriteCas, 3_000, 1_000, 100),
                measurement(HsxImcEventKind::RpqNonEmpty, 400, 1_000, 100),
                measurement(HsxImcEventKind::WpqNonEmpty, 600, 1_000, 100),
                measurement(HsxImcEventKind::WpqFull, 20, 1_000, 100),
            ]),
        )]))
        .unwrap();

        let imc = metrics.scopes[0];

        assert_eq!(imc.activate_commands_per_second, 10_000.0);
        assert_eq!(imc.page_miss_precharge_commands_per_second, 7_000.0);
        assert_eq!(imc.read_bytes_per_second, 1_280_000.0);
        assert_eq!(imc.write_bytes_per_second, 1_920_000.0);
        assert_eq!(imc.rpq_non_empty_ratio, 0.4);
        assert_eq!(imc.wpq_non_empty_ratio, 0.6);
        assert_eq!(imc.wpq_full_ratio, 0.02);
    }

    #[test]
    fn averages_queue_cycle_events_across_channels() {
        let group = IMC_EVENT_GROUPS[1];
        let readings = [ChannelReading {
            counters: [400, 600, 10, 20],
            ticks: 1_000,
        }; 2];
        let mut measurements = BTreeMap::new();
        for (index, reading) in readings.into_iter().enumerate() {
            record_channel(
                &mut measurements,
                index,
                group.events.map(|event| (event.kind, event.aggregate)),
                reading,
                Duration::from_secs(1),
            );
        }
        assert_eq!(measurements.len(), 3);
        for (event, count) in group.events.into_iter().zip(readings[0].counters) {
            if let Some(kind) = event.kind {
                assert_eq!(measurements[&kind].rate(), count as f64);
            }
        }
    }

    #[test]
    fn keeps_fractional_queue_and_clock_averages() {
        let mut measurements = BTreeMap::new();
        for (index, (cycles, ticks)) in [(1, 2), (0, 1)].into_iter().enumerate() {
            record_channel(
                &mut measurements,
                index,
                IMC_EVENT_GROUPS[1]
                    .events
                    .map(|event| (event.kind, event.aggregate)),
                ChannelReading {
                    counters: [cycles, 0, 0, 0],
                    ticks,
                },
                Duration::from_secs(1),
            );
        }
        let queue = &measurements[&HsxImcEventKind::RpqNonEmpty];
        assert_eq!(queue.rate(), 0.5);
        assert_eq!(queue.frequency_hz(), 1.5);
        assert_eq!(queue.per_cycle(), 1.0 / 3.0);
    }

    #[test]
    fn schedules_short_interval_once_per_group() {
        let collector = test_collector();
        let slices = collector.schedule(Duration::from_millis(100));

        assert_eq!(
            slices.collect::<Vec<_>>(),
            IMC_EVENT_GROUPS.map(|group| (group, Duration::from_millis(50)))
        );
    }

    #[test]
    fn gives_each_group_half_of_a_long_interval() {
        let collector = test_collector();
        let slices = collector.schedule(Duration::from_secs(1));

        assert_eq!(slices.len(), 10);
        for (position, (group, duration)) in slices.enumerate() {
            assert_eq!(duration, Duration::from_millis(100));
            assert_eq!(group, IMC_EVENT_GROUPS[position % 2]);
        }
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector();

        let [a, b] = IMC_EVENT_GROUPS;
        for expected in [[a, b], [b, a], [a, b]] {
            let slices = collector.schedule(Duration::from_millis(100));
            assert_eq!(slices.map(|(group, _)| group).collect::<Vec<_>>(), expected);
            collector.rotate_group();
        }
    }

    fn measurement(
        kind: HsxImcEventKind,
        value: u64,
        ticks: u64,
        milliseconds: u64,
    ) -> (HsxImcEventKind, EventMeasurement) {
        (
            kind,
            EventMeasurement::single(value, ticks, Duration::from_millis(milliseconds)),
        )
    }

    #[test]
    fn defaults_skip_disabled_slots_and_write_dclk_last() {
        assert_eq!(
            IMC_EVENT_GROUPS[0].writes().collect::<Vec<_>>(),
            [
                (0xd8, 0x52_0304),
                (0xdc, 0x52_0c04),
                (0xe0, 0x52_0b01),
                (0xe4, 0x52_0102),
                (0xf0, 0x48_0000),
            ]
        );
        assert_eq!(
            IMC_EVENT_GROUPS[1].writes().collect::<Vec<_>>(),
            [
                (0xd8, 0x52_0011),
                (0xdc, 0x52_0021),
                (0xe0, 0x52_0022),
                (0xf0, 0x48_0000),
            ]
        );
        let channels = [test_channel(0, 0, &[0xff; 0x100])];
        program_channels(&channels, IMC_EVENT_GROUPS[1]).unwrap();
        assert_eq!(
            [0xf4, 0xd8, 0xdc, 0xe0, 0xe4, 0xf0]
                .map(|offset| channels[0].unit.read_dword(offset).unwrap()),
            [
                0x3_0103,
                0x52_0011,
                0x52_0021,
                0x52_0022,
                u32::MAX,
                0x48_0000
            ]
        );
    }

    #[test]
    fn programs_two_general_counters_and_dclk_on_channel_3() {
        let program = config_program(
            BoxType::Imc,
            Grouping::Fixed,
            vec![config_group(
                0,
                vec![
                    config_counter(CounterSlot::General(0), 0x40_0304),
                    config_counter(CounterSlot::General(3), 0x40_0c04),
                    config_counter(CounterSlot::Fixed, 0x40_0000),
                ],
                BTreeMap::from([(1, BTreeSet::from([3]))]),
            )],
        );
        let slices = config_schedule(&program, Duration::from_secs(1), 0);
        assert_eq!(
            config_targets(&program, &slices[0]),
            [ConfigTarget {
                package: 1,
                unit: 3,
                group: &program.groups[0],
            }]
        );
        assert_eq!(
            IMC_CONFIG_BOX.unit_writes(&program.groups[0]).unwrap(),
            vec![
                (0xf4, 0x3_0103),
                (0xd8, 0x42_0304),
                (0xdc, 0),
                (0xe0, 0),
                (0xe4, 0x42_0c04),
                (0xf0, 0x48_0000),
            ]
        );
    }

    #[test]
    fn fixed_only_and_empty_groups_clear_all_general_controls() {
        for (counters, fixed) in [
            (
                vec![config_counter(CounterSlot::Fixed, 0x40_0000)],
                0x48_0000,
            ),
            (vec![], 0),
        ] {
            let group = config_group(3, counters, BTreeMap::new());
            assert_eq!(
                IMC_CONFIG_BOX.unit_writes(&group).unwrap(),
                [
                    (0xf4, 0x3_0103),
                    (0xd8, 0),
                    (0xdc, 0),
                    (0xe0, 0),
                    (0xe4, 0),
                    (0xf0, fixed),
                ]
            );
        }
        let wide = config_group(
            3,
            vec![config_counter(CounterSlot::Fixed, 1 << 32)],
            BTreeMap::new(),
        );
        assert_eq!(
            IMC_CONFIG_BOX.unit_writes(&wide).unwrap_err(),
            "IMC config group 3 slot fixed control 0x100000000 does not fit in 32 bits"
        );
    }

    #[test]
    fn clears_dclk_control_of_groups_without_fixed() {
        let group = config_group(
            0,
            vec![config_counter(CounterSlot::General(1), 0x40_0304)],
            BTreeMap::from([(0, BTreeSet::from([0]))]),
        );

        assert_eq!(
            IMC_CONFIG_BOX.unit_writes(&group).unwrap(),
            vec![
                (0xf4, 0x3_0103),
                (0xd8, 0),
                (0xdc, 0x42_0304),
                (0xe0, 0),
                (0xe4, 0),
                (0xf0, 0),
            ]
        );
    }

    fn test_bus() -> hsx::HsxSocketBusScope {
        hsx::HsxSocketBusScope {
            bus: PciBus {
                bus: 0x7f,
                group: 1,
            },
            scope: HsxUncoreScope { package_id: 1 },
        }
    }

    #[test]
    fn distinguishes_a_missing_channel_from_a_failed_probe() {
        for model in [
            IntelServerCpuModel::HaswellXeon,
            IntelServerCpuModel::BroadwellXeon,
        ] {
            let spec = HsxUncoreSpec::from_model(model).unwrap();
            let error = present_channels(spec, test_bus(), |_, _| Ok(None)).unwrap_err();
            assert!(
                error.contains("package 1") && error.contains("0001:7f"),
                "{error}"
            );
            for failure in ["permission denied", "I/O failure", "wrong device ID"] {
                let error = present_channels(spec, test_bus(), |channel, bus| {
                    if channel == spec.imc_channels[7] {
                        Err(failure.to_string())
                    } else {
                        Ok(Some(channel.location(bus)))
                    }
                })
                .unwrap_err();
                assert!(
                    error.contains("0001:7f:18.1")
                        && error.contains("package 1")
                        && error.contains(failure),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn numbers_channels_by_their_index_in_the_channel_table() {
        // D21:F0, the third channel of the table, is absent.
        let spec = HsxUncoreSpec::from_model(IntelServerCpuModel::BroadwellXeon).unwrap();
        let present = present_channels(spec, test_bus(), |channel, bus| {
            Ok((channel.device != 21 || channel.function != 0).then_some(channel.location(bus)))
        })
        .unwrap();
        assert_eq!(
            present
                .iter()
                .map(|(id, location)| (*id, location.device, location.function))
                .collect::<Vec<_>>(),
            vec![
                (0, 20, 0),
                (1, 20, 1),
                (3, 21, 1),
                (4, 23, 0),
                (5, 23, 1),
                (6, 24, 0),
                (7, 24, 1),
            ]
        );

        let mut collector = test_collector();
        collector.channels = present
            .iter()
            .map(|&(id, _)| test_channel(1, id, &[0; 0x100]))
            .collect();
        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(1, BTreeSet::from([0, 1, 3, 4, 5, 6, 7]))])
        );
    }

    #[test]
    fn rejects_configs_imc_channels_cannot_count() {
        let host = BTreeMap::from([(0, BTreeSet::from([0, 1, 3])), (1, (0..8).collect())]);
        let valid = || {
            config_program(
                BoxType::Imc,
                Grouping::Fixed,
                vec![config_group(
                    0,
                    vec![
                        config_counter(CounterSlot::General(3), 0x40_0304),
                        config_counter(CounterSlot::Fixed, 0x40_0000),
                    ],
                    BTreeMap::from([(0, BTreeSet::from([0, 3])), (1, BTreeSet::from([7]))]),
                )],
            )
        };
        IMC_CONFIG_BOX.check_config(&valid(), &host).unwrap();

        let mut ha = valid();
        ha.box_type = BoxType::Ha;
        let mut package = valid();
        package.groups[0].units.insert(2, BTreeSet::from([0]));
        let mut channel = valid();
        channel.groups[0].units.insert(0, BTreeSet::from([2]));
        let mut slot = valid();
        slot.groups[0]
            .counters
            .push(config_counter(CounterSlot::General(4), 0x40_0304));
        let mut control = valid();
        control.groups[0].counters[0].control = 1 << 32;
        let mut filters = valid();
        filters.groups[0].filters = Some(ChaFilters {
            filter0: 0,
            filter1: 0,
        });

        for (program, error) in [
            (ha, "Haswell-EP/Broadwell-EP IMC cannot count a ha config"),
            (
                package,
                "IMC config group 0 runs on package 2, which has no IMC channels on this host",
            ),
            (
                channel,
                "IMC config group 0 runs on channel 2 of package 0, which this host does not have",
            ),
            (
                slot,
                "IMC config group 0: Haswell-EP/Broadwell-EP IMC channels have no counter slot 4",
            ),
            (
                control,
                "IMC config group 0 slot 3 control 0x100000000 does not fit in 32 bits",
            ),
            (
                filters,
                "IMC config group 0 has filters, which IMC channels do not have",
            ),
        ] {
            assert_eq!(
                IMC_CONFIG_BOX.check_config(&program, &host),
                Err(error.to_string())
            );
        }
    }

    #[test]
    fn counts_a_config_on_its_channels_only() {
        let mut collector = test_collector();
        collector.channels = vec![
            test_channel(1, 0, &test_config_space()),
            test_channel(1, 3, &test_config_space()),
        ];
        collector
            .set_config(Some(config(dclk_and_cas_program())))
            .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();

        for (cas, dclk) in [(5, 1_000), (10, 2_000)] {
            let counts = runtime
                .block_on(collector.sample_config(Duration::from_millis(1), 0))
                .unwrap();
            assert_eq!(
                count_values(&counts),
                vec![
                    (1, CountUnit::Box(3), CounterSlot::General(0), cas),
                    (1, CountUnit::Box(3), CounterSlot::Fixed, dclk),
                ]
            );
            assert!(counts.running[0].seconds >= 0.001);
        }

        let registers = |channel: &HsxImcChannel| {
            [0xf4, 0xd8, 0xdc, 0xe0, 0xe4, 0xf0]
                .map(|offset| channel.unit.read_dword(offset).unwrap())
        };
        // Channel 3 ends frozen, with the group's controls; channel 0 is in
        // no group and keeps what it had.
        assert_eq!(
            registers(&collector.channels[1]),
            [0x3_0100, 0x42_0304, 0, 0, 0, 0x48_0000]
        );
        assert_eq!(
            registers(&collector.channels[0]),
            [0, 0, 0x40_0001, 0x40_0001, 0x40_0001, 0]
        );
    }

    #[test]
    fn restarts_counts_when_the_config_changes() {
        let mut collector = test_collector();
        collector.channels = vec![test_channel(1, 3, &test_config_space())];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let sample = |collector: &mut HsxImcCollector| {
            runtime
                .block_on(collector.sample_config(Duration::from_millis(1), 0))
                .unwrap()
        };
        let cas = |counts: &UncoreCounts| count_values(counts)[0].3;

        collector
            .set_config(Some(config(dclk_and_cas_program())))
            .unwrap();
        sample(&mut collector);
        assert_eq!(cas(&sample(&mut collector)), 10);

        // An invalid config leaves the current one and its counts alone.
        let mut elsewhere = dclk_and_cas_program();
        elsewhere.groups[0].units = BTreeMap::from([(1, BTreeSet::from([2]))]);
        assert!(collector.set_config(Some(config(elsewhere))).is_err());
        assert_eq!(cas(&sample(&mut collector)), 15);

        // Setting a config, even the same one again, restarts its counts.
        collector
            .set_config(Some(config(dclk_and_cas_program())))
            .unwrap();
        let restarted = collector.config.as_ref().unwrap().counts();
        assert!(count_values(&restarted).iter().all(|count| count.3 == 0));
        assert!(
            restarted
                .running
                .iter()
                .all(|running| running.seconds == 0.0)
        );
        assert_eq!(cas(&sample(&mut collector)), 5);

        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
        assert_eq!(
            runtime.block_on(collector.sample_config(Duration::from_millis(1), 0)),
            Err("no PMU config is set for HSX IMC".to_string())
        );
    }

    /// CAS reads on counter 0 and DCLK, on channel 3 of package 1.
    fn dclk_and_cas_program() -> crate::pmu_config::types::ProgrammedBoxType {
        config_program(
            BoxType::Imc,
            Grouping::Fixed,
            vec![config_group(
                0,
                vec![
                    config_counter(CounterSlot::General(0), 0x40_0304),
                    config_counter(CounterSlot::Fixed, 0x40_0000),
                ],
                BTreeMap::from([(1, BTreeSet::from([3]))]),
            )],
        )
    }

    /// A channel's config space whose counter 0 holds 5 above bit 48 junk,
    /// DCLK 1000, and controls 1-3 a stale event.
    fn test_config_space() -> [u8; 0x100] {
        let mut config_space = [0_u8; 0x100];
        config_space[0xa0..0xa8].copy_from_slice(&((0xabcd_u64 << 48) | 5).to_le_bytes());
        config_space[0xd0..0xd8].copy_from_slice(&1_000_u64.to_le_bytes());
        for offset in [0xdc, 0xe0, 0xe4] {
            config_space[offset..offset + 4].copy_from_slice(&0x40_0001_u32.to_le_bytes());
        }
        config_space
    }

    fn test_channel(package_id: u32, id: u16, config_space: &[u8]) -> HsxImcChannel {
        HsxImcChannel {
            id,
            scope: HsxUncoreScope { package_id },
            unit: HsxUncoreUnit::from_config_space(config_space),
        }
    }

    fn test_collector() -> HsxImcCollector {
        HsxImcCollector {
            channels: Vec::new(),
            config: None,
            next_group: 0,
        }
    }

    fn test_scope() -> HsxUncoreScope {
        HsxUncoreScope { package_id: 0 }
    }
}
