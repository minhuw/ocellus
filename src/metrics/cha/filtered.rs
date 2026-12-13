//! Config checks for generations that program explicit CHA or CBo filters.

use super::CHA_COUNTER_COUNT;
use crate::metrics::uncore::config::{self, ConfigTopology, MissingTarget};
use crate::pmu_config::types::{
    BoxType, ChaFilters, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup,
};

pub(super) fn counter_index(slot: CounterSlot, boxes: &str) -> Result<usize, String> {
    config::counter_index(slot, CHA_COUNTER_COUNT, false)
        .map_err(|_| format!("{boxes} have no counter slot {}", slot.label()))
        .map(|index| index.expect("CHAs and CBos have no fixed counter"))
}

pub(super) fn validate_group(
    group: &ProgrammedGroup,
    boxes: &str,
    single_filter_model: Option<&str>,
) -> Result<ChaFilters, String> {
    let filters = group
        .filters
        .ok_or_else(|| format!("CHA config group {} has no filters", group.index))?;
    if let Some(model) = single_filter_model
        && filters.filter1 != 0
    {
        return Err(format!(
            "CHA config group {} sets filter1 {:#x}, but {model} CBos have one filter register",
            group.index, filters.filter1
        ));
    }
    for counter in &group.counters {
        counter_index(counter.slot, boxes)?;
    }
    Ok(filters)
}

pub(super) fn prepare_config(
    topology: &ConfigTopology<impl Copy>,
    config: Option<PmuConfig>,
    unit_name: &str,
    boxes: &str,
    single_filter_model: Option<&str>,
) -> Result<Option<CountAccumulator>, String> {
    let Some(config) = config else {
        return Ok(None);
    };
    let program = &config.program;
    if program.box_type != BoxType::Cha {
        return Err(format!(
            "CHA collector cannot run {} configs",
            program.box_type.label()
        ));
    }
    let host_units = topology.units();
    for group in &program.groups {
        let index = group.index;
        config::check_group_units(group, &host_units).map_err(|missing| match missing {
            MissingTarget::Package(package) => {
                format!("CHA config group {index} runs in package {package}, which this host lacks")
            }
            MissingTarget::Unit { package, unit } => format!(
                "CHA config group {index} runs on {unit_name} {unit}, which package {package} lacks"
            ),
        })?;
        validate_group(group, boxes, single_filter_model)?;
    }
    config::check_group_targets(program, unit_name)?;
    Ok(Some(CountAccumulator::new(config)))
}
