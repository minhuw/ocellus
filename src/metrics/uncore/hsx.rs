use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::config::{self, ConfigBox};
use crate::arch::IntelServerCpuModel;
use crate::metal;
use crate::metal::arch::skx::pmon;
use crate::metal::pci::PciDevice;
use crate::metal::topology::{CpuTopology, TopologyLevelKind};
use crate::pmu_config::types::{
    BoxType, CountAccumulator, CounterSlot, ProgrammedBoxType, ProgrammedGroup, UncoreCounts,
};

pub const COUNTER_COUNT: usize = 4;
pub const COUNTER_WIDTH: u32 = 48;
pub const CTL_OFFSETS: [u64; COUNTER_COUNT] = [0xd8, 0xdc, 0xe0, 0xe4];
pub const CTR_OFFSETS: [u64; COUNTER_COUNT] = [0xa0, 0xa8, 0xb0, 0xb8];
pub const DCLK_CTL_OFFSET: u64 = 0xf0;
pub const DCLK_CTR_OFFSET: u64 = 0xd0;
pub const UNIT_CTL_OFFSET: u64 = 0xf4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct HsxUncoreScope {
    pub package_id: u32,
}

impl HsxUncoreScope {
    fn from_topology(topology: &CpuTopology) -> Result<Self, String> {
        Ok(Self {
            package_id: topology
                .level_id(TopologyLevelKind::Package)
                .ok_or_else(|| "CPU topology is missing package level".to_string())?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HsxUncoreSpec {
    pub imc_channels: &'static [metal::pci::PciDeviceSpec],
    pub name: &'static str,
    pub ubox: metal::ubox::UboxSpec,
}

impl HsxUncoreSpec {
    pub fn from_model(model: IntelServerCpuModel) -> Option<Self> {
        match model {
            IntelServerCpuModel::HaswellXeon => Some(Self {
                imc_channels: &metal::arch::hsx::pci::HASWELL_IMC_CHANNELS,
                name: "Haswell",
                ubox: metal::ubox::HASWELL_UBOX,
            }),
            IntelServerCpuModel::BroadwellXeon => Some(Self {
                imc_channels: &metal::arch::hsx::pci::BROADWELL_IMC_CHANNELS,
                name: "Broadwell",
                ubox: metal::ubox::BROADWELL_UBOX,
            }),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct HsxUncoreUnit {
    pub(crate) device: PciDevice,
}

impl HsxUncoreUnit {
    pub fn new(location: metal::pci::PciLocation) -> Result<Self, String> {
        Ok(Self {
            device: PciDevice::open(location)?,
        })
    }

    pub fn freeze(&self) -> Result<(), String> {
        self.device.write_u32(UNIT_CTL_OFFSET, pmon::UNIT_FREEZE)
    }

    pub fn read_dword(&self, offset: u64) -> Result<u32, String> {
        self.device.read_u32(offset)
    }

    pub fn read_counter(&self, counter_index: usize) -> Result<u64, String> {
        self.device
            .read_u64(CTR_OFFSETS[counter_index])
            .map(mask_counter)
    }

    pub fn read_fixed_counter(&self) -> Result<u64, String> {
        self.device.read_u64(DCLK_CTR_OFFSET).map(mask_counter)
    }

    pub fn unfreeze(&self) -> Result<(), String> {
        self.device.write_u32(UNIT_CTL_OFFSET, pmon::UNIT_UNFREEZE)
    }

    /// A unit whose config space is a temporary file holding `config_space`.
    #[cfg(test)]
    pub(crate) fn from_config_space(config_space: &[u8]) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ocellus-hsx-unit-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, config_space).unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();

        Self {
            device: PciDevice::from_file(
                file,
                metal::pci::PciLocation {
                    bus: 0,
                    device: 0,
                    function: 0,
                    group: 0,
                },
            ),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HsxSocketBusScope {
    pub bus: metal::pci::PciBus,
    pub scope: HsxUncoreScope,
}

pub fn bus_scopes(spec: HsxUncoreSpec) -> Result<Vec<HsxSocketBusScope>, String> {
    let scopes = package_scopes()?;
    let package_ids = scopes
        .iter()
        .map(|scope| scope.package_id)
        .collect::<Vec<_>>();
    let node_map = metal::ubox::UboxNodeMap::discover(spec.ubox, &package_ids)?;

    metal::arch::hsx::pci::imc_socket_buses(spec.imc_channels, &node_map)?
        .into_iter()
        .map(|socket_bus| {
            Ok(HsxSocketBusScope {
                bus: socket_bus.bus,
                scope: metal::ubox::package_scope(&scopes, socket_bus.package_id, |scope| {
                    scope.package_id
                })?,
            })
        })
        .collect()
}

pub fn package_scopes() -> Result<Vec<HsxUncoreScope>, String> {
    let mut scopes = BTreeMap::new();

    for topology in metal::topology::cpu_topologies()? {
        scopes
            .entry(HsxUncoreScope::from_topology(&topology)?)
            .or_insert(topology.cpu);
    }

    if scopes.is_empty() {
        return Err("failed to discover any Haswell/Broadwell uncore scopes".to_string());
    }

    Ok(scopes.into_keys().collect())
}

pub fn mask_counter(counter: u64) -> u64 {
    super::mask_counter(counter, COUNTER_WIDTH)
}

/// The units of `table` that `find` locates, each with its index in `table`
/// as its id, so an absent unit shifts no other unit's id.
pub fn present_units<T: Copy>(
    table: &[T],
    mut find: impl FnMut(T) -> Option<metal::pci::PciLocation>,
) -> Vec<(u16, metal::pci::PciLocation)> {
    table
        .iter()
        .enumerate()
        .filter_map(|(id, &unit)| Some((id as u16, find(unit)?)))
        .collect()
}

const HSX_FAMILY: &str = "Haswell-EP/Broadwell-EP";

/// A box type of `HsxUncoreUnit`s that PMU configs program.
#[derive(Clone, Copy, Debug)]
pub struct HsxConfigBox {
    pub box_type: BoxType,
    /// The box type in errors.
    pub name: &'static str,
    /// One unit of the box type in errors.
    pub unit: &'static str,
    /// Whether the units have the DCLK fixed counter.
    pub fixed: bool,
}

impl HsxConfigBox {
    /// Errs for a program the units in `units` cannot count.
    pub fn check_config(
        self,
        program: &ProgrammedBoxType,
        units: &BTreeMap<u16, BTreeSet<u16>>,
    ) -> Result<(), String> {
        self.check_pci_config(HSX_FAMILY, HSX_FAMILY, program, units)
    }

    /// The model names the collector, while slot errors name the family
    /// sharing the register layout (e.g. Sandy/Ivy Bridge-EP).
    pub(crate) fn check_pci_config(
        self,
        model: &str,
        family: &str,
        program: &ProgrammedBoxType,
        units: &BTreeMap<u16, BTreeSet<u16>>,
    ) -> Result<(), String> {
        let (name, unit_name) = (self.name, self.unit);
        if program.box_type != self.box_type {
            return Err(format!(
                "{model} {name} cannot count a {} config",
                program.box_type.label()
            ));
        }

        for group in &program.groups {
            if group.filters.is_some() {
                return Err(format!(
                    "{name} config group {} has filters, which {name} {unit_name}s do not have",
                    group.index
                ));
            }
            for (package, group_units) in &group.units {
                let host_units = units.get(package).ok_or_else(|| {
                    format!(
                        "{name} config group {} runs on package {package}, which has no {name} {unit_name}s on this host",
                        group.index
                    )
                })?;
                if let Some(unit) = group_units.difference(host_units).next() {
                    return Err(format!(
                        "{name} config group {} runs on {unit_name} {unit} of package {package}, which this host does not have",
                        group.index
                    ));
                }
            }
            config::check_pci_slots(name, group, |slot| self.counter_offset(family, slot))?;
        }

        Ok(())
    }

    /// The (offset, value) writes that program one unit for `group`: freeze
    /// and reset the unit, then reset and enable each counter of the group,
    /// and write 0 to the controls of the others, DCLK included.
    pub fn unit_writes(self, group: &ProgrammedGroup) -> Result<Vec<(u64, u32)>, String> {
        config::check_pci_slots(self.name, group, |slot| {
            self.counter_offset(HSX_FAMILY, slot)
        })?;
        self.pci_writes(group, pmon::UNIT_FREEZE_AND_RESET)
    }

    pub(crate) fn pci_writes(
        self,
        group: &ProgrammedGroup,
        freeze_and_reset: u32,
    ) -> Result<Vec<(u64, u32)>, String> {
        let mut writes = vec![(UNIT_CTL_OFFSET, freeze_and_reset)];
        config::dword_writes(
            self.name,
            Some(group),
            &mut writes,
            &CTL_OFFSETS,
            pmon::COUNTER_RESET,
            self.fixed
                .then_some((DCLK_CTL_OFFSET, pmon::FIXED_COUNTER_RESET)),
        )?;
        Ok(writes)
    }

    /// Samples the config of `accumulator` for `interval` on `units`, each
    /// with its package and unit id, and returns its counts so far; `cycle`
    /// sets the group temporal groups start from. Units in none of the
    /// config's groups stay untouched.
    pub async fn sample_config(
        self,
        units: &[((u16, u16), &HsxUncoreUnit)],
        accumulator: &mut CountAccumulator,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        if interval.is_zero() {
            return Err(format!(
                "HSX {} measure interval must be non-zero",
                self.name
            ));
        }

        config::sample_config(accumulator, interval, cycle, |package, unit| {
            units
                .iter()
                .find(|(id, _)| *id == (package, unit))
                .map(|&(_, device)| HsxConfigUnit { spec: self, device })
                .ok_or_else(|| {
                    format!(
                        "this host has no {} unit {unit} in package {package}",
                        self.box_type.label()
                    )
                })
        })
        .await
    }

    pub(crate) fn counter_offset(self, family: &str, slot: CounterSlot) -> Result<u64, String> {
        let offset = match slot {
            CounterSlot::General(index) => CTR_OFFSETS.get(usize::from(index)).copied(),
            CounterSlot::Fixed => self.fixed.then_some(DCLK_CTR_OFFSET),
        };

        offset.ok_or_else(|| {
            format!(
                "{family} {} {}s have no counter slot {}",
                self.name,
                self.unit,
                slot.label()
            )
        })
    }
}

struct HsxConfigUnit<'a> {
    spec: HsxConfigBox,
    device: &'a HsxUncoreUnit,
}

impl ConfigBox for HsxConfigUnit<'_> {
    const WIDTH: u32 = COUNTER_WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        super::write_pci(&self.device.device, self.spec.unit_writes(group)?)
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.device.freeze()
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.device.unfreeze()
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let offset = self.spec.counter_offset(HSX_FAMILY, slot)?;
        read_counter_dwords(offset, |offset| self.device.read_dword(offset))
    }
}

/// The unit ids of each package, from the package and unit id of each unit.
pub fn unit_map(ids: impl IntoIterator<Item = (u16, u16)>) -> BTreeMap<u16, BTreeSet<u16>> {
    let mut units = BTreeMap::<u16, BTreeSet<u16>>::new();
    for (package, unit) in ids {
        units.entry(package).or_default().insert(unit);
    }

    units
}

/// Reads the counter at `offset` from its two dwords: high, low, high, and
/// again until the high dword holds.
pub fn read_counter_dwords(
    offset: u64,
    mut read_dword: impl FnMut(u64) -> Result<u32, String>,
) -> Result<u64, String> {
    let mut high = read_dword(offset + 4)?;

    loop {
        let low = read_dword(offset)?;
        let next_high = read_dword(offset + 4)?;
        if next_high == high {
            return Ok((u64::from(high) << 32) | u64::from(low));
        }
        high = next_high;
    }
}

#[cfg(test)]
mod tests {
    use super::config_fixtures::*;
    use super::*;
    use crate::metrics::uncore::config::{
        ConfigSlice, UnitReading, config_schedule, config_targets, fold_timed_readings,
    };
    use crate::pmu_config::types::{Aggregate, CountUnit, Grouping};

    #[test]
    fn selects_model_specific_imc_device_ids() {
        let haswell = HsxUncoreSpec::from_model(IntelServerCpuModel::HaswellXeon).unwrap();
        let broadwell = HsxUncoreSpec::from_model(IntelServerCpuModel::BroadwellXeon).unwrap();

        assert_eq!(
            haswell.imc_channels,
            &metal::arch::hsx::pci::HASWELL_IMC_CHANNELS
        );
        assert_eq!(
            broadwell.imc_channels,
            &metal::arch::hsx::pci::BROADWELL_IMC_CHANNELS
        );
        assert_ne!(haswell.imc_channels[0], broadwell.imc_channels[0]);
    }

    #[test]
    fn schedules_config_slices() {
        let units = |units: &[u16]| BTreeMap::from([(1, units.iter().copied().collect())]);
        let general = || vec![config_counter(CounterSlot::General(0), 0x40_0304)];
        let targets = |program: &ProgrammedBoxType, slice: &ConfigSlice| {
            config_targets(program, slice)
                .into_iter()
                .map(|target| (target.package, target.unit, target.group.index))
                .collect::<Vec<_>>()
        };

        let fixed = config_program(
            BoxType::Imc,
            Grouping::Fixed,
            vec![config_group(0, general(), units(&[0, 7]))],
        );
        let slices = config_schedule(&fixed, Duration::from_secs(1), 0);
        assert_eq!(
            slices,
            vec![ConfigSlice {
                duration: Duration::from_secs(1),
                groups: vec![0],
            }]
        );
        assert_eq!(targets(&fixed, &slices[0]), vec![(1, 0, 0), (1, 7, 0)]);

        let spatial = config_program(
            BoxType::Imc,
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
            targets(&spatial, &slices[0]),
            vec![(1, 0, 0), (1, 1, 0), (1, 2, 1)]
        );

        let temporal = config_program(
            BoxType::Imc,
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
        assert_eq!(targets(&temporal, &slices[1]), vec![(1, 5, 1)]);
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

    #[test]
    fn temporal_schedules_balance_the_groups_over_windows() {
        config::fixtures::assert_config_schedule(BoxType::Imc);
        config::fixtures::assert_config_schedule(BoxType::Ha);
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

    #[test]
    fn folds_config_readings_per_box_or_sum() {
        for aggregate in [Aggregate::Box, Aggregate::Sum] {
            let mut program = config_program(
                BoxType::Imc,
                Grouping::Fixed,
                vec![config_group(
                    0,
                    vec![
                        config_counter(CounterSlot::General(0), 0x40_0304),
                        config_counter(CounterSlot::Fixed, 0x40_0000),
                    ],
                    BTreeMap::from([(0, BTreeSet::from([1, 6])), (1, BTreeSet::from([1]))]),
                )],
            );
            program.aggregate = aggregate;
            let mut accumulator = CountAccumulator::new(config(program));
            let readings = [
                config_reading(0, 1, 0, [10, 1_000]),
                config_reading(0, 6, 0, [(0xffff << 48) | 20, (0x1 << 48) | 1_000]),
                config_reading(1, 1, 0, [30, 2_000]),
            ];

            let times = [250, 750, 500].map(Duration::from_millis);
            for _ in 0..2 {
                fold_timed_readings(&mut accumulator, &readings, &times, mask_counter).unwrap();
            }
            let counts = accumulator.counts();

            match aggregate {
                Aggregate::Box => assert_eq!(
                    count_values(&counts),
                    vec![
                        (0, CountUnit::Box(1), CounterSlot::General(0), 20),
                        (0, CountUnit::Box(1), CounterSlot::Fixed, 2_000),
                        (0, CountUnit::Box(6), CounterSlot::General(0), 40),
                        (0, CountUnit::Box(6), CounterSlot::Fixed, 2_000),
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
        let general = || vec![config_counter(CounterSlot::General(0), 0x40_0304)];
        let units = || BTreeMap::from([(0, BTreeSet::from([0]))]);
        let mut accumulator = CountAccumulator::new(config(config_program(
            BoxType::Ha,
            Grouping::Temporal,
            vec![
                config_group(0, general(), units()),
                config_group(1, general(), units()),
            ],
        )));

        for _ in 0..2 {
            for (group, value, milliseconds) in [(0, 1, 250), (1, 2, 125)] {
                let reading = UnitReading {
                    package: 0,
                    unit: 0,
                    group,
                    counters: vec![(CounterSlot::General(0), value)],
                };
                fold_timed_readings(
                    &mut accumulator,
                    &[reading],
                    &[Duration::from_millis(milliseconds)],
                    mask_counter,
                )
                .unwrap();
            }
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
    fn keeps_the_table_index_of_present_units() {
        let present = present_units(&[10, 11, 12, 13], |unit| {
            (unit != 11).then_some(metal::pci::PciLocation {
                bus: 0x7f,
                device: unit,
                function: 0,
                group: 0,
            })
        });

        assert_eq!(
            present
                .iter()
                .map(|(id, location)| (*id, location.device))
                .collect::<Vec<_>>(),
            vec![(0, 10), (2, 12), (3, 13)]
        );
        assert_eq!(
            unit_map([(1, 3), (0, 2), (1, 0)]),
            BTreeMap::from([(0, BTreeSet::from([2])), (1, BTreeSet::from([0, 3]))])
        );
    }

    fn config_reading(
        package: u16,
        unit: u16,
        group: u8,
        [general, fixed]: [u64; 2],
    ) -> UnitReading {
        UnitReading {
            package,
            unit,
            group,
            counters: vec![
                (CounterSlot::General(0), general),
                (CounterSlot::Fixed, fixed),
            ],
        }
    }
}

/// Configs and counts for the tests of the HSX collectors.
#[cfg(test)]
pub(crate) mod config_fixtures {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::SystemTime;

    use crate::pmu_config::types::{
        Aggregate, BoxType, CountUnit, CounterSlot, EventLabels, Grouping, PmuConfig,
        ProgrammedBoxType, ProgrammedCounter, ProgrammedGroup, TemporalStart, UncoreCounts,
    };

    pub(crate) fn config_counter(slot: CounterSlot, control: u64) -> ProgrammedCounter {
        ProgrammedCounter {
            slot,
            control,
            labels: EventLabels::new(),
        }
    }

    pub(crate) fn config_group(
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

    /// A program of per-box counts.
    pub(crate) fn config_program(
        box_type: BoxType,
        grouping: Grouping,
        groups: Vec<ProgrammedGroup>,
    ) -> ProgrammedBoxType {
        ProgrammedBoxType {
            box_type,
            grouping,
            temporal_start: TemporalStart::Precession,
            aggregate: Aggregate::Box,
            groups,
        }
    }

    pub(crate) fn config(program: ProgrammedBoxType) -> PmuConfig {
        PmuConfig {
            config_id: 1,
            started_at: SystemTime::UNIX_EPOCH,
            program,
        }
    }

    pub(crate) fn count_values(counts: &UncoreCounts) -> Vec<(u16, CountUnit, CounterSlot, u64)> {
        counts
            .counts
            .iter()
            .map(|count| (count.package, count.unit, count.slot, count.value))
            .collect()
    }
}
