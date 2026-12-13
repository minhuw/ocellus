use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use crate::metal::topology::parse_cpu_list;
use crate::metal::ubox::UboxNodeMap;

const INTEL_VENDOR_ID: u16 = 0x8086;
const PCI_CONFIG_ROOT: &str = "/proc/bus/pci";
const PCI_SYSFS_ROOT: &str = "/sys/bus/pci/devices";
const PCI_VENDOR_DEVICE_OFFSET: u64 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciBus {
    pub bus: u8,
    pub group: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciDeviceSpec {
    pub device: u8,
    pub device_id: u16,
    pub function: u8,
}

impl PciDeviceSpec {
    pub fn location(self, bus: PciBus) -> PciLocation {
        PciLocation {
            bus: bus.bus,
            device: self.device,
            function: self.function,
            group: bus.group,
        }
    }

    pub fn verify_on_bus(self, bus: PciBus, vendor_device: u32) -> Result<(), String> {
        let (vendor, device) = split_ids(vendor_device);
        if (vendor, device) != (INTEL_VENDOR_ID, self.device_id) {
            return Err(format!(
                "PCI {} has {vendor:04x}:{device:04x}, expected Intel {INTEL_VENDOR_ID:04x}:{:04x}",
                self.location(bus),
                self.device_id
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciVendorDevice {
    pub device_id: u16,
    pub location: PciLocation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PciLocation {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub group: u16,
}

#[derive(Debug)]
pub struct PciDevice {
    file: File,
    location: PciLocation,
}

impl PciDevice {
    pub fn open(location: PciLocation) -> Result<Self, String> {
        Self::open_with_options(location, true)
    }

    pub fn read_u32(&self, offset: u64) -> Result<u32, String> {
        self.read_u32_raw(offset)
            .map_err(|error| format!("failed to read PCI {self} offset 0x{offset:x}: {error}"))
    }

    pub fn read_u64(&self, offset: u64) -> Result<u64, String> {
        self.read_u64_raw(offset)
            .map_err(|error| format!("failed to read PCI {self} offset 0x{offset:x}: {error}"))
    }

    pub fn write_u32(&self, offset: u64, value: u32) -> Result<(), String> {
        self.write_u32_raw(offset, value).map_err(|error| {
            format!("failed to write PCI {self} offset 0x{offset:x} value 0x{value:x}: {error}")
        })
    }

    pub fn open_readonly(location: PciLocation) -> Result<Self, String> {
        Self::open_with_options(location, false)
    }

    /// The bytes of config space the kernel exposes: 256, or 4096 with PCIe
    /// extended config space.
    pub fn config_size(&self) -> Result<u64, String> {
        self.file
            .metadata()
            .map(|metadata| metadata.len())
            .map_err(|error| format!("failed to read PCI {self} config space size: {error}"))
    }

    /// A device whose config space is `file`, for tests that must not touch PCI.
    #[cfg(test)]
    pub(crate) fn from_file(file: File, location: PciLocation) -> Self {
        Self { file, location }
    }

    fn open_with_options(location: PciLocation, write: bool) -> Result<Self, String> {
        Self::open_raw(location, write).map_err(|error| open_error(location, error))
    }

    fn open_raw(location: PciLocation, write: bool) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(write);
        let file = match options.open(pci_config_path(location)) {
            // Some kernels include the domain even for segment zero.
            Err(error) if location.group == 0 && error.kind() == io::ErrorKind::NotFound => options
                .open(format!(
                    "{PCI_CONFIG_ROOT}/0000:{:02x}/{:02x}.{:x}",
                    location.bus, location.device, location.function
                ))?,
            result => result?,
        };
        Ok(Self { file, location })
    }

    fn read_u32_raw(&self, offset: u64) -> io::Result<u32> {
        let mut bytes = [0_u8; 4];
        self.file.read_exact_at(&mut bytes, offset)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn read_u64_raw(&self, offset: u64) -> io::Result<u64> {
        let mut bytes = [0_u8; 8];
        self.file.read_exact_at(&mut bytes, offset)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn write_u32_raw(&self, offset: u64, value: u32) -> io::Result<()> {
        self.file.write_all_at(&value.to_le_bytes(), offset)
    }
}

impl fmt::Display for PciDevice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.location)
    }
}

impl fmt::Display for PciLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{:04x}:{:02x}:{:02x}.{}",
            self.group, self.bus, self.device, self.function
        )
    }
}

pub fn find_intel_device_matching_spec_on_bus(
    spec: PciDeviceSpec,
    bus: PciBus,
) -> Result<PciLocation, String> {
    probe_intel_device_matching_spec_on_bus(spec, bus)?.ok_or_else(|| {
        format!(
            "Intel PCI device 0x{:04x} is absent at {}",
            spec.device_id,
            spec.location(bus)
        )
    })
}

/// For a known bus and optional function. Only a missing function is absent.
/// A present device with a different identity is unsafe to program.
pub fn probe_intel_device_matching_spec_on_bus(
    spec: PciDeviceSpec,
    bus: PciBus,
) -> Result<Option<PciLocation>, String> {
    let location = spec.location(bus);
    let Some(ids) = vendor_device_id(location)? else {
        return Ok(None);
    };
    spec.verify_on_bus(bus, ids)?;
    Ok(Some(location))
}

pub fn find_intel_devices() -> Result<Vec<PciVendorDevice>, String> {
    let mut devices = Vec::new();

    scan_pci_devices(|location, vendor_device_id| {
        devices.push(PciVendorDevice {
            device_id: vendor_device_id,
            location,
        });
    })?;

    devices.sort_by_key(|device| {
        (
            device.location.group,
            device.location.bus,
            device.location.device,
            device.location.function,
            device.device_id,
        )
    });
    devices.dedup_by_key(|device| {
        (
            device.location.group,
            device.location.bus,
            device.location.device,
            device.location.function,
        )
    });
    Ok(devices)
}

pub fn find_intel_devices_matching_device_id(device_id: u16) -> Result<Vec<PciLocation>, String> {
    let mut locations = Vec::new();

    scan_pci_devices(|location, vendor_device_id| {
        if vendor_device_id == device_id {
            locations.push(location);
        }
    })?;

    sort_and_dedup_locations(&mut locations);
    Ok(locations)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImcSocketBus {
    pub bus: PciBus,
    pub package_id: u32,
}

/// The bus of each package's IMC channels, by package.
pub fn imc_socket_buses(
    channels: &[PciDeviceSpec],
    node_map: &UboxNodeMap,
) -> Result<Vec<ImcSocketBus>, String> {
    imc_socket_buses_with(
        channels,
        node_map,
        pci_buses()?.into_iter().map(|(bus, _)| bus),
        vendor_device_id,
    )
}

fn imc_socket_buses_with(
    channels: &[PciDeviceSpec],
    node_map: &UboxNodeMap,
    buses: impl IntoIterator<Item = PciBus>,
    mut probe: impl FnMut(PciLocation) -> Result<Option<u32>, String>,
) -> Result<Vec<ImcSocketBus>, String> {
    let mut locations = Vec::new();
    for bus in buses {
        locations.extend(matching_locations_on_bus(bus, channels, &mut probe)?);
    }

    // Keep one representative per segment and bus for the UBOX package checks.
    sort_and_dedup_locations(&mut locations);
    locations.dedup_by_key(|location| (location.group, location.bus));
    let socket_devices = node_map.socket_devices(&locations, "IMC")?;

    Ok(socket_devices
        .into_iter()
        .map(|(package_id, location)| ImcSocketBus {
            bus: PciBus {
                bus: location.bus,
                group: location.group,
            },
            package_id,
        })
        .collect())
}

// During a search across all buses the same address can legitimately hold
// an unrelated device. Check every candidate, including later channels.
fn matching_locations_on_bus(
    bus: PciBus,
    specs: &[PciDeviceSpec],
    mut probe: impl FnMut(PciLocation) -> Result<Option<u32>, String>,
) -> Result<Vec<PciLocation>, String> {
    let mut locations = Vec::new();
    for &spec in specs {
        let location = spec.location(bus);
        if let Some(ids) = probe(location)?
            && split_ids(ids) == (INTEL_VENDOR_ID, spec.device_id)
        {
            locations.push(location);
        }
    }
    Ok(locations)
}

pub fn local_cpus(location: PciLocation) -> Result<Vec<u32>, String> {
    let path = pci_sysfs_path(location).join("local_cpulist");
    let cpulist = std::fs::read_to_string(&path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    parse_cpu_list(&cpulist).map_err(|error| {
        format!(
            "failed to parse {} value {cpulist:?}: {error}",
            path.display()
        )
    })
}

impl fmt::Display for PciBus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:04x}:{:02x}", self.group, self.bus)
    }
}

fn pci_buses() -> Result<Vec<(PciBus, PathBuf)>, String> {
    let mut buses = Vec::new();
    for entry in std::fs::read_dir(PCI_CONFIG_ROOT)
        .map_err(|error| format!("failed to read {PCI_CONFIG_ROOT}: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("failed to read {PCI_CONFIG_ROOT} entry: {error}"))?;
        if let Some(bus) = parse_pci_bus_dir(&entry.file_name())
            && entry
                .file_type()
                .map_err(|error| {
                    format!(
                        "failed to read PCI entry type at {}: {error}",
                        entry.path().display()
                    )
                })?
                .is_dir()
        {
            buses.push((bus, entry.path()));
        }
    }
    Ok(buses)
}

fn scan_pci_devices(mut on_intel_device: impl FnMut(PciLocation, u16)) -> Result<(), String> {
    for (bus, path) in pci_buses()? {
        for device_entry in std::fs::read_dir(&path).map_err(|error| {
            format!(
                "failed to read PCI bus directory {}: {error}",
                path.display()
            )
        })? {
            let device_entry = device_entry.map_err(|error| {
                format!(
                    "failed to read PCI bus directory {} entry: {error}",
                    path.display()
                )
            })?;
            if !device_entry
                .file_type()
                .map_err(|error| {
                    format!(
                        "failed to read PCI device entry type at {}: {error}",
                        device_entry.path().display()
                    )
                })?
                .is_file()
            {
                continue;
            }

            let Some((device, function)) = parse_pci_device_file(&device_entry.file_name()) else {
                continue;
            };

            let location = PciLocation {
                bus: bus.bus,
                device,
                function,
                group: bus.group,
            };

            let ids = vendor_device_id(location)?
                .ok_or_else(|| format!("PCI {location} disappeared during enumeration"))?;
            let (vendor_id, device_id) = split_ids(ids);
            if vendor_id == INTEL_VENDOR_ID {
                on_intel_device(location, device_id);
            }
        }
    }

    Ok(())
}

fn sort_and_dedup_locations(locations: &mut Vec<PciLocation>) {
    locations.sort_by_key(|location| {
        (
            location.group,
            location.bus,
            location.device,
            location.function,
        )
    });
    locations.dedup_by_key(|location| {
        (
            location.group,
            location.bus,
            location.device,
            location.function,
        )
    });
}

fn open_error(location: PciLocation, error: io::Error) -> String {
    format!("failed to open PCI {location} under {PCI_CONFIG_ROOT}: {error}")
}

fn split_ids(ids: u32) -> (u16, u16) {
    (ids as u16, (ids >> 16) as u16)
}

/// The vendor/device dword, or None if the PCI function does not exist.
pub fn vendor_device_id(location: PciLocation) -> Result<Option<u32>, String> {
    read_identity(location, PciDevice::open_raw(location, false), |device| {
        device.read_u32_raw(PCI_VENDOR_DEVICE_OFFSET)
    })
}

fn read_identity<D>(
    location: PciLocation,
    opened: io::Result<D>,
    read: impl FnOnce(D) -> io::Result<u32>,
) -> Result<Option<u32>, String> {
    let device = match opened {
        Ok(device) => device,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(open_error(location, error)),
    };
    let ids = read(device).map_err(|error| {
        format!("failed to read PCI {location} vendor/device ID at offset 0x0: {error}")
    })?;
    if ids == u32::MAX {
        return Err(format!(
            "PCI {location} returned all ones for its vendor/device ID at offset 0x0"
        ));
    }
    Ok(Some(ids))
}

fn parse_pci_bus_dir(name: &std::ffi::OsStr) -> Option<PciBus> {
    let name = name.to_str()?;
    let (group, bus) = match name.split_once(':') {
        Some((group, bus)) => (u16::from_str_radix(group, 16).ok()?, bus),
        None => (0, name),
    };

    Some(PciBus {
        bus: u8::from_str_radix(bus, 16).ok()?,
        group,
    })
}

fn parse_pci_device_file(name: &std::ffi::OsStr) -> Option<(u8, u8)> {
    let name = name.to_str()?;
    let (device, function) = name.split_once('.')?;

    Some((
        u8::from_str_radix(device, 16).ok()?,
        u8::from_str_radix(function, 16).ok()?,
    ))
}

fn pci_config_path(location: PciLocation) -> PathBuf {
    let mut path = PathBuf::from(PCI_CONFIG_ROOT);

    if location.group == 0 {
        path.push(format!("{:02x}", location.bus));
    } else {
        path.push(format!("{:04x}:{:02x}", location.group, location.bus));
    }
    path.push(format!("{:02x}.{:x}", location.device, location.function));

    path
}

fn pci_sysfs_path(location: PciLocation) -> PathBuf {
    PathBuf::from(PCI_SYSFS_ROOT).join(location.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::arch::skx::pci::IMC_CHANNELS;
    use crate::metal::ubox::{SKYLAKE_UBOX, tests::fake_node_map};

    const BUS: PciBus = PciBus {
        group: 1,
        bus: 0x7f,
    };
    const CHANNEL: PciDeviceSpec = PciDeviceSpec {
        device: 20,
        function: 0,
        device_id: 0x2fb0,
    };

    #[test]
    fn only_a_missing_function_is_an_absent_probe() {
        let location = CHANNEL.location(BUS);
        let open_error = |kind| {
            read_identity(
                location,
                Err::<(), _>(io::Error::from(kind)),
                |_| unreachable!(),
            )
        };
        assert_eq!(open_error(io::ErrorKind::NotFound), Ok(None));
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::Other] {
            let error = open_error(kind).unwrap_err();
            assert!(
                error.contains("open PCI 0001:7f:14.0")
                    && error.contains(&io::Error::from(kind).to_string()),
                "{error}"
            );
        }
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::PermissionDenied,
        ] {
            let error =
                read_identity(location, Ok(()), |_| Err(io::Error::from(kind))).unwrap_err();
            assert!(
                error.contains("read PCI 0001:7f:14.0")
                    && error.contains("offset 0x0")
                    && error.contains(&io::Error::from(kind).to_string()),
                "{error}"
            );
        }
        assert!(read_identity(location, Ok(()), |_| Ok(u32::MAX)).is_err());
        assert_eq!(
            read_identity(location, Ok(()), |_| Ok(0x2fb0_8086)),
            Ok(Some(0x2fb0_8086))
        );
    }

    #[test]
    fn scans_later_channels_and_propagates_their_read_errors() {
        let second = PciDeviceSpec {
            function: 1,
            device_id: 0x2fb1,
            ..CHANNEL
        };
        let specs = [CHANNEL, second];
        let matches = matching_locations_on_bus(BUS, &specs, |location| {
            Ok(Some(if location.function == 0 {
                0x2fb0_8086
            } else {
                0x2fb1_8086
            }))
        })
        .unwrap();
        assert_eq!(matches, [CHANNEL.location(BUS), second.location(BUS)]);
        for other in [None, Some(0x2fb0_1234), Some(0x6fb0_8086)] {
            assert!(
                matching_locations_on_bus(BUS, &specs, |_| Ok(other))
                    .unwrap()
                    .is_empty()
            );
        }
        let error = matching_locations_on_bus(BUS, &specs, |location| {
            read_identity(location, Ok(()), |_| match location.function {
                0 => Ok(0x2fb0_8086),
                _ => Err(io::Error::other("injected I/O failure")),
            })
        })
        .unwrap_err();
        assert!(
            error.contains("0001:7f:14.1") && error.contains("injected I/O failure"),
            "{error}"
        );
    }

    fn bus(bus: u8) -> PciBus {
        PciBus { group: 0, bus }
    }

    fn skx_channel(location: PciLocation) -> Option<u32> {
        match (location.device, location.function) {
            (10 | 12, 2) => Some(0x2042_8086),
            (10 | 12, 6) => Some(0x2046_8086),
            (11 | 13, 2) => Some(0x204a_8086),
            _ => None,
        }
    }

    #[test]
    fn skx_rejects_an_extra_bus_matching_only_the_second_channel() {
        let map = fake_node_map(SKYLAKE_UBOX, &[0x10], &[0], 0, &[0]).unwrap();
        let scan = |second_channel: Result<Option<u32>, String>| {
            imc_socket_buses_with(
                &IMC_CHANNELS,
                &map,
                [bus(0x10), bus(0x11)],
                |location| match (location.bus, location.device, location.function) {
                    (0x10, _, _) => Ok(skx_channel(location)),
                    (0x11, 10, 6) => second_channel.clone(),
                    _ => Ok(None),
                },
            )
        };
        let error = scan(Ok(Some(0x2046_8086))).unwrap_err();
        assert!(
            error.contains("0000:10:0a.2")
                && error.contains("0000:11:0a.6")
                && error.contains("both map to package 0"),
            "{error}"
        );
        assert_eq!(scan(Ok(None)).unwrap().len(), 1);
        let failure = "failed to read PCI 0000:11:0a.6".to_string();
        assert_eq!(scan(Err(failure.clone())), Err(failure));
    }

    #[test]
    fn skx_groups_six_channels_per_bus_in_ubox_package_order() {
        let single = fake_node_map(SKYLAKE_UBOX, &[0x10], &[0], 0, &[0]).unwrap();
        let mut probes = Vec::new();
        let sockets = imc_socket_buses_with(&IMC_CHANNELS, &single, [bus(0x10)], |location| {
            probes.push((location.device, location.function));
            Ok(skx_channel(location))
        })
        .unwrap();
        assert_eq!(
            probes,
            [(10, 2), (10, 6), (11, 2), (12, 2), (12, 6), (13, 2)]
        );
        let socket = |package_id, id| ImcSocketBus {
            bus: bus(id),
            package_id,
        };
        assert_eq!(sockets, [socket(0, 0x10)]);

        let map = fake_node_map(SKYLAKE_UBOX, &[0, 0x80], &[1, 0], 0b001_000, &[0, 1]).unwrap();
        let scan = |buses: &[PciBus]| {
            imc_socket_buses_with(&IMC_CHANNELS, &map, buses.iter().copied(), |location| {
                Ok(skx_channel(location))
            })
        };
        for buses in [[bus(0x10), bus(0x90)], [bus(0x90), bus(0x10)]] {
            assert_eq!(scan(&buses).unwrap(), [socket(0, 0x90), socket(1, 0x10)]);
        }
        let error = scan(&[bus(0x10)]).unwrap_err();
        assert!(
            error.contains("packages [1] for packages {0, 1}"),
            "{error}"
        );
    }

    #[test]
    fn builds_zero_group_pci_path() {
        assert_eq!(
            pci_config_path(PciLocation {
                bus: 0x7f,
                device: 0x0a,
                function: 2,
                group: 0,
            }),
            PathBuf::from("/proc/bus/pci/7f/0a.2")
        );
    }

    #[test]
    fn builds_non_zero_group_pci_path() {
        assert_eq!(
            pci_config_path(PciLocation {
                bus: 0xff,
                device: 0x0d,
                function: 6,
                group: 1,
            }),
            PathBuf::from("/proc/bus/pci/0001:ff/0d.6")
        );
    }

    #[test]
    fn builds_pci_sysfs_path() {
        assert_eq!(
            pci_sysfs_path(PciLocation {
                bus: 0xff,
                device: 0x0d,
                function: 6,
                group: 1,
            }),
            PathBuf::from("/sys/bus/pci/devices/0001:ff:0d.6")
        );
    }

    #[test]
    fn parses_pci_bus_directory_names() {
        assert_eq!(
            parse_pci_bus_dir(std::ffi::OsStr::new("7f")),
            Some(PciBus {
                bus: 0x7f,
                group: 0,
            })
        );
        assert_eq!(
            parse_pci_bus_dir(std::ffi::OsStr::new("0001:ff")),
            Some(PciBus {
                bus: 0xff,
                group: 1,
            })
        );
        assert_eq!(parse_pci_bus_dir(std::ffi::OsStr::new("devices")), None);
    }

    #[test]
    fn parses_pci_device_file_names() {
        assert_eq!(
            parse_pci_device_file(std::ffi::OsStr::new("05.6")),
            Some((5, 6))
        );
        assert_eq!(
            parse_pci_device_file(std::ffi::OsStr::new("1f.3")),
            Some((0x1f, 3))
        );
        assert_eq!(parse_pci_device_file(std::ffi::OsStr::new("devices")), None);
    }
}
