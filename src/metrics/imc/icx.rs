use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::ScopeGauges;
use super::control::config_writes;
use super::scope::{self, COUNTER_COUNT, Channel, EventGroup as IcxImcEventGroup, ScopeLabels};
pub use super::scope::{
    EventKind as IcxImcEventKind, EventSpec as IcxImcEventSpec, ScopeMetrics as IcxImcScopeMetrics,
};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal;
use crate::metal::arch::skx::pmon::{self, FREEZE_ENABLE_UNIT as UNIT};
use crate::metal::ubox::UboxNodeMap;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::default_counter_writes;
pub use crate::metrics::uncore::skx::UncoreScope as IcxImcScope;
use crate::metrics::uncore::skx::{mask_counter, uncore_leaders};
use crate::pmu_config::types::{
    CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

pub type IcxImcMetrics = scope::Metrics<IcxImcScopeMetrics>;

const COUNTER_WIDTH: u32 = 48;
const SERVER_MEM_BAR_OFFSET: u64 = 0xd8;
const SERVER_MC_CH_PMON_BASE_ADDR: u64 = 0x22800;
const SERVER_MC_CH_PMON_BOX_CTL_OFFSET: u64 = 0x00;
const SERVER_MC_CH_PMON_CTR0_OFFSET: u64 = 0x08;
const SERVER_MC_CH_PMON_CTL0_OFFSET: u64 = 0x40;
const SERVER_MC_CH_PMON_FIXED_CTR_OFFSET: u64 = 0x38;
const SERVER_MC_CH_PMON_FIXED_CTL_OFFSET: u64 = 0x54;
const SERVER_MC_CH_PMON_STEP: u64 = 0x4000;
// The UBOX0 function with the memory BAR registers, Linux's
// SNR_MC_DEVICE_ID, which snr_uncore_get_mc_dev() finds by device id on
// each die.
const SERVER_UBOX0_DEVICE_ID: u16 = 0x3451;
const SERVER_UBOX0_MMIO_BASE_OFFSET: u64 = 0xd0;

pub(super) const ICX_IMC_EVENT_GROUPS: [IcxImcEventGroup; 3] = [
    IcxImcEventGroup {
        events: [
            IcxImcEventSpec::sum(IcxImcEventKind::ReadOccupancy, 0x80, 0x00),
            IcxImcEventSpec::sum(IcxImcEventKind::ReadOccupancy, 0x81, 0x00),
            IcxImcEventSpec::sum(IcxImcEventKind::WriteOccupancy, 0x82, 0x00),
            IcxImcEventSpec::sum(IcxImcEventKind::WriteOccupancy, 0x83, 0x00),
        ],
    },
    IcxImcEventGroup {
        events: [
            IcxImcEventSpec::sum(IcxImcEventKind::ReadInsert, 0x10, 0x03),
            IcxImcEventSpec::sum(IcxImcEventKind::WriteInsert, 0x20, 0x03),
            IcxImcEventSpec::sum(IcxImcEventKind::ReadCas, 0x04, 0x0f),
            IcxImcEventSpec::sum(IcxImcEventKind::WriteCas, 0x04, 0x30),
        ],
    },
    IcxImcEventGroup {
        events: [
            IcxImcEventSpec::sum(IcxImcEventKind::Activate, 0x01, 0x0b),
            IcxImcEventSpec::sum(IcxImcEventKind::PageMissPrecharge, 0x02, 0x0c),
            IcxImcEventSpec::disabled(),
            IcxImcEventSpec::disabled(),
        ],
    },
];

#[derive(Debug)]
pub struct IcxImcCollector {
    channels: Vec<IcxImcChannel>,
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    next_group: usize,
    spec: IcxImcSpec,
}

impl IcxImcCollector {
    /// The channel ids of each package that PMU configs can program.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        let mut units = BTreeMap::<u16, BTreeSet<u16>>::new();
        for ((package, unit), _) in config_channels(&self.channels) {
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
        if let Some(config) = &config {
            scope::check_config(config, &self.config_units())?;
        }

        self.config = config.map(CountAccumulator::new);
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
            return Err("Ice Lake-SP IMC measure interval must be non-zero".to_string());
        }
        let channels = config_channels(&self.channels);
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "IMC collector has no PMU config to sample".to_string())?;

        config::sample_config(accumulator, interval, cycle, |package, unit| {
            channels
                .iter()
                .find(|(id, _)| *id == (package, unit))
                .map(|(_, channel)| *channel)
                .ok_or_else(|| format!("IMC channel {unit} does not exist in package {package}"))
        })
        .await
    }

    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        if !matches!(model, IntelServerCpuModel::IceLakeXeon) {
            return Err(format!(
                "Ice Lake-SP IMC collection is not supported for {model:?}"
            ));
        }

        let spec = icx_imc_spec();
        Ok(Self {
            channels: discover_channels(spec)?,
            config: None,
            next_group: 0,
            spec,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<IcxImcMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} IMC measure interval must be non-zero",
                self.spec.name
            ));
        }

        scope::sample(
            &self.channels,
            self.spec.event_groups,
            &mut self.next_group,
            interval,
        )
        .await
    }
}

