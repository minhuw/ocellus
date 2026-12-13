use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::ScopeGauges;
use super::control::config_writes;
use super::scope::{self, COUNTER_COUNT, Channel, EventGroup as SprImcEventGroup, ScopeLabels};
pub use super::scope::{
    EventKind as SprImcEventKind, EventSpec as SprImcEventSpec, ScopeMetrics as SprImcScopeMetrics,
};
use crate::metal;
use crate::metal::arch::skx::pmon::{FIXED_COUNTER_RESET, FIXED_COUNTER_RESET_AND_ENABLE};
use crate::metrics::uncore::config::{self, ConfigBox};
pub use crate::metrics::uncore::skx::UncoreScope as SprImcScope;
use crate::metrics::uncore::skx::mask_counter;
use crate::metrics::uncore::spr::{
    UncoreBoxDiscovery, UncoreDiscoverySocketBoxes, discover_uncore_boxes,
};
use crate::metrics::uncore::spr_pmon::{self, FREEZE_AND_RESET_SEQUENCE, RESET_SEQUENCE};
use crate::pmu_config::types::{
    CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

pub type SprImcMetrics = scope::Metrics<SprImcScopeMetrics>;

const COUNTER_WIDTH: u32 = 48;
const UNIT_CONTROL_OFFSET: u64 = 0;
const SERVER_MC_CH_PMON_FIXED_CTR_OFFSET: u64 = 0x38;
const SERVER_MC_CH_PMON_FIXED_CTL_OFFSET: u64 = 0x54;
const SPR_IMC_BOX_TYPE: u16 = 6;
const SPR_IMC_DISCOVERY_ACCESS_TYPE_MMIO: u8 = 1;

pub(super) const SPR_EMR_IMC_EVENT_GROUPS: [SprImcEventGroup; 3] = [
    SprImcEventGroup {
        events: [
            SprImcEventSpec::sum(SprImcEventKind::ReadOccupancy, 0x80, 0x00),
            SprImcEventSpec::sum(SprImcEventKind::ReadOccupancy, 0x81, 0x00),
            SprImcEventSpec::sum(SprImcEventKind::WriteOccupancy, 0x82, 0x00),
            SprImcEventSpec::sum(SprImcEventKind::WriteOccupancy, 0x83, 0x00),
        ],
    },
    SprImcEventGroup {
        events: [
            SprImcEventSpec::sum(SprImcEventKind::ReadInsert, 0x10, 0x03),
            SprImcEventSpec::sum(SprImcEventKind::WriteInsert, 0x20, 0x03),
            SprImcEventSpec::sum(SprImcEventKind::ReadCas, 0x05, 0xcf),
            SprImcEventSpec::sum(SprImcEventKind::WriteCas, 0x05, 0xf0),
        ],
    },
    SprImcEventGroup {
        events: [
            SprImcEventSpec::sum(SprImcEventKind::Activate, 0x02, 0xff),
            SprImcEventSpec::sum(SprImcEventKind::PageMissPrecharge, 0x03, 0x33),
            SprImcEventSpec::disabled(),
            SprImcEventSpec::disabled(),
        ],
    },
];

#[derive(Debug)]
pub struct SprImcCollector {
    channels: Vec<SprImcChannel>,
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    next_group: usize,
}

impl SprImcCollector {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            channels: discover_channels()?,
            config: None,
            next_group: 0,
        })
    }

    /// The channel ids of each package that PMU configs can program.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        let mut units = BTreeMap::<u16, BTreeSet<u16>>::new();
        for channel in &self.channels {
            let (package, unit) = channel.config_unit;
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
            return Err("SPR/EMR IMC measure interval must be non-zero".to_string());
        }
        let channels = &self.channels;
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "IMC collector has no PMU config to sample".to_string())?;

        config::sample_config(accumulator, interval, cycle, |package, unit| {
            channels
                .iter()
                .find(|channel| channel.config_unit == (package, unit))
                .ok_or_else(|| format!("IMC channel {unit} does not exist in package {package}"))
        })
        .await
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SprImcMetrics, String> {
        if interval.is_zero() {
            return Err("SPR/EMR IMC measure interval must be non-zero".to_string());
        }

        scope::sample(
            &self.channels,
            &SPR_EMR_IMC_EVENT_GROUPS,
            &mut self.next_group,
            interval,
        )
        .await
    }
}

