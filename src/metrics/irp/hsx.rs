use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal;
use crate::metal::arch::skx::pmon;
use crate::metal::pci::PciDevice;
use crate::metrics::irp::controls::{
    IRP_CONTROL_OFFSETS, IRP_COUNTER_COUNT, IRP_UNIT_CONTROL_OFFSET, PciEventGroup, PciPackage,
    PciUnit, mask_irp_counter, probe_writable_pci,
};
use crate::metrics::irp::sampling::{EventSpec, Schedule};
use crate::metrics::irp::{EventMeasurement, registration, required_measurement};
use crate::metrics::uncore::config::{
    ConfigSlice, ConfigTarget, ConfigTopology, UnitReading, check_group_targets, check_pci_slots,
    config_schedule, config_targets, dword_writes, fold_timed_readings,
};
use crate::metrics::uncore::hsx::{HsxUncoreScope, read_counter_dwords};
use crate::metrics::uncore::timing::measure_units;
use crate::metrics::uncore::write_pci;
use crate::pmu_config::types::{
    BoxType, CountAccumulator, CounterSlot, PmuConfig, ProgrammedBoxType, ProgrammedGroup,
    UncoreCounts,
};

// Not a0/b0/b8/c0 as Intel 331051 table 2-144 and 334291 list (the IvyTown
// layout): Linux commit 41a134a5830a moved Haswell-EP to a0/a8/b0/b8 after
// hardware testing, and Broadwell-EP reuses those offsets.
use crate::metrics::uncore::hsx::CTR_OFFSETS as IRP_COUNTER_OFFSETS;

/// PMU configs program the IRP box's two counter sets as units 0 (IRP0:
/// controls d8/dc, counters a0/a8) and 1 (IRP1: e0/e4, counters b0/b8)
/// of 2 counters each, the counters Intel's event
/// lists allow (see `pmu_config::spec::hsx`). The box control freezes and
/// resets both.
const IRP_CONFIG_SET_COUNT: usize = 2;
const IRP_CONFIG_SET_COUNTERS: usize = IRP_COUNTER_COUNT / IRP_CONFIG_SET_COUNT;

type HsxIrpPackage = PciPackage<HsxUncoreScope>;
type HsxIrpEventGroup = PciEventGroup<HsxIrpEventKind>;
type HsxIrpEventSpec = EventSpec<HsxIrpEventKind>;
const DISABLED: HsxIrpEventSpec = HsxIrpEventSpec::sum(HsxIrpEventKind::Disabled, 0, 0);

