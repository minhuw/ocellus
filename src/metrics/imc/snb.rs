use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::control::{IMC_CONFIG_BOX, PciEventGroup, PciEventSpec};
use super::measurement::{ChannelReading, EventMeasurement, record_channel, required_measurement};
use super::{ImcGauge, register_gauges};
use crate::arch::Architecture;
use crate::metal;
use crate::metal::pci::{PciBus, PciDevice, PciDeviceSpec, PciVendorDevice};
use crate::metal::topology::{CpuTopology, TopologyLevelKind};
use crate::metal::ubox::{UboxNodeMap, UboxSpec};
use crate::metrics::common::measurement_schedule;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::hsx::{self, UNIT_CTL_OFFSET as SNB_IMC_UNIT_CTL_OFFSET, mask_counter};
use crate::metrics::uncore::snb::SnbArchitecture as SnbImcArchitecture;
use crate::metrics::uncore::timing::measure_units;
use crate::metrics::uncore::{self, read_pci_counters};
use crate::pmu_config::types::{
    CountAccumulator, CounterSlot, PmuConfig, ProgrammedBoxType, ProgrammedGroup, UncoreCounts,
};

const SNB_IMC_CHANNELS: [PciDeviceSpec; 4] = [
    PciDeviceSpec {
        device: 16,
        function: 0,
        device_id: 0x3cb0,
    },
    PciDeviceSpec {
        device: 16,
        function: 1,
        device_id: 0x3cb1,
    },
    PciDeviceSpec {
        device: 16,
        function: 4,
        device_id: 0x3cb4,
    },
    PciDeviceSpec {
        device: 16,
        function: 5,
        device_id: 0x3cb5,
    },
];

const IVB_IMC_CHANNELS: [PciDeviceSpec; 8] = [
    PciDeviceSpec {
        device: 16,
        function: 4,
        device_id: 0x0eb4,
    },
    PciDeviceSpec {
        device: 16,
        function: 5,
        device_id: 0x0eb5,
    },
    PciDeviceSpec {
        device: 16,
        function: 0,
        device_id: 0x0eb0,
    },
    PciDeviceSpec {
        device: 16,
        function: 1,
        device_id: 0x0eb1,
    },
    PciDeviceSpec {
        device: 30,
        function: 4,
        device_id: 0x0ef4,
    },
    PciDeviceSpec {
        device: 30,
        function: 5,
        device_id: 0x0ef5,
    },
    PciDeviceSpec {
        device: 30,
        function: 0,
        device_id: 0x0ef0,
    },
    PciDeviceSpec {
        device: 30,
        function: 1,
        device_id: 0x0ef1,
    },
];

const SNB_IMC_EVENT_GROUPS: [SnbImcEventGroup; 3] = [
    SnbImcEventGroup::read_write_queue(),
    SnbImcEventGroup {
        events: [
            SnbImcEventSpec::disabled(),
            SnbImcEventSpec::average(SnbImcEventKind::WpqFull, 0x22, 0x00),
            SnbImcEventSpec::sum(SnbImcEventKind::ReadCas, 0x04, 0x03),
            SnbImcEventSpec::sum(SnbImcEventKind::WriteCas, 0x04, 0x0c),
        ],
    },
    SnbImcEventGroup {
        events: [
            SnbImcEventSpec::sum(SnbImcEventKind::Activate, 0x01, 0x00),
            SnbImcEventSpec::sum(SnbImcEventKind::PageMissPrecharge, 0x02, 0x01),
            SnbImcEventSpec::disabled(),
            SnbImcEventSpec::disabled(),
        ],
    },
];

const IVB_IMC_EVENT_GROUPS: [SnbImcEventGroup; 3] = [
    SnbImcEventGroup::read_write_queue(),
    SnbImcEventGroup {
        events: [
            SnbImcEventSpec::average(SnbImcEventKind::WpqFull, 0x22, 0x00),
            SnbImcEventSpec::sum(SnbImcEventKind::ReadCas, 0x04, 0x03),
            SnbImcEventSpec::sum(SnbImcEventKind::WriteCas, 0x04, 0x0c),
            SnbImcEventSpec::disabled(),
        ],
    },
    SnbImcEventGroup {
        events: [
            SnbImcEventSpec::sum(SnbImcEventKind::Activate, 0x01, 0x0b),
            SnbImcEventSpec::sum(SnbImcEventKind::PageMissPrecharge, 0x02, 0x01),
            SnbImcEventSpec::disabled(),
            SnbImcEventSpec::disabled(),
        ],
    },
];