#[derive(Debug)]
pub struct IcxImcPrometheusMetrics(ScopeGauges<ScopeLabels>);

impl IcxImcPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self(ScopeGauges::register(
            registry,
            "across all channels in this scope, including both occupancy counters per channel",
        ))
    }

    pub fn update(&self, metrics: IcxImcMetrics) {
        self.0.update(metrics);
    }
}

#[derive(Debug)]
struct IcxImcChannel {
    pmon: IcxImcPmon,
    scope: IcxImcScope,
}

impl Channel for IcxImcChannel {
    fn scope(&self) -> IcxImcScope {
        self.scope
    }

    fn freeze_and_reset(&self) -> Result<(), String> {
        let (offset, value) = self.reset_write();
        self.pmon.mmio.write_u32(offset, value)
    }

    fn program(&self, group: IcxImcEventGroup) -> Result<(), String> {
        for (offset, value) in self.program_writes(group) {
            self.pmon.mmio.write_u32(offset, value)?;
        }
        Ok(())
    }
}

impl IcxImcChannel {
    fn reset_write(&self) -> (u64, u32) {
        (self.pmon.unit_control, UNIT.freeze_and_reset)
    }

    fn program_writes(&self, group: IcxImcEventGroup) -> impl Iterator<Item = (u64, u32)> {
        default_counter_writes(
            self.pmon.controls,
            group
                .events
                .map(|event| event.kind.map(|_| (event.event, event.umask))),
            Some(0),
            Some(self.pmon.fixed_control),
        )
    }

    /// The MMIO writes, as (offset, value), that program config `group`:
    /// freeze and reset the channel, then set each counter control with its
    /// reset bit, 0 for the counters the group leaves unused, the fixed
    /// counter's included.
    fn config_writes(&self, group: &ProgrammedGroup) -> Result<Vec<(u64, u32)>, String> {
        let pmon = &self.pmon;
        config_writes(
            group,
            vec![self.reset_write()],
            pmon.controls,
            pmon::COUNTER_RESET,
            pmon.fixed_control,
            pmon::FIXED_COUNTER_RESET,
        )
    }
}

impl ConfigBox for IcxImcChannel {
    const WIDTH: u32 = COUNTER_WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        for (offset, value) in self.config_writes(group)? {
            self.pmon.mmio.write_u32(offset, value)?;
        }

        Ok(())
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.pmon.write_unit_control(UNIT.freeze)
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.pmon.write_unit_control(UNIT.unfreeze)
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        match config::counter_index(slot, COUNTER_COUNT, true)? {
            Some(index) => self.pmon.read_counter(index),
            None => self.pmon.read_fixed_counter(),
        }
    }
}

/// Each channel with its package and unit id, its position among the
/// channels of its package in discovery order.
fn config_channels(channels: &[IcxImcChannel]) -> Vec<((u16, u16), &IcxImcChannel)> {
    let mut next_ids = BTreeMap::<u16, u16>::new();
    channels
        .iter()
        .map(|channel| {
            let package = channel.scope.package_id as u16;
            let id = next_ids.entry(package).or_default();
            *id += 1;
            ((package, *id - 1), channel)
        })
        .collect()
}

