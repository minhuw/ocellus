use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

pub use super::ChaSample as IcxChaMetrics;
use super::icx_spr::{self, EventGroup, EventSpec};
use super::sampling::{MeasurementSlice, SamplingPhase};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal;
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metrics::cha::{
    CHA_COUNTER_COUNT, ChaLookupOperation, ChaMeasurementAccumulator, ChaMultiplexMode,
    linux_uncore_unit_ids, llc_lookup_metrics, pci_location_for_cpu, sf_eviction_metrics,
};
use crate::metrics::uncore;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::skx::{UncoreScope, uncore_leaders};
use crate::pmu_config::types::{
    BoxType, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const ICX_CAPID_DEVICE_ID: u16 = 0x345b;
const ICX_CAPID6_OFFSET: u64 = 0x9c;
const ICX_CAPID7_OFFSET: u64 = 0xa0;
const ICX_CAPID_BITMAP_WIDTH: usize = 40;
const ICX_MAX_CHA_COUNT: usize = 42;
const ICX_UNIT_FREEZE: u64 = 0x10100;
const ICX_UNIT_FREEZE_AND_RESET: u64 = 0x10103;
const ICX_UNIT_UNFREEZE: u64 = 0x10000;

const ICX_CHA_MSR_PMON_BOX_CTL: [u64; ICX_MAX_CHA_COUNT] = [
    0x0e00, 0x0e0e, 0x0e1c, 0x0e2a, 0x0e38, 0x0e46, 0x0e54, 0x0e62, 0x0e70, 0x0e7e, 0x0e8c, 0x0e9a,
    0x0ea8, 0x0eb6, 0x0ec4, 0x0ed2, 0x0ee0, 0x0eee, 0x0f0a, 0x0f18, 0x0f26, 0x0f34, 0x0f42, 0x0f50,
    0x0f5e, 0x0f6c, 0x0f7a, 0x0f88, 0x0f96, 0x0fa4, 0x0fb2, 0x0fc0, 0x0fce, 0x0fdc, 0x0b60, 0x0b6e,
    0x0b7c, 0x0b8a, 0x0b98, 0x0ba6, 0x0bb4, 0x0bc2,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IcxChaArchitecture {
    Icx,
}

impl IcxChaArchitecture {
    pub(crate) const fn model(self) -> IntelServerCpuModel {
        match self {
            Self::Icx => IntelServerCpuModel::IceLakeXeon,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Icx => "Ice Lake-SP",
        }
    }

    const fn clock_event(self) -> u8 {
        match self {
            Self::Icx => 0x00,
        }
    }

    const fn counter_offset(self, cha_id: usize, counter_index: usize) -> u64 {
        match self {
            Self::Icx => ICX_CHA_MSR_PMON_BOX_CTL[cha_id] + 8 + counter_index as u64,
        }
    }

    const fn control_offset(self, cha_id: usize, counter_index: usize) -> u64 {
        match self {
            Self::Icx => ICX_CHA_MSR_PMON_BOX_CTL[cha_id] + 1 + counter_index as u64,
        }
    }

    const fn filter_offset(self, cha_id: usize) -> u64 {
        match self {
            Self::Icx => ICX_CHA_MSR_PMON_BOX_CTL[cha_id] + 5,
        }
    }

    const fn unit_control_offset(self, cha_id: usize) -> u64 {
        match self {
            Self::Icx => ICX_CHA_MSR_PMON_BOX_CTL[cha_id],
        }
    }

    const fn unit_freeze(self) -> u64 {
        match self {
            Self::Icx => ICX_UNIT_FREEZE,
        }
    }

    const fn unit_unfreeze(self) -> u64 {
        match self {
            Self::Icx => ICX_UNIT_UNFREEZE,
        }
    }

    fn freeze_and_reset(self, msr: &Msr, cha_id: usize) -> Result<(), String> {
        match self {
            Self::Icx => msr.write(self.unit_control_offset(cha_id), ICX_UNIT_FREEZE_AND_RESET),
        }
    }

    fn event_groups(self) -> &'static [EventGroup] {
        match self {
            Self::Icx => &ICX_CHA_EVENT_GROUPS,
        }
    }
}

pub(crate) const EVENT_GROUP_COUNT: usize = icx_spr::GROUP_COUNT;

// ICX LLC_LOOKUP counts WRITES_AND_OTHER (icx_uc_events.v1.00p.pl) in slot 1.
pub(super) const ICX_CHA_EVENT_GROUPS: [EventGroup; EVENT_GROUP_COUNT] = icx_spr::event_groups(
    IcxChaArchitecture::Icx.clock_event(),
    (ChaLookupOperation::Write, 0x1a42),
);

pub(super) fn from_measurements(
    measurements: ChaMeasurementAccumulator,
) -> Result<IcxChaMetrics, String> {
    icx_spr::from_measurements(measurements, llc_lookup_metrics, sf_eviction_metrics)
}

#[derive(Debug)]
pub struct IcxChaCollector {
    architecture: IcxChaArchitecture,
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    phase: SamplingPhase,
    packages: Vec<IcxChaPackage>,
    topology: config::ConfigTopology<IcxChaUnit>,
}

impl IcxChaCollector {
    /// The CHA ids of each package that PMU configs can program.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        self.topology.units()
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    ///
    /// The default samples need no reset: they program every CHA they read
    /// in every slice.
    pub fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        self.config =
            self.topology
                .prepare_config(config, BoxType::Cha, CHA_COUNTER_COUNT, "CHA")?;
        Ok(())
    }

    /// Samples the set config for `interval`; `cycle` sets the group temporal
    /// groups start from. Its counts are cumulative since the config was set.
    pub async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} CHA measure interval must be non-zero",
                self.architecture.name()
            ));
        }
        let accumulator = super::active_config(&mut self.config)?;
        self.topology.sample(accumulator, interval, cycle).await
    }

    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        let architecture = IcxChaArchitecture::Icx;
        if model != architecture.model() {
            return Err(format!(
                "{} CHA collection is not supported for {model:?}",
                architecture.name()
            ));
        }

        let collector = Self::from_packages(
            architecture,
            discover_packages(architecture)?,
            IcxChaUnit::freeze_and_reset,
        )?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(
        architecture: IcxChaArchitecture,
        mut packages: Vec<IcxChaPackage>,
        probe: impl FnMut(IcxChaUnit) -> Result<(), String>,
    ) -> Result<Self, String> {
        let topology = super::probe_units(
            "Ice Lake-SP CHA",
            packages.iter_mut().map(|p| (p.scope, &mut p.units)),
            |unit| unit.id,
            probe,
        )?;
        Ok(Self {
            architecture,
            config: None,
            phase: SamplingPhase::default(),
            packages,
            topology,
        })
    }

    pub fn set_multiplex_mode(&mut self, mode: ChaMultiplexMode) {
        self.phase.set_mode(
            mode,
            format_args!("{} CHA", self.architecture.name()),
            "CHA",
            self.packages.iter().map(|p| (p.scope, p.units.len())),
        );
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<IcxChaMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} CHA measure interval must be non-zero",
                self.architecture.name()
            ));
        }

        let mut measurements = ChaMeasurementAccumulator::default();
        let slices = self.schedule(interval);
        let measured_slice_count = slices.len();

        for slice in slices {
            let partitions = slice
                .measure(
                    self.packages
                        .iter()
                        .map(|package| (package.scope, package.units.as_slice())),
                    IcxChaUnit::freeze_and_reset,
                    IcxChaUnit::program,
                )
                .await?;
            icx_spr::record_slice(&mut measurements, &partitions);
        }

        let metrics = from_measurements(measurements)?;
        self.phase
            .advance(self.architecture.event_groups().len(), measured_slice_count);
        Ok(metrics)
    }

    fn schedule(&self, interval: Duration) -> Vec<IcxChaMeasurementSlice> {
        self.phase
            .schedule(self.architecture.event_groups(), interval)
    }
}