impl SnbImcArchitecture {
    const fn channel_specs(self) -> &'static [PciDeviceSpec] {
        match self {
            Self::Ivb => &IVB_IMC_CHANNELS,
            Self::Snb => &SNB_IMC_CHANNELS,
        }
    }

    const fn imc_event_groups(self) -> &'static [SnbImcEventGroup] {
        match self {
            Self::Ivb => &IVB_IMC_EVENT_GROUPS,
            Self::Snb => &SNB_IMC_EVENT_GROUPS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct SnbImcScope {
    pub package_id: u32,
}

impl SnbImcScope {
    fn from_topology(topology: &CpuTopology) -> Result<Self, String> {
        Ok(Self {
            package_id: topology
                .level_id(TopologyLevelKind::Package)
                .ok_or_else(|| "CPU topology is missing package level".to_string())?,
        })
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct SnbImcScopeMetrics {
    pub activate_commands_per_second: f64,
    pub frequency_hz: f64,
    pub page_miss_precharge_commands_per_second: f64,
    pub read_bytes_per_second: f64,
    pub read_cas_commands_per_second: f64,
    pub rpq_non_empty_ratio: f64,
    #[serde(flatten)]
    pub scope: SnbImcScope,
    pub write_bytes_per_second: f64,
    pub write_cas_commands_per_second: f64,
    pub wpq_full_ratio: f64,
    pub wpq_non_empty_ratio: f64,
}

impl SnbImcScopeMetrics {
    fn from_measurements(
        scope: SnbImcScope,
        measurements: &BTreeMap<SnbImcEventKind, EventMeasurement>,
    ) -> Result<Self, String> {
        let activate = required_measurement(measurements, SnbImcEventKind::Activate)?;
        let page_miss_precharge =
            required_measurement(measurements, SnbImcEventKind::PageMissPrecharge)?;
        let read_cas = required_measurement(measurements, SnbImcEventKind::ReadCas)?;
        let read_insert = required_measurement(measurements, SnbImcEventKind::ReadInsert)?;
        let read_queue_non_empty =
            required_measurement(measurements, SnbImcEventKind::RpqNonEmpty)?;
        let write_cas = required_measurement(measurements, SnbImcEventKind::WriteCas)?;
        let write_queue_full = required_measurement(measurements, SnbImcEventKind::WpqFull)?;
        let write_queue_non_empty =
            required_measurement(measurements, SnbImcEventKind::WpqNonEmpty)?;

        Ok(Self {
            activate_commands_per_second: activate.rate(),
            frequency_hz: read_insert.frequency_hz(),
            page_miss_precharge_commands_per_second: page_miss_precharge.rate(),
            read_bytes_per_second: read_cas.bytes_per_second(),
            read_cas_commands_per_second: read_cas.rate(),
            rpq_non_empty_ratio: read_queue_non_empty.per_cycle(),
            scope,
            write_bytes_per_second: write_cas.bytes_per_second(),
            write_cas_commands_per_second: write_cas.rate(),
            wpq_full_ratio: write_queue_full.per_cycle(),
            wpq_non_empty_ratio: write_queue_non_empty.per_cycle(),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SnbImcMetrics {
    pub scopes: Vec<SnbImcScopeMetrics>,
}

impl SnbImcMetrics {
    fn from_measurements(
        measurements: BTreeMap<SnbImcScope, BTreeMap<SnbImcEventKind, EventMeasurement>>,
    ) -> Result<Self, String> {
        let mut scopes = Vec::with_capacity(measurements.len());

        for (scope, scope_measurements) in measurements {
            scopes.push(SnbImcScopeMetrics::from_measurements(
                scope,
                &scope_measurements,
            )?);
        }

        Ok(Self { scopes })
    }
}

#[derive(Debug)]
pub struct SnbImcCollector {
    architecture: SnbImcArchitecture,
    channels: Vec<SnbImcChannel>,
    config: Option<CountAccumulator>,
    next_group: usize,
}

impl SnbImcCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        let architecture = SnbImcArchitecture::from_model(model).ok_or_else(|| {
            format!("Sandy/Ivy Bridge-EP IMC collection is not supported for {model:?}")
        })?;

        Ok(Self {
            architecture,
            channels: discover_channels(architecture)?,
            config: None,
            next_group: 0,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SnbImcMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} IMC measure interval must be non-zero",
                self.architecture.name()
            ));
        }

        let mut measurements = BTreeMap::new();
        let channels = &self.channels;

        for (group, duration) in self.schedule(interval) {
            program_channels(channels, group)?;
            let running = measure_units(
                channels,
                duration,
                SnbImcChannel::unfreeze,
                SnbImcChannel::freeze,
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

        SnbImcMetrics::from_measurements(measurements)
    }

    fn rotate_group(&mut self) {
        self.next_group = (self.next_group + 1) % self.architecture.imc_event_groups().len();
    }

    fn schedule(
        &self,
        interval: Duration,
    ) -> impl ExactSizeIterator<Item = (SnbImcEventGroup, Duration)> {
        measurement_schedule(
            self.architecture.imc_event_groups(),
            self.next_group,
            interval,
        )
    }
}

impl SnbImcCollector {
    /// The IMC channels of each package that PMU configs can program.
    /// Unit id: the channel's index in the model's IMC channel table, 0..=3
    /// on Sandy Bridge-EP and 0..=7 on Ivy Bridge-EP.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        hsx::unit_map(self.channels.iter().map(SnbImcChannel::config_unit))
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
        check_config(self.architecture, &config.program, &self.config_units())?;
        self.config = Some(CountAccumulator::new(config));

        Ok(())
    }

    /// Samples the set config for `interval`; `cycle` sets the group temporal
    /// groups start from. Its counts are cumulative since the config was set.
    /// Channels in none of the config's groups stay untouched.
    pub async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        let name = self.architecture.name();
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| format!("no PMU config is set for {name} IMC"))?;
        if interval.is_zero() {
            return Err(format!("{name} IMC measure interval must be non-zero"));
        }

        config::sample_config(accumulator, interval, cycle, |package, unit| {
            self.channels
                .iter()
                .find(|channel| channel.config_unit() == (package, unit))
                .ok_or_else(|| {
                    format!("{name} IMC channel {unit} does not exist in package {package}")
                })
        })
        .await
    }
}

#[derive(Debug)]
pub struct SnbImcPrometheusMetrics {
    activate_commands_per_second: ImcGauge<SnbImcScopeLabels>,
    frequency_hz: ImcGauge<SnbImcScopeLabels>,
    page_miss_precharge_commands_per_second: ImcGauge<SnbImcScopeLabels>,
    read_cas_commands_per_second: ImcGauge<SnbImcScopeLabels>,
    read_bytes_per_second: ImcGauge<SnbImcScopeLabels>,
    rpq_non_empty_ratio: ImcGauge<SnbImcScopeLabels>,
    write_cas_commands_per_second: ImcGauge<SnbImcScopeLabels>,
    write_bytes_per_second: ImcGauge<SnbImcScopeLabels>,
    wpq_full_ratio: ImcGauge<SnbImcScopeLabels>,
    wpq_non_empty_ratio: ImcGauge<SnbImcScopeLabels>,
}

impl SnbImcPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        let mut gauge = register_gauges(registry);
        Self {
            activate_commands_per_second: gauge(super::ACTIVATE),
            frequency_hz: gauge((
                super::FREQUENCY_HZ,
                "Mean DCLK frequency in hertz across IMC channels in the package",
            )),
            page_miss_precharge_commands_per_second: gauge(super::PAGE_MISS_PRECHARGE),
            read_cas_commands_per_second: gauge(super::READ_CAS),
            read_bytes_per_second: gauge(super::READ_BYTES),
            rpq_non_empty_ratio: gauge((
                "ocellus_imc_rpq_non_empty_ratio",
                "Mean read pending queue non-empty cycles per second divided by mean DCLK across IMC channels in the package",
            )),
            write_cas_commands_per_second: gauge(super::WRITE_CAS),
            write_bytes_per_second: gauge(super::WRITE_BYTES),
            wpq_full_ratio: gauge((
                "ocellus_imc_wpq_full_ratio",
                "Mean write pending queue full cycles per second divided by mean DCLK across IMC channels in the package",
            )),
            wpq_non_empty_ratio: gauge((
                "ocellus_imc_wpq_non_empty_ratio",
                "Mean write pending queue non-empty cycles per second divided by mean DCLK across IMC channels in the package",
            )),
        }
    }

    pub fn update(&self, metrics: SnbImcMetrics) {
        for scope in metrics.scopes {
            let labels = SnbImcScopeLabels::from_scope(scope.scope);

            self.activate_commands_per_second
                .get_or_create(&labels)
                .set(scope.activate_commands_per_second);
            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.page_miss_precharge_commands_per_second
                .get_or_create(&labels)
                .set(scope.page_miss_precharge_commands_per_second);
            self.read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.read_bytes_per_second);
            self.read_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.read_cas_commands_per_second);
            self.rpq_non_empty_ratio
                .get_or_create(&labels)
                .set(scope.rpq_non_empty_ratio);
            self.write_bytes_per_second
                .get_or_create(&labels)
                .set(scope.write_bytes_per_second);
            self.write_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.write_cas_commands_per_second);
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
struct SnbImcScopeLabels {
    package: String,
}