#[derive(Debug)]
pub struct SprImcPrometheusMetrics(ScopeGauges<ScopeLabels>);

impl SprImcPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self(ScopeGauges::register(
            registry,
            "across both pseudo-channels of every channel in this scope",
        ))
    }

    pub fn update(&self, metrics: SprImcMetrics) {
        self.0.update(metrics);
    }
}

#[derive(Debug)]
struct SprImcChannel {
    /// Package and position among that package's channels in discovery order.
    config_unit: (u16, u16),
    pmon: SprImcPmon,
    scope: SprImcScope,
}

impl Channel for SprImcChannel {
    fn scope(&self) -> SprImcScope {
        self.scope
    }

    fn freeze_and_reset(&self) -> Result<(), String> {
        spr_pmon::write_sequence(&FREEZE_AND_RESET_SEQUENCE, |word| {
            self.pmon.write_unit_control(word)
        })
    }

    fn program(&self, group: SprImcEventGroup) -> Result<(), String> {
        for (counter_index, event) in group.events.into_iter().enumerate() {
            self.pmon
                .write_counter_control(counter_index, counter_control(event))?;
        }

        self.pmon
            .write_fixed_control(FIXED_COUNTER_RESET_AND_ENABLE)
    }
}

impl SprImcChannel {
    /// The MMIO writes, as (offset, value), that program config `group`:
    /// freeze the channel, reset its controls and then its counters, then
    /// set each counter control, 0 for the counters the group leaves unused,
    /// the fixed counter's included. General controls take no reset bit: the
    /// unit resets the counters. The fixed counter takes its reset bit, as
    /// the default groups program it.
    fn config_writes(&self, group: &ProgrammedGroup) -> Result<Vec<(u64, u32)>, String> {
        let pmon = &self.pmon;
        config_writes(
            group,
            RESET_SEQUENCE
                .map(|word| (pmon.unit_control, word))
                .to_vec(),
            pmon.controls,
            0,
            pmon.fixed_control,
            FIXED_COUNTER_RESET,
        )
    }
}

impl ConfigBox for SprImcChannel {
    const WIDTH: u32 = COUNTER_WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        for (offset, value) in self.config_writes(group)? {
            self.pmon.mmio.write_u32(offset, value)?;
        }

        Ok(())
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.pmon.write_unit_control(spr_pmon::UNIT_FREEZE)
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.pmon.write_unit_control(spr_pmon::UNIT_UNFREEZE)
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        match config::counter_index(slot, COUNTER_COUNT, true)? {
            Some(index) => self.pmon.read_counter(index),
            None => self.pmon.read_fixed_counter(),
        }
    }
}

#[derive(Debug)]
struct SprImcPmon {
    counters: [u64; COUNTER_COUNT],
    controls: [u64; COUNTER_COUNT],
    fixed_counter: u64,
    fixed_control: u64,
    mmio: metal::mmio::Mmio,
    unit_control: u64,
}

fn counter_offsets(unit: UncoreBoxDiscovery) -> [u64; COUNTER_COUNT] {
    std::array::from_fn(|index| u64::from(unit.counter_offset) + index as u64 * 8)
}

fn control_offsets(unit: UncoreBoxDiscovery) -> [u64; COUNTER_COUNT] {
    std::array::from_fn(|index| u64::from(unit.control_offset) + index as u64 * 4)
}