#[derive(Clone, Copy, Debug)]
struct IcxChaUnit {
    architecture: IcxChaArchitecture,
    cpu: u32,
    id: usize,
}

impl IcxChaUnit {
    fn freeze(self) -> Result<(), String> {
        self.write_unit_control(self.architecture.unit_freeze())
    }

    fn freeze_and_reset(self) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;
        self.architecture.freeze_and_reset(&msr, self.id)
    }

    fn program(self, group: EventGroup) -> Result<(), String> {
        uncore::write_msrs(
            self.cpu,
            self.event_writes(group.events.map(counter_control)),
        )
    }

    fn event_writes(self, controls: [u64; CHA_COUNTER_COUNT]) -> impl Iterator<Item = (u64, u64)> {
        icx_spr::event_writes(
            self.architecture.filter_offset(self.id),
            self.architecture.control_offset(self.id, 0),
            controls,
        )
    }

    fn unfreeze(self) -> Result<(), String> {
        self.write_unit_control(self.architecture.unit_unfreeze())
    }

    fn read_counter(self, counter_index: usize) -> Result<u64, String> {
        Msr::open_readonly(self.cpu)?.read(self.architecture.counter_offset(self.id, counter_index))
    }

    fn write_unit_control(self, value: u64) -> Result<(), String> {
        Msr::open(self.cpu)?.write(self.architecture.unit_control_offset(self.id), value)
    }

    /// The MSR writes, as (address, value), that program config `group`:
    /// freeze and reset the unit, clear its filter, then set each counter
    /// control with the reset bit, 0 for unused counters.
    fn config_writes(self, group: &ProgrammedGroup) -> Vec<(u64, u64)> {
        let controls = std::array::from_fn(|index| {
            config::general_control(group, index, u64::from(pmon::COUNTER_RESET))
        });
        std::iter::once((
            self.architecture.unit_control_offset(self.id),
            ICX_UNIT_FREEZE_AND_RESET,
        ))
        .chain(self.event_writes(controls))
        .collect()
    }
}

