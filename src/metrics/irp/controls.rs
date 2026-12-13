//! Shared controls for four-counter PCI boxes and two-counter MSR stacks.

use super::sampling::{COUNTER_COUNT, EventGroup, EventSpec};
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metal::pci::PciDevice;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::{self, write_msrs};
use crate::pmu_config::types::{CounterSlot, ProgrammedGroup};

use uncore::hsx::COUNTER_WIDTH as IRP_COUNTER_WIDTH;
pub(super) use uncore::hsx::{
    COUNTER_COUNT as IRP_COUNTER_COUNT, CTL_OFFSETS as IRP_CONTROL_OFFSETS,
    UNIT_CTL_OFFSET as IRP_UNIT_CONTROL_OFFSET, mask_counter as mask_irp_counter,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PciEventGroup<K> {
    pub events: [EventSpec<K>; IRP_COUNTER_COUNT],
}

impl<K: PartialEq> PciEventGroup<K> {
    pub(super) fn writes(self, disabled: K) -> impl Iterator<Item = (u64, u32)> + Clone {
        uncore::default_counter_writes(
            IRP_CONTROL_OFFSETS,
            self.events
                .map(|event| (event.kind != disabled).then_some((event.event, event.umask))),
            Some(0),
            None,
        )
    }
}

#[derive(Debug)]
pub(super) struct PciPackage<S> {
    pub scope: S,
    pub unit: PciUnit,
}

#[derive(Debug)]
pub(super) struct PciUnit {
    pub device: PciDevice,
    pub counters: &'static [u64; IRP_COUNTER_COUNT],
    pub freeze: u32,
    pub freeze_and_reset: u32,
    pub unfreeze: u32,
}

impl PciUnit {
    pub(super) fn freeze(&self) -> Result<(), String> {
        self.device.write_u32(IRP_UNIT_CONTROL_OFFSET, self.freeze)
    }

    pub(super) fn unfreeze(&self) -> Result<(), String> {
        self.device
            .write_u32(IRP_UNIT_CONTROL_OFFSET, self.unfreeze)
    }

    pub(super) fn read(&self) -> Result<[u64; IRP_COUNTER_COUNT], String> {
        uncore::read_pci_counters(&self.device, *self.counters, IRP_COUNTER_WIDTH)
    }
}

pub(super) fn probe_writable_pci<S>(packages: &[PciPackage<S>]) -> Result<(), String> {
    for package in packages {
        package.unit.freeze()?;
    }
    Ok(())
}

pub(super) fn program_packages<S, K: Copy + PartialEq>(
    packages: &[PciPackage<S>],
    group: PciEventGroup<K>,
    disabled: K,
) -> Result<(), String> {
    uncore::program_pci_units(
        packages
            .iter()
            .map(|package| (&package.unit.device, package.unit.freeze_and_reset)),
        group.writes(disabled),
    )
}

#[cfg(test)]
pub(super) fn test_device(config_space: &[u8], readable: bool) -> PciDevice {
    use crate::metal::pci::PciLocation;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "ocellus-irp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, config_space).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(readable)
        .write(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();

    PciDevice::from_file(
        file,
        PciLocation {
            bus: 0,
            device: 0,
            function: 0,
            group: 0,
        },
    )
}

#[derive(Clone, Copy, Debug)]
pub(super) struct StackUnit<S> {
    pub cpu: u32,
    pub stack: S,
    pub unit_control: u64,
    pub controls: [u64; COUNTER_COUNT],
    pub counters: [u64; COUNTER_COUNT],
}

impl<S> StackUnit<S> {
    pub(super) fn reset_write(&self) -> (u64, u64) {
        (self.unit_control, u64::from(pmon::UNIT_FREEZE_AND_RESET))
    }

    // Default sampling resets all stacks before programming any counters.
    pub(super) fn freeze_and_reset(self) -> Result<(), String> {
        write_msrs(self.cpu, [self.reset_write()])
    }

    pub(super) fn program_writes<K>(
        &self,
        group: EventGroup<K>,
    ) -> impl Iterator<Item = (u64, u64)> {
        self.controls.into_iter().zip(
            group
                .events
                .map(|event| u64::from(pmon::counter_control(event.event, event.umask, true))),
        )
    }

    pub(super) fn program<K>(self, group: EventGroup<K>) -> Result<(), String> {
        write_msrs(self.cpu, self.program_writes(group))
    }

    pub(super) fn config_writes(
        &self,
        group: &ProgrammedGroup,
    ) -> impl Iterator<Item = (u64, u64)> {
        let controls =
            config::general_controls(group, COUNTER_COUNT, u64::from(pmon::COUNTER_RESET));
        std::iter::once(self.reset_write()).chain(self.controls.into_iter().zip(controls))
    }
}

impl<S> ConfigBox for StackUnit<S> {
    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        write_msrs(self.cpu, self.config_writes(group))
    }

    fn freeze_box(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(self.unit_control, u64::from(pmon::UNIT_FREEZE))
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(self.unit_control, u64::from(pmon::UNIT_UNFREEZE))
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let index = config::counter_index(slot, COUNTER_COUNT, false)?
            .expect("IRP stacks have no fixed counter");
        Msr::open_readonly(self.cpu)?.read(self.counters[index])
    }
}
