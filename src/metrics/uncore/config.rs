//! Shared scheduling, sampling and folding for uncore PMU configs.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::hsx::HsxUncoreScope;
use super::skx::{SKX_UNCORE_COUNTER_WIDTH, UncoreScope, mask_counter};
use super::timing::measure_units;
use crate::metrics::common::measurement_positions;
use crate::pmu_config::types::{
    BoxType, CountAccumulator, CounterSlot, Grouping, PmuConfig, ProgrammedBoxType,
    ProgrammedGroup, UncoreCounts, temporal_first_group,
};

impl From<HsxUncoreScope> for UncoreScope {
    fn from(scope: HsxUncoreScope) -> Self {
        Self {
            package_id: scope.package_id,
            die_id: None,
            die_group_id: None,
        }
    }
}

/// Configs address units by package and unit ID, even when discovery and default
/// sampling distinguish dies. Keep the physical target behind each checked
/// key so registration and sampling always use the same projection.
#[derive(Debug)]
pub(crate) struct ConfigTopology<U> {
    name: &'static str,
    targets: BTreeMap<(u16, u16), (UncoreScope, U)>,
}

impl<U: Copy> ConfigTopology<U> {
    pub(crate) fn new(
        name: &'static str,
        units: impl IntoIterator<Item = (UncoreScope, usize, U)>,
    ) -> Result<Self, String> {
        let mut targets = BTreeMap::new();
        for (scope, id, unit) in units {
            let package = u16::try_from(scope.package_id).map_err(|_| {
                format!(
                    "{name} package ID {} exceeds the config ID range in {scope:?}",
                    scope.package_id
                )
            })?;
            let id = u16::try_from(id)
                .map_err(|_| format!("{name} ID {id} exceeds the config ID range in {scope:?}"))?;
            if let Some((other, _)) = targets.insert((package, id), (scope, unit)) {
                return Err(format!(
                    "duplicate {name} {id} on package {package} in {other:?} and {scope:?}"
                ));
            }
        }
        Ok(Self { name, targets })
    }

    pub(crate) fn from_units<'a>(
        name: &'static str,
        scopes: impl IntoIterator<Item = (UncoreScope, &'a [U])>,
        id: impl Fn(U) -> usize,
    ) -> Result<Self, String>
    where
        U: 'a,
    {
        let id = &id;
        Self::new(
            name,
            scopes
                .into_iter()
                .flat_map(|(scope, units)| units.iter().map(move |&unit| (scope, id(unit), unit))),
        )
    }

    pub(crate) fn units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        let mut units = BTreeMap::<_, BTreeSet<_>>::new();
        for &(package, unit) in self.targets.keys() {
            units.entry(package).or_default().insert(unit);
        }
        units
    }

    pub(crate) fn get(&self, package: u16, unit: u16) -> Result<U, String> {
        self.targets
            .get(&(package, unit))
            .map(|&(_, target)| target)
            .ok_or_else(|| format!("{} {unit} does not exist in package {package}", self.name))
    }
}

impl<U: ConfigBox + Copy> ConfigTopology<U> {
    /// For boxes without filters or fixed counters, validate the complete
    /// assignment before replacing an active config or its counts.
    pub(crate) fn prepare_config(
        &self,
        config: Option<PmuConfig>,
        box_type: BoxType,
        counter_count: usize,
        unit_name: &str,
    ) -> Result<Option<CountAccumulator>, String> {
        let Some(config) = config else {
            return Ok(None);
        };
        check_config(&config, box_type, &self.units(), counter_count, false)?;
        check_group_targets(&config.program, unit_name)?;
        Ok(Some(CountAccumulator::new(config)))
    }

    pub(crate) async fn sample(
        &self,
        accumulator: &mut CountAccumulator,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        sample_config(accumulator, interval, cycle, |package, unit| {
            self.get(package, unit)
        })
        .await
    }
}

/// A box that counts one group of a config at a time.
pub(crate) trait ConfigBox {
    /// Width of the raw counters returned by `read_slot`.
    const WIDTH: u32 = SKX_UNCORE_COUNTER_WIDTH;

    /// Freezes the box, resets its counters and controls, and programs
    /// `group`; counters the group leaves unused get control 0.
    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String>;
    fn freeze_box(&self) -> Result<(), String>;
    fn unfreeze_box(&self) -> Result<(), String>;
    /// The raw value of the counter in `slot`.
    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String>;
}

impl<B: ConfigBox> ConfigBox for &B {
    const WIDTH: u32 = B::WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        (*self).program_group(group)
    }

    fn freeze_box(&self) -> Result<(), String> {
        (*self).freeze_box()
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        (*self).unfreeze_box()
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        (*self).read_slot(slot)
    }
}

pub(crate) enum MissingTarget {
    Package(u16),
    Unit { package: u16, unit: u16 },
}

/// Check physical IDs in config order, keeping collector-specific diagnostics
/// separate from the topology lookup.
pub(crate) fn check_group_units(
    group: &ProgrammedGroup,
    host_units: &BTreeMap<u16, BTreeSet<u16>>,
) -> Result<(), MissingTarget> {
    for (&package, units) in &group.units {
        let host = host_units
            .get(&package)
            .ok_or(MissingTarget::Package(package))?;
        if let Some(&unit) = units.difference(host).next() {
            return Err(MissingTarget::Unit { package, unit });
        }
    }
    Ok(())
}