impl SnbImcScopeLabels {
    fn from_scope(scope: SnbImcScope) -> Self {
        Self {
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Debug)]
struct SnbImcChannel {
    architecture: SnbImcArchitecture,
    device: PciDevice,
    /// Index in the model's IMC channel table.
    id: u16,
    scope: SnbImcScope,
}

impl SnbImcChannel {
    fn new(spec: SnbImcChannelSpec) -> Result<Self, String> {
        Ok(Self {
            architecture: spec.architecture,
            device: PciDevice::open(spec.location)?,
            id: spec.id,
            scope: spec.scope,
        })
    }

    /// The channel's package and unit id in PMU configs.
    fn config_unit(&self) -> (u16, u16) {
        (self.scope.package_id as u16, self.id)
    }

    fn freeze(&self) -> Result<(), String> {
        self.device
            .write_u32(SNB_IMC_UNIT_CTL_OFFSET, self.architecture.unit_freeze())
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
            .write_u32(SNB_IMC_UNIT_CTL_OFFSET, self.architecture.unit_unfreeze())
    }
}

impl ConfigBox for SnbImcChannel {
    const WIDTH: u32 = hsx::COUNTER_WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        uncore::write_pci(&self.device, config_unit_writes(self.architecture, group)?)
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.freeze()
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.unfreeze()
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let offset = IMC_CONFIG_BOX.counter_offset(SnbImcArchitecture::FAMILY, slot)?;
        hsx::read_counter_dwords(offset, |offset| self.device.read_u32(offset))
    }
}

#[derive(Clone, Copy, Debug)]
struct SnbImcChannelSpec {
    architecture: SnbImcArchitecture,
    id: u16,
    location: metal::pci::PciLocation,
    scope: SnbImcScope,
}

type SnbImcEventGroup = PciEventGroup<SnbImcEventKind>;
type SnbImcEventSpec = PciEventSpec<SnbImcEventKind>;