#[derive(Debug)]
struct IcxImcPmon {
    counters: [u64; COUNTER_COUNT],
    controls: [u64; COUNTER_COUNT],
    fixed_counter: u64,
    fixed_control: u64,
    mmio: metal::mmio::Mmio,
    unit_control: u64,
}

impl IcxImcPmon {
    fn legacy(base: u64) -> Result<Self, String> {
        Ok(Self {
            counters: std::array::from_fn(|index| SERVER_MC_CH_PMON_CTR0_OFFSET + index as u64 * 8),
            controls: std::array::from_fn(|index| SERVER_MC_CH_PMON_CTL0_OFFSET + index as u64 * 4),
            fixed_counter: SERVER_MC_CH_PMON_FIXED_CTR_OFFSET,
            fixed_control: SERVER_MC_CH_PMON_FIXED_CTL_OFFSET,
            mmio: metal::mmio::Mmio::open(base)?,
            unit_control: SERVER_MC_CH_PMON_BOX_CTL_OFFSET,
        })
    }

    fn read_counter(&self, counter_index: usize) -> Result<u64, String> {
        self.mmio
            .read_u64(self.counters[counter_index])
            .map(|value| mask_counter(value, COUNTER_WIDTH))
    }

    fn read_fixed_counter(&self) -> Result<u64, String> {
        self.mmio
            .read_u64(self.fixed_counter)
            .map(|value| mask_counter(value, COUNTER_WIDTH))
    }

