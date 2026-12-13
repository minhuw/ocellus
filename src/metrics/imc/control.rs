//! IMC configs program four general counters and one fixed DCLK counter.

use super::measurement::Aggregate;
use crate::metrics::uncore::{self, config, hsx};
use crate::pmu_config::types::{BoxType, ProgrammedGroup};

pub(super) const IMC_CONFIG_BOX: hsx::HsxConfigBox = hsx::HsxConfigBox {
    box_type: BoxType::Imc,
    name: "IMC",
    unit: "channel",
    fixed: true,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PciEventGroup<K> {
    pub events: [PciEventSpec<K>; hsx::COUNTER_COUNT],
}

impl<K> PciEventGroup<K> {
    /// The command group on Haswell/Broadwell and Skylake-SP.
    pub(super) const fn commands(read_cas: K, write_cas: K, activate: K, page_miss: K) -> Self {
        Self {
            events: [
                PciEventSpec::sum(read_cas, 0x04, 0x03),
                PciEventSpec::sum(write_cas, 0x04, 0x0c),
                PciEventSpec::sum(activate, 0x01, 0x0b),
                PciEventSpec::sum(page_miss, 0x02, 0x01),
            ],
        }
    }

    /// The PCI unit reset already clears disabled slots. Keep enabled counters
    /// at their original indices and program DCLK last.
    pub(super) fn writes(self) -> impl Iterator<Item = (u64, u32)> + Clone {
        uncore::default_counter_writes(
            hsx::CTL_OFFSETS,
            self.events
                .map(|event| event.kind.map(|_| (event.event, event.umask))),
            None,
            Some(hsx::DCLK_CTL_OFFSET),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PciEventSpec<K> {
    pub aggregate: Aggregate,
    pub event: u8,
    pub kind: Option<K>,
    pub umask: u8,
}

impl<K> PciEventSpec<K> {
    pub(super) const fn average(kind: K, event: u8, umask: u8) -> Self {
        Self {
            aggregate: Aggregate::Average,
            event,
            kind: Some(kind),
            umask,
        }
    }

    pub(super) const fn disabled() -> Self {
        Self {
            aggregate: Aggregate::Sum,
            event: 0,
            kind: None,
            umask: 0,
        }
    }

    pub(super) const fn sum(kind: K, event: u8, umask: u8) -> Self {
        Self {
            aggregate: Aggregate::Sum,
            event,
            kind: Some(kind),
            umask,
        }
    }
}

pub(super) fn imc_control(control: u64) -> Result<u32, String> {
    config::dword_control(control, || "IMC counter".to_string())
}

/// MMIO channels supply their own register layout and reset sequence.
pub(super) fn config_writes(
    group: &ProgrammedGroup,
    mut writes: Vec<(u64, u32)>,
    offsets: [u64; 4],
    general_reset: u32,
    fixed_offset: u64,
    fixed_reset: u32,
) -> Result<Vec<(u64, u32)>, String> {
    config::dword_writes(
        "IMC",
        Some(group),
        &mut writes,
        &offsets,
        general_reset,
        Some((fixed_offset, fixed_reset)),
    )?;
    Ok(writes)
}