impl SnbImcEventGroup {
    const fn read_write_queue() -> Self {
        Self {
            events: [
                SnbImcEventSpec::sum(SnbImcEventKind::ReadInsert, 0x10, 0x00),
                SnbImcEventSpec::sum(SnbImcEventKind::WriteInsert, 0x20, 0x00),
                SnbImcEventSpec::average(SnbImcEventKind::RpqNonEmpty, 0x11, 0x00),
                SnbImcEventSpec::average(SnbImcEventKind::WpqNonEmpty, 0x21, 0x00),
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SnbImcEventKind {
    Activate,
    PageMissPrecharge,
    ReadCas,
    ReadInsert,
    RpqNonEmpty,
    WpqFull,
    WpqNonEmpty,
    WriteCas,
    WriteInsert,
}

fn discover_channels(architecture: SnbImcArchitecture) -> Result<Vec<SnbImcChannel>, String> {
    let channel_specs = discover_channel_specs(architecture)?;
    let mut channels = Vec::with_capacity(channel_specs.len());

    for spec in channel_specs {
        channels.push(SnbImcChannel::new(spec)?);
    }

    Ok(channels)
}

fn discover_channel_specs(
    architecture: SnbImcArchitecture,
) -> Result<Vec<SnbImcChannelSpec>, String> {
    mapped_channels(
        architecture,
        &imc_scopes()?,
        &metal::pci::find_intel_devices()?,
        UboxNodeMap::discover,
    )
}

fn mapped_channels(
    architecture: SnbImcArchitecture,
    scopes: &[SnbImcScope],
    devices: &[PciVendorDevice],
    discover: impl FnOnce(UboxSpec, &[u32]) -> Result<UboxNodeMap, String>,
) -> Result<Vec<SnbImcChannelSpec>, String> {
    let name = architecture.name();
    let packages = scopes
        .iter()
        .map(|scope| scope.package_id)
        .collect::<Vec<_>>();
    let node_map = discover(architecture.ubox(), &packages)
        .map_err(|error| format!("{name} IMC UBOX mapping: {error}"))?;
    let specs = architecture.channel_specs();
    // Keep PCI function order within each bus. Config IDs are the table
    // indices, which differ from function order on Ivy Bridge.
    let mut by_bus = BTreeMap::<_, BTreeMap<_, _>>::new();
    for device in devices {
        let location = device.location;
        let device_id = device.device_id;
        let Some(id) = specs.iter().position(|spec| spec.device_id == device_id) else {
            continue;
        };
        let bus = PciBus {
            group: location.group,
            bus: location.bus,
        };
        let expected = specs[id].location(bus);
        if location != expected {
            return Err(format!(
                "{name} IMC channel {id} (0x{device_id:04x}) at PCI {location}, expected {expected}"
            ));
        }
        let channels = by_bus.entry((bus.group, bus.bus)).or_default();
        if channels.insert(location, id as u16).is_some() {
            return Err(format!(
                "duplicate {name} IMC channel {id} at PCI {location}"
            ));
        }
    }

    // Channels are optional, but every CPUID package needs exactly one bus.
    let buses = node_map
        .bus_packages(by_bus.keys().map(|&(group, bus)| PciBus { group, bus }))
        .map_err(|error| format!("IMC bus mapping: {error}"))?;
    let mut channels = Vec::new();
    for package in packages {
        let scope = metal::ubox::package_scope(scopes, package, |scope| scope.package_id)
            .map_err(|error| format!("{name} IMC: {error}"))?;
        let bus = buses.get(&package).ok_or_else(|| {
            format!("no {name} IMC channels for package {package} (discovered buses {buses:?})")
        })?;
        for (&location, &id) in &by_bus[&(bus.group, bus.bus)] {
            channels.push(SnbImcChannelSpec {
                architecture,
                id,
                location,
                scope,
            });
        }
    }
    Ok(channels)
}

fn imc_scopes() -> Result<Vec<SnbImcScope>, String> {
    let mut scopes = BTreeMap::new();

    for topology in metal::topology::cpu_topologies()? {
        scopes
            .entry(SnbImcScope::from_topology(&topology)?)
            .or_insert(topology.cpu);
    }

    if scopes.is_empty() {
        return Err("failed to discover any Sandy/Ivy Bridge-EP IMC scopes".to_string());
    }

    Ok(scopes.into_keys().collect())
}

/// Errs for a program the channels in `units` cannot count.
fn check_config(
    architecture: SnbImcArchitecture,
    program: &ProgrammedBoxType,
    units: &BTreeMap<u16, BTreeSet<u16>>,
) -> Result<(), String> {
    IMC_CONFIG_BOX.check_pci_config(
        architecture.name(),
        SnbImcArchitecture::FAMILY,
        program,
        units,
    )
}

/// The (offset, value) writes that program one channel for `group`: freeze
/// and reset the channel as the default groups do, then reset and enable
/// each counter of the group, and write 0 to the controls of the others,
/// DCLK included.
fn config_unit_writes(
    architecture: SnbImcArchitecture,
    group: &ProgrammedGroup,
) -> Result<Vec<(u64, u32)>, String> {
    IMC_CONFIG_BOX.pci_writes(group, architecture.unit_freeze_and_reset())
}

fn program_channels(channels: &[SnbImcChannel], group: SnbImcEventGroup) -> Result<(), String> {
    uncore::program_pci_units(
        channels.iter().map(|channel| {
            (
                &channel.device,
                channel.architecture.unit_freeze_and_reset(),
            )
        }),
        group.writes(),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::arch::IntelServerCpuModel;
    use crate::metal::arch::skx::pmon;
    use crate::metal::ubox;
    use crate::metrics::ConfigurableCollector;
    use crate::metrics::uncore::hsx::config_fixtures::*;
    use crate::pmu_config::types::{BoxType, ChaFilters, CountUnit, Grouping, PmuTopology};
    use hsx::{CTL_OFFSETS as SNB_IMC_CTL_OFFSETS, DCLK_CTL_OFFSET as SNB_IMC_DCLK_CTL_OFFSET};

    #[test]
    fn computes_snb_imc_metrics() {
        let scope = test_scope();
        let metrics = SnbImcMetrics::from_measurements(BTreeMap::from([(
            scope,
            BTreeMap::from([
                measurement(SnbImcEventKind::Activate, 1_000, 1_000, 100),
                measurement(SnbImcEventKind::PageMissPrecharge, 700, 1_000, 100),
                measurement(SnbImcEventKind::ReadCas, 2_000, 1_000, 100),
                measurement(SnbImcEventKind::ReadInsert, 200, 1_000, 100),
                measurement(SnbImcEventKind::RpqNonEmpty, 400, 1_000, 100),
                measurement(SnbImcEventKind::WriteCas, 3_000, 1_000, 100),
                measurement(SnbImcEventKind::WriteInsert, 300, 1_000, 100),
                measurement(SnbImcEventKind::WpqFull, 30, 1_000, 100),
                measurement(SnbImcEventKind::WpqNonEmpty, 600, 1_000, 100),
            ]),
        )]))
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
        assert_eq!(scope_metrics.rpq_non_empty_ratio, 0.4);
        assert_eq!(scope_metrics.wpq_full_ratio, 0.03);
        assert_eq!(scope_metrics.wpq_non_empty_ratio, 0.6);
    }

    #[test]
    fn averages_queue_cycle_events_across_channels() {
        let group = SNB_IMC_EVENT_GROUPS[0];
        let readings = [
            ChannelReading {
                counters: [100, 200, 400, 600],
                ticks: 1_000,
            },
            ChannelReading {
                counters: [300, 400, 800, 1_000],
                ticks: 2_000,
            },
        ];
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
        assert_eq!(measurements[&SnbImcEventKind::ReadInsert].rate(), 400.0);
        assert_eq!(measurements[&SnbImcEventKind::RpqNonEmpty].rate(), 600.0);
        assert_eq!(measurements[&SnbImcEventKind::RpqNonEmpty].per_cycle(), 0.4);
    }

    #[test]
    fn schedules_short_interval_once_per_group() {
        let collector = test_collector(SnbImcArchitecture::Snb);
        let slices = collector.schedule(Duration::from_millis(100));

        assert_eq!(
            slices.collect::<Vec<_>>(),
            SNB_IMC_EVENT_GROUPS.map(|group| (group, Duration::from_nanos(33_333_333)))
        );
    }

    #[test]
    fn rotates_starting_event_group() {
        for (architecture, [a, b, c]) in [
            (SnbImcArchitecture::Snb, SNB_IMC_EVENT_GROUPS),
            (SnbImcArchitecture::Ivb, IVB_IMC_EVENT_GROUPS),
        ] {
            let mut collector = test_collector(architecture);
            for expected in [[a, b, c], [b, c, a], [c, a, b], [a, b, c]] {
                for (interval, rounds) in [(100, 1), (601, 3)] {
                    let slices = collector.schedule(Duration::from_millis(interval));
                    assert_eq!(
                        slices.map(|(group, _)| group).collect::<Vec<_>>(),
                        expected.repeat(rounds)
                    );
                }
                collector.rotate_group();
            }
        }
    }

    #[test]
    fn uses_documented_snb_ivb_imc_event_encodings() {
        assert_event(SnbImcEventKind::ReadInsert, 0x10, 0x00);
        assert_event(SnbImcEventKind::WriteInsert, 0x20, 0x00);
        assert_event(SnbImcEventKind::RpqNonEmpty, 0x11, 0x00);
        assert_event(SnbImcEventKind::WpqNonEmpty, 0x21, 0x00);
        assert_event(SnbImcEventKind::WpqFull, 0x22, 0x00);
        assert_event(SnbImcEventKind::ReadCas, 0x04, 0x03);
        assert_event(SnbImcEventKind::WriteCas, 0x04, 0x0c);
        assert_event_in(&SNB_IMC_EVENT_GROUPS, SnbImcEventKind::Activate, 0x01, 0x00);
        assert_event_in(&IVB_IMC_EVENT_GROUPS, SnbImcEventKind::Activate, 0x01, 0x0b);
        assert_event(SnbImcEventKind::PageMissPrecharge, 0x02, 0x01);
    }

    #[test]
    fn uses_snb_ivb_pci_device_ids() {
        assert_eq!(
            spec_addresses(&SNB_IMC_CHANNELS),
            vec![
                (16, 0, 0x3cb0),
                (16, 1, 0x3cb1),
                (16, 4, 0x3cb4),
                (16, 5, 0x3cb5),
            ]
        );
        assert_eq!(SnbImcArchitecture::Snb.ubox().device_id, 0x3ce0);
        assert_eq!(
            spec_addresses(&IVB_IMC_CHANNELS),
            vec![
                (16, 4, 0x0eb4),
                (16, 5, 0x0eb5),
                (16, 0, 0x0eb0),
                (16, 1, 0x0eb1),
                (30, 4, 0x0ef4),
                (30, 5, 0x0ef5),
                (30, 0, 0x0ef0),
                (30, 1, 0x0ef1),
            ]
        );
        assert_eq!(SnbImcArchitecture::Ivb.ubox().device_id, 0x0e1e);
    }

    #[test]
    fn encodes_snb_ivb_unit_control_values() {
        assert_eq!(SnbImcArchitecture::Snb.unit_freeze(), 0x10100);
        assert_eq!(SnbImcArchitecture::Snb.unit_freeze_and_reset(), 0x10103);
        assert_eq!(SnbImcArchitecture::Snb.unit_unfreeze(), 0x10000);
        assert_eq!(SnbImcArchitecture::Ivb.unit_freeze(), 0x100);
        assert_eq!(SnbImcArchitecture::Ivb.unit_freeze_and_reset(), 0x103);
        assert_eq!(SnbImcArchitecture::Ivb.unit_unfreeze(), 0);
    }

    #[test]
    fn encodes_event_and_fixed_counter_control_values() {
        assert_eq!(
            pmon::counter_control(0x10, 0x20, true),
            0x10 | (0x20 << 8) | (1 << 17) | (1 << 20) | (1 << 22)
        );
        assert_eq!(pmon::FIXED_COUNTER_RESET_AND_ENABLE, (1 << 19) | (1 << 22));
    }

    fn channel(spec: PciDeviceSpec, bus: u8) -> PciVendorDevice {
        PciVendorDevice {
            device_id: spec.device_id,
            location: spec.location(PciBus { bus, group: 0 }),
        }
    }

    #[test]
    fn maps_channels_by_ubox_package_and_keeps_table_ids_and_pci_order() {
        for architecture in [SnbImcArchitecture::Snb, SnbImcArchitecture::Ivb] {
            let scopes = [0, 2].map(|package_id| SnbImcScope { package_id });
            let table = architecture.channel_specs();
            let mut devices = [
                channel(table[0], 0x70),
                channel(table[2], 0x70),
                channel(table[3], 0xff),
            ];
            let expected = match architecture {
                SnbImcArchitecture::Snb => [(0, 3, 0xff), (2, 0, 0x70), (2, 2, 0x70)],
                SnbImcArchitecture::Ivb => [(0, 3, 0xff), (2, 2, 0x70), (2, 0, 0x70)],
            };
            for _ in 0..2 {
                devices.reverse();
                let channels =
                    mapped_channels(architecture, &scopes, &devices, |spec, packages| {
                        ubox::tests::fake_node_map(
                            spec,
                            &[0xff, 0x7f],
                            &[0, 2],
                            0b010_001_000,
                            packages,
                        )
                    })
                    .unwrap();
                assert_eq!(
                    channels
                        .iter()
                        .map(|c| (c.scope.package_id, c.id, c.location.bus))
                        .collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }

    #[test]
    fn rejects_repeated_or_truncated_packages_before_assigning_imc_channels() {
        for architecture in [SnbImcArchitecture::Snb, SnbImcArchitecture::Ivb] {
            let device = channel(architecture.channel_specs()[0], 0x7f);
            // Package 7 is the last UBOX map entry. A premature u16 cast
            // would also put package 65543 on its bus.
            let map = |scopes: &[SnbImcScope]| {
                mapped_channels(architecture, scopes, &[device], |spec, packages| {
                    ubox::tests::fake_node_map(spec, &[0x7f], &[7], 7 << 21, packages)
                })
            };
            let last = SnbImcScope { package_id: 7 };
            assert_eq!(map(&[last]).unwrap()[0].scope, last);
            let error = map(&[last, last]).unwrap_err();
            assert!(
                error.contains("package 7 has more than one CPU scope"),
                "{error}"
            );
            let error = map(&[last, SnbImcScope { package_id: 65543 }]).unwrap_err();
            assert!(
                error.contains("IMC UBOX") && error.contains("65543"),
                "{error}"
            );
        }
    }

    #[test]
    fn rejects_missing_duplicate_or_unmapped_imc_buses_and_channels() {
        let architecture = SnbImcArchitecture::Ivb;
        let scopes = [0, 1].map(|package_id| SnbImcScope { package_id });
        let reject = |devices: &[PciVendorDevice]| {
            mapped_channels(architecture, &scopes, devices, |spec, packages| {
                ubox::tests::fake_node_map(spec, &[0x7f, 0xff], &[1, 0], 0b010_001_000, packages)
            })
            .unwrap_err()
        };
        let a = channel(IVB_IMC_CHANNELS[0], 0x7f);
        let b = channel(IVB_IMC_CHANNELS[7], 0xff);
        assert!(reject(&[a]).contains("no Ivy Bridge-EP IMC channels for package 0"));
        assert!(reject(&[a, b, a]).contains("duplicate"));
        assert!(
            reject(&[a, b, channel(IVB_IMC_CHANNELS[1], 0x70)]).contains("both map to package 1")
        );
        let mut extra = a;
        extra.location.group = 1;
        assert!(reject(&[a, b, extra]).contains("0001:7f"));
        let mut misplaced = a;
        misplaced.location.function = 3;
        assert!(reject(&[a, b, misplaced]).contains("0000:7f:10.3"));
    }

    #[test]
    fn two_imc_buses_do_not_compensate_for_missing_or_invalid_uboxes() {
        let scopes = [0, 1].map(|package_id| SnbImcScope { package_id });
        let devices = [0x7f, 0xff].map(|bus| channel(SNB_IMC_CHANNELS[0], bus));
        let buses = [0x7f, 0xff];
        for (uboxes, nodes, reason) in [
            (&buses[..1], &[0][..], "CPUs are on packages {0, 1}"),
            (&buses, &[0], "0000:ff:08.2 offset 0x40"),
            (&buses, &[1, 1], "both map to package 1"),
            (&buses, &[0, 2], "map to packages {0, 2}"),
            (&buses, &[0, 3], "node id 3 is not in its node id map"),
        ] {
            let error = mapped_channels(
                SnbImcArchitecture::Snb,
                &scopes,
                &devices,
                |spec, packages| {
                    ubox::tests::fake_node_map(spec, uboxes, nodes, 0b010_001_000, packages)
                },
            )
            .unwrap_err();
            assert!(error.contains("IMC") && error.contains(reason), "{error}");
        }
    }

    #[test]
    fn wraps_48_bit_counters() {
        assert_eq!(mask_counter((1_u64 << 50) | 7), 7);
    }

    #[test]
    fn masks_snb_imc_dclk_counter_to_48_bits() {
        let mut config_space = [0_u8; 0x100];
        config_space[0xa0..0xa8].copy_from_slice(&((0x1234_u64 << 48) | 5).to_le_bytes());
        config_space[0xd0..0xd8].copy_from_slice(&((0xabcd_u64 << 48) | 1_234).to_le_bytes());
        let channel = test_channel(SnbImcArchitecture::Snb, 0, 0, &config_space);

        let reading = channel.read().unwrap();

        assert_eq!(reading.counters[0], 5);
        assert_eq!(reading.ticks, 1_234);
    }

    #[test]
    fn computes_rates_from_actual_running_time() {
        let rate = |running| EventMeasurement::single(100, 0, running).rate();
        assert_eq!(rate(Duration::from_millis(100)), 1_000.0);
        assert_eq!(rate(Duration::ZERO), 0.0);
    }

    #[test]
    fn accumulates_repeated_multiplex_slices() {
        for (group, slot) in [(SNB_IMC_EVENT_GROUPS[1], 2), (IVB_IMC_EVENT_GROUPS[1], 1)] {
            let mut measurements = BTreeMap::new();
            for (cas, ticks, ms) in [(100, 1_000, 100), (200, 2_000, 200)] {
                let mut counters = [0; 4];
                counters[slot] = cas;
                record_channel(
                    &mut measurements,
                    0,
                    group.events.map(|event| (event.kind, event.aggregate)),
                    ChannelReading { counters, ticks },
                    Duration::from_millis(ms),
                );
            }
            let measurement = &measurements[&SnbImcEventKind::ReadCas];
            assert_eq!(measurement.rate(), 1_000.0);
            assert_eq!(measurement.frequency_hz(), 10_000.0);
            assert_eq!(measurement.bytes_per_second(), 64_000.0);
        }
    }

    fn measurement(
        kind: SnbImcEventKind,
        value: u64,
        ticks: u64,
        milliseconds: u64,
    ) -> (SnbImcEventKind, EventMeasurement) {
        (
            kind,
            EventMeasurement::single(value, ticks, Duration::from_millis(milliseconds)),
        )
    }

    fn assert_event(kind: SnbImcEventKind, event: u8, umask: u8) {
        assert_event_in(&SNB_IMC_EVENT_GROUPS, kind, event, umask);
        assert_event_in(&IVB_IMC_EVENT_GROUPS, kind, event, umask);
    }

    fn assert_event_in(
        event_groups: &[SnbImcEventGroup],
        kind: SnbImcEventKind,
        event: u8,
        umask: u8,
    ) {
        let actual = event_groups
            .iter()
            .flat_map(|group| group.events)
            .find(|event| event.kind == Some(kind))
            .unwrap();

        assert_eq!(actual.event, event);
        assert_eq!(actual.umask, umask);
    }

    fn spec_addresses(specs: &[PciDeviceSpec]) -> Vec<(u8, u8, u16)> {
        specs
            .iter()
            .map(|spec| (spec.device, spec.function, spec.device_id))
            .collect()
    }

    /// Every default group, as a config request by raw event with the fixed
    /// counter, validates to the controls the default collector programs,
    /// less the overflow enable (bit 20, reserved on Sandy Bridge-EP) it
    /// adds, and writes the same registers.
    #[test]
    fn config_mode_programs_the_default_groups_alike() {
        for (architecture, model) in [
            (SnbImcArchitecture::Snb, IntelServerCpuModel::SandyBridgeEp),
            (SnbImcArchitecture::Ivb, IntelServerCpuModel::IvyTown),
        ] {
            for &group in architecture.imc_event_groups() {
                let events = group
                    .events
                    .map(|event| {
                        event
                            .kind
                            .map(|_| json!({"event": event.event, "umask": event.umask}))
                    })
                    .to_vec();
                let request: crate::pmu_config::spec::PmuConfigRequest =
                    serde_json::from_value(json!({"pmus": {"imc": {"groups": [
                        {"events": events, "fixed": true}
                    ]}}}))
                    .unwrap();
                let topology = PmuTopology {
                    units: BTreeMap::from([(
                        BoxType::Imc,
                        BTreeMap::from([(0, BTreeSet::from([0]))]),
                    )]),
                };
                let mut configs =
                    crate::pmu_config::spec::validate(request, &topology, model).unwrap();
                let programmed = configs.remove(0).program.groups.remove(0);

                let mut expected = vec![(
                    SNB_IMC_UNIT_CTL_OFFSET,
                    architecture.unit_freeze_and_reset(),
                )];
                expected.extend(group.events.into_iter().enumerate().map(|(index, event)| {
                    let control = match event.kind {
                        Some(_) => {
                            pmon::counter_control(event.event, event.umask, true) & !(1 << 20)
                        }
                        None => 0,
                    };
                    (SNB_IMC_CTL_OFFSETS[index], control)
                }));
                expected.push((
                    SNB_IMC_DCLK_CTL_OFFSET,
                    pmon::FIXED_COUNTER_RESET_AND_ENABLE,
                ));
                assert_eq!(
                    config_unit_writes(architecture, &programmed).unwrap(),
                    expected,
                    "{architecture:?} {group:?}"
                );
            }
        }
    }

    #[test]
    fn default_groups_skip_disabled_slots_without_shifting_events() {
        for (architecture, reset, expected) in [
            (
                SnbImcArchitecture::Snb,
                0x1_0103,
                [
                    (0xdc, 0x52_0022),
                    (0xe0, 0x52_0304),
                    (0xe4, 0x52_0c04),
                    (0xf0, 0x48_0000),
                ],
            ),
            (
                SnbImcArchitecture::Ivb,
                0x103,
                [
                    (0xd8, 0x52_0022),
                    (0xdc, 0x52_0304),
                    (0xe0, 0x52_0c04),
                    (0xf0, 0x48_0000),
                ],
            ),
        ] {
            let group = architecture.imc_event_groups()[1];
            assert_eq!(group.writes().collect::<Vec<_>>(), expected);
            let channels = [test_channel(architecture, 0, 0, &[0xff; 0x100])];
            program_channels(&channels, group).unwrap();
            let device = &channels[0].device;
            assert_eq!(device.read_u32(0xf4), Ok(reset));
            for offset in [0xd8, 0xdc, 0xe0, 0xe4, 0xf0] {
                let value = expected
                    .iter()
                    .find(|pair| pair.0 == offset)
                    .map_or(u32::MAX, |pair| pair.1);
                assert_eq!(device.read_u32(offset), Ok(value));
            }
        }
    }

    #[test]
    fn dclk_only_resets_every_general_control_on_both_models() {
        let group = config_group(
            0,
            vec![config_counter(CounterSlot::Fixed, 0x40_0000)],
            BTreeMap::new(),
        );
        for (architecture, reset) in [
            (SnbImcArchitecture::Snb, 0x1_0103),
            (SnbImcArchitecture::Ivb, 0x103),
        ] {
            assert_eq!(
                config_unit_writes(architecture, &group).unwrap(),
                [
                    (0xf4, reset),
                    (0xd8, 0),
                    (0xdc, 0),
                    (0xe0, 0),
                    (0xe4, 0),
                    (0xf0, 0x48_0000),
                ]
            );
        }
    }

    #[test]
    fn programs_two_general_counters_and_dclk_on_each_model() {
        let group = config_group(
            0,
            vec![
                config_counter(CounterSlot::General(0), 0x40_0304),
                config_counter(CounterSlot::General(3), 0x40_0c04),
                config_counter(CounterSlot::Fixed, 0x40_0000),
            ],
            BTreeMap::from([(1, BTreeSet::from([3]))]),
        );
        let controls = [
            (0xd8, 0x42_0304),
            (0xdc, 0),
            (0xe0, 0),
            (0xe4, 0x42_0c04),
            (0xf0, 0x48_0000),
        ];

        // Sandy Bridge-EP keeps the freeze enable bit 16 set.
        for (architecture, unit_control) in [
            (SnbImcArchitecture::Snb, 0x1_0103),
            (SnbImcArchitecture::Ivb, 0x103),
        ] {
            let mut expected = vec![(0xf4, unit_control)];
            expected.extend(controls);
            assert_eq!(
                config_unit_writes(architecture, &group).unwrap(),
                expected,
                "{architecture:?}"
            );
        }

        let without_fixed = config_group(
            0,
            vec![config_counter(CounterSlot::General(1), 0x40_0304)],
            BTreeMap::from([(0, BTreeSet::from([0]))]),
        );
        assert_eq!(
            config_unit_writes(SnbImcArchitecture::Ivb, &without_fixed).unwrap(),
            vec![
                (0xf4, 0x103),
                (0xd8, 0),
                (0xdc, 0x42_0304),
                (0xe0, 0),
                (0xe4, 0),
                (0xf0, 0),
            ]
        );
    }

    #[test]
    fn numbers_channels_by_their_index_in_the_channel_table() {
        let mut collector = test_collector(SnbImcArchitecture::Ivb);
        collector.channels = [(0, 0), (0, 1), (0, 3), (1, 0), (1, 7)]
            .into_iter()
            .map(|(package, id)| test_channel(SnbImcArchitecture::Ivb, package, id, &[0; 0x100]))
            .collect();

        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(0, BTreeSet::from([0, 1, 3])), (1, BTreeSet::from([0, 7]))])
        );
        // The table order is Linux's: IVB MC0 channels 0-3 are D16:F4, F5,
        // F0 and F1.
        let id = |device, function| {
            IVB_IMC_CHANNELS
                .iter()
                .position(|spec| (spec.device, spec.function) == (device, function))
        };
        assert_eq!(
            [id(16, 4), id(16, 0), id(30, 4), id(30, 1)],
            [Some(0), Some(2), Some(4), Some(7)]
        );
    }

    #[test]
    fn rejects_configs_imc_channels_cannot_count() {
        let host = BTreeMap::from([(0, BTreeSet::from([0, 1, 3])), (1, (0..4).collect())]);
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
                    BTreeMap::from([(0, BTreeSet::from([0, 3])), (1, BTreeSet::from([2]))]),
                )],
            )
        };
        check_config(SnbImcArchitecture::Snb, &valid(), &host).unwrap();

        let mut cha = valid();
        cha.box_type = BoxType::Cha;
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
            (cha, "Sandy Bridge-EP IMC cannot count a cha config"),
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
                "IMC config group 0: Sandy/Ivy Bridge-EP IMC channels have no counter slot 4",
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
                check_config(SnbImcArchitecture::Snb, &program, &host),
                Err(error.to_string())
            );
        }
    }

    #[test]
    fn counts_a_config_on_its_channels_only() {
        for (architecture, frozen) in [
            (SnbImcArchitecture::Snb, 0x1_0100),
            (SnbImcArchitecture::Ivb, 0x100),
        ] {
            let mut collector = test_collector(architecture);
            collector.channels = vec![
                test_channel(architecture, 1, 0, &test_config_space()),
                test_channel(architecture, 1, 3, &test_config_space()),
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
                assert_eq!(counts.unit_running.len(), 1);
                let time = counts.unit_running[0];
                assert_eq!((time.package, time.unit, time.group), (1, 3, 0));
                assert!((time.seconds - counts.running[0].seconds).abs() < 1e-12);
            }

            let registers = |channel: &SnbImcChannel| {
                [0xf4, 0xd8, 0xdc, 0xe0, 0xe4, 0xf0]
                    .map(|offset| channel.device.read_u32(offset).unwrap())
            };
            // Channel 3 ends frozen, with the group's controls; channel 0 is
            // in no group and keeps what it had.
            assert_eq!(
                registers(&collector.channels[1]),
                [frozen, 0x42_0304, 0, 0, 0, 0x48_0000]
            );
            assert_eq!(
                registers(&collector.channels[0]),
                [0, 0, 0x40_0001, 0x40_0001, 0x40_0001, 0]
            );
        }
    }

    #[tokio::test]
    async fn dropping_a_config_freezes_all_selected_channels_and_discards_the_slice() {
        use std::task::{Context, Poll, Waker};

        let architecture = SnbImcArchitecture::Snb;
        let mut collector = test_collector(architecture);
        collector.channels = [3, 0, 1]
            .map(|id| test_channel(architecture, 1, id, &test_config_space()))
            .into();
        let mut program = dclk_and_cas_program();
        program.groups[0].units.insert(1, BTreeSet::from([1, 3]));
        collector.set_config(Some(config(program))).unwrap();
        let before = collector.config.as_ref().unwrap().counts();
        let mut sample = Box::pin(collector.sample_config(Duration::from_secs(60), 0));
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(sample.as_mut().poll(&mut context), Poll::Pending);
        drop(sample);
        assert_eq!(collector.config.as_ref().unwrap().counts(), before);
        for channel in &collector.channels {
            let expected = if channel.id == 0 {
                0
            } else {
                architecture.unit_freeze()
            };
            assert_eq!(
                channel.device.read_u32(SNB_IMC_UNIT_CTL_OFFSET).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn restarts_counts_when_the_config_changes() {
        let mut collector = test_collector(SnbImcArchitecture::Snb);
        collector.channels = vec![test_channel(
            SnbImcArchitecture::Snb,
            1,
            3,
            &test_config_space(),
        )];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let sample = |collector: &mut SnbImcCollector| {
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
        assert_eq!(restarted.running[0].seconds, 0.0);
        assert_eq!(restarted.unit_running[0].seconds, 0.0);
        assert_eq!(cas(&sample(&mut collector)), 5);

        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
        assert_eq!(
            runtime.block_on(collector.sample_config(Duration::from_millis(1), 0)),
            Err("no PMU config is set for Sandy Bridge-EP IMC".to_string())
        );
    }

    #[test]
    fn routes_configs_through_the_imc_dispatcher() {
        for architecture in [SnbImcArchitecture::Snb, SnbImcArchitecture::Ivb] {
            let mut snb = test_collector(architecture);
            snb.channels = vec![test_channel(architecture, 1, 3, &test_config_space())];
            let mut collector = match architecture {
                SnbImcArchitecture::Snb => super::super::ImcCollector::Snb(snb),
                SnbImcArchitecture::Ivb => super::super::ImcCollector::Ivb(snb),
            };

            assert_eq!(
                ConfigurableCollector::config_units(&collector),
                BTreeMap::from([(1, BTreeSet::from([3]))])
            );
            collector
                .set_config(Some(config(dclk_and_cas_program())))
                .unwrap();
            assert!(collector.has_config());
            collector.set_config(None).unwrap();
            assert!(!collector.has_config());
        }
    }

    /// CAS reads on counter 0 and DCLK, on channel 3 of package 1.
    fn dclk_and_cas_program() -> ProgrammedBoxType {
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

    /// Counter 0 holds 5 and DCLK 1000, both with junk above bit 47.
    /// Controls 1-3 hold a stale event.
    fn test_config_space() -> [u8; 0x100] {
        let mut config_space = [0_u8; 0x100];
        config_space[0xa0..0xa8].copy_from_slice(&((0xabcd_u64 << 48) | 5).to_le_bytes());
        config_space[0xd0..0xd8].copy_from_slice(&((0x1234_u64 << 48) | 1_000).to_le_bytes());
        for offset in [0xdc, 0xe0, 0xe4] {
            config_space[offset..offset + 4].copy_from_slice(&0x40_0001_u32.to_le_bytes());
        }
        config_space
    }

    /// A channel whose config space is a temporary file holding
    /// `config_space`.
    fn test_channel(
        architecture: SnbImcArchitecture,
        package_id: u32,
        id: u16,
        config_space: &[u8],
    ) -> SnbImcChannel {
        SnbImcChannel {
            architecture,
            device: super::super::tests::pci_device(config_space, true),
            id,
            scope: SnbImcScope { package_id },
        }
    }

    fn test_collector(architecture: SnbImcArchitecture) -> SnbImcCollector {
        SnbImcCollector {
            architecture,
            channels: Vec::new(),
            config: None,
            next_group: 0,
        }
    }

    fn test_scope() -> SnbImcScope {
        SnbImcScope { package_id: 0 }
    }
}