/// Checks that `config` programs `box_type` on units of `host_units`, with no
/// filters, general counters below `counter_count`, and the fixed counter
/// only where the boxes have one (`fixed`).
pub(crate) fn check_config(
    config: &PmuConfig,
    box_type: BoxType,
    host_units: &BTreeMap<u16, BTreeSet<u16>>,
    counter_count: usize,
    fixed: bool,
) -> Result<(), String> {
    let label = box_type.label();
    if config.program.box_type != box_type {
        return Err(format!(
            "the {label} collector cannot run a config for {}",
            config.program.box_type.label()
        ));
    }

    for group in &config.program.groups {
        let path = format!("{label} config {} group {}", config.config_id, group.index);
        if group.filters.is_some() {
            return Err(format!("{path}: {label} groups take no filters"));
        }
        for counter in &group.counters {
            counter_index(counter.slot, counter_count, fixed)
                .map_err(|error| format!("{path}: {error}"))?;
        }
        check_group_units(group, host_units).map_err(|missing| match missing {
            MissingTarget::Package(package) => {
                format!("{path}: package {package} has no {label} boxes")
            }
            MissingTarget::Unit { package, unit } => {
                format!("{path}: unit {unit} does not exist in package {package}")
            }
        })?;
    }

    Ok(())
}

/// A direct collector config must identify one group per running unit and
/// one control per counter. Only temporal slices can reuse a unit.
pub(crate) fn check_group_targets(
    program: &ProgrammedBoxType,
    unit_name: &str,
) -> Result<(), String> {
    let name = program.box_type.label().to_ascii_uppercase();
    if program.groups.is_empty() {
        return Err(format!("{name} config has no groups"));
    }
    let mut groups = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for group in &program.groups {
        let index = group.index;
        if !groups.insert(index) {
            return Err(format!("{name} config repeats group {index}"));
        }
        if group.counters.is_empty() {
            return Err(format!("{name} group {index} has no counters"));
        }
        if group.units.is_empty() {
            return Err(format!("{name} group {index} has no packages"));
        }
        let mut slots = BTreeSet::new();
        let duplicate = group
            .counters
            .iter()
            .find(|counter| !slots.insert(counter.slot));
        for (&package, units) in &group.units {
            let Some(first) = units.first() else {
                return Err(format!(
                    "{name} package {package} group {index} has no {unit_name}s"
                ));
            };
            if let Some(counter) = duplicate {
                return Err(format!(
                    "{name} package {package} group {index} unit {first} repeats slot {}",
                    counter.slot.label()
                ));
            }
            if program.grouping != Grouping::Temporal
                && let Some(unit) = units.iter().find(|&&unit| !targets.insert((package, unit)))
            {
                return Err(format!(
                    "{name} package {package} {unit_name} {unit} assigned twice in one slice"
                ));
            }
        }
    }
    Ok(())
}

/// The index of general counter `slot` among `counter_count`, or `None` for
/// the fixed counter where the boxes have one (`fixed`).
pub(crate) fn counter_index(
    slot: CounterSlot,
    counter_count: usize,
    fixed: bool,
) -> Result<Option<usize>, String> {
    match slot {
        CounterSlot::General(index) if usize::from(index) < counter_count => {
            Ok(Some(usize::from(index)))
        }
        CounterSlot::Fixed if fixed => Ok(None),
        _ => Err(format!(
            "slot {} is not one of the {counter_count} general counters{}",
            slot.label(),
            if fixed { " or the fixed counter" } else { "" }
        )),
    }
}

/// The control of each of `counter_count` general counters for `group`, 0
/// for the counters it leaves unused, with `reset` added to the others.
pub(crate) fn general_controls(
    group: &ProgrammedGroup,
    counter_count: usize,
    reset: u64,
) -> Vec<u64> {
    (0..counter_count)
        .map(|index| general_control(group, index, reset))
        .collect()
}

pub(crate) fn general_control(group: &ProgrammedGroup, index: usize, reset: u64) -> u64 {
    slot_control(group, CounterSlot::General(index as u8), reset)
}

fn slot_control(group: &ProgrammedGroup, slot: CounterSlot, reset: u64) -> u64 {
    group
        .counters
        .iter()
        .find(|counter| counter.slot == slot)
        .map_or(0, |counter| counter.control | reset)
}

/// Validate in input order, before emitting controls in register order.
pub(crate) fn check_pci_slots<T>(
    name: &str,
    group: &ProgrammedGroup,
    slot_offset: impl Fn(CounterSlot) -> Result<T, String>,
) -> Result<(), String> {
    for counter in &group.counters {
        slot_offset(counter.slot)
            .map_err(|error| format!("{name} config group {}: {error}", group.index))?;
        dword_control(counter.control, || {
            format!(
                "{name} config group {} slot {}",
                group.index,
                counter.slot.label()
            )
        })?;
    }
    Ok(())
}

pub(crate) fn dword_control(control: u64, context: impl FnOnce() -> String) -> Result<u32, String> {
    u32::try_from(control)
        .map_err(|_| format!("{} control {control:#x} does not fit in 32 bits", context()))
}

/// Append one general counter bank, then its optional fixed control. A bank
/// without a group (the other HSX IRP set) must also be cleared.
pub(crate) fn dword_writes(
    name: &str,
    group: Option<&ProgrammedGroup>,
    writes: &mut Vec<(u64, u32)>,
    offsets: &[u64],
    reset: u32,
    fixed: Option<(u64, u32)>,
) -> Result<(), String> {
    let controls = group.map_or_else(
        || vec![0; offsets.len()],
        |group| general_controls(group, offsets.len(), u64::from(reset)),
    );
    let fixed = fixed.map(|(offset, reset)| {
        let control = group.map_or(0, |group| {
            slot_control(group, CounterSlot::Fixed, u64::from(reset))
        });
        (offset, control)
    });
    for (offset, control) in offsets.iter().copied().zip(controls).chain(fixed) {
        let value = dword_control(control, || format!("{name} counter"))?;
        writes.push((offset, value));
    }
    Ok(())
}