    fn write_unit_control(&self, value: u32) -> Result<(), String> {
        self.mmio.write_u32(self.unit_control, value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IcxImcSpec {
    channels: IcxImcChannels,
    event_groups: &'static [IcxImcEventGroup],
    name: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IcxImcChannels {
    UboxBars {
        bars_per_package: usize,
        channels_per_bar: usize,
    },
}

fn discover_channels(spec: IcxImcSpec) -> Result<Vec<IcxImcChannel>, String> {
    match spec.channels {
        IcxImcChannels::UboxBars {
            bars_per_package,
            channels_per_bar,
        } => discover_channels_from_ubox_bars(bars_per_package, channels_per_bar),
    }
}

struct UboxBars {
    scope: IcxImcScope,
    ubox: metal::pci::PciLocation,
    mmio_base: u32,
    memory_offsets: Vec<u32>,
}

fn discover_channels_from_ubox_bars(
    bars_per_package: usize,
    channels_per_bar: usize,
) -> Result<Vec<IcxImcChannel>, String> {
    let scopes = uncore_leaders()?
        .into_iter()
        .map(|leader| leader.scope)
        .collect::<Vec<_>>();
    let package_ids = scopes
        .iter()
        .map(|scope| scope.package_id)
        .collect::<Vec<_>>();
    let node_map = UboxNodeMap::discover(metal::ubox::ICE_LAKE_UBOX, &package_ids)?;
    let uboxes = metal::pci::find_intel_devices_matching_device_id(SERVER_UBOX0_DEVICE_ID)?;

    let mut bars = Vec::with_capacity(scopes.len());
    for (scope, ubox) in scope_uboxes(&node_map, &uboxes, &scopes)? {
        let device = metal::pci::PciDevice::open_readonly(ubox)?;
        let mmio_base = device.read_u32(SERVER_UBOX0_MMIO_BASE_OFFSET)?;
        let mut memory_offsets = Vec::with_capacity(bars_per_package);
        for bar_index in 0..bars_per_package {
            memory_offsets.push(
                device.read_u32(SERVER_MEM_BAR_OFFSET + u64::try_from(bar_index).unwrap() * 4)?,
            );
        }
        bars.push(UboxBars {
            scope,
            ubox,
            mmio_base,
            memory_offsets,
        });
    }

    channel_bases(&bars, channels_per_bar)?
        .into_iter()
        .map(|(scope, base)| {
            Ok(IcxImcChannel {
                pmon: IcxImcPmon::legacy(base)?,
                scope,
            })
        })
        .collect()
}

/// Physical addresses are global, but config unit ids follow BAR and channel
/// order within each package, even when the BARs are out of address order.
fn channel_bases(
    bars: &[UboxBars],
    channels_per_bar: usize,
) -> Result<Vec<(IcxImcScope, u64)>, String> {
    let mut channels = Vec::new();
    let mut owners = BTreeMap::new();
    for registers in bars {
        let scope = registers.scope;
        for (bar_index, &offset) in registers.memory_offsets.iter().enumerate() {
            let memory_bar = server_memory_bar(registers.mmio_base, offset);
            if memory_bar == 0 {
                return Err(format!(
                    "server memory BAR {bar_index} for UBOX0 {} is zero",
                    registers.ubox
                ));
            }

            for channel_index in 0..channels_per_bar {
                let base = memory_bar
                    + SERVER_MC_CH_PMON_BASE_ADDR
                    + u64::try_from(channel_index).unwrap() * SERVER_MC_CH_PMON_STEP;
                let unit = bar_index * channels_per_bar + channel_index;
                if let Some((other_scope, other_unit)) = owners.insert(base, (scope, unit)) {
                    return Err(format!(
                        "duplicate Ice Lake-SP IMC physical channel base {base:#x} for unit {other_unit} in {other_scope:?} and unit {unit} in {scope:?}"
                    ));
                }
                channels.push((scope, base));
            }
        }
    }

    if channels.is_empty() {
        return Err("failed to discover any IMC channels from UBOX memory BARs".to_string());
    }

    Ok(channels)
}

/// The UBOX0 device of each scope, of the package the UBOX node id map gives
/// its bus.
fn scope_uboxes(
    node_map: &UboxNodeMap,
    uboxes: &[metal::pci::PciLocation],
    scopes: &[IcxImcScope],
) -> Result<Vec<(IcxImcScope, metal::pci::PciLocation)>, String> {
    node_map
        .socket_devices(uboxes, "UBOX0")?
        .into_iter()
        .map(|(package_id, ubox)| {
            Ok((
                metal::ubox::package_scope(scopes, package_id, |scope| scope.package_id)?,
                ubox,
            ))
        })
        .collect()
}

fn icx_imc_spec() -> IcxImcSpec {
    IcxImcSpec {
        channels: IcxImcChannels::UboxBars {
            bars_per_package: 4,
            channels_per_bar: 3,
        },
        event_groups: &ICX_IMC_EVENT_GROUPS,
        name: "Ice Lake-SP",
    }
}

fn server_memory_bar(mmio_base: u32, memory_offset: u32) -> u64 {
    (u64::from(mmio_base) & ((1_u64 << 29) - 1)) << 23
        | (u64::from(memory_offset) & ((1_u64 << 11) - 1)) << 12
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::imc::measurement::EventMeasurement;
    use crate::pmu_config::types::BoxType;

    #[test]
    fn encodes_enabled_and_disabled_counter_controls() {
        assert_eq!(
            ICX_IMC_EVENT_GROUPS.map(|group| {
                let channel = config_channel(1);
                let mut writes = channel.program_writes(group);
                std::array::from_fn(|_| writes.next().unwrap().1)
            }),
            [
                [0x52_0080, 0x52_0081, 0x52_0082, 0x52_0083],
                [0x52_0310, 0x52_0320, 0x52_0f04, 0x52_3004],
                [0x52_0b01, 0x52_0c02, 0, 0],
            ]
        );
    }

    #[test]
    fn uses_imc_event_encodings() {
        assert_event(
            &ICX_IMC_EVENT_GROUPS,
            IcxImcEventKind::ReadInsert,
            0x10,
            0x03,
        );
        assert_event(
            &ICX_IMC_EVENT_GROUPS,
            IcxImcEventKind::WriteInsert,
            0x20,
            0x03,
        );
        assert_event(
            &ICX_IMC_EVENT_GROUPS,
            IcxImcEventKind::ReadOccupancy,
            0x80,
            0x00,
        );
        assert_event(
            &ICX_IMC_EVENT_GROUPS,
            IcxImcEventKind::ReadOccupancy,
            0x81,
            0x00,
        );
        assert_event(
            &ICX_IMC_EVENT_GROUPS,
            IcxImcEventKind::WriteOccupancy,
            0x82,
            0x00,
        );
        assert_event(
            &ICX_IMC_EVENT_GROUPS,
            IcxImcEventKind::WriteOccupancy,
            0x83,
            0x00,
        );
        assert_event(&ICX_IMC_EVENT_GROUPS, IcxImcEventKind::ReadCas, 0x04, 0x0f);
        assert_event(&ICX_IMC_EVENT_GROUPS, IcxImcEventKind::WriteCas, 0x04, 0x30);
        assert_event(&ICX_IMC_EVENT_GROUPS, IcxImcEventKind::Activate, 0x01, 0x0b);
        assert_event(
            &ICX_IMC_EVENT_GROUPS,
            IcxImcEventKind::PageMissPrecharge,
            0x02,
            0x0c,
        );
    }

    #[test]
    fn computes_server_bar_from_ubox_registers() {
        assert_eq!(
            server_memory_bar(0x0000_0123, 0x0000_0456),
            (0x123_u64 << 23) | (0x456_u64 << 12)
        );
        assert_eq!(server_memory_bar(0, 0), 0);
    }

    fn fake_bars(package: u8, mmio_base: u32, offsets: [u32; 4]) -> UboxBars {
        UboxBars {
            scope: IcxImcScope {
                die_group_id: None,
                die_id: Some(0),
                package_id: u32::from(package),
            },
            ubox: metal::pci::PciLocation {
                bus: package,
                device: 1,
                function: 1,
                group: 0,
            },
            mmio_base,
            memory_offsets: offsets.into(),
        }
    }

    #[test]
    fn rejects_repeated_memory_bars() {
        let bars = fake_bars(2, 1, [0x10, 0x10, 0x20, 0x30]);
        let error = channel_bases(&[bars], 3).unwrap_err();
        assert!(error.contains("0x832800"), "{error}");
        assert!(error.contains("unit 0"), "{error}");
        assert!(error.contains("unit 3"), "{error}");
        assert!(error.contains("package_id: 2"), "{error}");
    }

    #[test]
    fn rejects_overlapping_channels_from_distinct_memory_bars() {
        let bars = fake_bars(2, 1, [0x10, 0x14, 0x20, 0x30]);
        let error = channel_bases(&[bars], 3).unwrap_err();
        assert!(error.contains("0x836800"), "{error}");
        assert!(error.contains("unit 1"), "{error}");
        assert!(error.contains("unit 3"), "{error}");
    }

    #[test]
    fn rejects_channel_aliases_across_packages_and_mmio_bases() {
        // The last channel of package 2 crosses into the next MMIO window.
        let bars = [
            fake_bars(2, 1, [0x10, 0x20, 0x30, 0x7fc]),
            fake_bars(5, 2, [0x04, 0x20, 0x30, 0x40]),
        ];
        let error = channel_bases(&bars, 3).unwrap_err();
        assert!(error.contains("0x1026800"), "{error}");
        assert!(error.contains("unit 11"), "{error}");
        assert!(error.contains("package_id: 2"), "{error}");
        assert!(error.contains("unit 0"), "{error}");
        assert!(error.contains("package_id: 5"), "{error}");
    }

    #[test]
    fn preserves_channel_order_for_sparse_packages_and_unordered_bars() {
        let offsets = [0x30, 0x10, 0x50, 0x20];
        let bars = [fake_bars(2, 2, offsets), fake_bars(5, 1, offsets)];
        let channels = channel_bases(&bars, 3).unwrap();
        let bases = [
            0x852800, 0x856800, 0x85a800, 0x832800, 0x836800, 0x83a800, 0x872800, 0x876800,
            0x87a800, 0x842800, 0x846800, 0x84a800,
        ];
        assert_eq!(channels.len(), 24);
        assert_eq!(
            channels[..12],
            bases.map(|base| (bars[0].scope, base + 0x800000))
        );
        assert_eq!(channels[12..], bases.map(|base| (bars[1].scope, base)));
    }

    #[test]
    fn pairs_ubox0_devices_with_packages_by_node_id() {
        // The UBOX on bus 0x7e is node 1, package 1; UBOX0 need not be D0:F1.
        let node_map = metal::ubox::tests::fake_node_map(
            metal::ubox::ICE_LAKE_UBOX,
            &[0x7e, 0xfe],
            &[1, 0],
            0b001_000,
            &[0, 1],
        )
        .unwrap();
        let ubox0 = |bus| metal::pci::PciLocation {
            bus,
            device: 1,
            function: 1,
            group: 0,
        };
        let scope = |package_id| IcxImcScope {
            die_group_id: None,
            die_id: Some(0),
            package_id,
        };

        assert_eq!(
            scope_uboxes(
                &node_map,
                &[ubox0(0x7e), ubox0(0xfe)],
                &[scope(0), scope(1)]
            ),
            Ok(vec![(scope(0), ubox0(0xfe)), (scope(1), ubox0(0x7e))])
        );
        let second_die = IcxImcScope {
            die_id: Some(1),
            ..scope(1)
        };
        let error = scope_uboxes(
            &node_map,
            &[ubox0(0x7e), ubox0(0xfe)],
            &[scope(0), scope(1), second_die],
        )
        .unwrap_err();
        assert!(
            error.contains("package 1 has more than one CPU scope"),
            "{error}"
        );
        assert_eq!(
            scope_uboxes(&node_map, &[ubox0(0x7e)], &[scope(0), scope(1)]),
            Err(
                "discovered Ice Lake-SP UBOX0 devices on packages [1] for packages {0, 1}"
                    .to_string()
            )
        );
    }

    #[test]
    fn ice_lake_uses_three_channels_per_bar() {
        let spec = icx_imc_spec();
        assert_eq!(
            spec.channels,
            IcxImcChannels::UboxBars {
                bars_per_package: 4,
                channels_per_bar: 3,
            }
        );
    }

    #[test]
    fn computes_multiplexed_metrics() {
        let scope = IcxImcScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        };
        let metrics = IcxImcMetrics::from_measurements(BTreeMap::from([(
            scope,
            BTreeMap::from([
                measurement(IcxImcEventKind::ReadInsert, 200, 1_000, 100),
                measurement(IcxImcEventKind::WriteInsert, 300, 1_000, 100),
                measurement(IcxImcEventKind::ReadOccupancy, 400, 1_000, 100),
                measurement(IcxImcEventKind::WriteOccupancy, 600, 1_000, 100),
                measurement(IcxImcEventKind::ReadCas, 2_000, 1_000, 100),
                measurement(IcxImcEventKind::WriteCas, 3_000, 1_000, 100),
                measurement(IcxImcEventKind::Activate, 1_000, 1_000, 100),
                measurement(IcxImcEventKind::PageMissPrecharge, 700, 1_000, 100),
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
        assert_eq!(scope_metrics.rpq_occupancy_entries, 0.4);
        assert_eq!(scope_metrics.wpq_occupancy_entries, 0.6);
        assert_close(scope_metrics.rpq_residency_seconds, 0.0002);
        assert_close(scope_metrics.wpq_residency_seconds, 0.0002);
    }

    #[test]
    fn computes_residency_from_occupancy_dclk_and_insert_rate() {
        let occupancy = EventMeasurement::single(800, 400, Duration::from_millis(400));
        let insert = EventMeasurement::single(2_000_000, 200, Duration::from_millis(200));

        assert_close(occupancy.residency_seconds(&insert), 0.0000002);
    }

    fn assert_event(groups: &[IcxImcEventGroup], kind: IcxImcEventKind, event: u8, umask: u8) {
        let event_spec = groups
            .iter()
            .flat_map(|group| group.events)
            .find(|event_spec| {
                event_spec.kind == Some(kind)
                    && event_spec.event == event
                    && event_spec.umask == umask
            })
            .unwrap();

        assert_eq!(event_spec.event, event);
        assert_eq!(event_spec.umask, umask);
    }

    fn measurement(
        kind: IcxImcEventKind,
        value: u64,
        ticks: u64,
        milliseconds: u64,
    ) -> (IcxImcEventKind, EventMeasurement) {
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

    fn config_channel(package_id: u32) -> IcxImcChannel {
        IcxImcChannel {
            pmon: IcxImcPmon {
                counters: std::array::from_fn(|index| {
                    SERVER_MC_CH_PMON_CTR0_OFFSET + index as u64 * 8
                }),
                controls: std::array::from_fn(|index| {
                    SERVER_MC_CH_PMON_CTL0_OFFSET + index as u64 * 4
                }),
                fixed_counter: SERVER_MC_CH_PMON_FIXED_CTR_OFFSET,
                fixed_control: SERVER_MC_CH_PMON_FIXED_CTL_OFFSET,
                mmio: metal::mmio::Mmio::null(0),
                unit_control: SERVER_MC_CH_PMON_BOX_CTL_OFFSET,
            },
            scope: IcxImcScope {
                die_group_id: None,
                die_id: None,
                package_id,
            },
        }
    }

    /// Three channels in each of two packages, interleaved as discovery
    /// never finds them, to show that ids count per package.
    fn config_collector() -> IcxImcCollector {
        IcxImcCollector {
            channels: [0, 1, 0, 1, 0, 1].map(config_channel).into(),
            config: None,
            next_group: 0,
            spec: icx_imc_spec(),
        }
    }

    #[test]
    fn programs_default_group_with_disabled_slots_before_fixed_control() {
        let channel = config_channel(1);
        assert_eq!(UNIT.freeze, 0x10100);
        assert_eq!(UNIT.unfreeze, 0x10000);
        assert_eq!(channel.reset_write(), (0x00, 0x10103));
        assert_eq!(
            channel
                .program_writes(ICX_IMC_EVENT_GROUPS[2])
                .collect::<Vec<_>>(),
            [
                (0x40, 0x52_0b01),
                (0x44, 0x52_0c02),
                (0x48, 0),
                (0x4c, 0),
                (0x54, 0x48_0000),
            ]
        );
    }

    #[test]
    fn programs_a_config_group_on_one_channel() {
        // UNC_M_CAS_COUNT.RD as the spec programs it, and the fixed counter.
        let group = config::fixtures::group(
            0,
            1,
            &[2],
            &[
                (CounterSlot::General(1), 0x50_0f04),
                (CounterSlot::Fixed, 0x40_0000),
            ],
        );

        assert_eq!(
            config_channel(1).config_writes(&group).unwrap(),
            [
                (0x00, 0x10103),
                (0x40, 0),
                (0x44, 0x52_0f04),
                (0x48, 0),
                (0x4c, 0),
                (0x54, 0x48_0000),
            ]
        );
        let unused = config::fixtures::group(0, 1, &[2], &[]);
        assert_eq!(
            config_channel(1).config_writes(&unused).unwrap().last(),
            Some(&(0x54, 0))
        );
    }

    #[test]
    fn runs_imc_configs_on_discovered_channels() {
        let units = BTreeMap::from([
            (0, BTreeSet::from([0, 1, 2])),
            (1, BTreeSet::from([0, 1, 2])),
        ]);
        config::fixtures::assert_runs_configs(
            &mut crate::metrics::imc::ImcCollector::Icx(config_collector()),
            BoxType::Imc,
            units,
            COUNTER_COUNT,
            true,
        );
    }

    #[test]
    fn rejects_configs_whose_controls_do_not_fit_the_imc_controls() {
        let mut collector = config_collector();
        let config = config::fixtures::config(
            BoxType::Imc,
            config::fixtures::group(0, 0, &[1], &[(CounterSlot::General(0), 1 << 32)]),
        );

        assert_eq!(
            collector.set_config(Some(config)),
            Err("IMC counter control 0x100000000 does not fit in 32 bits".to_string())
        );
        assert!(!collector.has_config());
    }

    #[test]
    fn schedules_imc_config_groups() {
        config::fixtures::assert_config_schedule(BoxType::Imc);
    }
}
