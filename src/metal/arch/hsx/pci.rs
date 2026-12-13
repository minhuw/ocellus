use crate::arch::IntelServerCpuModel;
pub use crate::metal::pci::imc_socket_buses;
use crate::metal::pci::{PciDeviceSpec, PciLocation};
use crate::metal::topology::TopologyLevelKind;
use crate::metal::ubox::{self, UboxNodeMap, UboxSpec};

/// HA0 and HA1 in the hswep_uncore_pci_ids and bdx_uncore_pci_ids tables
/// in Linux arch/x86/events/intel/uncore_snbep.c.
pub fn ha_units(model: IntelServerCpuModel) -> Option<[PciDeviceSpec; 2]> {
    let [ha0, ha1] = match model {
        IntelServerCpuModel::HaswellXeon => [0x2f30, 0x2f38],
        IntelServerCpuModel::BroadwellXeon => [0x6f30, 0x6f38],
        _ => return None,
    };
    Some([
        PciDeviceSpec {
            device: 18,
            function: 1,
            device_id: ha0,
        },
        PciDeviceSpec {
            device: 18,
            function: 5,
            device_id: ha1,
        },
    ])
}

pub const IRP_DEVICE: u8 = 5;
pub const IRP_FUNCTION: u8 = 6;

const BROADWELL_IRP_DEVICE_ID: u16 = 0x6f39;
const HASWELL_IRP_DEVICE_ID: u16 = 0x2f39;

pub const HASWELL_IMC_CHANNELS: [PciDeviceSpec; 8] = [
    PciDeviceSpec {
        device: 20,
        function: 0,
        device_id: 0x2fb0,
    },
    PciDeviceSpec {
        device: 20,
        function: 1,
        device_id: 0x2fb1,
    },
    PciDeviceSpec {
        device: 21,
        function: 0,
        device_id: 0x2fb4,
    },
    PciDeviceSpec {
        device: 21,
        function: 1,
        device_id: 0x2fb5,
    },
    PciDeviceSpec {
        device: 23,
        function: 0,
        device_id: 0x2fd0,
    },
    PciDeviceSpec {
        device: 23,
        function: 1,
        device_id: 0x2fd1,
    },
    PciDeviceSpec {
        device: 24,
        function: 0,
        device_id: 0x2fd4,
    },
    PciDeviceSpec {
        device: 24,
        function: 1,
        device_id: 0x2fd5,
    },
];

pub const BROADWELL_IMC_CHANNELS: [PciDeviceSpec; 8] = [
    PciDeviceSpec {
        device: 20,
        function: 0,
        device_id: 0x6fb0,
    },
    PciDeviceSpec {
        device: 20,
        function: 1,
        device_id: 0x6fb1,
    },
    PciDeviceSpec {
        device: 21,
        function: 0,
        device_id: 0x6fb4,
    },
    PciDeviceSpec {
        device: 21,
        function: 1,
        device_id: 0x6fb5,
    },
    PciDeviceSpec {
        device: 23,
        function: 0,
        device_id: 0x6fd0,
    },
    PciDeviceSpec {
        device: 23,
        function: 1,
        device_id: 0x6fd1,
    },
    PciDeviceSpec {
        device: 24,
        function: 0,
        device_id: 0x6fd4,
    },
    PciDeviceSpec {
        device: 24,
        function: 1,
        device_id: 0x6fd5,
    },
];

pub fn irp_device_id(model: IntelServerCpuModel) -> Option<u16> {
    match model {
        IntelServerCpuModel::HaswellXeon => Some(HASWELL_IRP_DEVICE_ID),
        IntelServerCpuModel::BroadwellXeon => Some(BROADWELL_IRP_DEVICE_ID),
        _ => None,
    }
}

fn ubox_spec(model: IntelServerCpuModel) -> Option<UboxSpec> {
    match model {
        IntelServerCpuModel::HaswellXeon => Some(ubox::HASWELL_UBOX),
        IntelServerCpuModel::BroadwellXeon => Some(ubox::BROADWELL_UBOX),
        _ => None,
    }
}

pub fn irp_locations(model: IntelServerCpuModel) -> Result<Vec<IrpSocketLocation>, String> {
    let irp_device_id = irp_device_id(model)
        .ok_or_else(|| format!("HSX/BDX IRP collection is not supported for {model:?}"))?;
    let ubox_spec = ubox_spec(model)
        .ok_or_else(|| format!("HSX/BDX UBox mapping is not supported for {model:?}"))?;
    let irp_locations = crate::metal::pci::find_intel_devices_matching_device_id(irp_device_id)?;
    let node_map = UboxNodeMap::discover(ubox_spec, &cpu_package_ids()?)?;
    mapped_irp_locations(irp_device_id, &irp_locations, &node_map)
}

