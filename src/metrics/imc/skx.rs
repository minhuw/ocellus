use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::ScopeGauges;
use super::control::{IMC_CONFIG_BOX, PciEventGroup, PciEventSpec};
use super::measurement::{ChannelReading, EventMeasurement, record_channel, required_measurement};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal;
use crate::metal::arch::skx::pci::IMC_CHANNELS;
use crate::metal::arch::skx::pmon;
use crate::metal::pci::PciDevice;
use crate::metal::topology::{CpuTopology, TopologyLevelKind};
use crate::metal::ubox::UboxNodeMap;
use crate::metrics::EventProfile;
use crate::metrics::common::{measurement_schedule, topology_label};
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::hsx::{
    self, UNIT_CTL_OFFSET as IMC_UNIT_CTL_OFFSET, mask_counter, read_counter_dwords,
};
use crate::metrics::uncore::timing::measure_units;
use crate::metrics::uncore::{self, read_pci_counters};
use crate::pmu_config::types::{
    CountAccumulator, CounterSlot, PmuConfig, ProgrammedBoxType, ProgrammedGroup, UncoreCounts,
};

const SKX_FAMILY: &str = "Skylake-SP";

const SKX_IMC_QUEUE_GROUP: ImcEventGroup = ImcEventGroup {
    events: [
        PciEventSpec::sum(ImcEventKind::ReadInsert, 0x10, 0),
        PciEventSpec::sum(ImcEventKind::WriteInsert, 0x20, 0),
        PciEventSpec::sum(ImcEventKind::ReadOccupancy, 0x80, 0),
        PciEventSpec::sum(ImcEventKind::WriteOccupancy, 0x81, 0),
    ],
};

const SKX_IMC_COMMAND_GROUP: ImcEventGroup = ImcEventGroup::commands(
    ImcEventKind::ReadCas,
    ImcEventKind::WriteCas,
    ImcEventKind::Activate,
    ImcEventKind::PageMissPrecharge,
);

const SKX_IMC_EVENT_GROUPS: [ImcEventGroup; 2] = [SKX_IMC_QUEUE_GROUP, SKX_IMC_COMMAND_GROUP];

/// The mem-io profiles need only memory bandwidth, so the CAS group counts
/// for the whole interval, as peacock measured it.
const SKX_IMC_COMMAND_EVENT_GROUPS: [ImcEventGroup; 1] = [SKX_IMC_COMMAND_GROUP];

