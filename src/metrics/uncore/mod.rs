pub mod config;
pub mod hsx;
pub mod skx;
pub mod spr;
pub(crate) mod spr_pmon;
pub(crate) mod timing;

use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metal::pci::PciDevice;

pub fn mask_counter(counter: u64, width: u32) -> u64 {
    if width >= u64::BITS {
        counter
    } else {
        counter & ((1_u64 << width) - 1)
    }
}

pub fn wrapping_delta(previous: u64, current: u64, width: u32) -> u64 {
    mask_counter(current.wrapping_sub(previous), width)
}

pub(crate) fn read_pci_counters<const N: usize>(
    device: &PciDevice,
    offsets: [u64; N],
    width: u32,
) -> Result<[u64; N], String> {
    let mut counters = [0; N];
    for (counter, offset) in counters.iter_mut().zip(offsets) {
        *counter = mask_counter(device.read_u64(offset)?, width);
    }
    Ok(counters)
}

/// Default groups enable overflow. Legacy IMC skips unused slots after
/// resetting the unit, while IRP and ICX IMC explicitly clear them.
pub(crate) fn default_counter_writes(
    offsets: [u64; hsx::COUNTER_COUNT],
    events: [Option<(u8, u8)>; hsx::COUNTER_COUNT],
    disabled: Option<u32>,
    fixed_offset: Option<u64>,
) -> impl Iterator<Item = (u64, u32)> + Clone {
    offsets
        .into_iter()
        .zip(events)
        .filter_map(move |(offset, event)| {
            let value = event
                .map(|(event, umask)| pmon::counter_control(event, umask, true))
                .or(disabled)?;
            Some((offset, value))
        })
        .chain(fixed_offset.map(|offset| (offset, pmon::FIXED_COUNTER_RESET_AND_ENABLE)))
}

pub(crate) fn write_pci(
    device: &PciDevice,
    writes: impl IntoIterator<Item = (u64, u32)>,
) -> Result<(), String> {
    for (offset, value) in writes {
        device.write_u32(offset, value)?;
    }
    Ok(())
}

/// Reset every unit before programming the first unit's default group.
pub(crate) fn program_pci_units<'a>(
    units: impl Iterator<Item = (&'a PciDevice, u32)> + Clone,
    writes: impl Iterator<Item = (u64, u32)> + Clone,
) -> Result<(), String> {
    for (device, reset) in units.clone() {
        device.write_u32(hsx::UNIT_CTL_OFFSET, reset)?;
    }
    for (device, _) in units {
        write_pci(device, writes.clone())?;
    }
    Ok(())
}

/// Consecutive MSR controls, including zeroes for disabled slots.
pub(crate) fn counter_writes<const N: usize>(
    base: u64,
    controls: [u64; N],
) -> impl Iterator<Item = (u64, u64)> {
    controls
        .into_iter()
        .enumerate()
        .map(move |(i, value)| (base + i as u64, value))
}

pub(crate) fn write_msrs(
    cpu: u32,
    writes: impl IntoIterator<Item = (u64, u64)>,
) -> Result<(), String> {
    let msr = Msr::open(cpu)?;
    for (address, value) in writes {
        msr.write(address, value)?;
    }
    Ok(())
}

/// Sandy and Ivy Bridge-EP box controls shared by PCI and MSR units.
pub(crate) mod snb {
    use crate::arch::IntelServerCpuModel;
    use crate::metal::arch::skx::pmon;
    use crate::metal::ubox::{self, UboxSpec};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum SnbArchitecture {
        Ivb,
        Snb,
    }

    impl SnbArchitecture {
        pub(crate) const FAMILY: &str = "Sandy/Ivy Bridge-EP";

        pub(crate) fn from_model(model: IntelServerCpuModel) -> Option<Self> {
            match model {
                IntelServerCpuModel::IvyTown => Some(Self::Ivb),
                IntelServerCpuModel::SandyBridgeEp => Some(Self::Snb),
                _ => None,
            }
        }

        pub(crate) const fn name(self) -> &'static str {
            match self {
                Self::Ivb => "Ivy Bridge-EP",
                Self::Snb => "Sandy Bridge-EP",
            }
        }

        pub(crate) const fn ubox(self) -> UboxSpec {
            match self {
                Self::Ivb => ubox::IVY_BRIDGE_UBOX,
                Self::Snb => ubox::SANDY_BRIDGE_UBOX,
            }
        }

        const fn unit_control(self) -> pmon::UnitControl {
            match self {
                Self::Ivb => pmon::PLAIN_UNIT,
                Self::Snb => pmon::FREEZE_ENABLE_UNIT,
            }
        }

        pub(crate) const fn unit_unfreeze(self) -> u32 {
            self.unit_control().unfreeze
        }

        pub(crate) const fn unit_freeze(self) -> u32 {
            self.unit_control().freeze
        }

        pub(crate) const fn unit_freeze_and_reset(self) -> u32 {
            self.unit_control().freeze_and_reset
        }
    }
}