impl ConfigBox for IcxChaUnit {
    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.config_writes(group))
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.freeze()
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.unfreeze()
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        let index = config::counter_index(slot, CHA_COUNTER_COUNT, false)?
            .expect("CHAs have no fixed counter");
        self.read_counter(index)
    }
}

#[derive(Debug)]
struct IcxChaPackage {
    scope: UncoreScope,
    units: Vec<IcxChaUnit>,
}

impl IcxChaPackage {
    fn new(scope: UncoreScope, units: Vec<IcxChaUnit>) -> Self {
        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

type IcxChaMeasurementSlice = MeasurementSlice<EventGroup>;

#[derive(Debug)]
pub struct IcxChaPrometheusMetrics(super::prometheus::Metrics);

impl IcxChaPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self(super::prometheus::Metrics::register_icx_spr(
            registry,
            super::prometheus::SF_COMPONENTS_HELP,
        ))
    }

    pub fn update(&self, metrics: IcxChaMetrics) {
        self.0.update(metrics);
    }
}

fn discover_packages(architecture: IcxChaArchitecture) -> Result<Vec<IcxChaPackage>, String> {
    let mut packages = Vec::new();

    for leader in uncore_leaders()? {
        packages.push(IcxChaPackage::new(
            leader.scope,
            discover_units(architecture, leader.cpu)?,
        ));
    }

    if packages.is_empty() {
        return Err(format!(
            "failed to discover any {} CHA packages",
            architecture.name()
        ));
    }

    Ok(packages)
}

fn discover_units(architecture: IcxChaArchitecture, cpu: u32) -> Result<Vec<IcxChaUnit>, String> {
    let cha_ids = icx_cha_ids(cpu)?;
    let msr = Msr::open_readonly(cpu)?;
    let mut units = Vec::new();

    for id in cha_ids {
        if msr.read(architecture.unit_control_offset(id)).is_ok()
            && msr.read(architecture.counter_offset(id, 0)).is_ok()
            && msr.read(architecture.control_offset(id, 0)).is_ok()
            && msr.read(architecture.filter_offset(id)).is_ok()
        {
            units.push(IcxChaUnit {
                architecture,
                cpu,
                id,
            });
        }
    }

    if units.is_empty() {
        return Err(format!(
            "failed to discover any {} CHA units on CPU {cpu}",
            architecture.name()
        ));
    }

    Ok(units)
}

fn icx_cha_ids(cpu: u32) -> Result<Vec<usize>, String> {
    match linux_uncore_unit_ids(&["uncore_cha_"], ICX_MAX_CHA_COUNT) {
        Ok(ids) => Ok(ids),
        Err(error) => {
            eprintln!("ocellus: falling back to ICX CAPID for CHA discovery: {error}");
            icx_cha_ids_from_capid_pci(cpu)
        }
    }
}