fn skx_imc_event_groups(profile: EventProfile) -> &'static [ImcEventGroup] {
    match profile {
        EventProfile::Default => &SKX_IMC_EVENT_GROUPS,
        EventProfile::MemIo2Hit | EventProfile::MemIoBasic | EventProfile::MemIoItom => {
            &SKX_IMC_COMMAND_EVENT_GROUPS
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct ImcScope {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_group_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_id: Option<u32>,
    pub package_id: u32,
}

impl ImcScope {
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

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ImcScopeMetrics {
    #[serde(flatten)]
    pub scope: ImcScope,
    pub activate_commands_per_second: f64,
    pub frequency_hz: f64,
    pub page_miss_precharge_commands_per_second: f64,
    pub read_cas_commands_per_second: f64,
    pub read_bytes_per_second: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpq_residency_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpq_occupancy_entries: Option<f64>,
    pub write_cas_commands_per_second: f64,
    pub write_bytes_per_second: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wpq_residency_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wpq_occupancy_entries: Option<f64>,
}

impl ImcScopeMetrics {
    /// Queue metrics come only from profiles that measure the queue group.
    fn from_measurements(
        scope: ImcScope,
        measurements: &BTreeMap<ImcEventKind, EventMeasurement>,
        measures_queues: bool,
    ) -> Result<Self, String> {
        let queues = if measures_queues {
            Some(ImcQueueMeasurements {
                read_insert: required_measurement(measurements, ImcEventKind::ReadInsert)?,
                read_occupancy: required_measurement(measurements, ImcEventKind::ReadOccupancy)?,
                write_insert: required_measurement(measurements, ImcEventKind::WriteInsert)?,
                write_occupancy: required_measurement(measurements, ImcEventKind::WriteOccupancy)?,
            })
        } else {
            None
        };
        let activate = required_measurement(measurements, ImcEventKind::Activate)?;
        let page_miss_precharge =
            required_measurement(measurements, ImcEventKind::PageMissPrecharge)?;
        let read_cas = required_measurement(measurements, ImcEventKind::ReadCas)?;
        let write_cas = required_measurement(measurements, ImcEventKind::WriteCas)?;

        Ok(Self {
            scope,
            activate_commands_per_second: activate.rate(),
            frequency_hz: queues
                .as_ref()
                .map_or(read_cas, |queues| queues.read_insert)
                .frequency_hz(),
            page_miss_precharge_commands_per_second: page_miss_precharge.rate(),
            read_cas_commands_per_second: read_cas.rate(),
            read_bytes_per_second: read_cas.bytes_per_second(),
            rpq_residency_seconds: queues
                .as_ref()
                .map(|queues| queues.read_occupancy.residency_seconds(queues.read_insert)),
            rpq_occupancy_entries: queues
                .as_ref()
                .map(|queues| queues.read_occupancy.per_cycle()),
            write_cas_commands_per_second: write_cas.rate(),
            write_bytes_per_second: write_cas.bytes_per_second(),
            wpq_residency_seconds: queues.as_ref().map(|queues| {
                queues
                    .write_occupancy
                    .residency_seconds(queues.write_insert)
            }),
            wpq_occupancy_entries: queues
                .as_ref()
                .map(|queues| queues.write_occupancy.per_cycle()),
        })
    }
}

struct ImcQueueMeasurements<'a> {
    read_insert: &'a EventMeasurement,
    read_occupancy: &'a EventMeasurement,
    write_insert: &'a EventMeasurement,
    write_occupancy: &'a EventMeasurement,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ImcMetrics {
    pub scopes: Vec<ImcScopeMetrics>,
}

impl ImcMetrics {
    fn from_measurements(
        groups: &[ImcEventGroup],
        measurements: BTreeMap<ImcScope, BTreeMap<ImcEventKind, EventMeasurement>>,
    ) -> Result<Self, String> {
        let measures_queues = groups.contains(&SKX_IMC_QUEUE_GROUP);
        let mut scopes = Vec::with_capacity(measurements.len());

        for (scope, scope_measurements) in measurements {
            scopes.push(ImcScopeMetrics::from_measurements(
                scope,
                &scope_measurements,
                measures_queues,
            )?);
        }

        Ok(Self { scopes })
    }
}

#[derive(Debug)]
pub struct SkxImcCollector {
    channels: Vec<ImcChannel>,
    config: Option<CountAccumulator>,
    groups: &'static [ImcEventGroup],
    next_group: usize,
}

impl SkxImcCollector {
    /// The IMC channels of each package that PMU configs can program.
    /// Unit id: the channel's index in its package, 0..=5 by (memory controller, channel).
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        let mut units = BTreeMap::<u16, BTreeSet<u16>>::new();
        for (package, unit) in channel_units(self.channels.iter().map(|channel| channel.scope)) {
            units.entry(package).or_default().insert(unit);
        }

        units
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    pub fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        // The default sample reprograms every counter, DCLK included.
        let Some(config) = config else {
            self.config = None;
            return Ok(());
        };
        check_config(&config.program, &self.config_units())?;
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
            .ok_or_else(|| "no PMU config is set for Skylake-SP IMC".to_string())?;
        if interval.is_zero() {
            return Err("IMC measure interval must be non-zero".to_string());
        }

        let units = channel_units(self.channels.iter().map(|channel| channel.scope));
        config::sample_config(accumulator, interval, cycle, |package, unit| {
            units
                .iter()
                .position(|&id| id == (package, unit))
                .map(|index| &self.channels[index])
                .ok_or_else(|| format!("this host has no IMC channel {unit} in package {package}"))
        })
        .await
    }
}

impl SkxImcCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        Ok(Self {
            channels: discover_channels(architecture.intel_server_model())?,
            config: None,
            groups: &SKX_IMC_EVENT_GROUPS,
            next_group: 0,
        })
    }

    pub fn set_event_profile(&mut self, profile: EventProfile) {
        self.groups = skx_imc_event_groups(profile);
        self.next_group = 0;
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<ImcMetrics, String> {
        if interval.is_zero() {
            return Err("IMC measure interval must be non-zero".to_string());
        }

        let mut measurements = BTreeMap::new();
        let channels = &self.channels;

        for (group, duration) in self.schedule(interval) {
            program_channels(channels, group)?;
            let running =
                measure_units(channels, duration, ImcChannel::unfreeze, ImcChannel::freeze).await?;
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

        ImcMetrics::from_measurements(self.groups, measurements)
    }

    fn rotate_group(&mut self) {
        self.next_group = (self.next_group + 1) % self.groups.len();
    }

    fn schedule(
        &self,
        interval: Duration,
    ) -> impl ExactSizeIterator<Item = (ImcEventGroup, Duration)> {
        measurement_schedule(self.groups, self.next_group, interval)
    }
}

#[derive(Debug)]
pub struct ImcPrometheusMetrics(ScopeGauges<ImcScopeLabels>);

impl ImcPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self(ScopeGauges::register(
            registry,
            "across all channels in this scope (default profile only)",
        ))
    }

    pub fn update(&self, metrics: ImcMetrics) {
        for scope in metrics.scopes {
            let labels = ImcScopeLabels::from_scope(scope.scope);

            let gauges = &self.0;
            gauges
                .activate_commands_per_second
                .get_or_create(&labels)
                .set(scope.activate_commands_per_second);
            gauges
                .frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            gauges
                .page_miss_precharge_commands_per_second
                .get_or_create(&labels)
                .set(scope.page_miss_precharge_commands_per_second);
            gauges
                .read_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.read_cas_commands_per_second);
            gauges
                .read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.read_bytes_per_second);
            if let Some(value) = scope.rpq_residency_seconds {
                gauges
                    .rpq_residency_seconds
                    .get_or_create(&labels)
                    .set(value);
            }
            if let Some(value) = scope.rpq_occupancy_entries {
                gauges
                    .rpq_occupancy_entries
                    .get_or_create(&labels)
                    .set(value);
            }
            gauges
                .write_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.write_cas_commands_per_second);
            gauges
                .write_bytes_per_second
                .get_or_create(&labels)
                .set(scope.write_bytes_per_second);
            if let Some(value) = scope.wpq_residency_seconds {
                gauges
                    .wpq_residency_seconds
                    .get_or_create(&labels)
                    .set(value);
            }
            if let Some(value) = scope.wpq_occupancy_entries {
                gauges
                    .wpq_occupancy_entries
                    .get_or_create(&labels)
                    .set(value);
            }
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ImcScopeLabels {
    die: String,
    die_group: String,
    package: String,
}

impl ImcScopeLabels {
    fn from_scope(scope: ImcScope) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Debug)]
struct ImcChannel {
    device: PciDevice,
    scope: ImcScope,
}

impl ImcChannel {
    fn new(spec: ImcChannelSpec) -> Result<Self, String> {
        Ok(Self {
            device: PciDevice::open(spec.location)?,
            scope: spec.scope,
        })
    }