const HSX_IRP_EVENT_GROUPS: [HsxIrpEventGroup; 4] = [
    HsxIrpEventGroup {
        events: [
            HsxIrpEventSpec::sum(HsxIrpEventKind::PcieReadCurrent, 0x13, 0x01),
            HsxIrpEventSpec::sum(HsxIrpEventKind::CoreRead, 0x13, 0x02),
            HsxIrpEventSpec::sum(HsxIrpEventKind::DemandRead, 0x13, 0x04),
            HsxIrpEventSpec::sum(HsxIrpEventKind::ReadForOwnership, 0x13, 0x08),
        ],
    },
    HsxIrpEventGroup {
        events: [
            HsxIrpEventSpec::sum(HsxIrpEventKind::PciItoM, 0x13, 0x10),
            HsxIrpEventSpec::sum(HsxIrpEventKind::PciDcaHint, 0x13, 0x20),
            HsxIrpEventSpec::sum(HsxIrpEventKind::WbMtoI, 0x13, 0x40),
            HsxIrpEventSpec::sum(HsxIrpEventKind::ClFlush, 0x13, 0x80),
        ],
    },
    HsxIrpEventGroup {
        events: [
            HsxIrpEventSpec::sum(HsxIrpEventKind::TotalIrpOccupancy, 0x12, 0x01),
            HsxIrpEventSpec::sum(HsxIrpEventKind::PcieInboundReads, 0x16, 0x01),
            HsxIrpEventSpec::sum(HsxIrpEventKind::PcieInboundWrites, 0x16, 0x02),
            HsxIrpEventSpec::sum(HsxIrpEventKind::LostFwd, 0x15, 0x10),
        ],
    },
    HsxIrpEventGroup {
        events: [
            HsxIrpEventSpec::sum(HsxIrpEventKind::Clockticks, 0x00, 0x00),
            DISABLED,
            DISABLED,
            DISABLED,
        ],
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HsxIrpEventKind {
    ClFlush,
    Clockticks,
    CoreRead,
    DemandRead,
    Disabled,
    LostFwd,
    PciDcaHint,
    PciItoM,
    PcieInboundReads,
    PcieInboundWrites,
    PcieReadCurrent,
    ReadForOwnership,
    TotalIrpOccupancy,
    WbMtoI,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct HsxIrpScopeMetrics {
    #[serde(flatten)]
    pub scope: HsxUncoreScope,
    pub clflush_bytes_per_second: f64,
    pub core_read_bytes_per_second: f64,
    pub demand_read_bytes_per_second: f64,
    pub frequency_hz: f64,
    pub io_write_conflict_ratio: f64,
    pub pci_dca_hint_bytes_per_second: f64,
    pub pci_itom_bytes_per_second: f64,
    pub pcie_inbound_reads_per_second: f64,
    pub pcie_inbound_writes_per_second: f64,
    pub pcie_read_current_bytes_per_second: f64,
    pub read_for_ownership_bytes_per_second: f64,
    pub total_irp_occupancy_entries: f64,
    pub wbmtoi_bytes_per_second: f64,
}

impl HsxIrpScopeMetrics {
    fn from_measurements(
        scope: HsxUncoreScope,
        measurements: &BTreeMap<HsxIrpEventKind, EventMeasurement>,
    ) -> Result<Self, String> {
        let clflush = required_measurement(measurements, HsxIrpEventKind::ClFlush)?;
        let clockticks = required_measurement(measurements, HsxIrpEventKind::Clockticks)?;
        let core_read = required_measurement(measurements, HsxIrpEventKind::CoreRead)?;
        let demand_read = required_measurement(measurements, HsxIrpEventKind::DemandRead)?;
        let lost_fwd = required_measurement(measurements, HsxIrpEventKind::LostFwd)?;
        let pci_dca_hint = required_measurement(measurements, HsxIrpEventKind::PciDcaHint)?;
        let pci_itom = required_measurement(measurements, HsxIrpEventKind::PciItoM)?;
        let pcie_inbound_reads =
            required_measurement(measurements, HsxIrpEventKind::PcieInboundReads)?;
        let pcie_inbound_writes =
            required_measurement(measurements, HsxIrpEventKind::PcieInboundWrites)?;
        let pcie_read_current =
            required_measurement(measurements, HsxIrpEventKind::PcieReadCurrent)?;
        let read_for_ownership =
            required_measurement(measurements, HsxIrpEventKind::ReadForOwnership)?;
        let total_irp_occupancy =
            required_measurement(measurements, HsxIrpEventKind::TotalIrpOccupancy)?;
        let wbmtoi = required_measurement(measurements, HsxIrpEventKind::WbMtoI)?;

        Ok(Self {
            scope,
            clflush_bytes_per_second: clflush.bytes_per_second(),
            core_read_bytes_per_second: core_read.bytes_per_second(),
            demand_read_bytes_per_second: demand_read.bytes_per_second(),
            frequency_hz: clockticks.rate(),
            io_write_conflict_ratio: lost_fwd.ratio_to(pcie_inbound_writes),
            pci_dca_hint_bytes_per_second: pci_dca_hint.bytes_per_second(),
            pci_itom_bytes_per_second: pci_itom.bytes_per_second(),
            pcie_inbound_reads_per_second: pcie_inbound_reads.rate(),
            pcie_inbound_writes_per_second: pcie_inbound_writes.rate(),
            pcie_read_current_bytes_per_second: pcie_read_current.bytes_per_second(),
            read_for_ownership_bytes_per_second: read_for_ownership.bytes_per_second(),
            total_irp_occupancy_entries: total_irp_occupancy.ratio_to(clockticks),
            wbmtoi_bytes_per_second: wbmtoi.bytes_per_second(),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct HsxIrpMetrics {
    pub scopes: Vec<HsxIrpScopeMetrics>,
}

#[derive(Debug)]
pub struct HsxIrpCollector {
    config: Option<CountAccumulator>,
    schedule: Schedule<HsxIrpEventGroup>,
    packages: Vec<HsxIrpPackage>,
    topology: ConfigTopology<usize>,
}

impl HsxIrpCollector {
    /// The IRP counter sets of each package that PMU configs can program:
    /// unit 0 is IRP0, unit 1 IRP1.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        self.topology.units()
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    pub fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        // The default sample resets and programs every IRP box on every
        // slice.
        let Some(config) = config else {
            self.config = None;
            return Ok(());
        };
        check_config(&config.program, &self.config_units())?;
        check_group_targets(&config.program, "set")?;
        self.config = Some(CountAccumulator::new(config));

        Ok(())
    }

    /// Samples the set config for `interval`; `cycle` sets the group temporal
    /// groups start from. Its counts are cumulative since the config was set.
    /// The IRP boxes of packages in none of the config's groups stay
    /// untouched.
    pub async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        if interval.is_zero() {
            return Err("HSX IRP measure interval must be non-zero".to_string());
        }
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "no PMU config is set for HSX IRP".to_string())?;
        let mut sample = accumulator.clone();
        let program = &accumulator.config().program;
        for slice in config_schedule(program, interval, cycle) {
            let boxes = config_boxes(&self.packages, &self.topology, program, &slice)?;
            for device in &boxes {
                let groups = device.sets.map(|set| set.map(|target| target.group));
                write_pci(&device.unit.device, config_box_writes(groups)?)?;
            }
            let running = measure_units(
                &boxes,
                slice.duration,
                |device| device.unit.unfreeze(),
                |device| device.unit.freeze(),
            )
            .await?;
            read_config_boxes(&mut sample, &boxes, &running)?;
        }

        *accumulator = sample;
        Ok(accumulator.counts())
    }
}

impl HsxIrpCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        let collector = Self::from_packages(discover_packages(model)?)?;
        probe_writable_pci(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(packages: Vec<HsxIrpPackage>) -> Result<Self, String> {
        // Both sets point to the same PCI device. Its position is only a
        // handle into this vector, never the package ID.
        let topology = ConfigTopology::new(
            "HSX/BDX IRP set",
            packages.iter().enumerate().flat_map(|(index, package)| {
                (0..IRP_CONFIG_SET_COUNT).map(move |set| (package.scope.into(), set, index))
            }),
        )?;
        Ok(Self {
            config: None,
            schedule: Schedule::new(&HSX_IRP_EVENT_GROUPS),
            packages,
            topology,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<HsxIrpMetrics, String> {
        let scopes = self
            .schedule
            .sample_pci(
                interval,
                &self.packages,
                HsxIrpEventKind::Disabled,
                "Haswell/Broadwell",
                HsxIrpScopeMetrics::from_measurements,
            )
            .await?;
        Ok(HsxIrpMetrics { scopes })
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct HsxIrpScopeLabels {
    package: String,
}

impl HsxIrpScopeLabels {
    fn from_scope(scope: HsxUncoreScope) -> Self {
        Self {
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Debug)]
pub struct HsxIrpPrometheusMetrics {
    clflush_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    core_read_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    demand_read_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    frequency_hz: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    io_write_conflict_ratio: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    pci_dca_hint_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    pci_itom_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_inbound_reads_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_inbound_writes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    pcie_read_current_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    read_for_ownership_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    total_irp_occupancy_entries: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
    wbmtoi_bytes_per_second: Family<HsxIrpScopeLabels, Gauge<f64, AtomicU64>>,
}

impl HsxIrpPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            clflush_bytes_per_second: registration::CLFLUSH.register(registry),
            core_read_bytes_per_second: registration::CORE_READ.register(registry),
            demand_read_bytes_per_second: registration::DEMAND_READ.register(registry),
            frequency_hz: registration::FREQUENCY.register(registry),
            io_write_conflict_ratio: registration::LOST_FORWARDS.register(registry),
            pci_dca_hint_bytes_per_second: registration::PCI_DCA_HINT.register(registry),
            pci_itom_bytes_per_second: registration::PCI_ITOM.register(registry),
            pcie_inbound_reads_per_second: registration::INBOUND_READS.register(registry),
            pcie_inbound_writes_per_second: registration::INBOUND_WRITES.register(registry),
            pcie_read_current_bytes_per_second: registration::PCIE_READ_CURRENT.register(registry),
            read_for_ownership_bytes_per_second: registration::READ_FOR_OWNERSHIP
                .register(registry),
            total_irp_occupancy_entries: registration::TOTAL_OCCUPANCY.register(registry),
            wbmtoi_bytes_per_second: registration::WBMTOI.register(registry),
        }
    }

    pub fn update(&self, metrics: HsxIrpMetrics) {
        for scope in metrics.scopes {
            let labels = HsxIrpScopeLabels::from_scope(scope.scope);

            self.clflush_bytes_per_second
                .get_or_create(&labels)
                .set(scope.clflush_bytes_per_second);
            self.core_read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.core_read_bytes_per_second);
            self.demand_read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.demand_read_bytes_per_second);
            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.io_write_conflict_ratio
                .get_or_create(&labels)
                .set(scope.io_write_conflict_ratio);
            self.pci_dca_hint_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pci_dca_hint_bytes_per_second);
            self.pci_itom_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pci_itom_bytes_per_second);
            self.pcie_inbound_reads_per_second
                .get_or_create(&labels)
                .set(scope.pcie_inbound_reads_per_second);
            self.pcie_inbound_writes_per_second
                .get_or_create(&labels)
                .set(scope.pcie_inbound_writes_per_second);
            self.pcie_read_current_bytes_per_second
                .get_or_create(&labels)
                .set(scope.pcie_read_current_bytes_per_second);
            self.read_for_ownership_bytes_per_second
                .get_or_create(&labels)
                .set(scope.read_for_ownership_bytes_per_second);
            self.total_irp_occupancy_entries
                .get_or_create(&labels)
                .set(scope.total_irp_occupancy_entries);
            self.wbmtoi_bytes_per_second
                .get_or_create(&labels)
                .set(scope.wbmtoi_bytes_per_second);
        }
    }
}

fn irp_unit(device: PciDevice) -> PciUnit {
    PciUnit {
        device,
        counters: &IRP_COUNTER_OFFSETS,
        freeze: pmon::UNIT_FREEZE,
        freeze_and_reset: pmon::UNIT_FREEZE_AND_RESET,
        unfreeze: pmon::UNIT_UNFREEZE,
    }
}

/// Both logical sets share the package's freeze and reset register.
struct IrpConfigBox<'a> {
    unit: &'a PciUnit,
    sets: [Option<ConfigTarget<'a>>; IRP_CONFIG_SET_COUNT],
}

fn config_boxes<'a>(
    packages: &'a [HsxIrpPackage],
    topology: &ConfigTopology<usize>,
    program: &'a ProgrammedBoxType,
    slice: &ConfigSlice,
) -> Result<Vec<IrpConfigBox<'a>>, String> {
    let mut boxes = BTreeMap::new();
    for target in config_targets(program, slice) {
        let package = &packages[topology.get(target.package, target.unit)?];
        let device = boxes.entry(target.package).or_insert(IrpConfigBox {
            unit: &package.unit,
            sets: [None; IRP_CONFIG_SET_COUNT],
        });
        let set = &mut device.sets[usize::from(target.unit)];
        if set.replace(target).is_some() {
            return Err(format!(
                "HSX IRP package {} set {} assigned twice in one slice",
                target.package, target.unit
            ));
        }
    }
    Ok(boxes.into_values().collect())
}

fn read_config_boxes(
    sample: &mut CountAccumulator,
    boxes: &[IrpConfigBox<'_>],
    running: &[Duration],
) -> Result<(), String> {
    if boxes.len() != running.len() {
        return Err(format!(
            "{} HSX IRP boxes but {} durations",
            boxes.len(),
            running.len()
        ));
    }
    let mut readings = Vec::new();
    let mut times = Vec::new();
    for (device, &time) in boxes.iter().zip(running) {
        for target in device.sets.into_iter().flatten() {
            let mut counters = Vec::with_capacity(target.group.counters.len());
            for counter in &target.group.counters {
                let index = config_counter_index(usize::from(target.unit), counter.slot)?;
                let value = read_counter_dwords(IRP_COUNTER_OFFSETS[index], |offset| {
                    device.unit.device.read_u32(offset)
                })
                .map_err(|error| {
                    format!(
                        "HSX IRP package {} set {} group {} slot {}: {error}",
                        target.package,
                        target.unit,
                        target.group.index,
                        counter.slot.label()
                    )
                })?;
                counters.push((counter.slot, value));
            }
            readings.push(UnitReading {
                package: target.package,
                unit: target.unit,
                group: target.group.index,
                counters,
            });
            times.push(time);
        }
    }
    fold_timed_readings(sample, &readings, &times, mask_irp_counter)
}

/// Errs for a program the IRP counter sets in `units` cannot count.
fn check_config(
    program: &ProgrammedBoxType,
    units: &BTreeMap<u16, BTreeSet<u16>>,
) -> Result<(), String> {
    if program.box_type != BoxType::Irp {
        return Err(format!(
            "Haswell-EP/Broadwell-EP IRP cannot count a {} config",
            program.box_type.label()
        ));
    }

    for group in &program.groups {
        if group.filters.is_some() {
            return Err(format!(
                "IRP config group {} has filters, which IRP counter sets do not have",
                group.index
            ));
        }
        for (package, group_units) in &group.units {
            let host_units = units.get(package).ok_or_else(|| {
                format!(
                    "IRP config group {} runs on package {package}, which has no IRP box on this host",
                    group.index
                )
            })?;
            if let Some(unit) = group_units.difference(host_units).next() {
                return Err(format!(
                    "IRP config group {} runs on counter set {unit} of package {package}, which this host does not have",
                    group.index
                ));
            }
        }
        // Both sets take the same slots.
        config_box_writes([Some(group), None])?;
    }

    Ok(())
}

/// The (offset, value) writes that program one IRP box for a slice, from the
/// group each counter set runs: freeze and reset the box, then reset and
/// enable each counter of a set's group, and write 0 to every other control,
/// those of a set in no group included.
fn config_box_writes(
    sets: [Option<&ProgrammedGroup>; IRP_CONFIG_SET_COUNT],
) -> Result<Vec<(u64, u32)>, String> {
    let mut writes = vec![(IRP_UNIT_CONTROL_OFFSET, pmon::UNIT_FREEZE_AND_RESET)];
    let (banks, _) = IRP_CONTROL_OFFSETS.as_chunks::<IRP_CONFIG_SET_COUNTERS>();
    for (group, offsets) in sets.into_iter().zip(banks) {
        if let Some(group) = group {
            check_pci_slots("IRP", group, |slot| config_counter_index(0, slot))?;
        }
        dword_writes(
            "IRP",
            group,
            &mut writes,
            offsets,
            pmon::COUNTER_RESET,
            None,
        )?;
    }
    Ok(writes)
}

/// The index in `IRP_CONTROL_OFFSETS` and `IRP_COUNTER_OFFSETS` of a slot of
/// counter set `set`.
fn config_counter_index(set: usize, slot: CounterSlot) -> Result<usize, String> {
    match slot {
        CounterSlot::General(index) if usize::from(index) < IRP_CONFIG_SET_COUNTERS => {
            Ok(set * IRP_CONFIG_SET_COUNTERS + usize::from(index))
        }
        slot => Err(format!(
            "Haswell-EP/Broadwell-EP IRP counter sets have no counter slot {}",
            slot.label()
        )),
    }
}

fn discover_packages(model: IntelServerCpuModel) -> Result<Vec<HsxIrpPackage>, String> {
    if !matches!(
        model,
        IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon
    ) {
        return Err(format!(
            "Haswell/Broadwell IRP collection is not supported for {model:?}"
        ));
    }

    let locations = metal::arch::hsx::pci::irp_locations(model)?;
    let mut packages = Vec::with_capacity(locations.len());

    for socket_location in locations {
        packages.push(HsxIrpPackage {
            scope: HsxUncoreScope {
                package_id: socket_location.package_id,
            },
            unit: irp_unit(PciDevice::open(socket_location.location)?),
        });
    }

    Ok(packages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::irp::controls::{program_packages, test_device};
    use crate::metrics::uncore::hsx::config_fixtures::*;
    use crate::pmu_config::types::{ChaFilters, CountUnit, Grouping};

    #[test]
    fn computes_hsx_irp_metrics() {
        let scope = HsxUncoreScope { package_id: 0 };
        let scope_metrics = HsxIrpScopeMetrics::from_measurements(
            scope,
            &BTreeMap::from([
                measurement(HsxIrpEventKind::ClFlush, 100, 100),
                measurement(HsxIrpEventKind::Clockticks, 1_000, 100),
                measurement(HsxIrpEventKind::CoreRead, 200, 100),
                measurement(HsxIrpEventKind::DemandRead, 300, 100),
                measurement(HsxIrpEventKind::LostFwd, 150, 100),
                measurement(HsxIrpEventKind::PciDcaHint, 400, 100),
                measurement(HsxIrpEventKind::PciItoM, 200, 100),
                measurement(HsxIrpEventKind::PcieInboundReads, 250, 100),
                measurement(HsxIrpEventKind::PcieInboundWrites, 600, 100),
                measurement(HsxIrpEventKind::PcieReadCurrent, 300, 100),
                measurement(HsxIrpEventKind::ReadForOwnership, 400, 100),
                measurement(HsxIrpEventKind::TotalIrpOccupancy, 500, 100),
                measurement(HsxIrpEventKind::WbMtoI, 500, 100),
            ]),
        )
        .unwrap();

        assert_eq!(scope_metrics.clflush_bytes_per_second, 64_000.0);
        assert_eq!(scope_metrics.core_read_bytes_per_second, 128_000.0);
        assert_eq!(scope_metrics.demand_read_bytes_per_second, 192_000.0);
        assert_eq!(scope_metrics.frequency_hz, 10_000.0);
        assert_eq!(scope_metrics.io_write_conflict_ratio, 0.25);
        assert_eq!(scope_metrics.pci_dca_hint_bytes_per_second, 256_000.0);
        assert_eq!(scope_metrics.pci_itom_bytes_per_second, 128_000.0);
        assert_eq!(scope_metrics.pcie_inbound_reads_per_second, 2_500.0);
        assert_eq!(scope_metrics.pcie_inbound_writes_per_second, 6_000.0);
        assert_eq!(scope_metrics.pcie_read_current_bytes_per_second, 192_000.0);
        assert_eq!(scope_metrics.read_for_ownership_bytes_per_second, 256_000.0);
        assert_eq!(scope_metrics.total_irp_occupancy_entries, 0.5);
        assert_eq!(scope_metrics.wbmtoi_bytes_per_second, 320_000.0);
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector(Vec::new());

        assert_eq!(
            collector.schedule.scheduled_groups(Duration::from_secs(1)),
            HSX_IRP_EVENT_GROUPS
                .into_iter()
                .chain(HSX_IRP_EVENT_GROUPS)
                .chain(HSX_IRP_EVENT_GROUPS)
                .collect::<Vec<_>>()
        );

        collector.schedule.rotate();
        let mut expected = HSX_IRP_EVENT_GROUPS.to_vec();
        expected.rotate_left(1);
        assert_eq!(
            collector
                .schedule
                .scheduled_groups(Duration::from_millis(100)),
            expected
        );
    }

    #[test]
    fn default_readout_keeps_slot_positions_and_per_package_running_time() {
        let ms = Duration::from_millis;
        let packages = [(5, 1), (0, 3)].map(|(id, count)| {
            let mut space = [0; 0x100];
            space[0xa0] = count;
            space[0xa8] = 99;
            space[0xb0] = 2 * count;
            space[0xb8] = 77;
            test_package(id, &space)
        });
        let [current, _, demand, _] = HSX_IRP_EVENT_GROUPS[0].events;
        let group = HsxIrpEventGroup {
            events: [current, DISABLED, demand, DISABLED],
        };
        let mut measurements = BTreeMap::new();
        for (times, bandwidths) in [
            ([ms(2), ms(400)], [32_000.0, 480.0]),
            ([ms(6), ms(100)], [16_000.0, 768.0]),
        ] {
            group
                .read_packages(
                    &mut measurements,
                    &packages,
                    &times,
                    ms(1),
                    HsxIrpEventKind::Disabled,
                )
                .unwrap();
            for (package, bandwidth) in packages.iter().zip(bandwidths) {
                let events = &measurements[&package.scope];
                assert!(!events.contains_key(&HsxIrpEventKind::Disabled));
                assert_eq!(events[&current.kind].ratio_to(&events[&demand.kind]), 0.5);
                assert_eq!(events[&current.kind].bytes_per_second(), bandwidth);
            }
        }
        let first = measurements[&packages[0].scope][&current.kind];
        let second = measurements[&packages[1].scope][&current.kind];
        assert_eq!(
            (first.value, first.running, first.scaled()),
            (2, ms(8), 0.25)
        );
        assert_eq!(
            (second.value, second.running, second.rate()),
            (6, ms(500), 12.0)
        );
    }

    #[tokio::test]
    async fn default_sample_discards_failed_reads_and_rotates_only_after_reduction() {
        let mut space = [0; 0x100];
        space[0xa0] = 9;
        space[0xb0] = 2;
        space[0xb8] = 1;
        let mut collector = test_collector(vec![test_package(5, &space), test_package(0, &space)]);
        // Only the last counter on the second package falls outside the fixture.
        collector.packages[1].unit.counters = &[0xa0, 0xa8, 0xb0, 0x100];
        let interval = Duration::from_millis(1);
        let error = collector.sample(interval).await.unwrap_err();
        assert!(error.contains("failed to read PCI"), "{error}");
        assert_eq!(
            collector.schedule.scheduled_groups(interval),
            HSX_IRP_EVENT_GROUPS
        );
        for package in &collector.packages {
            assert_eq!(
                package.unit.device.read_u32(IRP_UNIT_CONTROL_OFFSET),
                Ok(pmon::UNIT_FREEZE)
            );
        }

        collector.packages[1].unit.counters = &IRP_COUNTER_OFFSETS;
        // All reads succeed, but the incomplete schedule cannot yield metrics.
        const INCOMPLETE: [HsxIrpEventGroup; 2] =
            [HSX_IRP_EVENT_GROUPS[0], HSX_IRP_EVENT_GROUPS[1]];
        collector.schedule = Schedule::new(&INCOMPLETE);
        let error = collector.sample(interval).await.unwrap_err();
        assert!(error.contains("Clockticks is missing"), "{error}");
        assert_eq!(collector.schedule.scheduled_groups(interval), INCOMPLETE);

        collector.schedule = Schedule::new(&HSX_IRP_EVENT_GROUPS);
        for package in &collector.packages {
            package.unit.device.write_u32(0xa0, 0).unwrap();
        }
        let metrics = collector.sample(interval).await.unwrap();
        assert_eq!(metrics.scopes.len(), 2);
        assert_eq!(metrics.scopes[0].scope.package_id, 0);
        assert_eq!(metrics.scopes[1].scope.package_id, 5);
        for scope in metrics.scopes {
            assert_eq!(scope.pcie_read_current_bytes_per_second, 0.0);
            assert_eq!(scope.io_write_conflict_ratio, 0.5);
        }
        let mut expected = HSX_IRP_EVENT_GROUPS;
        expected.rotate_left(1);
        assert_eq!(collector.schedule.scheduled_groups(interval), expected);
    }

    #[test]
    fn uses_hsx_irp_event_encodings() {
        assert_event(HsxIrpEventKind::PcieReadCurrent, 0x13, 0x01);
        assert_event(HsxIrpEventKind::CoreRead, 0x13, 0x02);
        assert_event(HsxIrpEventKind::DemandRead, 0x13, 0x04);
        assert_event(HsxIrpEventKind::ReadForOwnership, 0x13, 0x08);
        assert_event(HsxIrpEventKind::PciItoM, 0x13, 0x10);
        assert_event(HsxIrpEventKind::PciDcaHint, 0x13, 0x20);
        assert_event(HsxIrpEventKind::WbMtoI, 0x13, 0x40);
        assert_event(HsxIrpEventKind::ClFlush, 0x13, 0x80);
        assert_event(HsxIrpEventKind::TotalIrpOccupancy, 0x12, 0x01);
        assert_event(HsxIrpEventKind::PcieInboundReads, 0x16, 0x01);
        assert_event(HsxIrpEventKind::PcieInboundWrites, 0x16, 0x02);
        assert_event(HsxIrpEventKind::LostFwd, 0x15, 0x10);
        assert_event(HsxIrpEventKind::Clockticks, 0x00, 0x00);
    }

    #[test]
    fn uses_hsx_irp_pci_address_map() {
        assert_eq!(IRP_UNIT_CONTROL_OFFSET, 0xf4);
        assert_eq!(IRP_CONTROL_OFFSETS, [0xd8, 0xdc, 0xe0, 0xe4]);
        assert_eq!(IRP_COUNTER_OFFSETS, [0xa0, 0xa8, 0xb0, 0xb8]);
    }

    #[test]
    fn writes_default_controls_in_pci_dword_order_including_disabled_slots() {
        for (group, expected) in [
            (
                HSX_IRP_EVENT_GROUPS[0],
                [0x52_0113, 0x52_0213, 0x52_0413, 0x52_0813],
            ),
            (HSX_IRP_EVENT_GROUPS[3], [0x52_0000, 0, 0, 0]),
        ] {
            let writes = group.writes(HsxIrpEventKind::Disabled).collect::<Vec<_>>();
            assert_eq!(
                writes,
                [
                    (0xd8, expected[0]),
                    (0xdc, expected[1]),
                    (0xe0, expected[2]),
                    (0xe4, expected[3]),
                ]
            );
        }
    }

    #[test]
    fn programs_both_hsx_sets_and_reads_the_contiguous_counter_map() {
        let mut space = [0xff; 0x100];
        for (offset, value) in [(0xa0, 1_u64), (0xa8, 2), (0xb0, 3), (0xb8, 1 << 47)] {
            space[offset..offset + 8].copy_from_slice(&(value | (1 << 48)).to_le_bytes());
        }
        let packages = [test_package(0, &space)];
        let unit = &packages[0].unit;
        probe_writable_pci(&packages).unwrap();
        assert_eq!(unit.device.read_u32(0xf4), Ok(0x3_0100));
        program_packages(
            &packages,
            HSX_IRP_EVENT_GROUPS[3],
            HsxIrpEventKind::Disabled,
        )
        .unwrap();
        assert_eq!(unit.device.read_u32(0xf4), Ok(0x3_0103));
        assert_eq!(
            [0xd8, 0xdc, 0xe0, 0xe4].map(|o| unit.device.read_u32(o).unwrap()),
            [0x52_0000, 0, 0, 0]
        );
        unit.unfreeze().unwrap();
        assert_eq!(unit.device.read_u32(0xf4), Ok(0x3_0000));
        unit.freeze().unwrap();
        assert_eq!(unit.read(), Ok([1, 2, 3, 1 << 47]));
    }

    #[test]
    fn places_hsx_irp_events_on_control_counter_pairs() {
        let placements = HSX_IRP_EVENT_GROUPS
            .iter()
            .map(|group| {
                group
                    .events
                    .iter()
                    .zip(IRP_CONTROL_OFFSETS.into_iter().zip(IRP_COUNTER_OFFSETS))
                    .filter(|(event, _)| event.kind != HsxIrpEventKind::Disabled)
                    .map(|(event, (control, counter))| (event.kind, control, counter))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();

        assert_eq!(
            placements,
            [
                vec![
                    (HsxIrpEventKind::PcieReadCurrent, 0xd8, 0xa0),
                    (HsxIrpEventKind::CoreRead, 0xdc, 0xa8),
                    (HsxIrpEventKind::DemandRead, 0xe0, 0xb0),
                    (HsxIrpEventKind::ReadForOwnership, 0xe4, 0xb8),
                ],
                vec![
                    (HsxIrpEventKind::PciItoM, 0xd8, 0xa0),
                    (HsxIrpEventKind::PciDcaHint, 0xdc, 0xa8),
                    (HsxIrpEventKind::WbMtoI, 0xe0, 0xb0),
                    (HsxIrpEventKind::ClFlush, 0xe4, 0xb8),
                ],
                vec![
                    (HsxIrpEventKind::TotalIrpOccupancy, 0xd8, 0xa0),
                    (HsxIrpEventKind::PcieInboundReads, 0xdc, 0xa8),
                    (HsxIrpEventKind::PcieInboundWrites, 0xe0, 0xb0),
                    (HsxIrpEventKind::LostFwd, 0xe4, 0xb8),
                ],
                vec![(HsxIrpEventKind::Clockticks, 0xd8, 0xa0)],
            ]
        );
    }

    #[test]
    fn reports_two_counter_sets_per_package_as_config_units() {
        let collector = test_collector(vec![
            test_package(0, &[0; 0x100]),
            test_package(1, &[0; 0x100]),
        ]);

        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(0, BTreeSet::from([0, 1])), (1, BTreeSet::from([0, 1]))])
        );
    }

    #[test]
    fn rejects_duplicate_and_wide_pci_packages_before_probing() {
        for (id, reason) in [
            (0, "duplicate HSX/BDX IRP set 0"),
            (65536, "package ID 65536"),
        ] {
            let error = HsxIrpCollector::from_packages(vec![
                test_package(0, &[0; 0x100]),
                test_package(id, &[0; 0x100]),
            ])
            .unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn programs_each_counter_set_on_its_controls() {
        let program = spatial_program();

        assert_eq!(
            config_box_writes([Some(&program.groups[0]), Some(&program.groups[1])]).unwrap(),
            vec![
                (0xf4, 0x3_0103),
                (0xd8, 0x42_1013),
                (0xdc, 0x42_0216),
                (0xe0, 0x42_0000),
                (0xe4, 0),
            ]
        );
        // The controls of a set in no group of the slice are cleared.
        assert_eq!(
            config_box_writes([None, Some(&program.groups[0])]).unwrap(),
            vec![
                (0xf4, 0x3_0103),
                (0xd8, 0),
                (0xdc, 0),
                (0xe0, 0x42_1013),
                (0xe4, 0x42_0216),
            ]
        );
    }

    #[test]
    fn rejects_configs_irp_counter_sets_cannot_count() {
        let host = BTreeMap::from([(0, BTreeSet::from([0, 1]))]);
        check_config(&spatial_program(), &host).unwrap();

        let mut ha = spatial_program();
        ha.box_type = BoxType::Ha;
        let mut package = spatial_program();
        package.groups[0].units.insert(1, BTreeSet::from([0]));
        let mut unit = spatial_program();
        unit.groups[1].units.insert(0, BTreeSet::from([2]));
        let mut slot = spatial_program();
        slot.groups[1]
            .counters
            .push(config_counter(CounterSlot::General(2), 0x40_0000));
        let mut fixed = spatial_program();
        fixed.groups[0]
            .counters
            .push(config_counter(CounterSlot::Fixed, 0x40_0000));
        let mut wide = spatial_program();
        wide.groups[0].counters[0].control = 1 << 32;
        let mut filters = spatial_program();
        filters.groups[0].filters = Some(ChaFilters {
            filter0: 0,
            filter1: 0,
        });

        for (program, error) in [
            (ha, "Haswell-EP/Broadwell-EP IRP cannot count a ha config"),
            (
                package,
                "IRP config group 0 runs on package 1, which has no IRP box on this host",
            ),
            (
                unit,
                "IRP config group 1 runs on counter set 2 of package 0, which this host does not have",
            ),
            (
                slot,
                "IRP config group 1: Haswell-EP/Broadwell-EP IRP counter sets have no counter slot 2",
            ),
            (
                fixed,
                "IRP config group 0: Haswell-EP/Broadwell-EP IRP counter sets have no counter slot fixed",
            ),
            (
                wide,
                "IRP config group 0 slot 0 control 0x100000000 does not fit in 32 bits",
            ),
            (
                filters,
                "IRP config group 0 has filters, which IRP counter sets do not have",
            ),
        ] {
            assert_eq!(check_config(&program, &host), Err(error.to_string()));
        }
    }

    #[test]
    fn pairs_each_counter_set_with_its_physical_box_interval() {
        let mut space = [0_u8; 0x100];
        for (offset, value) in [(0xa0, 3_u64), (0xa8, 5), (0xb0, (1 << 48) | 7)] {
            space[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        let collector = test_collector(vec![test_package(5, &space), test_package(0, &space)]);
        let mut program = spatial_program();
        program.groups[1].units.insert(5, BTreeSet::from([1]));
        let slice = &config_schedule(&program, Duration::from_millis(100), 0)[0];
        let boxes =
            config_boxes(&collector.packages, &collector.topology, &program, slice).unwrap();
        assert!(std::ptr::eq(boxes[0].unit, &collector.packages[1].unit));
        assert!(std::ptr::eq(boxes[1].unit, &collector.packages[0].unit));
        assert_eq!(boxes.len(), 2);
        let mut accumulator = CountAccumulator::new(config(program.clone()));
        let times = [125, 375].map(Duration::from_millis);
        for _ in 0..2 {
            read_config_boxes(&mut accumulator, &boxes, &times).unwrap();
        }
        let counts = accumulator.counts();
        assert_eq!(
            counts
                .unit_running
                .iter()
                .map(|t| (t.package, t.group, t.unit, t.seconds))
                .collect::<Vec<_>>(),
            [(0, 0, 0, 0.25), (0, 1, 1, 0.25), (5, 1, 1, 0.75)]
        );
        assert_eq!(
            counts
                .running
                .iter()
                .map(|t| (t.package, t.group, t.seconds))
                .collect::<Vec<_>>(),
            [(0, 0, 0.25), (0, 1, 0.25), (5, 1, 0.75)]
        );
        assert_eq!(
            counts.counts.iter().map(|c| c.value).collect::<Vec<_>>(),
            [6, 10, 14, 14]
        );
        assert!(read_config_boxes(&mut accumulator, &boxes, &times[..1]).is_err());
        assert_eq!(accumulator.counts(), counts);
    }

    #[tokio::test]
    async fn dropping_a_slice_freezes_only_the_participating_boxes() {
        use std::task::{Context, Waker};

        let mut collector =
            test_collector((0..3).map(|id| test_package(id, &[0; 0x100])).collect());
        let mut program = spatial_program();
        program.groups[1].units.insert(2, BTreeSet::from([1]));
        collector.set_config(Some(config(program))).unwrap();
        let previous = collector.config.as_ref().unwrap().counts();
        let mut sample = Box::pin(collector.sample_config(Duration::from_secs(60), 0));
        assert!(
            sample
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(sample);
        let controls = collector
            .packages
            .iter()
            .map(|package| {
                package
                    .unit
                    .device
                    .read_u32(IRP_UNIT_CONTROL_OFFSET)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(controls, [pmon::UNIT_FREEZE, 0, pmon::UNIT_FREEZE]);
        assert_eq!(collector.config.as_ref().unwrap().counts(), previous);
    }

    #[tokio::test]
    async fn later_read_failure_discards_earlier_counts_and_times() {
        let mut space = [0_u8; 0x100];
        space[0xa0] = 7;
        let mut collector = test_collector(vec![test_package(0, &space), test_package(1, &space)]);
        let mut program = spatial_program();
        program.grouping = Grouping::Temporal;
        program.groups[1].units = BTreeMap::from([(1, BTreeSet::from([1]))]);
        collector.set_config(Some(config(program))).unwrap();
        let previous = collector
            .sample_config(Duration::from_millis(2), 0)
            .await
            .unwrap();
        // Programming and both transitions succeed, then the counter read fails.
        collector.packages[1] = test_package_with_access(1, &space, false);
        let error = collector
            .sample_config(Duration::from_millis(2), 0)
            .await
            .unwrap_err();
        assert!(error.contains("package 1 set 1 group 1 slot 0"), "{error}");
        assert!(error.contains("failed to read PCI"), "{error}");
        assert_eq!(collector.config.as_ref().unwrap().counts(), previous);
        assert_eq!(
            collector.packages[0].unit.device.read_u32(0xf4),
            Ok(pmon::UNIT_FREEZE)
        );
    }

    #[test]
    fn counts_a_config_on_its_counter_sets_and_restarts_when_it_changes() {
        let mut config_space = [0_u8; 0x100];
        for (offset, value) in [
            (0xa0, 7_u64),
            (0xa8, 9),
            (0xb0, (0xff << 48) | 11),
            (0xb8, 13),
        ] {
            config_space[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        for offset in [0xd8, 0xdc, 0xe0, 0xe4, 0xf4] {
            config_space[offset..offset + 4].copy_from_slice(&0x40_0001_u32.to_le_bytes());
        }
        let mut collector = test_collector(vec![
            test_package(0, &config_space),
            test_package(1, &config_space),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        collector
            .set_config(Some(config(spatial_program())))
            .unwrap();
        for factor in [1, 2] {
            let counts = runtime
                .block_on(collector.sample_config(Duration::from_millis(1), 0))
                .unwrap();
            assert_eq!(counts.unit_running.len(), 2);
            assert!(counts.unit_running[0].seconds > 0.0);
            assert_eq!(
                counts.unit_running[0].seconds,
                counts.unit_running[1].seconds
            );
            assert_eq!(
                count_values(&counts),
                vec![
                    (0, CountUnit::Box(0), CounterSlot::General(0), 7 * factor),
                    (0, CountUnit::Box(0), CounterSlot::General(1), 9 * factor),
                    (0, CountUnit::Box(1), CounterSlot::General(0), 11 * factor),
                ]
            );
        }

        let registers = |package: &HsxIrpPackage| {
            [0xf4, 0xd8, 0xdc, 0xe0, 0xe4]
                .map(|offset| package.unit.device.read_u32(offset).unwrap())
        };
        // Package 0's box ends frozen with each set's controls; package 1 is
        // in no group.
        assert_eq!(
            registers(&collector.packages[0]),
            [0x3_0100, 0x42_1013, 0x42_0216, 0x42_0000, 0]
        );
        assert_eq!(registers(&collector.packages[1]), [0x40_0001; 5]);

        collector
            .set_config(Some(config(spatial_program())))
            .unwrap();
        let restarted = collector.config.as_ref().unwrap().counts();
        assert!(count_values(&restarted).iter().all(|count| count.3 == 0));
        assert!(restarted.unit_running.iter().all(|t| t.seconds == 0.0));
        let counts = runtime
            .block_on(collector.sample_config(Duration::from_millis(1), 0))
            .unwrap();
        assert_eq!(count_values(&counts)[0].3, 7);

        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
    }

    /// PCIItoM and inbound writes on IRP0, clockticks on IRP1, of package 0.
    fn spatial_program() -> ProgrammedBoxType {
        config_program(
            BoxType::Irp,
            Grouping::Spatial,
            vec![
                config_group(
                    0,
                    vec![
                        config_counter(CounterSlot::General(0), 0x40_1013),
                        config_counter(CounterSlot::General(1), 0x40_0216),
                    ],
                    BTreeMap::from([(0, BTreeSet::from([0]))]),
                ),
                config_group(
                    1,
                    vec![config_counter(CounterSlot::General(0), 0x40_0000)],
                    BTreeMap::from([(0, BTreeSet::from([1]))]),
                ),
            ],
        )
    }

    fn test_collector(packages: Vec<HsxIrpPackage>) -> HsxIrpCollector {
        HsxIrpCollector::from_packages(packages).unwrap()
    }

    /// A package whose IRP box's config space is a temporary file holding
    /// `config_space`.
    fn test_package(package_id: u32, config_space: &[u8]) -> HsxIrpPackage {
        test_package_with_access(package_id, config_space, true)
    }

    fn test_package_with_access(
        package_id: u32,
        config_space: &[u8],
        readable: bool,
    ) -> HsxIrpPackage {
        HsxIrpPackage {
            scope: HsxUncoreScope { package_id },
            unit: irp_unit(test_device(config_space, readable)),
        }
    }

    fn assert_event(kind: HsxIrpEventKind, event: u8, umask: u8) {
        let event_spec = HSX_IRP_EVENT_GROUPS
            .iter()
            .flat_map(|group| group.events)
            .find(|event_spec| event_spec.kind == kind)
            .unwrap();

        assert_eq!(event_spec.event, event);
        assert_eq!(event_spec.umask, umask);
    }

    fn measurement(
        kind: HsxIrpEventKind,
        value: u64,
        milliseconds: u64,
    ) -> (HsxIrpEventKind, EventMeasurement) {
        (
            kind,
            EventMeasurement {
                enabled: Duration::from_millis(milliseconds),
                running: Duration::from_millis(milliseconds),
                value,
            },
        )
    }
}