/// One slice of a config sample, with group positions in the config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSlice {
    pub duration: Duration,
    pub groups: Vec<usize>,
}

/// Fixed and spatial groups count together. Temporal groups take turns in
/// equal slices, starting every round at the same position for this cycle.
pub fn config_schedule(
    program: &ProgrammedBoxType,
    interval: Duration,
    cycle: u64,
) -> Vec<ConfigSlice> {
    let group_count = program.groups.len();
    match program.grouping {
        Grouping::Fixed | Grouping::Spatial => vec![ConfigSlice {
            duration: interval,
            groups: (0..group_count).collect(),
        }],
        Grouping::Temporal => {
            let start = temporal_first_group(program.temporal_start, cycle, group_count);
            measurement_positions(group_count, start, interval)
                .map(|(position, duration)| ConfigSlice {
                    duration,
                    groups: vec![position],
                })
                .collect()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConfigTarget<'a> {
    pub(crate) package: u16,
    pub(crate) unit: u16,
    pub(crate) group: &'a ProgrammedGroup,
}

/// Targets in group, package and unit order.
pub(crate) fn config_targets<'a>(
    program: &'a ProgrammedBoxType,
    slice: &ConfigSlice,
) -> Vec<ConfigTarget<'a>> {
    let mut targets = Vec::new();
    for &position in &slice.groups {
        let group = &program.groups[position];
        for (&package, units) in &group.units {
            for &unit in units {
                targets.push(ConfigTarget {
                    package,
                    unit,
                    group,
                });
            }
        }
    }
    targets
}

/// Raw slots of one participating unit, before the backend's width mask.
#[derive(Debug)]
pub struct UnitReading {
    pub package: u16,
    pub unit: u16,
    pub group: u8,
    pub counters: Vec<(CounterSlot, u64)>,
}

/// Fold one reading per target, in the same order as `measure_units`.
pub(crate) fn fold_timed_readings(
    accumulator: &mut CountAccumulator,
    readings: &[UnitReading],
    running: &[Duration],
    mask: impl Fn(u64) -> u64,
) -> Result<(), String> {
    if readings.len() != running.len() {
        return Err(format!(
            "{} unit readings but {} durations",
            readings.len(),
            running.len()
        ));
    }
    // Validate the slots before committing times. The timing batch checks
    // that each (package, group, unit) exists and appears exactly once.
    for reading in readings {
        let group = accumulator
            .config()
            .program
            .groups
            .iter()
            .find(|group| group.index == reading.group)
            .ok_or_else(|| format!("unknown PMU config group {}", reading.group))?;
        let has_slot = |slot| reading.counters.iter().any(|&(read, _)| read == slot);
        if reading.counters.len() != group.counters.len()
            || group.counters.iter().any(|counter| !has_slot(counter.slot))
        {
            return Err(format!(
                "unexpected slots for package {} group {} unit {}",
                reading.package, reading.group, reading.unit
            ));
        }
    }
    accumulator.add_unit_running(
        readings
            .iter()
            .zip(running)
            .map(|(reading, &duration)| (reading.package, reading.group, reading.unit, duration)),
    )?;
    for reading in readings {
        for &(slot, value) in &reading.counters {
            accumulator.add_count(
                reading.package,
                reading.unit,
                reading.group,
                slot,
                mask(value),
            )?;
        }
    }
    Ok(())
}

/// Samples the config of `accumulator` for `interval` and returns its counts
/// so far; `cycle` sets the group temporal groups start from. `find` gives
/// the box of a package and unit id. Boxes in none of the slice's groups stay
/// untouched.
pub(crate) async fn sample_config<B: ConfigBox>(
    accumulator: &mut CountAccumulator,
    interval: Duration,
    cycle: u64,
    find: impl Fn(u16, u16) -> Result<B, String>,
) -> Result<UncoreCounts, String> {
    // A request (including a rejected one) can cancel a later dwell. Only
    // commit when every slice has been stopped, read and folded successfully.
    let mut sample = accumulator.clone();
    let program = &accumulator.config().program;
    for slice in config_schedule(program, interval, cycle) {
        let targets = config_targets(program, &slice)
            .into_iter()
            .map(|target| Ok((find(target.package, target.unit)?, target)))
            .collect::<Result<Vec<_>, String>>()?;
        let context = |target: &ConfigTarget<'_>, error| {
            format!(
                "{} package {} unit {} group {}: {error}",
                program.box_type.label(),
                target.package,
                target.unit,
                target.group.index
            )
        };
        for (unit, target) in &targets {
            unit.program_group(target.group)
                .map_err(|error| context(target, error))?;
        }
        let running = measure_units(
            &targets,
            slice.duration,
            |(unit, target)| unit.unfreeze_box().map_err(|error| context(target, error)),
            |(unit, target)| unit.freeze_box().map_err(|error| context(target, error)),
        )
        .await?;

        let mut readings = Vec::with_capacity(targets.len());
        for (unit, target) in &targets {
            let mut counters = Vec::with_capacity(target.group.counters.len());
            for counter in &target.group.counters {
                let raw = unit
                    .read_slot(counter.slot)
                    .map_err(|error| context(target, error))?;
                counters.push((counter.slot, raw));
            }
            readings.push(UnitReading {
                package: target.package,
                unit: target.unit,
                group: target.group.index,
                counters,
            });
        }
        fold_timed_readings(&mut sample, &readings, &running, |raw| {
            mask_counter(raw, B::WIDTH)
        })?;
    }

    *accumulator = sample;
    Ok(accumulator.counts())
}

