//! Haswell/Broadwell CBos and Skylake-SP CHAs share this two-filter MSR layout.
//! The collectors encode their own filter and event words.

use super::{CHA_COUNTER_COUNT, filtered};
use crate::metal::arch::skx::pmon;
use crate::metrics::uncore::{config, counter_writes};
use crate::pmu_config::types::{ChaFilters, ProgrammedGroup};

const COUNTER_BASE: u64 = 0x0e08;
const CONTROL_BASE: u64 = 0x0e01;
const FILTER0_BASE: u64 = 0x0e05;
const FILTER1_BASE: u64 = 0x0e06;
const UNIT_CONTROL_BASE: u64 = 0x0e00;
const UNIT_STRIDE: u64 = 0x10;

fn unit_offset(base: u64, id: usize) -> u64 {
    base + UNIT_STRIDE * id as u64
}

pub(super) fn control_offset(id: usize, index: usize) -> u64 {
    unit_offset(CONTROL_BASE, id) + index as u64
}

pub(super) fn counter_offset(id: usize, index: usize) -> u64 {
    unit_offset(COUNTER_BASE, id) + index as u64
}

pub(super) fn filter0_offset(id: usize) -> u64 {
    unit_offset(FILTER0_BASE, id)
}

pub(super) fn filter1_offset(id: usize) -> u64 {
    unit_offset(FILTER1_BASE, id)
}

pub(super) fn unit_control_offset(id: usize) -> u64 {
    unit_offset(UNIT_CONTROL_BASE, id)
}

/// Default sampling freezes and resets the unit separately before these writes.
pub(super) fn event_writes(
    id: usize,
    filters: ChaFilters,
    controls: [u64; CHA_COUNTER_COUNT],
) -> impl Iterator<Item = (u64, u64)> {
    [
        (filter0_offset(id), filters.filter0),
        (filter1_offset(id), filters.filter1),
    ]
    .into_iter()
    .chain(counter_writes(control_offset(id, 0), controls))
}

/// Config groups start with a unit reset. Only occupied controls get the reset bit.
pub(super) fn config_writes(
    id: usize,
    group: &ProgrammedGroup,
    boxes: &str,
) -> Result<Vec<(u64, u64)>, String> {
    let filters = filtered::validate_group(group, boxes, None)?;
    let controls = std::array::from_fn(|index| {
        config::general_control(group, index, u64::from(pmon::COUNTER_RESET))
    });
    let reset = (
        unit_control_offset(id),
        u64::from(pmon::UNIT_FREEZE_AND_RESET),
    );
    Ok(std::iter::once(reset)
        .chain(event_writes(id, filters, controls))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::cha::cbo;
    use crate::pmu_config::types::{CounterSlot, ProgrammedCounter};

    #[test]
    fn hsx_and_skx_share_write_order_with_a_separate_reset_for_default_groups() {
        for (boxes, filter0, filter1, control, expected) in [
            (
                "Haswell/Broadwell CBos",
                0x3e,
                0x1c80_0000,
                cbo::counter_control(0x35, 0x01, true),
                0x5a_0135,
            ),
            (
                "Skylake-SP CHA boxes",
                0x1fe_0000,
                0x3b,
                u64::from(pmon::counter_control(0x34, 0x11, true)),
                0x52_1134,
            ),
        ] {
            let filters = ChaFilters { filter0, filter1 };
            let writes = event_writes(17, filters, [0, 0, 0, control]).collect::<Vec<_>>();
            assert_eq!(
                writes,
                [
                    (0x0f15, filter0),
                    (0x0f16, filter1),
                    (0x0f11, 0),
                    (0x0f12, 0),
                    (0x0f13, 0),
                    (0x0f14, expected),
                ],
                "{boxes}"
            );

            let group = ProgrammedGroup {
                index: 0,
                counters: vec![ProgrammedCounter {
                    slot: CounterSlot::General(3),
                    control: control & !u64::from(pmon::COUNTER_RESET),
                    labels: Default::default(),
                }],
                filters: Some(filters),
                units: Default::default(),
            };
            let config = config_writes(17, &group, boxes).unwrap();
            assert_eq!(config[0], (0x0f10, 0x3_0103), "{boxes}");
            assert_eq!(config[1..], writes, "{boxes}");
        }
    }
}
