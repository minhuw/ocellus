use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use crate::arch::Architecture;
use crate::metal;
use crate::metal::pci::{PciDevice, PciLocation};
use crate::metal::topology::{CpuTopology, TopologyLevelKind};
use crate::metal::ubox::{UboxNodeMap, UboxSpec};
use crate::metrics::irp::controls::{
    IRP_COUNTER_COUNT, PciEventGroup, PciPackage, PciUnit, probe_writable_pci, program_packages,
};
use crate::metrics::irp::sampling::{EventSpec, Schedule};
use crate::metrics::irp::{EventMeasurement, record_events, registration};
use crate::metrics::uncore::snb::SnbArchitecture as SnbIrpArchitecture;
use crate::metrics::uncore::timing::measure_units;

const IRP_COUNTER_OFFSETS: [u64; IRP_COUNTER_COUNT] = [0xa0, 0xb0, 0xb8, 0xc0];

type SnbIrpPackage = PciPackage<SnbIrpScope>;
type SnbIrpEventGroup = PciEventGroup<SnbIrpEventKind>;
type SnbIrpEventSpec = EventSpec<SnbIrpEventKind>;
const DISABLED: SnbIrpEventSpec = SnbIrpEventSpec::sum(SnbIrpEventKind::Disabled, 0, 0);

const SNB_IRP_EVENT_GROUPS: [SnbIrpEventGroup; 2] = [
    SnbIrpEventGroup {
        events: [
            SnbIrpEventSpec::sum(SnbIrpEventKind::PcieInboundReads, 0x15, 0x01),
            SnbIrpEventSpec::sum(SnbIrpEventKind::PcieInboundWrites, 0x15, 0x02),
            SnbIrpEventSpec::sum(SnbIrpEventKind::LostOwnership, 0x16, 0x01),
            SnbIrpEventSpec::sum(SnbIrpEventKind::Clockticks, 0x00, 0x00),
        ],
    },
    SnbIrpEventGroup {
        events: [
            SnbIrpEventSpec::sum(SnbIrpEventKind::TotalIrpOccupancy, 0x12, 0x01),
            DISABLED,
            DISABLED,
            DISABLED,
        ],
    },
];

impl SnbIrpArchitecture {
    fn irp_unit(self, device: PciDevice) -> PciUnit {
        PciUnit {
            device,
            counters: &IRP_COUNTER_OFFSETS,
            freeze: self.unit_freeze(),
            freeze_and_reset: self.unit_freeze_and_reset(),
            unfreeze: self.unit_unfreeze(),
        }
    }