pub(crate) fn validate_registers(
    unit: UncoreBoxDiscovery,
    mut claim: impl FnMut(&'static str, u64, u64) -> Result<(), String>,
) -> Result<(), String> {
    // Both default and config samples mask the counters to this width.
    unit.check_layout(COUNTER_COUNT, COUNTER_WIDTH..=COUNTER_WIDTH)?;
    claim("unit control", UNIT_CONTROL_OFFSET, 4)?;
    for offset in control_offsets(unit) {
        claim("control", offset, 4)?;
    }
    for offset in counter_offsets(unit) {
        claim("counter", offset, 8)?;
    }
    claim("fixed control", SERVER_MC_CH_PMON_FIXED_CTL_OFFSET, 4)?;
    claim("fixed counter", SERVER_MC_CH_PMON_FIXED_CTR_OFFSET, 8)
}

impl SprImcPmon {
    fn discovered(unit: UncoreBoxDiscovery) -> Result<Self, String> {
        Ok(Self {
            counters: counter_offsets(unit),
            controls: control_offsets(unit),
            fixed_counter: SERVER_MC_CH_PMON_FIXED_CTR_OFFSET,
            fixed_control: SERVER_MC_CH_PMON_FIXED_CTL_OFFSET,
            mmio: metal::mmio::Mmio::open(unit.box_control)?,
            unit_control: UNIT_CONTROL_OFFSET,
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

    fn write_counter_control(&self, counter_index: usize, value: u32) -> Result<(), String> {
        self.mmio.write_u32(self.controls[counter_index], value)
    }

    fn write_fixed_control(&self, value: u32) -> Result<(), String> {
        self.mmio.write_u32(self.fixed_control, value)
    }

    fn write_unit_control(&self, value: u32) -> Result<(), String> {
        self.mmio.write_u32(self.unit_control, value)
    }
}

fn counter_control(event: SprImcEventSpec) -> u32 {
    if event.kind.is_none() {
        return 0;
    }

    spr_pmon::counter_control(event.event, event.umask)
}

fn discover_channels() -> Result<Vec<SprImcChannel>, String> {
    let sockets = discover_uncore_boxes(SPR_IMC_BOX_TYPE)?;
    discover_channels_from_discovery(sockets, SprImcPmon::discovered)
}

fn discover_channels_from_discovery(
    sockets: Vec<UncoreDiscoverySocketBoxes>,
    mut open: impl FnMut(UncoreBoxDiscovery) -> Result<SprImcPmon, String>,
) -> Result<Vec<SprImcChannel>, String> {
    let mut channels = Vec::new();
    let mut next_ids = BTreeMap::<u16, usize>::new();
    for socket in sockets {
        let scope = socket.scope;
        let package = u16::try_from(scope.package_id).map_err(|_| {
            format!(
                "SPR/EMR IMC package ID {} exceeds the config ID range",
                scope.package_id
            )
        })?;
        let start = channels.len();
        let next_id = next_ids.entry(package).or_default();
        for unit in socket.boxes.into_iter().filter(is_spr_imc_mmio_box) {
            let id = u16::try_from(*next_id).map_err(|_| {
                format!("too many SPR/EMR IMC channels on package {package} for config IDs")
            })?;
            *next_id += 1;
            let pmon = open(unit).map_err(|error| {
                format!(
                    "SPR/EMR IMC box {} at 0x{:x} in {scope:?}: {error}",
                    unit.box_id, unit.box_control
                )
            })?;
            channels.push(SprImcChannel {
                config_unit: (package, id),
                pmon,
                scope,
            });
        }
        if channels.len() == start {
            return Err(format!("no SPR/EMR IMC MMIO boxes for {scope:?}"));
        }
    }

    if channels.is_empty() {
        return Err("failed to discover any IMC channels from PMU discovery".to_string());
    }

    Ok(channels)
}

fn is_spr_imc_mmio_box(box_pmu: &UncoreBoxDiscovery) -> bool {
    box_pmu.access_type == SPR_IMC_DISCOVERY_ACCESS_TYPE_MMIO
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::imc::measurement::{ChannelReading, EventMeasurement, record_channel};
    use crate::pmu_config::types::BoxType;

    #[test]
    fn encodes_counter_controls_without_icx_flags() {
        assert_eq!(FIXED_COUNTER_RESET_AND_ENABLE, 0x48_0000);
        assert_eq!(
            counter_control(SprImcEventSpec {
                event: 0x05,
                umask: 0xcf,
                ..SprImcEventSpec::disabled()
            }),
            0
        );
        assert_eq!(
            SPR_EMR_IMC_EVENT_GROUPS.map(|group| group.events.map(counter_control)),
            [
                [0x0080, 0x0081, 0x0082, 0x0083],
                [0x0310, 0x0320, 0xcf05, 0xf005],
                [0xff02, 0x3303, 0, 0],
            ]
        );
    }

    #[test]
    fn uses_imc_event_encodings() {
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::ReadInsert,
            0x10,
            0x03,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::WriteInsert,
            0x20,
            0x03,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::ReadOccupancy,
            0x80,
            0x00,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::ReadOccupancy,
            0x81,
            0x00,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::WriteOccupancy,
            0x82,
            0x00,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::WriteOccupancy,
            0x83,
            0x00,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::ReadCas,
            0x05,
            0xcf,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::WriteCas,
            0x05,
            0xf0,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::Activate,
            0x02,
            0xff,
        );
        assert_event(
            &SPR_EMR_IMC_EVENT_GROUPS,
            SprImcEventKind::PageMissPrecharge,
            0x03,
            0x33,
        );
    }

    #[test]
    fn computes_multiplexed_metrics() {
        let scope = SprImcScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        };
        let metrics = SprImcMetrics::from_measurements(BTreeMap::from([(
            scope,
            BTreeMap::from([
                measurement(SprImcEventKind::ReadInsert, 200, 1_000, 100),
                measurement(SprImcEventKind::WriteInsert, 300, 1_000, 100),
                measurement(SprImcEventKind::ReadOccupancy, 400, 1_000, 100),
                measurement(SprImcEventKind::WriteOccupancy, 600, 1_000, 100),
                measurement(SprImcEventKind::ReadCas, 2_000, 1_000, 100),
                measurement(SprImcEventKind::WriteCas, 3_000, 1_000, 100),
                measurement(SprImcEventKind::Activate, 1_000, 1_000, 100),
                measurement(SprImcEventKind::PageMissPrecharge, 700, 1_000, 100),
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
    fn derives_fractional_bandwidth_and_overruns_from_measured_cas_time() {
        let collector = config_collector();
        let scope = collector.channels[0].scope;
        let ms = Duration::from_millis;
        for (target, cas, running, rate, bandwidth) in [
            (ms(1_000), 3, ms(400), 7.5, 480.0),
            (ms(1), 1, ms(2), 500.0, 32_000.0),
        ] {
            let mut measurements = BTreeMap::new();
            let slices = scope::schedule(&SPR_EMR_IMC_EVENT_GROUPS, collector.next_group, target);
            let rounds = slices.len() / SPR_EMR_IMC_EVENT_GROUPS.len();
            for (index, (group, _)) in slices.enumerate() {
                // All CAS events occur in the first round. Include every round's dwell.
                let count = if index < SPR_EMR_IMC_EVENT_GROUPS.len() {
                    cas
                } else {
                    0
                };
                record_channel(
                    &mut measurements,
                    0,
                    group.slots(),
                    ChannelReading {
                        counters: [0, 0, count, count],
                        ticks: 10,
                    },
                    running / rounds as u32,
                );
            }
            let metrics = SprImcScopeMetrics::from_measurements(scope, &measurements).unwrap();
            assert_eq!(metrics.read_cas_commands_per_second, rate);
            assert_eq!(metrics.write_cas_commands_per_second, rate);
            assert_eq!(metrics.read_bytes_per_second, bandwidth);
            assert_eq!(metrics.write_bytes_per_second, bandwidth);
        }
    }

    #[test]
    fn normalizes_staggered_channels_and_counts_each_pair_of_occupancy_slots_once() {
        let scope = config_collector().channels[0].scope;
        let mut measurements = BTreeMap::new();
        let [occupancy, commands, activate] = SPR_EMR_IMC_EVENT_GROUPS;
        for (channel, group, counters, ticks, ms) in [
            (0, commands, [1, 0, 3, 0], 4, 400),
            (1, commands, [3, 0, 1, 0], 1, 100),
            (0, occupancy, [1, 0, 0, 1], 2, 200),
            (1, occupancy, [1, 2, 1, 1], 4, 400),
            (0, activate, [1, 0, 0, 0], 2, 200),
            (1, activate, [1, 0, 0, 0], 4, 400),
        ] {
            record_channel(
                &mut measurements,
                channel,
                group.slots(),
                ChannelReading { counters, ticks },
                Duration::from_millis(ms),
            );
        }
        let metrics = SprImcScopeMetrics::from_measurements(scope, &measurements).unwrap();
        assert_eq!(metrics.read_cas_commands_per_second, 7.5 + 10.0);
        assert_eq!(metrics.read_bytes_per_second, 1_120.0);
        assert_eq!(metrics.frequency_hz, 10.0);
        assert_eq!(metrics.activate_commands_per_second, 7.5);
        assert_eq!(metrics.rpq_occupancy_entries, 0.5 + 0.75);
        assert_eq!(metrics.wpq_occupancy_entries, 1.0);
        assert_close(metrics.rpq_residency_seconds, 1.25 / (2.5 + 30.0));
        assert_eq!(metrics.wpq_residency_seconds, 0.0);
        assert_eq!(
            measurements[&SprImcEventKind::ReadOccupancy].frequency_hz(),
            10.0
        );
    }

    #[test]
    fn computes_residency_from_occupancy_dclk_and_insert_rate() {
        let occupancy = EventMeasurement::single(800, 400, Duration::from_millis(400));
        let insert = EventMeasurement::single(2_000_000, 200, Duration::from_millis(200));

        assert_close(occupancy.residency_seconds(&insert), 0.0000002);
    }

    #[test]
    fn discovery_uses_only_mmio_imc_boxes() {
        assert!(!is_spr_imc_mmio_box(&discovered_box_with_access_type(0)));
        assert!(is_spr_imc_mmio_box(&discovered_box_with_access_type(1)));
        assert!(!is_spr_imc_mmio_box(&discovered_box_with_access_type(2)));
    }

    fn socket(package_id: u32, die_id: u32, ids: &[u16]) -> UncoreDiscoverySocketBoxes {
        UncoreDiscoverySocketBoxes {
            scope: crate::metrics::uncore::skx::UncoreScope {
                package_id,
                die_id: Some(die_id),
                die_group_id: None,
            },
            boxes: ids
                .iter()
                .map(|&box_id| UncoreBoxDiscovery {
                    box_id,
                    box_control: 0xf000_0000 + u64::from(box_id) * 0x1000,
                    ..discovered_box_with_access_type(1)
                })
                .collect(),
        }
    }

    #[test]
    fn keeps_interleaved_imc_tables_in_config_order() {
        let mut first = socket(3, 0, &[7, 2]);
        first.boxes.insert(1, discovered_box_with_access_type(0));
        let mut opened = Vec::new();
        let channels = discover_channels_from_discovery(
            vec![
                first,
                socket(0, 0, &[4]),
                socket(3, 1, &[1]),
                socket(3, 0, &[0]),
            ],
            |unit| {
                opened.push(unit.box_id);
                Ok(test_pmon())
            },
        )
        .unwrap();
        assert_eq!(opened, [7, 2, 4, 1, 0]);
        assert_eq!(
            channels
                .iter()
                .map(|channel| (channel.config_unit, channel.scope.die_id))
                .collect::<Vec<_>>(),
            [
                ((3, 0), Some(0)),
                ((3, 1), Some(0)),
                ((0, 0), Some(0)),
                ((3, 2), Some(1)),
                ((3, 3), Some(0)),
            ]
        );
    }

    #[test]
    fn rejects_empty_or_unaddressable_imc_scopes_and_failed_mmio() {
        let first = socket(3, 0, &[7]);
        for boxes in [vec![], vec![discovered_box_with_access_type(0)]] {
            let second = UncoreDiscoverySocketBoxes {
                boxes,
                ..socket(3, 1, &[])
            };
            let error =
                discover_channels_from_discovery(vec![first.clone(), second], |_| Ok(test_pmon()))
                    .unwrap_err();
            assert!(
                error.contains("MMIO") && error.contains("die_id: Some(1)"),
                "{error}"
            );
        }
        let error =
            discover_channels_from_discovery(vec![socket(65536, 0, &[1])], |_| unreachable!())
                .unwrap_err();
        assert!(error.contains("65536"), "{error}");
        let error =
            discover_channels_from_discovery(vec![first], |_| Err("I/O failure".to_string()))
                .unwrap_err();
        assert!(
            error.contains("box 7")
                && error.contains("0xf0007000")
                && error.contains("I/O failure"),
            "{error}"
        );
    }

    fn assert_event(groups: &[SprImcEventGroup], kind: SprImcEventKind, event: u8, umask: u8) {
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
        kind: SprImcEventKind,
        value: u64,
        ticks: u64,
        milliseconds: u64,
    ) -> (SprImcEventKind, EventMeasurement) {
        (
            kind,
            EventMeasurement::single(value, ticks, Duration::from_millis(milliseconds)),
        )
    }

    fn discovered_box_with_access_type(access_type: u8) -> UncoreBoxDiscovery {
        UncoreBoxDiscovery::from_words([
            (u64::from(access_type) << 62) | (8 << 24) | (48 << 16) | (0x40 << 8) | 4,
            0x1000,
            u64::from(SPR_IMC_BOX_TYPE),
        ])
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    fn test_pmon() -> SprImcPmon {
        let unit = discovered_box_with_access_type(1);
        SprImcPmon {
            counters: counter_offsets(unit),
            controls: control_offsets(unit),
            fixed_counter: SERVER_MC_CH_PMON_FIXED_CTR_OFFSET,
            fixed_control: SERVER_MC_CH_PMON_FIXED_CTL_OFFSET,
            mmio: metal::mmio::Mmio::null(0),
            unit_control: 0,
        }
    }

    /// Three interleaved channels in each of two packages.
    fn config_collector() -> SprImcCollector {
        let sockets = (0..6)
            .map(|id| socket(u32::from(id % 2), 0, &[id]))
            .collect();
        SprImcCollector {
            channels: discover_channels_from_discovery(sockets, |_| Ok(test_pmon())).unwrap(),
            config: None,
            next_group: 0,
        }
    }

    #[test]
    fn programs_a_config_group_on_one_channel() {
        // UNC_M_CAS_COUNT.RD as the spec programs it, and the fixed counter.
        let group = config::fixtures::group(
            0,
            1,
            &[2],
            &[
                (CounterSlot::General(1), 0xcf05),
                (CounterSlot::Fixed, 0x40_0000),
            ],
        );

        let collector = config_collector();
        let channel = &collector.channels[5];
        assert_eq!(channel.config_unit, (1, 2));
        assert_eq!(
            channel.config_writes(&group).unwrap(),
            [
                (0x00, 0x101),
                (0x00, 0x201),
                (0x40, 0),
                (0x44, 0xcf05),
                (0x48, 0),
                (0x4c, 0),
                (0x54, 0x48_0000),
            ]
        );
        let unused = config::fixtures::group(0, 1, &[2], &[]);
        assert_eq!(
            channel.config_writes(&unused).unwrap().last(),
            Some(&(0x54, 0))
        );
    }

    #[test]
    fn runs_imc_configs_on_discovered_channels() {
        let units = BTreeMap::from([
            (0, BTreeSet::from([0, 1, 2])),
            (1, BTreeSet::from([0, 1, 2])),
        ]);
        for mut collector in [
            crate::metrics::imc::ImcCollector::Spr(config_collector()),
            crate::metrics::imc::ImcCollector::Emr(config_collector()),
        ] {
            config::fixtures::assert_runs_configs(
                &mut collector,
                BoxType::Imc,
                units.clone(),
                COUNTER_COUNT,
                true,
            );
        }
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