    fn freeze(&self) -> Result<(), String> {
        self.device
            .write_u32(IMC_UNIT_CTL_OFFSET, pmon::UNIT_FREEZE)
    }

    fn read(&self) -> Result<ChannelReading, String> {
        Ok(ChannelReading {
            counters: read_pci_counters(&self.device, hsx::CTR_OFFSETS, Self::WIDTH)?,
            ticks: self
                .device
                .read_u64(hsx::DCLK_CTR_OFFSET)
                .map(mask_counter)?,
        })
    }

    fn unfreeze(&self) -> Result<(), String> {
        self.device
            .write_u32(IMC_UNIT_CTL_OFFSET, pmon::UNIT_UNFREEZE)
    }
}

impl ConfigBox for ImcChannel {
    const WIDTH: u32 = hsx::COUNTER_WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        uncore::write_pci(&self.device, channel_writes(group)?)
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.freeze()
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.unfreeze()
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let offset = IMC_CONFIG_BOX.counter_offset(SKX_FAMILY, slot)?;
        read_counter_dwords(offset, |offset| self.device.read_u32(offset))
    }
}

#[derive(Clone, Copy, Debug)]
struct ImcChannelSpec {
    location: metal::pci::PciLocation,
    scope: ImcScope,
}

type ImcEventGroup = PciEventGroup<ImcEventKind>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ImcEventKind {
    Activate,
    PageMissPrecharge,
    ReadCas,
    ReadInsert,
    ReadOccupancy,
    WriteCas,
    WriteInsert,
    WriteOccupancy,
}

fn discover_channels(model: IntelServerCpuModel) -> Result<Vec<ImcChannel>, String> {
    let channel_specs = discover_channel_specs(model)?;
    let mut channels = Vec::with_capacity(channel_specs.len());

    for spec in channel_specs {
        channels.push(ImcChannel::new(spec)?);
    }

    Ok(channels)
}

fn discover_channel_specs(model: IntelServerCpuModel) -> Result<Vec<ImcChannelSpec>, String> {
    if !matches!(model, IntelServerCpuModel::SkylakeXeon) {
        return Err(format!("IMC collection is not supported for {model:?}"));
    }

    let bus_scopes = imc_bus_scopes()?;
    let mut channels = Vec::with_capacity(bus_scopes.len() * IMC_CHANNELS.len());

    for (bus, scope) in bus_scopes {
        for spec in IMC_CHANNELS {
            channels.push(ImcChannelSpec {
                location: metal::pci::find_intel_device_matching_spec_on_bus(spec, bus)?,
                scope,
            });
        }
    }

    Ok(channels)
}

fn imc_bus_scopes() -> Result<Vec<(metal::pci::PciBus, ImcScope)>, String> {
    let socket_scopes = imc_scopes()?;
    let package_ids = socket_scopes
        .iter()
        .map(|scope| scope.package_id)
        .collect::<Vec<_>>();
    let node_map = UboxNodeMap::discover(metal::ubox::SKYLAKE_UBOX, &package_ids)?;

    metal::pci::imc_socket_buses(&IMC_CHANNELS, &node_map)?
        .into_iter()
        .map(|socket_bus| {
            let scope =
                metal::ubox::package_scope(&socket_scopes, socket_bus.package_id, |scope| {
                    scope.package_id
                })?;

            Ok((socket_bus.bus, scope))
        })
        .collect()
}

fn imc_scopes() -> Result<Vec<ImcScope>, String> {
    let mut scopes = BTreeMap::new();

    for topology in metal::topology::cpu_topologies()? {
        scopes
            .entry(ImcScope::from_topology(&topology)?)
            .or_insert(topology.cpu);
    }

    if scopes.is_empty() {
        return Err("failed to discover any IMC scopes".to_string());
    }

    Ok(scopes.into_keys().collect())
}

fn program_channels(channels: &[ImcChannel], group: ImcEventGroup) -> Result<(), String> {
    uncore::program_pci_units(
        channels
            .iter()
            .map(|channel| (&channel.device, pmon::UNIT_FREEZE_AND_RESET)),
        group.writes(),
    )
}

/// The package and unit id of each channel, in channel order.
fn channel_units(scopes: impl IntoIterator<Item = ImcScope>) -> Vec<(u16, u16)> {
    let mut next_units = BTreeMap::<u16, u16>::new();

    scopes
        .into_iter()
        .map(|scope| {
            let package = scope.package_id as u16;
            let next_unit = next_units.entry(package).or_default();
            let unit = *next_unit;
            *next_unit += 1;
            (package, unit)
        })
        .collect()
}

/// Errs for a program the IMC channels in `units` cannot count.
fn check_config(
    program: &ProgrammedBoxType,
    units: &BTreeMap<u16, BTreeSet<u16>>,
) -> Result<(), String> {
    IMC_CONFIG_BOX.check_pci_config(SKX_FAMILY, SKX_FAMILY, program, units)
}

