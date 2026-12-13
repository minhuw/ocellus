use crate::metal::pci::PciDeviceSpec;

pub const IMC_CHANNELS: [PciDeviceSpec; 6] = [
    PciDeviceSpec {
        device: 10,
        function: 2,
        device_id: 0x2042,
    },
    PciDeviceSpec {
        device: 10,
        function: 6,
        device_id: 0x2046,
    },
    PciDeviceSpec {
        device: 11,
        function: 2,
        device_id: 0x204a,
    },
    PciDeviceSpec {
        device: 12,
        function: 2,
        device_id: 0x2042,
    },
    PciDeviceSpec {
        device: 12,
        function: 6,
        device_id: 0x2046,
    },
    PciDeviceSpec {
        device: 13,
        function: 2,
        device_id: 0x204a,
    },
];