fn mapped_irp_locations(
    device_id: u16,
    locations: &[PciLocation],
    node_map: &UboxNodeMap,
) -> Result<Vec<IrpSocketLocation>, String> {
    for location in locations {
        if location.device != IRP_DEVICE || location.function != IRP_FUNCTION {
            return Err(format!(
                "discovered IRP device id 0x{device_id:x} at unexpected PCI address {location}; expected D{IRP_DEVICE}:F{IRP_FUNCTION}"
            ));
        }
    }

    let devices = node_map
        .socket_devices(locations, "IRP")
        .map_err(|error| format!("IRP device id 0x{device_id:x}: {error}"))?;
    Ok(devices
        .into_iter()
        .map(|(package_id, location)| IrpSocketLocation {
            location,
            package_id,
        })
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrpSocketLocation {
    pub location: PciLocation,
    pub package_id: u32,
}

fn cpu_package_ids() -> Result<Vec<u32>, String> {
    crate::metal::topology::cpu_topologies()?
        .iter()
        .map(|topology| {
            topology
                .level_id(TopologyLevelKind::Package)
                .ok_or_else(|| "CPU topology is missing package level".to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::ubox::tests::fake_node_map;

    fn irp(bus: u8) -> PciLocation {
        PciLocation {
            bus,
            device: 5,
            function: 6,
            group: 0,
        }
    }

    #[test]
    fn irp_uses_ubox_packages_even_when_the_bus_order_is_reversed() {
        let single = fake_node_map(ubox::HASWELL_UBOX, &[0xff], &[0], 0, &[0]).unwrap();
        assert_eq!(
            mapped_irp_locations(0x2f39, &[irp(0xff)], &single).unwrap(),
            [IrpSocketLocation {
                location: irp(0xff),
                package_id: 0
            }]
        );

        let map = fake_node_map(
            ubox::BROADWELL_UBOX,
            &[0x7f, 0xff],
            &[1, 0],
            0b001_000,
            &[0, 1],
        )
        .unwrap();
        for locations in [[irp(0x7f), irp(0xff)], [irp(0xff), irp(0x7f)]] {
            assert_eq!(
                mapped_irp_locations(0x6f39, &locations, &map).unwrap(),
                [
                    IrpSocketLocation {
                        location: irp(0xff),
                        package_id: 0
                    },
                    IrpSocketLocation {
                        location: irp(0x7f),
                        package_id: 1
                    },
                ]
            );
        }
    }

    #[test]
    fn irp_rejects_partial_duplicate_unmapped_and_misplaced_devices() {
        let map = fake_node_map(
            ubox::HASWELL_UBOX,
            &[0x7f, 0xff],
            &[1, 0],
            0b001_000,
            &[0, 1],
        )
        .unwrap();
        let reject =
            |locations: &[PciLocation]| mapped_irp_locations(0x2f39, locations, &map).unwrap_err();
        let partial = reject(&[irp(0x7f)]);
        assert!(
            partial.contains("IRP") && partial.contains("packages [1] for packages {0, 1}"),
            "{partial}"
        );
        assert!(reject(&[]).contains("0x2f39"));
        for duplicate in [irp(0x7f), irp(0x70)] {
            let error = reject(&[irp(0xff), irp(0x7f), duplicate]);
            assert!(
                error.contains("both map to package 1") && error.contains(&duplicate.to_string()),
                "{error}"
            );
        }
        let unmapped = PciLocation {
            group: 2,
            ..irp(0xff)
        };
        assert!(reject(&[irp(0x7f), irp(0xff), unmapped]).contains("0002:ff"));
        let misplaced = PciLocation {
            function: 5,
            ..irp(0xff)
        };
        assert!(reject(&[irp(0x7f), misplaced]).contains("0000:ff:05.5"));
    }

    #[test]
    fn selects_model_specific_irp_device_ids() {
        assert_eq!(
            irp_device_id(IntelServerCpuModel::HaswellXeon),
            Some(HASWELL_IRP_DEVICE_ID)
        );
        assert_eq!(
            irp_device_id(IntelServerCpuModel::BroadwellXeon),
            Some(BROADWELL_IRP_DEVICE_ID)
        );
        assert_eq!(irp_device_id(IntelServerCpuModel::SkylakeXeon), None);
    }
}