fn icx_cha_ids_from_capid_pci(cpu: u32) -> Result<Vec<usize>, String> {
    let locations = metal::pci::find_intel_devices_matching_device_id(ICX_CAPID_DEVICE_ID)?;
    let location = pci_location_for_cpu(cpu, &locations, "Ice Lake-SP CAPID")?;
    let device = metal::pci::PciDevice::open_readonly(location)?;
    let capid6 = device.read_u32(ICX_CAPID6_OFFSET)?;
    let capid7 = device.read_u32(ICX_CAPID7_OFFSET)?;

    icx_cha_ids_from_capid(capid6, capid7)
}

fn icx_cha_ids_from_capid(capid6: u32, capid7: u32) -> Result<Vec<usize>, String> {
    let bitmap = u64::from(capid6) | ((u64::from(capid7) & 0xff) << 32);
    let max_count = ICX_CAPID_BITMAP_WIDTH.min(ICX_CHA_MSR_PMON_BOX_CTL.len());
    let count = (0..max_count)
        .filter(|id| ((bitmap >> id) & 1) != 0)
        .count();

    if count == 0 {
        Err("Ice Lake-SP CAPID reports zero available CHAs".to_string())
    } else {
        Ok((0..count).collect())
    }
}

fn probe_writable_msrs(packages: &[IcxChaPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

fn counter_control(event: EventSpec) -> u64 {
    // ICX adds the legacy enable, overflow and reset bits to every default slot.
    event.control() | u64::from(pmon::counter_control(0, 0, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::cha::icx_spr::TRANSACTIONS;
    use crate::metrics::cha::tor::{EXPECTED_TRANSACTIONS, Request, Transaction};
    use crate::metrics::cha::{
        ChaCacheState, ChaEventKind, ChaEventMeasurement, ChaRequestSource, ChaTransactionResult,
    };
    use EventSpec as IcxChaEventSpec;
    use Transaction as IcxChaTransaction;

    type IcxChaCounterKind = ChaTransactionResult;
    type IcxChaEventKind = crate::metrics::cha::DirectEvent<Transaction>;

    #[test]
    fn pins_icx_default_events_and_control_words() {
        icx_spr::assert_default_groups(
            &ICX_CHA_EVENT_GROUPS,
            counter_control,
            0x0052_0000,
            0x00,
            (ChaLookupOperation::Write, 0x1a42_0000_0000),
        );
    }

    #[test]
    fn encodes_icx_umask_ext_events_with_legacy_counter_control_bits() {
        let group = ICX_CHA_EVENT_GROUPS[14];
        assert_eq!(counter_control(group.events[1]), 0x00c8_f3fd_0052_0435);
    }

    #[test]
    fn configured_and_default_icx_cha_controls_keep_distinct_reset_and_unused_bits() {
        use crate::metrics::uncore::spr_pmon::fixtures;

        let mut events = ICX_CHA_EVENT_GROUPS[14].events;
        events[0].umask_ext = 0x03ff_ffff;
        assert_eq!(
            events.map(counter_control),
            [
                0x03ff_ffff_0052_0436,
                0x00c8_f3fd_0052_0435,
                0x0052_0000,
                0x0052_0000
            ]
        );
        assert_eq!(
            fixtures::cha_controls(IntelServerCpuModel::IceLakeXeon, 0x03ff_ffff),
            [0x03ff_ffff_0050_0436, 0x00c8_f3fd_0050_0435, 0x0050_0000, 0]
        );
    }

    #[test]
    fn builds_icx_io_itom_umask_ext_from_bitfields() {
        use ChaRequestSource::{Ia, Io};
        use ChaTransactionResult::{Hit, Miss};
        for (source, result, expected) in [
            (Ia, Hit, 0xcc47fd),
            (Ia, Miss, 0xcc47fe),
            (Io, Hit, 0xcc43fd),
            (Io, Miss, 0xcc43fe),
        ] {
            assert_eq!(Request::ItoM.umask_ext(source, result), expected);
        }
    }

    #[test]
    fn builds_icx_io_rfo_umask_ext_from_bitfields() {
        use ChaTransactionResult::{Hit, Miss};
        assert_eq!(Request::Rfo.umask_ext(ChaRequestSource::Io, Hit), 0xc803fd);
        assert_eq!(Request::Rfo.umask_ext(ChaRequestSource::Io, Miss), 0xc803fe);
    }

    #[test]
    fn uses_icx_transaction_umask_ext_values() {
        use crate::metrics::cha::DirectEvent::{TransactionInsert, TransactionOccupancy};
        use ChaTransactionResult::{Hit, Miss};

        let mut groups = ICX_CHA_EVENT_GROUPS[14..].iter();
        for (index, (tx, label, mask, [hit, miss])) in EXPECTED_TRANSACTIONS.into_iter().enumerate()
        {
            assert_eq!(TRANSACTIONS[index], tx);
            assert_eq!(tx.label().as_str(), label);
            for (result, ext) in [(Hit, hit), (Miss, miss)] {
                assert_eq!(
                    groups.next().unwrap().events,
                    [
                        IcxChaEventSpec::new(TransactionOccupancy(tx, result), 0x36, mask, ext),
                        IcxChaEventSpec::new(TransactionInsert(tx, result), 0x35, mask, ext),
                        IcxChaEventSpec::transaction_clockticks(tx, result, 0x00),
                        IcxChaEventSpec::unused(),
                    ]
                );
            }
        }
        assert!(groups.next().is_none());
    }

    #[test]
    fn uses_documented_icx_llc_victim_events() {
        let group = ICX_CHA_EVENT_GROUPS[13];

        assert_eq!(
            group.events,
            [
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::All)),
                    0x37,
                    0x0f,
                    0
                ),
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::M)),
                    0x37,
                    0x01,
                    0
                ),
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::E)),
                    0x37,
                    0x02,
                    0
                ),
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::S)),
                    0x37,
                    0x04,
                    0
                ),
            ]
        );
    }

    #[test]
    fn uses_documented_icx_llc_lookup_events() {
        let group = ICX_CHA_EVENT_GROUPS[9];

        assert_eq!(
            group.events,
            [
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcLookup(
                        ChaCacheState::F,
                        ChaLookupOperation::Read
                    )),
                    0x34,
                    0x80,
                    0x1bc1
                ),
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcLookup(
                        ChaCacheState::F,
                        ChaLookupOperation::Write
                    )),
                    0x34,
                    0x80,
                    0x1a42
                ),
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcLookup(
                        ChaCacheState::F,
                        ChaLookupOperation::RemoteSnoop
                    )),
                    0x34,
                    0x80,
                    0x1c19
                ),
                IcxChaEventSpec::new(
                    IcxChaEventKind::Exported(ChaEventKind::LlcLookup(
                        ChaCacheState::F,
                        ChaLookupOperation::Any
                    )),
                    0x34,
                    0x80,
                    0x20
                ),
            ]
        );
    }

    #[test]
    fn exports_icx_llc_lookup_mask_08_as_sf_h() {
        let lookups: Vec<_> = ICX_CHA_EVENT_GROUPS
            .iter()
            .flat_map(|group| group.events)
            .filter_map(|event| match event.kind {
                IcxChaEventKind::Exported(kind @ ChaEventKind::LlcLookup(state, _)) => {
                    Some((kind, state, event.umask))
                }
                _ => None,
            })
            .collect();
        let mask_08_labels: Vec<_> = lookups
            .iter()
            .filter(|(_, _, umask)| *umask == 0x08)
            .map(|(_, state, _)| state.label())
            .collect();
        assert_eq!(mask_08_labels, ["sf_h"; 4]);

        let scope = UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        };
        let measurements = lookups
            .iter()
            .map(|(kind, _, _)| {
                (
                    *kind,
                    ChaEventMeasurement {
                        running_seconds: Duration::from_secs(1).as_secs_f64(),
                        represented_unit_count: 1,
                        value: 1.0,
                    },
                )
            })
            .collect();
        let metrics = llc_lookup_metrics(scope, &measurements).unwrap();

        assert!(metrics.iter().any(|metric| metric.state.label() == "sf_h"));
    }

    #[test]
    fn discovers_icx_cha_ids_from_capid_bitmap() {
        assert_eq!(
            icx_cha_ids_from_capid(0x0000_0f0f, 0).unwrap(),
            (0..8).collect::<Vec<usize>>()
        );
        assert_eq!(
            icx_cha_ids_from_capid(0, 0xff).unwrap(),
            (0..8).collect::<Vec<usize>>()
        );
        assert!(icx_cha_ids_from_capid(0, 0).is_err());
    }

    #[test]
    fn icx_ia_drd_uses_direct_hit_events() {
        let group = ICX_CHA_EVENT_GROUPS[22];

        assert_eq!(group.events[0].event, 0x36);
        assert_eq!(group.events[0].umask, 0x01);
        assert_eq!(group.events[0].umask_ext, 0xc817fd);
        assert_eq!(group.events[1].event, 0x35);
        assert_eq!(group.events[1].umask, 0x01);
        assert_eq!(group.events[1].umask_ext, 0xc817fd);
    }

    #[test]
    fn exports_icx_rates_and_components_from_unequal_cha_windows() {
        let measurements = crate::metrics::cha::tests::direct_measurements(ICX_CHA_EVENT_GROUPS);
        let metrics = from_measurements(measurements).unwrap();
        assert_eq!(metrics.request_queues[0].occupancy_entries, 1.0);
        assert_eq!(metrics.transactions[0].hit_rate, 2.0 / 3.0);
        assert_eq!(
            metrics.transaction_results[0].bandwidth_bytes_per_second,
            32_000.0
        );
        assert_eq!(
            metrics.transaction_results[1].bandwidth_bytes_per_second,
            16_000.0
        );
        assert_eq!(metrics.sf_evictions.len(), 3);
        let mut registry = Registry::default();
        IcxChaPrometheusMetrics::register(&mut registry).update(metrics);
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
        assert!(text.contains("ocellus_cha_sf_eviction_bytes_per_second{die=\"2\",die_group=\"unknown\",package=\"3\",state=\"m\"} 32000.0"));
        assert!(!text.contains("SPR/EMR"));
        assert!(text.contains("operation=\"write\",package=\"3\",state=\"sf_h\""));
    }

    #[test]
    fn exports_direct_hit_and_miss_for_icx_transactions() {
        let mut accumulator = ChaMeasurementAccumulator::default();
        let scope = UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        };
        let measurement = |value: u64| ChaEventMeasurement {
            represented_unit_count: 4,
            running_seconds: 0.1,
            value: value as f64,
        };

        accumulator.add(
            scope,
            IcxChaEventKind::TransactionInsert(
                IcxChaTransaction::IaSpecItoM,
                IcxChaCounterKind::Hit,
            ),
            measurement(30),
        );
        accumulator.add(
            scope,
            IcxChaEventKind::TransactionOccupancy(
                IcxChaTransaction::IaSpecItoM,
                IcxChaCounterKind::Hit,
            ),
            measurement(70),
        );
        accumulator.add(
            scope,
            IcxChaEventKind::TransactionClockticks(
                IcxChaTransaction::IaSpecItoM,
                IcxChaCounterKind::Hit,
            ),
            measurement(100),
        );
        accumulator.add(
            scope,
            IcxChaEventKind::TransactionInsert(
                IcxChaTransaction::IaSpecItoM,
                IcxChaCounterKind::Miss,
            ),
            measurement(10),
        );
        accumulator.add(
            scope,
            IcxChaEventKind::TransactionOccupancy(
                IcxChaTransaction::IaSpecItoM,
                IcxChaCounterKind::Miss,
            ),
            measurement(20),
        );
        accumulator.add(
            scope,
            IcxChaEventKind::TransactionClockticks(
                IcxChaTransaction::IaSpecItoM,
                IcxChaCounterKind::Miss,
            ),
            measurement(100),
        );

        let measurements = accumulator.scopes;
        let scope_measurements = measurements.get(&scope).unwrap();
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionInsert(
                    IcxChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Hit,
                ))
                .unwrap()
                .value,
            30.0
        );
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionOccupancy(
                    IcxChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Hit,
                ))
                .unwrap()
                .value,
            70.0
        );
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionInsert(
                    IcxChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Miss,
                ))
                .unwrap()
                .value,
            10.0
        );
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionClockticks(
                    IcxChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Hit,
                ))
                .unwrap()
                .value,
            100.0
        );
    }

    #[test]
    fn partitions_cha_units_spatially() {
        let slice = IcxChaMeasurementSlice {
            duration: Duration::from_millis(1),
            groups: [None; CHA_COUNTER_COUNT],
            partition_offset: 1,
            partition_width: 4,
        };

        assert_eq!(slice.partition(0, 8), 0);
        assert_eq!(slice.partition(1, 8), 1);
        assert_eq!(slice.partition(6, 8), 3);
        assert_eq!(slice.partition(7, 8), 0);
    }

    fn config_collector() -> IcxChaCollector {
        let package = |package_id, cpu| {
            IcxChaPackage::new(
                UncoreScope {
                    die_group_id: None,
                    die_id: None,
                    package_id,
                },
                [0, 1, 5]
                    .map(|id| IcxChaUnit {
                        architecture: IcxChaArchitecture::Icx,
                        cpu,
                        id,
                    })
                    .to_vec(),
            )
        };

        IcxChaCollector::from_packages(
            IcxChaArchitecture::Icx,
            vec![package(0, 0), package(1, 32)],
            |_| Ok(()),
        )
        .unwrap()
    }

    #[test]
    fn validates_die_and_unit_ids_before_writable_probes() {
        let architecture = IcxChaArchitecture::Icx;
        super::super::assert_cha_topology(|inputs, probe| {
            let packages = inputs
                .into_iter()
                .map(|(scope, cpu, ids)| {
                    IcxChaPackage::new(
                        scope,
                        ids.into_iter()
                            .map(|id| IcxChaUnit {
                                architecture,
                                cpu,
                                id,
                            })
                            .collect(),
                    )
                })
                .collect();
            let collector =
                IcxChaCollector::from_packages(architecture, packages, |u| probe(u.cpu, u.id))?;
            Ok((collector.config_units(), collector.topology.get(3, 5)?.cpu))
        });
    }

    #[test]
    fn programs_a_config_group_on_one_cha() {
        // UNC_CHA_TOR_INSERTS.IA_HIT_DRD and UNC_CHA_CLOCKTICKS as the spec
        // programs them.
        let group = config::fixtures::group(
            0,
            0,
            &[5],
            &[
                (CounterSlot::General(0), 0x00c8_17fd_0050_0135),
                (CounterSlot::General(2), 0x0050_0000),
            ],
        );
        let unit = IcxChaUnit {
            architecture: IcxChaArchitecture::Icx,
            cpu: 3,
            id: 5,
        };

        let controls = ICX_CHA_EVENT_GROUPS[22].events.map(counter_control);
        assert_eq!(
            unit.event_writes(controls).collect::<Vec<_>>(),
            [
                (0x0e4b, 0),
                (0x0e47, 0x00c8_17fd_0052_0136),
                (0x0e48, 0x00c8_17fd_0052_0135),
                (0x0e49, 0x0052_0000),
                (0x0e4a, 0x0052_0000),
            ]
        );
        assert_eq!(
            unit.config_writes(&group),
            [
                (0x0e46, 0x10103),
                (0x0e4b, 0),
                (0x0e47, 0x00c8_17fd_0052_0135),
                (0x0e48, 0),
                (0x0e49, 0x0052_0000),
                (0x0e4a, 0),
            ]
        );
    }

    #[test]
    fn runs_cha_configs_on_discovered_chas() {
        super::super::assert_config_targets(
            super::super::ChaCollector::Icx(config_collector()),
            "CHA",
            None,
            2,
        );
        let units = BTreeMap::from([
            (0, BTreeSet::from([0, 1, 5])),
            (1, BTreeSet::from([0, 1, 5])),
        ]);
        config::fixtures::assert_runs_configs(
            &mut crate::metrics::cha::ChaCollector::Icx(config_collector()),
            BoxType::Cha,
            units,
            CHA_COUNTER_COUNT,
            false,
        );
    }

    #[test]
    fn schedules_cha_config_groups() {
        config::fixtures::assert_config_schedule(BoxType::Cha);
    }
}