/// Fixtures for the config tests of the collectors that use this module.
#[cfg(test)]
pub(crate) mod fixtures {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::metrics::ConfigurableCollector;
    use crate::metrics::testing::{
        ScheduledSlice, assert_temporal_schedule, assert_unbiased_over_windows,
    };
    use crate::pmu_config::types::{
        Aggregate, EventLabels, Grouping, ProgrammedBoxType, ProgrammedCounter, TemporalStart,
    };

    /// Both CPU leaders expose the same static stack IDs. Only separate
    /// packages can identify the two sets in a config.
    pub(crate) fn assert_stack_topology<U: Copy + std::fmt::Debug>(
        build: impl Fn(UncoreScope, UncoreScope) -> Result<ConfigTopology<U>, String>,
        cpu: impl Fn(U) -> u32,
    ) {
        let first = UncoreScope {
            package_id: 0,
            die_id: Some(2),
            die_group_id: Some(1),
        };
        let second = UncoreScope {
            die_id: Some(7),
            ..first
        };
        let wide = UncoreScope {
            package_id: 65536,
            ..first
        };
        for (a, b) in [(first, second), (second, first), (first, first)] {
            let error = build(a, b).unwrap_err();
            assert!(
                error.contains("duplicate")
                    && error.contains("stack 0 on package 0")
                    && error.contains(&format!("{a:?}"))
                    && error.contains(&format!("{b:?}")),
                "{error}"
            );
        }
        for (a, b) in [(wide, first), (first, wide)] {
            let error = build(a, b).unwrap_err();
            assert!(error.contains("package ID 65536"), "{error}");
        }
        let sparse = UncoreScope {
            package_id: 65535,
            ..second
        };
        let topology = build(sparse, first).unwrap();
        let units = topology.units();
        assert_eq!(units.keys().copied().collect::<Vec<_>>(), [0, 65535]);
        assert_eq!(units[&0], units[&65535]);
        for &id in &units[&0] {
            assert_eq!(cpu(topology.get(65535, id).unwrap()), 4);
            assert_eq!(cpu(topology.get(0, id).unwrap()), 9);
        }
        assert!(topology.get(1, 0).is_err());
    }

    /// A group of `index` on `units` of package `package`, with a counter of
    /// each control in `counters`.
    pub(crate) fn group(
        index: u8,
        package: u16,
        units: &[u16],
        counters: &[(CounterSlot, u64)],
    ) -> ProgrammedGroup {
        ProgrammedGroup {
            index,
            counters: counters
                .iter()
                .map(|&(slot, control)| ProgrammedCounter {
                    slot,
                    control,
                    labels: EventLabels::new(),
                })
                .collect(),
            filters: None,
            units: BTreeMap::from([(package, units.iter().copied().collect())]),
        }
    }

    /// A fixed config of `group` for `box_type`.
    pub(crate) fn config(box_type: BoxType, group: ProgrammedGroup) -> PmuConfig {
        PmuConfig {
            config_id: 1,
            started_at: UNIX_EPOCH,
            program: ProgrammedBoxType {
                box_type,
                grouping: Grouping::Fixed,
                temporal_start: TemporalStart::Precession,
                aggregate: Aggregate::Sum,
                groups: vec![group],
            },
        }
    }

    /// Asserts that config samples schedule temporal groups as every other
    /// config collector does.
    pub(crate) fn assert_config_schedule(box_type: BoxType) {
        let schedule = |program: &ProgrammedBoxType, interval: Duration, cycle: u64| {
            config_schedule(program, interval, cycle)
                .into_iter()
                .map(|slice| (slice.duration, slice.groups))
                .collect::<Vec<ScheduledSlice>>()
        };
        assert_temporal_schedule(box_type, schedule);
        assert_unbiased_over_windows(box_type, schedule);
    }