/// The (offset, value) writes that program one channel for `group`: freeze
/// and reset the channel, then reset and enable each counter of the group,
/// and write 0 to the controls of the others, DCLK included.
fn channel_writes(group: &ProgrammedGroup) -> Result<Vec<(u64, u32)>, String> {
    IMC_CONFIG_BOX.pci_writes(group, pmon::UNIT_FREEZE_AND_RESET)
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::metrics::uncore::config::{
        ConfigSlice, UnitReading as ConfigReading, config_schedule, config_targets,
        fold_timed_readings,
    };
    use crate::pmu_config::types::{
        Aggregate, BoxType, ChaFilters, CountUnit, EventLabels, Grouping, ProgrammedCounter,
        TemporalStart,
    };

    #[test]
    fn computes_multiplexed_metrics() {
        let scope = test_scope();
        let metrics = ImcMetrics::from_measurements(
            &SKX_IMC_EVENT_GROUPS,
            BTreeMap::from([(
                scope,
                BTreeMap::from([
                    measurement(ImcEventKind::ReadInsert, 200, 1_000, 100),
                    measurement(ImcEventKind::WriteInsert, 300, 1_000, 100),
                    measurement(ImcEventKind::ReadOccupancy, 400, 1_000, 100),
                    measurement(ImcEventKind::WriteOccupancy, 600, 1_000, 100),
                    measurement(ImcEventKind::ReadCas, 2_000, 1_000, 100),
                    measurement(ImcEventKind::WriteCas, 3_000, 1_000, 100),
                    measurement(ImcEventKind::Activate, 1_000, 1_000, 100),
                    measurement(ImcEventKind::PageMissPrecharge, 700, 1_000, 100),
                ]),
            )]),
        )
        .unwrap();

        let scope_metrics = metrics.scopes[0];

        assert_eq!(scope_metrics.activate_commands_per_second, 10_000.0);
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(
            scope_metrics.page_miss_precharge_commands_per_second,
            7_000.0
        );
        assert_eq!(scope_metrics.read_cas_commands_per_second, 20_000.0);
        assert_eq!(scope_metrics.read_bytes_per_second, 1_280_000.0);
        assert_eq!(scope_metrics.write_cas_commands_per_second, 30_000.0);
        assert_eq!(scope_metrics.write_bytes_per_second, 1_920_000.0);
        assert_eq!(scope_metrics.rpq_occupancy_entries, Some(0.4));
        assert_eq!(scope_metrics.wpq_occupancy_entries, Some(0.6));
        assert_close(scope_metrics.rpq_residency_seconds.unwrap(), 0.0002);
        assert_close(scope_metrics.wpq_residency_seconds.unwrap(), 0.0002);
    }

    #[test]
    fn computes_residency_from_occupancy_dclk_and_insert_rate() {
        let occupancy = EventMeasurement::single(800, 400, Duration::from_millis(400));
        let insert = EventMeasurement::single(2_000_000, 200, Duration::from_millis(200));

        assert_close(occupancy.residency_seconds(&insert), 0.0000002);
    }

    #[test]
    fn measures_only_cas_group_for_mem_io_profiles() {
        for profile in [
            EventProfile::MemIo2Hit,
            EventProfile::MemIoBasic,
            EventProfile::MemIoItom,
        ] {
            let mut collector = test_collector();
            collector.set_event_profile(profile);
            let slices = collector.schedule(Duration::from_secs(1));

            assert!(slices.eq([(SKX_IMC_COMMAND_GROUP, Duration::from_millis(100)); 10]));
        }
    }

    #[test]
    fn computes_bandwidth_without_queue_group() {
        let metrics = ImcMetrics::from_measurements(
            &SKX_IMC_COMMAND_EVENT_GROUPS,
            BTreeMap::from([(
                test_scope(),
                BTreeMap::from([
                    measurement(ImcEventKind::ReadCas, 100, 1_000, 100),
                    measurement(ImcEventKind::WriteCas, 50, 1_000, 100),
                    measurement(ImcEventKind::Activate, 10, 1_000, 100),
                    measurement(ImcEventKind::PageMissPrecharge, 5, 1_000, 100),
                ]),
            )]),
        )
        .unwrap();
        let scope_metrics = metrics.scopes[0];

        assert_eq!(scope_metrics.read_bytes_per_second, 64_000.0);
        assert_eq!(scope_metrics.write_bytes_per_second, 32_000.0);
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(scope_metrics.rpq_occupancy_entries, None);
        assert_eq!(scope_metrics.rpq_residency_seconds, None);
        assert_eq!(scope_metrics.wpq_occupancy_entries, None);
        assert_eq!(scope_metrics.wpq_residency_seconds, None);
    }

    #[test]
    fn omits_unmeasured_queue_metrics_from_exposition() {
        let mut registry = Registry::default();
        let prometheus = ImcPrometheusMetrics::register(&mut registry);
        let metrics = ImcMetrics::from_measurements(
            &SKX_IMC_COMMAND_EVENT_GROUPS,
            BTreeMap::from([(
                test_scope(),
                BTreeMap::from([
                    measurement(ImcEventKind::ReadCas, 100, 1_000, 100),
                    measurement(ImcEventKind::WriteCas, 50, 1_000, 100),
                    measurement(ImcEventKind::Activate, 10, 1_000, 100),
                    measurement(ImcEventKind::PageMissPrecharge, 5, 1_000, 100),
                ]),
            )]),
        )
        .unwrap();
        prometheus.update(metrics);
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();

        assert!(text.contains("ocellus_imc_read_bytes_per_second{"));
        assert!(!text.contains("ocellus_imc_rpq_occupancy_entries{"));
        assert!(!text.contains("ocellus_imc_wpq_residency_seconds{"));
    }

    #[test]
    fn schedules_short_interval_once_per_group() {
        let collector = test_collector();
        let slices = collector.schedule(Duration::from_millis(100));

        assert_eq!(
            slices.collect::<Vec<_>>(),
            SKX_IMC_EVENT_GROUPS.map(|group| (group, Duration::from_millis(50)))
        );
    }

    #[test]
    fn schedules_long_interval_with_bounded_slices() {
        let collector = test_collector();
        let slices = collector.schedule(Duration::from_secs(1));

        let round = SKX_IMC_EVENT_GROUPS.map(|group| (group, Duration::from_millis(100)));
        assert_eq!(slices.collect::<Vec<_>>(), round.repeat(5));
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector();

        let [a, b] = SKX_IMC_EVENT_GROUPS;
        for expected in [[a, b], [b, a], [a, b]] {
            let slices = collector.schedule(Duration::from_millis(100));
            assert_eq!(slices.map(|(group, _)| group).collect::<Vec<_>>(), expected);
            collector.rotate_group();
        }
    }

    #[test]
    fn wraps_48_bit_counters() {
        assert_eq!(mask_counter((1_u64 << 50) | 7), 7);
    }

    #[test]
    fn computes_rates_from_actual_running_time() {
        let rate = |running| EventMeasurement::single(100, 0, running).rate();
        assert_eq!(rate(Duration::from_millis(100)), 1_000.0);
        assert_eq!(rate(Duration::ZERO), 0.0);
    }

    #[test]
    fn accumulates_repeated_multiplex_slices() {
        let mut measurements = BTreeMap::new();
        for (inserts, ticks, ms) in [(100, 1_000, 100), (200, 2_000, 200)] {
            record_channel(
                &mut measurements,
                0,
                SKX_IMC_QUEUE_GROUP
                    .events
                    .map(|event| (event.kind, event.aggregate)),
                ChannelReading {
                    counters: [inserts, 0, 0, 0],
                    ticks,
                },
                Duration::from_millis(ms),
            );
        }
        let measurement = &measurements[&ImcEventKind::ReadInsert];
        assert_eq!(measurement.rate(), 1_000.0);
        assert_eq!(measurement.frequency_hz(), 10_000.0);
    }

    #[test]
    fn numbers_channels_within_each_package() {
        let scope = |package_id| ImcScope {
            die_group_id: None,
            die_id: None,
            package_id,
        };

        assert_eq!(
            channel_units([0, 0, 0, 1, 1].map(scope)),
            vec![(0, 0), (0, 1), (0, 2), (1, 0), (1, 1)]
        );
    }

    #[test]
    fn default_commands_write_all_general_slots_then_dclk() {
        let channels = [ImcChannel {
            device: hsx::HsxUncoreUnit::from_config_space(&[0xff; 0x100]).device,
            scope: test_scope(),
        }];
        program_channels(&channels, SKX_IMC_COMMAND_GROUP).unwrap();
        assert_eq!(
            [0xf4, 0xd8, 0xdc, 0xe0, 0xe4, 0xf0]
                .map(|offset| channels[0].device.read_u32(offset).unwrap()),
            [
                0x3_0103, 0x52_0304, 0x52_0c04, 0x52_0b01, 0x52_0102, 0x48_0000
            ]
        );
        assert_eq!(
            SKX_IMC_COMMAND_GROUP.writes().collect::<Vec<_>>(),
            [
                (0xd8, 0x52_0304),
                (0xdc, 0x52_0c04),
                (0xe0, 0x52_0b01),
                (0xe4, 0x52_0102),
                (0xf0, 0x48_0000),
            ]
        );
    }

    #[test]
    fn programs_two_general_counters_and_dclk_on_channel_3() {
        let program = config_program(
            Grouping::Fixed,
            vec![config_group(
                0,
                vec![
                    config_counter(CounterSlot::General(0), 0x50_0304),
                    config_counter(CounterSlot::General(3), 0x50_0c04),
                    config_counter(CounterSlot::Fixed, 0x40_0000),
                ],
                BTreeMap::from([(1, BTreeSet::from([3]))]),
            )],
        );
        let slices = config_schedule(&program, Duration::from_secs(1), 0);

        assert_eq!(slice_channels(&program, &slices[0]), vec![(9, 0)]);
        assert_eq!(
            channel_writes(&program.groups[0]).unwrap(),
            vec![
                (0xf4, 0x3_0103),
                (0xd8, 0x52_0304),
                (0xdc, 0),
                (0xe0, 0),
                (0xe4, 0x52_0c04),
                (0xf0, 0x48_0000),
            ]
        );
    }

    #[test]
    fn clears_dclk_control_of_groups_without_fixed() {
        let group = config_group(
            0,
            vec![config_counter(CounterSlot::General(1), 0x50_0304)],
            BTreeMap::from([(0, BTreeSet::from([0]))]),
        );

        assert_eq!(
            channel_writes(&group).unwrap(),
            vec![
                (0xf4, 0x3_0103),
                (0xd8, 0),
                (0xdc, 0x52_0304),
                (0xe0, 0),
                (0xe4, 0),
                (0xf0, 0),
            ]
        );
    }

    #[test]
    fn schedules_config_slices() {
        let units = |units: &[u16]| BTreeMap::from([(0, units.iter().copied().collect())]);
        let general = || vec![config_counter(CounterSlot::General(0), 0x50_0304)];

        let fixed = config_program(
            Grouping::Fixed,
            vec![config_group(0, general(), units(&[0, 4]))],
        );
        let slices = config_schedule(&fixed, Duration::from_secs(1), 0);
        assert_eq!(
            slices,
            vec![ConfigSlice {
                duration: Duration::from_secs(1),
                groups: vec![0],
            }]
        );
        assert_eq!(slice_channels(&fixed, &slices[0]), vec![(0, 0), (4, 0)]);

        let spatial = config_program(
            Grouping::Spatial,
            vec![
                config_group(0, general(), units(&[0, 1])),
                config_group(1, general(), units(&[2])),
            ],
        );
        let slices = config_schedule(&spatial, Duration::from_secs(1), 0);
        assert_eq!(
            slices,
            vec![ConfigSlice {
                duration: Duration::from_secs(1),
                groups: vec![0, 1],
            }]
        );
        assert_eq!(
            slice_channels(&spatial, &slices[0]),
            vec![(0, 0), (1, 0), (2, 1)]
        );

        let temporal = config_program(
            Grouping::Temporal,
            vec![
                config_group(0, general(), units(&[5])),
                config_group(1, general(), units(&[5])),
            ],
        );
        let slices = config_schedule(&temporal, Duration::from_secs(1), 0);
        assert_eq!(slices.len(), 10);
        for (position, slice) in slices.iter().enumerate() {
            assert_eq!(
                *slice,
                ConfigSlice {
                    duration: Duration::from_millis(100),
                    groups: vec![position % 2],
                }
            );
        }
        assert_eq!(slice_channels(&temporal, &slices[1]), vec![(5, 1)]);
        assert_eq!(
            config_schedule(&temporal, Duration::from_millis(100), 0),
            vec![
                ConfigSlice {
                    duration: Duration::from_millis(50),
                    groups: vec![0],
                },
                ConfigSlice {
                    duration: Duration::from_millis(50),
                    groups: vec![1],
                },
            ]
        );
    }

    fn scheduled_slices(
        program: &ProgrammedBoxType,
        interval: Duration,
        cycle: u64,
    ) -> Vec<crate::metrics::testing::ScheduledSlice> {
        config_schedule(program, interval, cycle)
            .into_iter()
            .map(|slice| (slice.duration, slice.groups))
            .collect()
    }

    #[test]
    fn starts_temporal_config_groups_by_their_start_rule() {
        crate::metrics::testing::assert_temporal_schedule(BoxType::Imc, scheduled_slices);
    }

    #[test]
    fn reads_phase_locked_sources_without_bias_over_balanced_windows() {
        crate::metrics::testing::assert_unbiased_over_windows(BoxType::Imc, scheduled_slices);
    }

    #[test]
    fn rereads_counter_when_high_dword_changes() {
        let read = |dwords: Vec<(u64, u32)>| {
            let mut dwords = dwords.into_iter();
            let value = read_counter_dwords(0xa8, |offset| {
                let (expected, dword) = dwords.next().unwrap();
                assert_eq!(offset, expected);
                Ok(dword)
            });
            assert!(dwords.next().is_none());
            value.unwrap()
        };

        assert_eq!(
            read(vec![(0xac, 0x7), (0xa8, 0x1234), (0xac, 0x7)]),
            0x7_0000_1234
        );
        assert_eq!(
            read(vec![
                (0xac, 0x7),
                (0xa8, 0xffff_fffe),
                (0xac, 0x8),
                (0xa8, 0x3),
                (0xac, 0x8),
            ]),
            0x8_0000_0003
        );
    }

    #[tokio::test]
    async fn cancelled_default_sample_freezes_channels_without_rotating_or_reusing_counts() {
        use std::task::{Context, Poll, Waker};

        let mut collector = test_collector();
        let mut registers = [0_u8; 0x100];
        registers[0xb0..0xb8].copy_from_slice(&1_u64.to_le_bytes());
        registers[0xd0..0xd8].copy_from_slice(&2_u64.to_le_bytes());
        for package_id in [0, 1] {
            collector.channels.push(ImcChannel {
                scope: ImcScope {
                    package_id,
                    ..test_scope()
                },
                device: super::super::tests::pci_device(&registers, true),
            });
        }
        let mut sample = Box::pin(collector.sample(Duration::from_secs(1)));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(sample.as_mut().poll(&mut context), Poll::Pending));
        drop(sample);
        assert_eq!(collector.next_group, 0);
        for channel in &collector.channels {
            assert_eq!(
                channel.device.read_u32(IMC_UNIT_CTL_OFFSET).unwrap(),
                pmon::UNIT_FREEZE
            );
        }
        let metrics = collector.sample(Duration::from_millis(1)).await.unwrap();
        assert_eq!(collector.next_group, 1);
        assert_eq!(metrics.scopes.len(), 2);
        for scope in metrics.scopes {
            assert_eq!(scope.rpq_occupancy_entries, Some(0.5));
            assert_eq!(scope.rpq_residency_seconds, Some(0.0));
        }
    }

    #[tokio::test]
    async fn samples_only_targeted_channels_and_discards_earlier_groups_on_read_failure() {
        use super::super::tests::pci_device;

        let mut collector = test_collector();
        let channel = |package_id, value: u64, readable| {
            let mut registers = [0_u8; 0x100];
            registers[0xb8..0xc0].copy_from_slice(&((0xffff << 48) | value).to_le_bytes());
            registers[0xd0..0xd8].copy_from_slice(&((0xabcd << 48) | (value << 32)).to_le_bytes());
            ImcChannel {
                scope: ImcScope {
                    package_id,
                    ..test_scope()
                },
                device: pci_device(&registers, readable),
            }
        };
        collector.channels = vec![
            channel(1, 7, true),
            channel(0, 9, true),
            channel(1, 5, true),
        ];
        let group = |index, unit| {
            config_group(
                index,
                vec![
                    config_counter(CounterSlot::General(3), 0x50_0304),
                    config_counter(CounterSlot::Fixed, 0x40_0000),
                ],
                BTreeMap::from([(1, BTreeSet::from([unit]))]),
            )
        };
        collector
            .set_config(Some(config(config_program(
                Grouping::Temporal,
                vec![group(0, 1), group(1, 0)],
            ))))
            .unwrap();
        let interval = Duration::from_millis(2);
        let first = collector.sample_config(interval, 0).await.unwrap();
        assert_eq!(
            count_values(&first),
            [
                (1, CountUnit::Box(0), CounterSlot::General(3), 7),
                (1, CountUnit::Box(0), CounterSlot::Fixed, 7 << 32),
                (1, CountUnit::Box(1), CounterSlot::General(3), 5),
                (1, CountUnit::Box(1), CounterSlot::Fixed, 5 << 32),
            ]
        );
        assert_eq!(first.unit_running.len(), 2);
        for (time, group) in first.unit_running.iter().zip(&first.running) {
            assert_eq!((time.package, time.group), (group.package, group.group));
            assert_eq!(time.unit, 1 - u16::from(time.group));
            assert!(time.seconds > 0.0);
            assert_eq!(time.seconds, group.seconds);
        }
        let control = |channel: &ImcChannel| channel.device.read_u32(IMC_UNIT_CTL_OFFSET).unwrap();
        assert_eq!(control(&collector.channels[0]), pmon::UNIT_FREEZE);
        assert_eq!(control(&collector.channels[1]), 0);
        assert_eq!(control(&collector.channels[2]), pmon::UNIT_FREEZE);

        // Cycle zero samples group 0 successfully before the failed group 1 read.
        collector.channels[0] = channel(1, 7, false);
        let error = collector.sample_config(interval, 0).await.unwrap_err();
        assert!(
            error.contains("package 1 unit 0 group 1") && error.contains("read PCI"),
            "{error}"
        );
        assert_eq!(collector.config.as_ref().unwrap().counts(), first);
        collector.channels[0] = channel(1, 7, true);
        let second = collector.sample_config(interval, 0).await.unwrap();
        for (old, new) in first.counts.iter().zip(&second.counts) {
            assert_eq!(new.value, 2 * old.value);
        }
    }

    #[test]
    fn folds_config_readings_per_box_or_sum() {
        for aggregate in [Aggregate::Box, Aggregate::Sum] {
            let mut program = config_program(
                Grouping::Fixed,
                vec![config_group(
                    0,
                    vec![
                        config_counter(CounterSlot::General(0), 0x50_0304),
                        config_counter(CounterSlot::Fixed, 0x40_0000),
                    ],
                    BTreeMap::from([(0, BTreeSet::from([1, 2])), (1, BTreeSet::from([1]))]),
                )],
            );
            program.aggregate = aggregate;
            let mut accumulator = CountAccumulator::new(config(program));
            let readings = [
                config_reading(0, 1, 0, [10, (0xffff << 48) | 1_000]),
                config_reading(0, 2, 0, [(0xffff << 48) | 20, 1_000]),
                config_reading(1, 1, 0, [30, 2_000]),
            ];

            let times = [250, 750, 500].map(Duration::from_millis);
            for _ in 0..2 {
                fold_timed_readings(&mut accumulator, &readings, &times, mask_counter).unwrap();
            }
            let counts = accumulator.counts();
            let times = counts
                .unit_running
                .iter()
                .map(|t| (t.package, t.unit, t.group, t.seconds))
                .collect::<Vec<_>>();
            match aggregate {
                Aggregate::Box => {
                    assert_eq!(times, [(0, 1, 0, 0.5), (0, 2, 0, 1.5), (1, 1, 0, 1.0)])
                }
                Aggregate::Sum => assert!(times.is_empty()),
            }

            match aggregate {
                Aggregate::Box => assert_eq!(
                    count_values(&counts),
                    vec![
                        (0, CountUnit::Box(1), CounterSlot::General(0), 20),
                        (0, CountUnit::Box(1), CounterSlot::Fixed, 2_000),
                        (0, CountUnit::Box(2), CounterSlot::General(0), 40),
                        (0, CountUnit::Box(2), CounterSlot::Fixed, 2_000),
                        (1, CountUnit::Box(1), CounterSlot::General(0), 60),
                        (1, CountUnit::Box(1), CounterSlot::Fixed, 4_000),
                    ]
                ),
                Aggregate::Sum => assert_eq!(
                    count_values(&counts),
                    vec![
                        (0, CountUnit::Sum, CounterSlot::General(0), 60),
                        (0, CountUnit::Sum, CounterSlot::Fixed, 4_000),
                        (1, CountUnit::Sum, CounterSlot::General(0), 60),
                        (1, CountUnit::Sum, CounterSlot::Fixed, 4_000),
                    ]
                ),
            }
            assert_eq!(
                counts
                    .running
                    .iter()
                    .map(|running| (running.package, running.group, running.seconds))
                    .collect::<Vec<_>>(),
                vec![(0, 0, 1.0), (1, 0, 1.0)]
            );
        }
    }

    #[test]
    fn folds_running_time_per_temporal_group() {
        let general = || vec![config_counter(CounterSlot::General(0), 0x50_0304)];
        let units = || BTreeMap::from([(0, BTreeSet::from([0]))]);
        let mut accumulator = CountAccumulator::new(config(config_program(
            Grouping::Temporal,
            vec![
                config_group(0, general(), units()),
                config_group(1, general(), units()),
            ],
        )));

        for _ in 0..2 {
            fold_timed_readings(
                &mut accumulator,
                &[ConfigReading {
                    package: 0,
                    unit: 0,
                    group: 0,
                    counters: vec![(CounterSlot::General(0), 1)],
                }],
                &[Duration::from_millis(250)],
                mask_counter,
            )
            .unwrap();
            fold_timed_readings(
                &mut accumulator,
                &[ConfigReading {
                    package: 0,
                    unit: 0,
                    group: 1,
                    counters: vec![(CounterSlot::General(0), 2)],
                }],
                &[Duration::from_millis(125)],
                mask_counter,
            )
            .unwrap();
        }
        let counts = accumulator.counts();

        assert_eq!(
            counts
                .counts
                .iter()
                .map(|count| (count.group, count.value))
                .collect::<Vec<_>>(),
            vec![(0, 2), (1, 4)]
        );
        assert_eq!(
            counts
                .running
                .iter()
                .map(|running| (running.group, running.seconds))
                .collect::<Vec<_>>(),
            vec![(0, 0.5), (1, 0.25)]
        );
    }

    #[test]
    fn rejects_configs_imc_channels_cannot_count() {
        let host = BTreeMap::from([(0, (0..6).collect()), (1, (0..6).collect())]);
        let valid = || {
            config_program(
                Grouping::Fixed,
                vec![config_group(
                    0,
                    vec![
                        config_counter(CounterSlot::General(3), 0x50_0304),
                        config_counter(CounterSlot::Fixed, 0x40_0000),
                    ],
                    BTreeMap::from([(0, BTreeSet::from([0, 5])), (1, BTreeSet::from([2]))]),
                )],
            )
        };
        check_config(&valid(), &host).unwrap();

        let mut cha = valid();
        cha.box_type = BoxType::Cha;
        let mut package = valid();
        package.groups[0].units.insert(2, BTreeSet::from([0]));
        let mut channel = valid();
        channel.groups[0].units.insert(1, BTreeSet::from([2, 6]));
        let mut slot = valid();
        slot.groups[0]
            .counters
            .push(config_counter(CounterSlot::General(4), 0x50_0304));
        let mut filters = valid();
        filters.groups[0].filters = Some(ChaFilters {
            filter0: 0,
            filter1: 0,
        });

        for (program, error) in [
            (cha, "Skylake-SP IMC cannot count a cha config"),
            (
                package,
                "IMC config group 0 runs on package 2, which has no IMC channels on this host",
            ),
            (
                channel,
                "IMC config group 0 runs on channel 6 of package 1, which this host does not have",
            ),
            (
                slot,
                "IMC config group 0: Skylake-SP IMC channels have no counter slot 4",
            ),
            (
                filters,
                "IMC config group 0 has filters, which IMC channels do not have",
            ),
        ] {
            assert_eq!(check_config(&program, &host), Err(error.to_string()));
        }
    }

    #[test]
    fn sets_and_drops_configs() {
        let mut collector = test_collector();
        let program = config_program(
            Grouping::Fixed,
            vec![config_group(
                0,
                vec![config_counter(CounterSlot::Fixed, 0x40_0000)],
                BTreeMap::from([(0, BTreeSet::from([0]))]),
            )],
        );

        assert!(collector.config_units().is_empty());
        assert_eq!(
            collector.set_config(Some(config(program))),
            Err(
                "IMC config group 0 runs on package 0, which has no IMC channels on this host"
                    .to_string()
            )
        );
        assert!(!collector.has_config());

        collector.config = Some(CountAccumulator::new(config(config_program(
            Grouping::Fixed,
            Vec::new(),
        ))));
        assert!(collector.has_config());
        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
    }

    fn config_counter(slot: CounterSlot, control: u64) -> ProgrammedCounter {
        ProgrammedCounter {
            slot,
            control,
            labels: EventLabels::new(),
        }
    }

    fn config_group(
        index: u8,
        counters: Vec<ProgrammedCounter>,
        units: BTreeMap<u16, BTreeSet<u16>>,
    ) -> ProgrammedGroup {
        ProgrammedGroup {
            index,
            counters,
            filters: None,
            units,
        }
    }

    fn config_program(grouping: Grouping, groups: Vec<ProgrammedGroup>) -> ProgrammedBoxType {
        ProgrammedBoxType {
            box_type: BoxType::Imc,
            grouping,
            temporal_start: TemporalStart::Precession,
            aggregate: Aggregate::Box,
            groups,
        }
    }

    fn config(program: ProgrammedBoxType) -> PmuConfig {
        PmuConfig {
            config_id: 1,
            started_at: SystemTime::UNIX_EPOCH,
            program,
        }
    }

    fn config_reading(
        package: u16,
        unit: u16,
        group: u8,
        [general, fixed]: [u64; 2],
    ) -> ConfigReading {
        ConfigReading {
            package,
            unit,
            group,
            counters: vec![
                (CounterSlot::General(0), general),
                (CounterSlot::Fixed, fixed),
            ],
        }
    }

    fn count_values(counts: &UncoreCounts) -> Vec<(u16, CountUnit, CounterSlot, u64)> {
        counts
            .counts
            .iter()
            .map(|count| (count.package, count.unit, count.slot, count.value))
            .collect()
    }

    /// Two packages of six channels each.
    fn slice_channels(program: &ProgrammedBoxType, slice: &ConfigSlice) -> Vec<(usize, u8)> {
        let units =
            channel_units(
                [0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1].map(|package_id| ImcScope {
                    die_group_id: None,
                    die_id: None,
                    package_id,
                }),
            );
        config_targets(program, slice)
            .into_iter()
            .map(|target| {
                let index = units
                    .iter()
                    .position(|&id| id == (target.package, target.unit))
                    .unwrap();
                (index, target.group.index)
            })
            .collect()
    }

    fn measurement(
        kind: ImcEventKind,
        value: u64,
        ticks: u64,
        milliseconds: u64,
    ) -> (ImcEventKind, EventMeasurement) {
        (
            kind,
            EventMeasurement::single(value, ticks, Duration::from_millis(milliseconds)),
        )
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    fn test_collector() -> SkxImcCollector {
        SkxImcCollector {
            channels: Vec::new(),
            config: None,
            groups: &SKX_IMC_EVENT_GROUPS,
            next_group: 0,
        }
    }

    fn test_scope() -> ImcScope {
        ImcScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        }
    }
}