    const fn irp_device_id(self) -> u16 {
        match self {
            Self::Ivb => 0x0e39,
            Self::Snb => 0x3c40,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct SnbIrpScope {
    pub package_id: u32,
}

impl SnbIrpScope {
    fn from_topology(topology: &CpuTopology) -> Result<Self, String> {
        Ok(Self {
            package_id: topology
                .level_id(TopologyLevelKind::Package)
                .ok_or_else(|| "CPU topology is missing package level".to_string())?,
        })
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct SnbIrpScopeMetrics {
    pub frequency_hz: f64,
    pub io_write_conflict_ratio: f64,
    pub pcie_inbound_reads_per_second: f64,
    pub pcie_inbound_writes_per_second: f64,
    #[serde(flatten)]
    pub scope: SnbIrpScope,
    pub total_irp_occupancy_entries: f64,
}

impl SnbIrpScopeMetrics {
    fn from_measurements(
        scope: SnbIrpScope,
        measurements: &BTreeMap<SnbIrpEventKind, EventMeasurement>,
    ) -> Result<Self, String> {
        let clockticks = required_measurement(measurements, SnbIrpEventKind::Clockticks)?;
        let lost_ownership = required_measurement(measurements, SnbIrpEventKind::LostOwnership)?;
        let pcie_inbound_reads =
            required_measurement(measurements, SnbIrpEventKind::PcieInboundReads)?;
        let pcie_inbound_writes =
            required_measurement(measurements, SnbIrpEventKind::PcieInboundWrites)?;
        let total_irp_occupancy =
            required_measurement(measurements, SnbIrpEventKind::TotalIrpOccupancy)?;

        Ok(Self {
            frequency_hz: clockticks.rate(),
            io_write_conflict_ratio: lost_ownership.ratio_to(pcie_inbound_writes),
            pcie_inbound_reads_per_second: pcie_inbound_reads.rate(),
            pcie_inbound_writes_per_second: pcie_inbound_writes.rate(),
            scope,
            total_irp_occupancy_entries: total_irp_occupancy.ratio_to(clockticks),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SnbIrpMetrics {
    pub scopes: Vec<SnbIrpScopeMetrics>,
}

impl SnbIrpMetrics {
    fn from_measurements(
        measurements: BTreeMap<SnbIrpScope, BTreeMap<SnbIrpEventKind, EventMeasurement>>,
    ) -> Result<Self, String> {
        let mut scopes = Vec::with_capacity(measurements.len());

        for (scope, scope_measurements) in measurements {
            scopes.push(SnbIrpScopeMetrics::from_measurements(
                scope,
                &scope_measurements,
            )?);
        }

        Ok(Self { scopes })
    }
}

#[derive(Debug)]
pub struct SnbIrpCollector {
    architecture: SnbIrpArchitecture,
    schedule: Schedule<SnbIrpEventGroup>,
    packages: Vec<SnbIrpPackage>,
}

impl SnbIrpCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        let architecture = SnbIrpArchitecture::from_model(model).ok_or_else(|| {
            format!("Sandy/Ivy Bridge-EP IRP collection is not supported for {model:?}")
        })?;
        let packages = discover_packages(architecture)?;
        probe_writable_pci(&packages)?;

        Ok(Self {
            architecture,
            schedule: Schedule::new(&SNB_IRP_EVENT_GROUPS),
            packages,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SnbIrpMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} IRP measure interval must be non-zero",
                self.architecture.name()
            ));
        }

        let mut measurements = BTreeMap::new();
        let packages = &self.packages;

        for (group, duration) in self.schedule.slices(interval) {
            program_packages(packages, group, SnbIrpEventKind::Disabled)?;
            let running = measure_units(
                packages,
                duration,
                |package| package.unit.unfreeze(),
                |package| package.unit.freeze(),
            )
            .await?;
            for (package, time) in packages.iter().zip(running) {
                let counters = package.unit.read()?;
                let events = group.events.into_iter().map(|event| event.kind);
                record_events(
                    measurements.entry(package.scope).or_default(),
                    events
                        .zip(counters)
                        .filter(|(kind, _)| *kind != SnbIrpEventKind::Disabled),
                    interval,
                    time,
                );
            }
        }

        self.schedule.rotate();

        SnbIrpMetrics::from_measurements(measurements)
    }
}

#[derive(Debug)]
pub struct SnbIrpPrometheusMetrics {
    frequency_hz: Family<SnbIrpScopeLabels, Gauge<f64, AtomicU64>>,
    io_write_conflict_ratio: Family<SnbIrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_inbound_reads_per_second: Family<SnbIrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_inbound_writes_per_second: Family<SnbIrpScopeLabels, Gauge<f64, AtomicU64>>,
    total_irp_occupancy_entries: Family<SnbIrpScopeLabels, Gauge<f64, AtomicU64>>,
}

impl SnbIrpPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            frequency_hz: registration::FREQUENCY.register(registry),
            io_write_conflict_ratio: registration::LOST_OWNERSHIP.register(registry),
            pcie_inbound_reads_per_second: registration::INBOUND_READS.register(registry),
            pcie_inbound_writes_per_second: registration::INBOUND_WRITES.register(registry),
            total_irp_occupancy_entries: registration::TOTAL_OCCUPANCY.register(registry),
        }
    }

    pub fn update(&self, metrics: SnbIrpMetrics) {
        for scope in metrics.scopes {
            let labels = SnbIrpScopeLabels::from_scope(scope.scope);

            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.io_write_conflict_ratio
                .get_or_create(&labels)
                .set(scope.io_write_conflict_ratio);
            self.pcie_inbound_reads_per_second
                .get_or_create(&labels)
                .set(scope.pcie_inbound_reads_per_second);
            self.pcie_inbound_writes_per_second
                .get_or_create(&labels)
                .set(scope.pcie_inbound_writes_per_second);
            self.total_irp_occupancy_entries
                .get_or_create(&labels)
                .set(scope.total_irp_occupancy_entries);
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct SnbIrpScopeLabels {
    package: String,
}

impl SnbIrpScopeLabels {
    fn from_scope(scope: SnbIrpScope) -> Self {
        Self {
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SnbIrpEventKind {
    Clockticks,
    Disabled,
    LostOwnership,
    PcieInboundReads,
    PcieInboundWrites,
    TotalIrpOccupancy,
}

fn discover_packages(architecture: SnbIrpArchitecture) -> Result<Vec<SnbIrpPackage>, String> {
    let scopes = irp_scopes()?;
    let locations =
        metal::pci::find_intel_devices_matching_device_id(architecture.irp_device_id())?;
    irp_locations(architecture, &scopes, &locations, UboxNodeMap::discover)?
        .into_iter()
        .map(|(package_id, location)| {
            Ok(SnbIrpPackage {
                scope: SnbIrpScope { package_id },
                unit: architecture.irp_unit(PciDevice::open(location)?),
            })
        })
        .collect()
}

fn irp_locations(
    architecture: SnbIrpArchitecture,
    scopes: &[SnbIrpScope],
    locations: &[PciLocation],
    discover: impl FnOnce(UboxSpec, &[u32]) -> Result<UboxNodeMap, String>,
) -> Result<BTreeMap<u32, PciLocation>, String> {
    let packages = scopes
        .iter()
        .map(|scope| scope.package_id)
        .collect::<Vec<_>>();
    discover(architecture.ubox(), &packages)
        .and_then(|map| map.socket_devices(locations, "IRP"))
        .map_err(|error| {
            format!(
                "{} IRP device ID 0x{:04x}: {error}",
                architecture.name(),
                architecture.irp_device_id()
            )
        })
}

fn irp_scopes() -> Result<Vec<SnbIrpScope>, String> {
    let mut scopes = BTreeMap::new();

    for topology in metal::topology::cpu_topologies()? {
        scopes
            .entry(SnbIrpScope::from_topology(&topology)?)
            .or_insert(topology.cpu);
    }

    if scopes.is_empty() {
        return Err("failed to discover any Sandy/Ivy Bridge-EP IRP scopes".to_string());
    }

    Ok(scopes.into_keys().collect())
}

fn required_measurement(
    measurements: &BTreeMap<SnbIrpEventKind, EventMeasurement>,
    kind: SnbIrpEventKind,
) -> Result<&EventMeasurement, String> {
    measurements
        .get(&kind)
        .ok_or_else(|| format!("Sandy/Ivy Bridge-EP IRP measurement {kind:?} is missing"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::ubox;
    use crate::metrics::irp::controls::{
        IRP_CONTROL_OFFSETS, IRP_UNIT_CONTROL_OFFSET, mask_irp_counter, test_device,
    };

    #[test]
    fn computes_snb_irp_metrics() {
        let scope = SnbIrpScope { package_id: 0 };
        let metrics = SnbIrpMetrics::from_measurements(BTreeMap::from([(
            scope,
            BTreeMap::from([
                measurement(SnbIrpEventKind::Clockticks, 1_000, 100),
                measurement(SnbIrpEventKind::LostOwnership, 150, 100),
                measurement(SnbIrpEventKind::PcieInboundReads, 250, 100),
                measurement(SnbIrpEventKind::PcieInboundWrites, 600, 100),
                measurement(SnbIrpEventKind::TotalIrpOccupancy, 500, 100),
            ]),
        )]))
        .unwrap();

        let scope_metrics = metrics.scopes[0];
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(scope_metrics.io_write_conflict_ratio, 0.25);
        assert_eq!(scope_metrics.pcie_inbound_reads_per_second, 2_500.0);
        assert_eq!(scope_metrics.pcie_inbound_writes_per_second, 6_000.0);
        assert_eq!(scope_metrics.total_irp_occupancy_entries, 0.5);
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector(SnbIrpArchitecture::Snb);

        assert_eq!(
            collector.schedule.scheduled_groups(Duration::from_secs(1)),
            SNB_IRP_EVENT_GROUPS
                .into_iter()
                .chain(SNB_IRP_EVENT_GROUPS)
                .chain(SNB_IRP_EVENT_GROUPS)
                .chain(SNB_IRP_EVENT_GROUPS)
                .chain(SNB_IRP_EVENT_GROUPS)
                .collect::<Vec<_>>()
        );

        collector.schedule.rotate();
        let mut expected = SNB_IRP_EVENT_GROUPS.to_vec();
        expected.rotate_left(1);
        assert_eq!(
            collector
                .schedule
                .scheduled_groups(Duration::from_millis(100)),
            expected
        );
    }

    #[test]
    fn uses_documented_snb_ivb_irp_event_encodings() {
        assert_event(SnbIrpEventKind::Clockticks, 0x00, 0x00);
        assert_event(SnbIrpEventKind::PcieInboundReads, 0x15, 0x01);
        assert_event(SnbIrpEventKind::PcieInboundWrites, 0x15, 0x02);
        assert_event(SnbIrpEventKind::LostOwnership, 0x16, 0x01);
        assert_event(SnbIrpEventKind::TotalIrpOccupancy, 0x12, 0x01);
    }

    #[test]
    fn uses_snb_ivb_irp_device_ids() {
        assert_eq!(SnbIrpArchitecture::Snb.irp_device_id(), 0x3c40);
        assert_eq!(SnbIrpArchitecture::Ivb.irp_device_id(), 0x0e39);
        assert_eq!(SnbIrpArchitecture::Snb.ubox().device_id, 0x3ce0);
        assert_eq!(SnbIrpArchitecture::Ivb.ubox().device_id, 0x0e1e);
    }

    #[test]
    fn encodes_snb_ivb_unit_control_values() {
        assert_eq!(SnbIrpArchitecture::Snb.unit_freeze(), 0x10100);
        assert_eq!(SnbIrpArchitecture::Snb.unit_freeze_and_reset(), 0x10103);
        assert_eq!(SnbIrpArchitecture::Snb.unit_unfreeze(), 0x10000);
        assert_eq!(SnbIrpArchitecture::Ivb.unit_freeze(), 0x100);
        assert_eq!(SnbIrpArchitecture::Ivb.unit_freeze_and_reset(), 0x103);
        assert_eq!(SnbIrpArchitecture::Ivb.unit_unfreeze(), 0);
    }

    #[test]
    fn uses_snb_ivb_irp_pci_address_map() {
        assert_eq!(IRP_UNIT_CONTROL_OFFSET, 0xf4);
        assert_eq!(IRP_CONTROL_OFFSETS, [0xd8, 0xdc, 0xe0, 0xe4]);
        assert_eq!(IRP_COUNTER_OFFSETS, [0xa0, 0xb0, 0xb8, 0xc0]);
    }

    #[test]
    fn default_occupancy_clears_disabled_slots_in_control_order() {
        assert_eq!(
            SNB_IRP_EVENT_GROUPS[1]
                .writes(SnbIrpEventKind::Disabled)
                .collect::<Vec<_>>(),
            [(0xd8, 0x52_0112), (0xdc, 0), (0xe0, 0), (0xe4, 0)]
        );
    }

    #[test]
    fn programs_snb_ivb_groups_and_reads_the_sparse_counter_map() {
        let mut space = [0xff; 0x100];
        for (offset, value) in [(0xa0, 1_u64), (0xb0, 2), (0xb8, 3), (0xc0, 1 << 47)] {
            space[offset..offset + 8].copy_from_slice(&(value | (1 << 48)).to_le_bytes());
        }
        for (arch, freeze, reset, unfreeze) in [
            (SnbIrpArchitecture::Snb, 0x1_0100, 0x1_0103, 0x1_0000),
            (SnbIrpArchitecture::Ivb, 0x100, 0x103, 0),
        ] {
            let packages = [SnbIrpPackage {
                scope: SnbIrpScope { package_id: 0 },
                unit: arch.irp_unit(test_device(&space, true)),
            }];
            let unit = &packages[0].unit;
            let controls = || [0xd8, 0xdc, 0xe0, 0xe4].map(|o| unit.device.read_u32(o).unwrap());
            probe_writable_pci(&packages).unwrap();
            assert_eq!(unit.device.read_u32(0xf4), Ok(freeze));
            let [traffic, occupancy] = SNB_IRP_EVENT_GROUPS;
            program_packages(&packages, traffic, SnbIrpEventKind::Disabled).unwrap();
            assert_eq!(unit.device.read_u32(0xf4), Ok(reset));
            assert_eq!(controls(), [0x52_0115, 0x52_0215, 0x52_0116, 0x52_0000]);
            unit.unfreeze().unwrap();
            assert_eq!(unit.device.read_u32(0xf4), Ok(unfreeze));
            unit.freeze().unwrap();
            assert_eq!(unit.read(), Ok([1, 2, 3, 1 << 47]));
            program_packages(&packages, occupancy, SnbIrpEventKind::Disabled).unwrap();
            assert_eq!(controls(), [0x52_0112, 0, 0, 0]);
        }
    }

    #[test]
    fn maps_irps_to_sparse_packages_independently_of_pci_order() {
        let irp = |bus| PciLocation {
            bus,
            group: 0,
            device: 5,
            function: 6,
        };
        let scopes = [0, 2].map(|package_id| SnbIrpScope { package_id });
        for architecture in [SnbIrpArchitecture::Snb, SnbIrpArchitecture::Ivb] {
            let map = |locations: &[PciLocation]| {
                irp_locations(architecture, &scopes, locations, |spec, packages| {
                    ubox::tests::fake_node_map(
                        spec,
                        &[0x7f, 0xff],
                        &[2, 0],
                        0b010_001_000,
                        packages,
                    )
                })
            };
            for locations in [[irp(0x70), irp(0xff)], [irp(0xff), irp(0x70)]] {
                assert_eq!(
                    map(&locations),
                    Ok(BTreeMap::from([(0, irp(0xff)), (2, irp(0x70))]))
                );
            }
            assert!(
                map(&[irp(0x70)])
                    .unwrap_err()
                    .contains("packages [2] for packages {0, 2}")
            );
            assert!(
                map(&[irp(0x70), irp(0x7f)])
                    .unwrap_err()
                    .contains("both map to package 2")
            );
            let other = PciLocation {
                group: 1,
                ..irp(0xff)
            };
            assert!(map(&[irp(0x70), other]).unwrap_err().contains("0001:ff"));
        }
    }

    #[test]
    fn never_falls_back_to_irp_order_on_ubox_failure() {
        let scopes = [0, 1].map(|package_id| SnbIrpScope { package_id });
        let locations = [0x7f, 0xff].map(|bus| PciLocation {
            bus,
            group: 0,
            device: 5,
            function: 6,
        });
        let map = |buses: &[u8], nodes: &[u32]| {
            irp_locations(
                SnbIrpArchitecture::Ivb,
                &scopes,
                &locations,
                |spec, packages| {
                    ubox::tests::fake_node_map(spec, buses, nodes, 0b010_001_000, packages)
                },
            )
        };
        let buses = [0x7f, 0xff];
        assert_eq!(
            map(&buses, &[0, 1]),
            Ok(BTreeMap::from([(0, locations[0]), (1, locations[1])]))
        );
        for (uboxes, nodes, reason) in [
            (&buses[..1], &[0][..], "CPUs are on packages {0, 1}"),
            (&buses, &[0], "0000:ff:08.2 offset 0x40"),
            (&buses, &[0, 0], "both map to package 0"),
            (&buses, &[0, 2], "CPUs are on packages {0, 1}"),
            (&buses, &[0, 3], "node id 3 is not in its node id map"),
        ] {
            let error = map(uboxes, nodes).unwrap_err();
            assert!(error.contains("IRP") && error.contains(reason), "{error}");
        }
    }

    #[test]
    fn wraps_48_bit_counters() {
        assert_eq!(mask_irp_counter((1_u64 << 50) | 7), 7);
    }

    fn assert_event(kind: SnbIrpEventKind, event: u8, umask: u8) {
        let event_spec = SNB_IRP_EVENT_GROUPS
            .iter()
            .flat_map(|group| group.events)
            .find(|event_spec| event_spec.kind == kind)
            .unwrap();

        assert_eq!(event_spec.event, event);
        assert_eq!(event_spec.umask, umask);
    }

    fn measurement(
        kind: SnbIrpEventKind,
        value: u64,
        milliseconds: u64,
    ) -> (SnbIrpEventKind, EventMeasurement) {
        (
            kind,
            EventMeasurement {
                enabled: Duration::from_millis(milliseconds),
                running: Duration::from_millis(milliseconds),
                value,
            },
        )
    }

    fn test_collector(architecture: SnbIrpArchitecture) -> SnbIrpCollector {
        SnbIrpCollector {
            architecture,
            schedule: Schedule::new(&SNB_IRP_EVENT_GROUPS),
            packages: Vec::new(),
        }
    }
}