    /// Asserts that `collector`, whose boxes of `box_type` have
    /// `counter_count` general counters and a fixed counter if `fixed`,
    /// reports `units`, takes a config of all its counters on them and drops
    /// it for `None`, and rejects configs it cannot run without dropping the
    /// one it has.
    pub(crate) fn assert_runs_configs(
        collector: &mut impl ConfigurableCollector,
        box_type: BoxType,
        units: BTreeMap<u16, BTreeSet<u16>>,
        counter_count: usize,
        fixed: bool,
    ) {
        assert_eq!(collector.config_units(), units);
        let (&package, package_units) = units.last_key_value().unwrap();
        let unit = *package_units.last().unwrap();
        let mut slots = (0..counter_count as u8)
            .map(|index| (CounterSlot::General(index), 0x40_0001))
            .collect::<Vec<_>>();
        if fixed {
            slots.push((CounterSlot::Fixed, 0x40_0000));
        }

        assert!(!collector.has_config());
        collector
            .set_config(Some(config(box_type, group(0, package, &[unit], &slots))))
            .unwrap();
        assert!(collector.has_config());
        collector.set_config(None).unwrap();
        assert!(!collector.has_config());

        let label = box_type.label();
        let other = if box_type == BoxType::Cha {
            BoxType::Imc
        } else {
            BoxType::Cha
        };
        let general = [(CounterSlot::General(0), 0x40_0001)];
        let mut cases = vec![
            (
                config(other, group(0, package, &[unit], &general)),
                format!(
                    "the {label} collector cannot run a config for {}",
                    other.label()
                ),
            ),
            (
                config(box_type, group(0, package, &[unit + 1], &general)),
                format!(
                    "{label} config 1 group 0: unit {} does not exist in package {package}",
                    unit + 1
                ),
            ),
            (
                config(box_type, group(0, package + 1, &[unit], &general)),
                format!(
                    "{label} config 1 group 0: package {} has no {label} boxes",
                    package + 1
                ),
            ),
            (
                config(
                    box_type,
                    group(
                        0,
                        package,
                        &[unit],
                        &[(CounterSlot::General(counter_count as u8), 0x40_0001)],
                    ),
                ),
                format!(
                    "{label} config 1 group 0: slot {counter_count} is not one of the {counter_count} general counters{}",
                    if fixed { " or the fixed counter" } else { "" }
                ),
            ),
        ];
        if !fixed {
            cases.push((
                config(
                    box_type,
                    group(0, package, &[unit], &[(CounterSlot::Fixed, 0x40_0000)]),
                ),
                format!(
                    "{label} config 1 group 0: slot fixed is not one of the {counter_count} general counters"
                ),
            ));
        }

        collector
            .set_config(Some(config(box_type, group(0, package, &[unit], &general))))
            .unwrap();
        for (config, error) in cases {
            assert_eq!(collector.set_config(Some(config)), Err(error));
            assert!(collector.has_config());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use tokio::sync::mpsc;

    use super::*;
    use crate::arch::IntelServerCpuModel;
    use crate::metrics::{
        ConfigurableCollector, MetricEvent, MetricUpdate, run_configurable_collector,
    };
    use crate::pmu_config::types::{
        Aggregate, CountUnit, EventLabels, Grouping, ProgrammedBoxType, ProgrammedCounter,
        TemporalStart,
    };
    use crate::runtime::pmu_control::PmuControl;

    fn group(index: u8, units: &[u16], slots: &[CounterSlot]) -> ProgrammedGroup {
        ProgrammedGroup {
            index,
            counters: slots
                .iter()
                .map(|&slot| ProgrammedCounter {
                    slot,
                    control: 0x40_0035,
                    labels: EventLabels::new(),
                })
                .collect(),
            filters: None,
            units: BTreeMap::from([(0, units.iter().copied().collect())]),
        }
    }

    fn config(grouping: Grouping, groups: Vec<ProgrammedGroup>) -> PmuConfig {
        PmuConfig {
            config_id: 7,
            started_at: UNIX_EPOCH,
            program: ProgrammedBoxType {
                box_type: BoxType::Cha,
                grouping,
                temporal_start: TemporalStart::Precession,
                aggregate: Aggregate::Box,
                groups,
            },
        }
    }

    /// Logs what the engine does to unit `id`; counter n reads `n + 10 *
    /// id`, with bits above the 48-bit width set.
    struct FakeBox<'a> {
        id: u16,
        log: &'a mpsc::UnboundedSender<String>,
    }

    impl ConfigBox for FakeBox<'_> {
        fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
            self.log
                .send(format!("program {} group {}", self.id, group.index))
                .unwrap();
            Ok(())
        }

        fn freeze_box(&self) -> Result<(), String> {
            self.log.send(format!("freeze {}", self.id)).unwrap();
            Ok(())
        }

        fn unfreeze_box(&self) -> Result<(), String> {
            self.log.send(format!("unfreeze {}", self.id)).unwrap();
            Ok(())
        }

        fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
            let CounterSlot::General(index) = slot else {
                self.log.send(format!("failed read {}", self.id)).unwrap();
                return Err("no fixed counter".to_string());
            };
            Ok((1 << 48) | (u64::from(index) + 10 * u64::from(self.id)))
        }
    }

    #[tokio::test]
    async fn samples_disjoint_units_on_their_original_dies_in_config_order() {
        let (log, mut entries) = mpsc::unbounded_channel();
        let first = UncoreScope {
            package_id: 0,
            die_id: Some(2),
            die_group_id: None,
        };
        let second = UncoreScope {
            die_id: Some(7),
            ..first
        };
        let boxes = [4, 9, 12].map(|id| FakeBox { id, log: &log });
        let topology = ConfigTopology::new(
            "CHA",
            [
                (second, 65535, &boxes[1]),
                (first, 3, &boxes[2]),
                (first, 0, &boxes[0]),
            ],
        )
        .unwrap();
        let mut accumulator = CountAccumulator::new(config(
            Grouping::Fixed,
            vec![group(0, &[0, 65535], &[CounterSlot::General(1)])],
        ));
        let counts = topology
            .sample(&mut accumulator, Duration::from_millis(1), 0)
            .await
            .unwrap();
        assert_eq!(
            std::iter::from_fn(|| entries.try_recv().ok()).collect::<Vec<_>>(),
            [
                "program 4 group 0",
                "program 9 group 0",
                "unfreeze 4",
                "unfreeze 9",
                "freeze 4",
                "freeze 9"
            ]
        );
        assert_eq!(
            counts
                .counts
                .iter()
                .map(|count| (count.unit, count.value))
                .collect::<Vec<_>>(),
            [(CountUnit::Box(0), 41), (CountUnit::Box(65535), 91)]
        );
    }

    #[test]
    fn checks_box_type_filters_slots_and_units() {
        let host = BTreeMap::from([(0, BTreeSet::from([0, 1, 2]))]);
        let valid = config(
            Grouping::Fixed,
            vec![group(0, &[0, 2], &[CounterSlot::General(3)])],
        );
        assert_eq!(check_config(&valid, BoxType::Cha, &host, 4, false), Ok(()));
        assert_eq!(
            check_config(&valid, BoxType::Imc, &host, 4, true).unwrap_err(),
            "the imc collector cannot run a config for cha"
        );
        assert_eq!(
            check_config(&valid, BoxType::Cha, &host, 2, false).unwrap_err(),
            "cha config 7 group 0: slot 3 is not one of the 2 general counters"
        );

        let fixed = config(Grouping::Fixed, vec![group(0, &[0], &[CounterSlot::Fixed])]);
        assert_eq!(check_config(&fixed, BoxType::Cha, &host, 4, true), Ok(()));
        assert_eq!(
            check_config(&fixed, BoxType::Cha, &host, 4, false).unwrap_err(),
            "cha config 7 group 0: slot fixed is not one of the 4 general counters"
        );

        let absent = config(Grouping::Fixed, vec![group(0, &[3], &[])]);
        assert_eq!(
            check_config(&absent, BoxType::Cha, &host, 4, false).unwrap_err(),
            "cha config 7 group 0: unit 3 does not exist in package 0"
        );
        let mut other_package = absent.clone();
        other_package.program.groups[0].units = BTreeMap::from([(1, BTreeSet::from([0]))]);
        assert_eq!(
            check_config(&other_package, BoxType::Cha, &host, 4, false).unwrap_err(),
            "cha config 7 group 0: package 1 has no cha boxes"
        );
    }

    #[test]
    fn controls_reset_used_counters_and_zero_the_others() {
        let group = group(0, &[0], &[CounterSlot::General(1), CounterSlot::General(3)]);
        assert_eq!(
            general_controls(&group, 4, 1 << 17),
            [0, 0x42_0035, 0, 0x42_0035]
        );
        assert_eq!(general_controls(&group, 4, 0), [0, 0x40_0035, 0, 0x40_0035]);
    }

    #[test]
    fn temporal_slices_rotate_positions_with_sparse_ids_and_distinct_targets() {
        let slots = [CounterSlot::General(2)];
        let program = config(
            Grouping::Temporal,
            vec![group(7, &[1], &slots), group(3, &[5], &slots)],
        )
        .program;
        // In floating-point seconds the second dwell is just above 50_000_000.5 ns.
        for (interval, rounds, dwell) in [(0, 1, 0), (200_000_002, 2, 50_000_001)] {
            let slices = config_schedule(&program, Duration::from_nanos(interval), 1);
            let expected = [(1, 3, 5), (0, 7, 1)].repeat(rounds);
            assert_eq!(slices.len(), expected.len());
            for (slice, (position, id, unit)) in slices.iter().zip(expected) {
                assert_eq!(slice.duration, Duration::from_nanos(dwell));
                assert_eq!(slice.groups, [position]);
                let targets = config_targets(&program, slice);
                assert_eq!(targets.len(), 1);
                assert_eq!((targets[0].group.index, targets[0].unit), (id, unit));
            }
        }
    }

    #[test]
    fn samples_each_slice_on_the_boxes_of_its_groups() {
        let (log, mut entries) = mpsc::unbounded_channel();
        let mut accumulator = CountAccumulator::new(config(
            Grouping::Temporal,
            vec![
                group(0, &[1, 2], &[CounterSlot::General(0)]),
                group(1, &[1, 2], &[CounterSlot::General(2)]),
            ],
        ));

        let counts = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(sample_config(
                &mut accumulator,
                Duration::from_millis(2),
                1,
                |_, id| Ok(FakeBox { id, log: &log }),
            ))
            .unwrap();

        // Cycle 1 of two precessing groups starts with group 1.
        assert_eq!(
            std::iter::from_fn(|| entries.try_recv().ok()).collect::<Vec<_>>(),
            [
                "program 1 group 1",
                "program 2 group 1",
                "unfreeze 1",
                "unfreeze 2",
                "freeze 1",
                "freeze 2",
                "program 1 group 0",
                "program 2 group 0",
                "unfreeze 1",
                "unfreeze 2",
                "freeze 1",
                "freeze 2",
            ]
        );
        let values = counts
            .counts
            .iter()
            .map(|count| (count.unit, count.group, count.value))
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            [
                (CountUnit::Box(1), 0, 10),
                (CountUnit::Box(1), 1, 12),
                (CountUnit::Box(2), 0, 20),
                (CountUnit::Box(2), 1, 22),
            ]
        );
        let running = counts
            .running
            .iter()
            .map(|running| (running.group, running.seconds > 0.0))
            .collect::<Vec<_>>();
        assert_eq!(running, [(0, true), (1, true)]);
        assert_eq!(counts.unit_running.len(), 4);
        for time in &counts.running {
            let mean = counts
                .unit_running
                .iter()
                .filter(|unit| unit.group == time.group)
                .map(|unit| unit.seconds)
                .sum::<f64>()
                / 2.0;
            assert!((time.seconds - mean).abs() < 1e-12);
        }
    }

    #[test]
    fn timed_folds_count_fixed_and_general_slots_once_per_unit() {
        let slots = [CounterSlot::General(2), CounterSlot::Fixed];
        let mut first = group(0, &[1, 2], &slots);
        first.units.insert(1, BTreeSet::from([1]));
        let ms = Duration::from_millis;
        for grouping in [Grouping::Spatial, Grouping::Temporal] {
            let other = if grouping == Grouping::Spatial { 3 } else { 1 };
            let config = config(grouping, vec![first.clone(), group(1, &[other], &slots)]);
            let mut accumulator = CountAccumulator::new(config.clone());
            for cycle in 0..2 {
                for slice in config_schedule(&config.program, ms(100), cycle) {
                    let mut readings = Vec::new();
                    let mut durations = Vec::new();
                    for target in config_targets(&config.program, &slice) {
                        let group = target.group.index;
                        durations.push(ms(match (target.package, group, target.unit) {
                            (0, 0, 1) => 125,
                            (0, 0, 2) => 375,
                            (1, 0, 1) => 750,
                            (0, 1, _) => 500,
                            _ => unreachable!(),
                        }));
                        readings.push(UnitReading {
                            package: target.package,
                            group,
                            unit: target.unit,
                            counters: vec![(slots[0], (1 << 48) | 3), (slots[1], (1 << 50) | 9)],
                        });
                    }
                    fold_timed_readings(&mut accumulator, &readings, &durations, |raw| {
                        mask_counter(raw, 48)
                    })
                    .unwrap();
                }
            }
            let counts = accumulator.counts();
            assert_eq!(
                counts
                    .running
                    .iter()
                    .map(|t| (t.package, t.group, t.seconds))
                    .collect::<Vec<_>>(),
                [(0, 0, 0.5), (0, 1, 1.0), (1, 0, 1.5)]
            );
            assert_eq!(
                counts
                    .unit_running
                    .iter()
                    .map(|t| (t.package, t.group, t.unit, t.seconds))
                    .collect::<Vec<_>>(),
                [
                    (0, 0, 1, 0.25),
                    (0, 0, 2, 0.75),
                    (0, 1, other, 1.0),
                    (1, 0, 1, 1.5)
                ]
            );
            assert_eq!(
                counts
                    .counts
                    .iter()
                    .map(|count| count.value)
                    .collect::<Vec<_>>(),
                [6, 18].repeat(4)
            );
        }
    }

    #[test]
    fn rejects_mismatched_times_or_slots_before_committing_the_slice() {
        let slots = [CounterSlot::General(0), CounterSlot::Fixed];
        let mut accumulator =
            CountAccumulator::new(config(Grouping::Fixed, vec![group(0, &[1, 2], &slots)]));
        let before = accumulator.counts();
        let mut readings = [1, 2].map(|unit| UnitReading {
            package: 0,
            unit,
            group: 0,
            counters: vec![(slots[0], 5), (slots[1], 10)],
        });
        let durations = [Duration::from_millis(100); 2];
        assert!(
            fold_timed_readings(
                &mut accumulator,
                &readings,
                &durations[..1],
                std::convert::identity
            )
            .is_err()
        );
        for slot in [slots[0], CounterSlot::General(1)] {
            readings[1].counters[1].0 = slot;
            assert!(
                fold_timed_readings(
                    &mut accumulator,
                    &readings,
                    &durations,
                    std::convert::identity
                )
                .is_err()
            );
        }
        assert_eq!(accumulator.counts(), before);
    }

    #[tokio::test]
    async fn later_read_failure_leaves_all_units_frozen_and_no_abandoned_counts() {
        let (log, mut entries) = mpsc::unbounded_channel();
        let mut accumulator = CountAccumulator::new(config(
            Grouping::Temporal,
            vec![
                group(0, &[1, 2], &[CounterSlot::General(0)]),
                group(1, &[1, 2], &[CounterSlot::General(0), CounterSlot::Fixed]),
            ],
        ));
        accumulator
            .add_count(0, 1, 0, CounterSlot::General(0), 42)
            .unwrap();
        let before = accumulator.counts();
        let error = sample_config(&mut accumulator, Duration::from_millis(2), 0, |_, id| {
            Ok(FakeBox { id, log: &log })
        })
        .await
        .unwrap_err();
        assert!(
            error.contains("cha package 0 unit 1 group 1: no fixed counter"),
            "{error}"
        );
        let entries = std::iter::from_fn(|| entries.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(
            &entries[entries.len() - 3..],
            ["freeze 1", "freeze 2", "failed read 1"]
        );
        assert_eq!(accumulator.counts(), before);
    }

    #[tokio::test]
    async fn cancelling_a_later_dwell_discards_earlier_groups_without_resetting_the_config() {
        let (log, mut entries) = mpsc::unbounded_channel();
        let slot = CounterSlot::General(1);
        let mut accumulator = CountAccumulator::new(config(
            Grouping::Temporal,
            vec![group(0, &[0, 1], &[slot]), group(1, &[0, 1], &[slot])],
        ));
        let before = sample_config(&mut accumulator, Duration::from_millis(2), 0, |_, id| {
            Ok(FakeBox { id, log: &log })
        })
        .await
        .unwrap();
        while entries.try_recv().is_ok() {}

        // A rejected request can leave this very accumulator in service.
        // Drop after the first fold and both starts of the second group.
        tokio::select! {
            biased;
            () = async {
                for entry in [
                    "program 0 group 0", "program 1 group 0", "unfreeze 0", "unfreeze 1",
                    "freeze 0", "freeze 1",
                    "program 0 group 1", "program 1 group 1", "unfreeze 0", "unfreeze 1",
                ] {
                    assert_eq!(entries.recv().await.unwrap(), entry);
                }
            } => {}
            result = sample_config(&mut accumulator, Duration::from_millis(200), 0, |_, id| {
                Ok(FakeBox { id, log: &log })
            }) => panic!("sample completed before cancellation: {result:?}"),
        }
        assert_eq!(entries.try_recv().unwrap(), "freeze 0");
        assert_eq!(entries.try_recv().unwrap(), "freeze 1");
        assert!(entries.is_empty());
        assert_eq!(accumulator.counts(), before);
    }

    struct BoxCollector {
        log: mpsc::UnboundedSender<String>,
        accumulator: Option<CountAccumulator>,
        first_sample: bool,
    }

    impl ConfigurableCollector for BoxCollector {
        async fn sample_update(&mut self, _: Duration) -> Result<MetricUpdate, String> {
            std::future::pending().await
        }

        fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
            BTreeMap::from([(0, BTreeSet::from([0, 1]))])
        }

        fn has_config(&self) -> bool {
            self.accumulator.is_some()
        }

        fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
            self.log.send("switch".into()).unwrap();
            self.accumulator = config.map(CountAccumulator::new);
            self.first_sample = true;
            Ok(())
        }

        async fn sample_config(
            &mut self,
            interval: Duration,
            cycle: u64,
        ) -> Result<UncoreCounts, String> {
            // Complete one sample per config. The next dwell lasts until
            // the test switches configs or drops the collector task.
            let dwell = if std::mem::take(&mut self.first_sample) {
                Duration::from_millis(1)
            } else {
                interval
            };
            sample_config(self.accumulator.as_mut().unwrap(), dwell, cycle, |_, id| {
                Ok(FakeBox { id, log: &self.log })
            })
            .await
        }
    }

    #[tokio::test]
    async fn switching_to_a_subset_stops_every_old_unit_before_reprogramming() {
        let (log, mut entries) = mpsc::unbounded_channel();
        let (events, mut updates) = mpsc::channel(8);
        let collector = BoxCollector {
            log,
            accumulator: None,
            first_sample: false,
        };
        let mut control = PmuControl::new(IntelServerCpuModel::SkylakeXeon);
        let requests = control.register(BoxType::Cha, collector.config_units());
        let task = tokio::spawn(run_configurable_collector(
            collector,
            Duration::from_secs(3600),
            requests,
            events,
        ));
        let program = |units: &[u16]| {
            let request = serde_json::from_value(serde_json::json!({"pmus": {"cha": {
                "aggregate": "box", "groups": [{"units": units, "events": [null, {"alias": "clockticks"}]}]
            }}})).unwrap();
            let validated =
                crate::pmu_config::spec::validate(request, control.topology(), control.model())
                    .unwrap()
                    .remove(0);
            PmuConfig {
                config_id: validated.config_id,
                started_at: std::time::SystemTime::now(),
                program: validated.program,
            }
        };
        let old = program(&[0, 1]);
        control.set(vec![old.clone()]).await.unwrap();
        let both = [
            "program 0 group 0",
            "program 1 group 0",
            "unfreeze 0",
            "unfreeze 1",
        ];
        for expected in ["switch"]
            .into_iter()
            .chain(both)
            .chain(["freeze 0", "freeze 1"])
            .chain(both)
        {
            assert_eq!(entries.recv().await.unwrap(), expected);
        }
        // Both boxes are running again, with a nonzero sample already committed.
        let new = program(&[0]);
        assert_ne!(new.config_id, old.config_id);
        control.set(vec![new.clone()]).await.unwrap();
        for expected in [
            "freeze 0",
            "freeze 1",
            "switch",
            "program 0 group 0",
            "unfreeze 0",
            "freeze 0",
            "program 0 group 0",
            "unfreeze 0",
        ] {
            assert_eq!(entries.recv().await.unwrap(), expected);
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(entries.recv().await.unwrap(), "freeze 0");
        assert!(entries.recv().await.is_none());
        for (config, expected) in [(old, vec![1, 11]), (new, vec![1])] {
            assert!(matches!(
                updates.recv().await,
                Some(MetricEvent::ConfigChanged(BoxType::Cha))
            ));
            let Some(MetricEvent::Update(update, window)) = updates.recv().await else {
                panic!("missing completed sample");
            };
            let MetricUpdate::Uncore(counts) = *update else {
                panic!("expected config counts");
            };
            assert_eq!(counts.config, config);
            assert!(window.start >= config.started_at && window.end >= window.start);
            assert_eq!(counts.counts.len(), expected.len());
            assert_eq!(counts.unit_running.len(), expected.len());
            for (unit, value) in expected.into_iter().enumerate() {
                let count = counts.counts[unit];
                assert_eq!(count.unit, CountUnit::Box(unit as u16));
                assert_eq!(count.slot, CounterSlot::General(1));
                assert_eq!(count.value, value);
                assert_eq!(counts.unit_running[unit].unit, unit as u16);
                assert!(counts.unit_running[unit].seconds > 0.0);
            }
            let mean =
                crate::metrics::common::average_f64(counts.unit_running.iter().map(|t| t.seconds));
            assert_eq!(counts.running.len(), 1);
            assert_eq!(counts.running[0].seconds, mean);
        }
        assert!(updates.recv().await.is_none());
    }

    #[test]
    fn fails_on_a_box_it_cannot_find() {
        let mut accumulator = CountAccumulator::new(config(
            Grouping::Fixed,
            vec![group(0, &[1], &[CounterSlot::General(0)])],
        ));

        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(sample_config(
                &mut accumulator,
                Duration::from_millis(1),
                0,
                |package, unit| -> Result<FakeBox<'_>, String> {
                    Err(format!("no unit {unit} in package {package}"))
                },
            ));

        assert_eq!(result.unwrap_err(), "no unit 1 in package 0");
    }
}
