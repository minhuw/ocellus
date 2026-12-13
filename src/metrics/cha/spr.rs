use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

pub use super::ChaSample as SprChaMetrics;
use super::icx_spr::{self, EventGroup};
use super::sampling::{MeasurementSlice, SamplingPhase};
use crate::metal;
use crate::metal::msr::Msr;
use crate::metrics::cha::{
    CHA_COUNTER_COUNT, ChaCacheState, ChaLlcLookupMetrics, ChaLookupOperation,
    ChaMeasurementAccumulator, ChaMultiplexMode, ChaSfEvictionMetrics, ScopeMeasurements,
    linux_uncore_unit_ids, pci_location_for_cpu, sf_eviction_metrics,
};
use crate::metrics::uncore;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::skx::{UncoreScope, uncore_leaders};
use crate::metrics::uncore::spr_pmon::{self, RESET_SEQUENCE};
use crate::pmu_config::types::{
    BoxType, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const SPR_CHA_COUNT_DEVICE_ID: u16 = 0x325b;
const SPR_CHA_COUNT_LOW_OFFSET: u64 = 0x9c;
const SPR_CHA_COUNT_HIGH_OFFSET: u64 = 0xa0;
const SPR_EMR_CHA_NAME: &str = "SPR/EMR";
const SPR_CHA_CLOCK_EVENT: u8 = 0x01;
const SPR_MAX_CHA_COUNT: usize = 128;
const SPR_MSR_UNC_CBO_CONFIG: u64 = 0x2ffe;

const fn spr_cha_counter_offset(cha_id: usize, counter_index: usize) -> u64 {
    0x2008 + 0x10 * cha_id as u64 + counter_index as u64
}

const fn spr_cha_control_offset(cha_id: usize, counter_index: usize) -> u64 {
    0x2002 + 0x10 * cha_id as u64 + counter_index as u64
}

const fn spr_cha_filter_offset(cha_id: usize) -> u64 {
    0x200e + 0x10 * cha_id as u64
}

const fn spr_cha_unit_control_offset(cha_id: usize) -> u64 {
    0x2000 + 0x10 * cha_id as u64
}

pub(crate) fn check_fixed_msrs(
    mut check: impl FnMut(u64, std::fmt::Arguments<'_>) -> Result<(), String>,
) -> Result<(), String> {
    check(
        SPR_MSR_UNC_CBO_CONFIG,
        format_args!("CHA count (CBO_CONFIG)"),
    )?;
    for id in 0..SPR_MAX_CHA_COUNT {
        check(
            spr_cha_unit_control_offset(id),
            format_args!("CHA {id} unit control"),
        )?;
        check(spr_cha_filter_offset(id), format_args!("CHA {id} filter"))?;
        for index in 0..CHA_COUNTER_COUNT {
            check(
                spr_cha_control_offset(id, index),
                format_args!("CHA {id} control {index}"),
            )?;
            check(
                spr_cha_counter_offset(id, index),
                format_args!("CHA {id} counter {index}"),
            )?;
        }
    }
    Ok(())
}

pub(crate) const EVENT_GROUP_COUNT: usize = icx_spr::GROUP_COUNT;

pub(super) const SPR_EMR_CHA_EVENT_GROUPS: [EventGroup; EVENT_GROUP_COUNT] =
    icx_spr::event_groups(SPR_CHA_CLOCK_EVENT, (ChaLookupOperation::Rfo, 0x1bc8));

pub(super) fn from_measurements(
    measurements: ChaMeasurementAccumulator,
) -> Result<SprChaMetrics, String> {
    icx_spr::from_measurements(
        measurements,
        spr_llc_lookup_metrics,
        spr_sf_eviction_metrics,
    )
}

#[derive(Debug)]
pub struct SprChaCollector {
    /// The PMU config counted instead of the default groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    phase: SamplingPhase,
    packages: Vec<SprChaPackage>,
    topology: config::ConfigTopology<SprChaUnit>,
}

impl SprChaCollector {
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
                "{SPR_EMR_CHA_NAME} CHA measure interval must be non-zero"
            ));
        }
        let accumulator = super::active_config(&mut self.config)?;
        self.topology.sample(accumulator, interval, cycle).await
    }

    pub fn new() -> Result<Self, String> {
        let collector = Self::from_packages(discover_packages()?, SprChaUnit::freeze_and_reset)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(
        mut packages: Vec<SprChaPackage>,
        probe: impl FnMut(SprChaUnit) -> Result<(), String>,
    ) -> Result<Self, String> {
        let topology = super::probe_units(
            "SPR/EMR CHA",
            packages.iter_mut().map(|p| (p.scope, &mut p.units)),
            |unit| unit.id,
            probe,
        )?;
        Ok(Self {
            config: None,
            phase: SamplingPhase::default(),
            packages,
            topology,
        })
    }

    pub fn set_multiplex_mode(&mut self, mode: ChaMultiplexMode) {
        self.phase.set_mode(
            mode,
            format_args!("{SPR_EMR_CHA_NAME} CHA"),
            "CHA",
            self.packages.iter().map(|p| (p.scope, p.units.len())),
        );
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SprChaMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{SPR_EMR_CHA_NAME} CHA measure interval must be non-zero"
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
                    SprChaUnit::freeze_and_reset,
                    SprChaUnit::program,
                )
                .await?;
            icx_spr::record_slice(&mut measurements, &partitions);
        }

        let metrics = from_measurements(measurements)?;
        self.phase
            .advance(SPR_EMR_CHA_EVENT_GROUPS.len(), measured_slice_count);
        Ok(metrics)
    }

    fn schedule(&self, interval: Duration) -> Vec<SprChaMeasurementSlice> {
        self.phase.schedule(&SPR_EMR_CHA_EVENT_GROUPS, interval)
    }
}

#[derive(Clone, Copy, Debug)]
struct SprChaUnit {
    cpu: u32,
    id: usize,
}

impl SprChaUnit {
    fn freeze(self) -> Result<(), String> {
        self.write_unit_control(spr_pmon::UNIT_FREEZE)
    }

    fn freeze_and_reset(self) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.reset_writes())
    }

    fn reset_writes(self) -> impl Iterator<Item = (u64, u64)> {
        let unit_control = spr_cha_unit_control_offset(self.id);
        RESET_SEQUENCE
            .into_iter()
            .map(move |word| (unit_control, u64::from(word)))
    }

    fn program(self, group: EventGroup) -> Result<(), String> {
        uncore::write_msrs(
            self.cpu,
            self.event_writes(group.events.map(icx_spr::EventSpec::control)),
        )
    }

    fn event_writes(self, controls: [u64; CHA_COUNTER_COUNT]) -> impl Iterator<Item = (u64, u64)> {
        icx_spr::event_writes(
            spr_cha_filter_offset(self.id),
            spr_cha_control_offset(self.id, 0),
            controls,
        )
    }

    fn unfreeze(self) -> Result<(), String> {
        self.write_unit_control(spr_pmon::UNIT_UNFREEZE)
    }

    fn read_counter(self, counter_index: usize) -> Result<u64, String> {
        Msr::open_readonly(self.cpu)?.read(spr_cha_counter_offset(self.id, counter_index))
    }

    fn write_unit_control(self, value: u32) -> Result<(), String> {
        Msr::open(self.cpu)?.write(spr_cha_unit_control_offset(self.id), u64::from(value))
    }

    /// The MSR writes, as (address, value), that program config `group`:
    /// freeze the unit, reset its controls and then its counters, clear its
    /// filter, then set each counter control, 0 for unused counters. The
    /// controls take no reset bit: the unit resets the counters.
    fn config_writes(self, group: &ProgrammedGroup) -> Vec<(u64, u64)> {
        let controls = std::array::from_fn(|index| config::general_control(group, index, 0));
        self.reset_writes()
            .chain(self.event_writes(controls))
            .collect()
    }
}

impl ConfigBox for SprChaUnit {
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
struct SprChaPackage {
    scope: UncoreScope,
    units: Vec<SprChaUnit>,
}

impl SprChaPackage {
    fn new(scope: UncoreScope, units: Vec<SprChaUnit>) -> Self {
        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

type SprChaMeasurementSlice = MeasurementSlice<EventGroup>;

#[derive(Debug)]
pub struct SprChaPrometheusMetrics(super::prometheus::Metrics);

impl SprChaPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self(super::prometheus::Metrics::register_icx_spr(
            registry,
            "CHA snoop filter eviction bandwidth in bytes per second. On SPR/EMR all = M + E + S. Query all or sum the components, never both",
        ))
    }

    pub fn update(&self, metrics: SprChaMetrics) {
        self.0.update(metrics);
    }
}

fn discover_packages() -> Result<Vec<SprChaPackage>, String> {
    let mut packages = Vec::new();

    for leader in uncore_leaders()? {
        packages.push(SprChaPackage::new(
            leader.scope,
            discover_units(leader.cpu)?,
        ));
    }

    if packages.is_empty() {
        return Err(format!(
            "failed to discover any {SPR_EMR_CHA_NAME} CHA packages"
        ));
    }

    Ok(packages)
}

fn discover_units(cpu: u32) -> Result<Vec<SprChaUnit>, String> {
    let ids = spr_cha_ids(cpu)?;
    let msr = Msr::open_readonly(cpu)?;
    let mut units = Vec::new();

    for id in ids {
        if msr.read(spr_cha_unit_control_offset(id)).is_ok()
            && msr.read(spr_cha_counter_offset(id, 0)).is_ok()
            && msr.read(spr_cha_control_offset(id, 0)).is_ok()
            && msr.read(spr_cha_filter_offset(id)).is_ok()
        {
            units.push(SprChaUnit { cpu, id });
        }
    }

    if units.is_empty() {
        return Err(format!(
            "failed to discover any {SPR_EMR_CHA_NAME} CHA units on CPU {cpu}"
        ));
    }

    Ok(units)
}

fn spr_cha_ids(cpu: u32) -> Result<Vec<usize>, String> {
    match linux_uncore_unit_ids(&["uncore_cha_"], SPR_MAX_CHA_COUNT) {
        Ok(ids) => Ok(ids),
        Err(error) => {
            eprintln!("ocellus: falling back to {SPR_EMR_CHA_NAME} MSR CHA count: {error}");
            let count = spr_cha_count(cpu)?.min(SPR_MAX_CHA_COUNT);
            Ok((0..count).collect())
        }
    }
}

fn spr_cha_count(cpu: u32) -> Result<usize, String> {
    match spr_cha_count_from_msr(cpu) {
        Ok(count) => return Ok(count),
        Err(error) => {
            eprintln!("ocellus: falling back to {SPR_EMR_CHA_NAME} CAPID on CPU {cpu}: {error}")
        }
    }
    capid_count_or_probe(
        metal::pci::find_intel_devices_matching_device_id(SPR_CHA_COUNT_DEVICE_ID),
        |locations| pci_location_for_cpu(cpu, locations, "SPR/EMR CHA count"),
        spr_cha_count_from_pci,
        || probe_cha_count(cpu),
    )
}

fn capid_count_or_probe(
    locations: Result<Vec<metal::pci::PciLocation>, String>,
    map: impl FnOnce(&[metal::pci::PciLocation]) -> Result<metal::pci::PciLocation, String>,
    read: impl FnOnce(metal::pci::PciLocation) -> Result<usize, String>,
    probe: impl FnOnce() -> Result<usize, String>,
) -> Result<usize, String> {
    // Missing or unreadable CAPID permits a local MSR probe. If devices
    // exist, their affinity must identify the target unambiguously.
    let reason = match locations {
        Err(error) => error,
        Ok(devices) if devices.is_empty() => "no CAPID device".to_string(),
        Ok(devices) => {
            let location = map(&devices)?;
            match read(location) {
                Ok(0) => format!("PCI {location} reports zero CHAs"),
                Ok(count) => return Ok(count),
                Err(error) => error,
            }
        }
    };
    eprintln!("ocellus: falling back to {SPR_EMR_CHA_NAME} CHA MSR probing: {reason}");
    probe()
}

fn probe_cha_count(cpu: u32) -> Result<usize, String> {
    let msr = Msr::open_readonly(cpu)?;
    let mut count = 0;
    for id in 0..SPR_MAX_CHA_COUNT {
        if msr.read(spr_cha_unit_control_offset(id)).is_ok() {
            count += 1;
        } else if count > 0 {
            break;
        }
    }
    if count == 0 {
        Err(format!(
            "failed to discover {SPR_EMR_CHA_NAME} CHA count on CPU {cpu}"
        ))
    } else {
        Ok(count)
    }
}

fn spr_cha_count_from_msr(cpu: u32) -> Result<usize, String> {
    let count = Msr::open_readonly(cpu)?.read(SPR_MSR_UNC_CBO_CONFIG)? as usize;
    if count == 0 || count > SPR_MAX_CHA_COUNT {
        Err(format!(
            "{SPR_EMR_CHA_NAME} MSR 0x{SPR_MSR_UNC_CBO_CONFIG:x} reports invalid CHA count {count}"
        ))
    } else {
        Ok(count)
    }
}

fn spr_cha_count_from_pci(location: metal::pci::PciLocation) -> Result<usize, String> {
    let device = metal::pci::PciDevice::open_readonly(location)?;
    let low = device.read_u32(SPR_CHA_COUNT_LOW_OFFSET)?;
    let high = device.read_u32(SPR_CHA_COUNT_HIGH_OFFSET)?;

    Ok((low.count_ones() + high.count_ones()) as usize)
}

fn probe_writable_msrs(packages: &[SprChaPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

fn spr_llc_lookup_metrics(
    scope: UncoreScope,
    measurements: &ScopeMeasurements,
) -> Result<Vec<ChaLlcLookupMetrics>, String> {
    super::lookup_metrics(
        scope,
        measurements,
        &super::LLC_LOOKUP_STATES,
        &[
            ChaLookupOperation::Read,
            ChaLookupOperation::Rfo,
            ChaLookupOperation::RemoteSnoop,
            ChaLookupOperation::Any,
        ],
    )
}

fn spr_sf_eviction_metrics(
    scope: UncoreScope,
    measurements: &ScopeMeasurements,
) -> Result<Vec<ChaSfEvictionMetrics>, String> {
    // EMR uncore guide 817509 table 2-120: the M/E/S umasks are disjoint.
    let mut metrics = sf_eviction_metrics(scope, measurements)?;
    metrics.push(ChaSfEvictionMetrics {
        bytes_per_second: metrics.iter().map(|metric| metric.bytes_per_second).sum(),
        scope,
        state: ChaCacheState::All,
    });

    Ok(metrics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::cha::icx_spr::TRANSACTIONS;
    use crate::metrics::cha::tor::{EXPECTED_TRANSACTIONS, Request, Transaction};
    use crate::metrics::cha::{
        ChaEventKind, ChaEventMeasurement, ChaRequestSource, ChaTransactionResult,
    };
    use Transaction as SprChaTransaction;
    use icx_spr::EventSpec as SprChaEventSpec;

    type SprChaCounterKind = ChaTransactionResult;
    type SprChaEventKind = crate::metrics::cha::DirectEvent<Transaction>;

    #[test]
    fn capid_mapping_errors_cannot_fall_through_to_msr_probing() {
        use crate::metal::{
            pci::PciLocation,
            topology::{CpuTopology, TopologyLevel, TopologyLevelKind},
        };
        let devices = [0, 1].map(|bus| PciLocation {
            bus,
            device: 0x1e,
            function: 3,
            group: 0,
        });
        let cpus = [0, 1].map(|cpu| CpuTopology {
            cpu,
            levels: vec![TopologyLevel {
                kind: TopologyLevelKind::Package,
                id: cpu,
                shift: 4,
            }],
            x2apic_id: cpu,
        });
        let count = |locations: &[PciLocation], affinity: &[u32], value: Result<usize, String>| {
            capid_count_or_probe(
                Ok(locations.to_vec()),
                |locations| {
                    super::super::pci_location_for_cpu_with_local_cpus(
                        0,
                        locations,
                        "SPR/EMR CHA count",
                        &cpus,
                        |_| Ok(affinity.to_vec()),
                    )
                },
                |_| value,
                || Ok(42),
            )
        };
        for (locations, affinity, reason) in [
            (&devices[..], &[0][..], "both map"),
            (&devices[..1], &[1, 0][..], "ambiguous"),
            (&devices[..1], &[1][..], "failed to map"),
        ] {
            let error = count(locations, affinity, Ok(8)).unwrap_err();
            assert!(
                error.contains(reason) && error.contains("0000:00:1e.3"),
                "{error}"
            );
        }
        assert_eq!(count(&devices[..1], &[0], Ok(8)), Ok(8));
        assert_eq!(count(&[], &[], Ok(8)), Ok(42));
        assert_eq!(count(&devices[..1], &[0], Ok(0)), Ok(42));
        assert_eq!(count(&devices[..1], &[0], Err("read".into())), Ok(42));
    }

    #[test]
    fn pins_spr_default_events_and_control_words() {
        icx_spr::assert_default_groups(
            &SPR_EMR_CHA_EVENT_GROUPS,
            SprChaEventSpec::control,
            0,
            0x01,
            (ChaLookupOperation::Rfo, 0x1bc8_0000_0000),
        );
    }

    #[test]
    fn encodes_spr_umask_ext_events_without_legacy_counter_control_bits() {
        let group = SPR_EMR_CHA_EVENT_GROUPS[14];
        assert_eq!(group.events[1].control(), 0x00c8_f3fd_0000_0435);
    }

    #[test]
    fn configured_and_default_cha_controls_match_on_spr_and_emr() {
        use crate::arch::IntelServerCpuModel::{EmeraldRapids, SapphireRapids};

        let mut events = SPR_EMR_CHA_EVENT_GROUPS[14].events;
        events[0].umask_ext = u32::MAX;
        let expected = [0xffff_ffff_0000_0436, 0x00c8_f3fd_0000_0435, 1, 0];
        assert_eq!(events.map(SprChaEventSpec::control), expected);
        for model in [SapphireRapids, EmeraldRapids] {
            assert_eq!(spr_pmon::fixtures::cha_controls(model, u32::MAX), expected);
        }
    }

    #[test]
    fn builds_spr_transaction_umask_ext_from_bitfields() {
        use ChaRequestSource::{Ia, Io};
        use ChaTransactionResult::{Hit, Miss};
        for (request, source, result, expected) in [
            (Request::Drd, Ia, Hit, 0xc817fd),
            (Request::Rfo, Ia, Miss, 0xc807fe),
            (Request::ItoM, Io, Hit, 0xcc43fd),
            (Request::ItoMCacheNear, Io, Miss, 0xcd43fe),
        ] {
            assert_eq!(request.umask_ext(source, result), expected);
        }
    }

    #[test]
    fn builds_spr_transaction_umask_ext_values() {
        use crate::metrics::cha::DirectEvent::{TransactionInsert, TransactionOccupancy};
        use ChaTransactionResult::{Hit, Miss};

        let mut groups = SPR_EMR_CHA_EVENT_GROUPS[14..].iter();
        for (index, (tx, label, mask, [hit, miss])) in EXPECTED_TRANSACTIONS.into_iter().enumerate()
        {
            assert_eq!(TRANSACTIONS[index], tx);
            assert_eq!(tx.label().as_str(), label);
            for (result, ext) in [(Hit, hit), (Miss, miss)] {
                assert_eq!(
                    groups.next().unwrap().events,
                    [
                        SprChaEventSpec::new(TransactionOccupancy(tx, result), 0x36, mask, ext),
                        SprChaEventSpec::new(TransactionInsert(tx, result), 0x35, mask, ext),
                        SprChaEventSpec::transaction_clockticks(tx, result, 0x01),
                        SprChaEventSpec::unused(),
                    ]
                );
            }
        }
        assert!(groups.next().is_none());
    }

    #[test]
    fn uses_documented_spr_llc_victim_events() {
        let group = SPR_EMR_CHA_EVENT_GROUPS[13];

        assert_eq!(
            group.events,
            [
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::All)),
                    0x37,
                    0x0f,
                    0
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::M)),
                    0x37,
                    0x01,
                    0
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::E)),
                    0x37,
                    0x02,
                    0
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcVictim(ChaCacheState::S)),
                    0x37,
                    0x04,
                    0
                ),
            ]
        );
    }

    #[test]
    fn uses_documented_spr_llc_lookup_events() {
        let group = SPR_EMR_CHA_EVENT_GROUPS[9];

        assert_eq!(
            group.events,
            [
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcLookup(
                        ChaCacheState::F,
                        ChaLookupOperation::Read
                    )),
                    0x34,
                    0x80,
                    0x1bc1
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcLookup(
                        ChaCacheState::F,
                        ChaLookupOperation::Rfo
                    )),
                    0x34,
                    0x80,
                    0x1bc8
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcLookup(
                        ChaCacheState::F,
                        ChaLookupOperation::RemoteSnoop
                    )),
                    0x34,
                    0x80,
                    0x1c19
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::LlcLookup(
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
    fn uses_spr_sf_state_eviction_events() {
        let group = SPR_EMR_CHA_EVENT_GROUPS[12];

        assert_eq!(
            group.events,
            [
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::SfEviction(ChaCacheState::M)),
                    0x3d,
                    0x01,
                    0
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::SfEviction(ChaCacheState::E)),
                    0x3d,
                    0x02,
                    0
                ),
                SprChaEventSpec::new(
                    SprChaEventKind::Exported(ChaEventKind::SfEviction(ChaCacheState::S)),
                    0x3d,
                    0x04,
                    0
                ),
                SprChaEventSpec::unused(),
            ]
        );
    }

    #[test]
    fn exports_spr_residency_and_sf_total_from_unequal_cha_windows() {
        let measurements =
            crate::metrics::cha::tests::direct_measurements(SPR_EMR_CHA_EVENT_GROUPS);
        let metrics = from_measurements(measurements).unwrap();
        assert_eq!(metrics.transaction_results[0].latency_seconds, 0.002);
        assert_eq!(metrics.transaction_results[1].latency_seconds, 0.004);
        assert_eq!(metrics.transactions[0].latency_seconds, 2.0 / 750.0);
        assert_eq!(metrics.transactions[0].hit_rate, 2.0 / 3.0);
        assert_eq!(metrics.request_queues[0].occupancy_entries, 1.0);
        let mut registry = Registry::default();
        SprChaPrometheusMetrics::register(&mut registry).update(metrics);
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
        assert!(text.contains("all = M + E + S"));
        assert!(text.contains("ocellus_cha_sf_eviction_bytes_per_second{die=\"2\",die_group=\"unknown\",package=\"3\",state=\"all\"} 96000.0"));
        assert!(text.contains("operation=\"rfo\",package=\"3\",state=\"sf_h\""));
    }

    #[test]
    fn derives_spr_all_sf_evictions_from_state_evictions() {
        let scope = UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        };
        let measurements = [
            (ChaCacheState::M, 10),
            (ChaCacheState::E, 20),
            (ChaCacheState::S, 30),
        ]
        .into_iter()
        .map(|(state, value)| {
            (
                ChaEventKind::SfEviction(state),
                ChaEventMeasurement {
                    running_seconds: Duration::from_secs(1).as_secs_f64(),
                    represented_unit_count: 1,
                    value: value as f64,
                },
            )
        })
        .collect();

        let metrics = spr_sf_eviction_metrics(scope, &measurements).unwrap();
        let all = metrics
            .iter()
            .find(|metric| metric.state == ChaCacheState::All)
            .unwrap();

        assert_eq!(metrics.len(), 4);
        assert_eq!(all.bytes_per_second, 60.0 * 64.0);
    }

    #[test]
    fn uses_counter_zero_for_spr_cha_tor_occupancy() {
        let group = SPR_EMR_CHA_EVENT_GROUPS[14];

        assert_eq!(group.events[0].event, 0x36);
        assert_eq!(group.events[1].event, 0x35);
    }

    #[test]
    fn exports_direct_hit_and_miss_for_spr_specitom() {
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
            SprChaEventKind::TransactionInsert(
                SprChaTransaction::IaSpecItoM,
                SprChaCounterKind::Hit,
            ),
            measurement(30),
        );
        accumulator.add(
            scope,
            SprChaEventKind::TransactionOccupancy(
                SprChaTransaction::IaSpecItoM,
                SprChaCounterKind::Hit,
            ),
            measurement(70),
        );
        accumulator.add(
            scope,
            SprChaEventKind::TransactionClockticks(
                SprChaTransaction::IaSpecItoM,
                SprChaCounterKind::Hit,
            ),
            measurement(100),
        );
        accumulator.add(
            scope,
            SprChaEventKind::TransactionInsert(
                SprChaTransaction::IaSpecItoM,
                SprChaCounterKind::Miss,
            ),
            measurement(10),
        );
        accumulator.add(
            scope,
            SprChaEventKind::TransactionOccupancy(
                SprChaTransaction::IaSpecItoM,
                SprChaCounterKind::Miss,
            ),
            measurement(20),
        );
        accumulator.add(
            scope,
            SprChaEventKind::TransactionClockticks(
                SprChaTransaction::IaSpecItoM,
                SprChaCounterKind::Miss,
            ),
            measurement(100),
        );

        let measurements = accumulator.scopes;
        let scope_measurements = measurements.get(&scope).unwrap();
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionInsert(
                    SprChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Hit,
                ))
                .unwrap()
                .value,
            30.0
        );
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionOccupancy(
                    SprChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Hit,
                ))
                .unwrap()
                .value,
            70.0
        );
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionInsert(
                    SprChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Miss,
                ))
                .unwrap()
                .value,
            10.0
        );
        assert_eq!(
            scope_measurements
                .get(&ChaEventKind::TransactionClockticks(
                    SprChaTransaction::IaSpecItoM.label(),
                    ChaTransactionResult::Hit,
                ))
                .unwrap()
                .value,
            100.0
        );
    }

    #[test]
    fn partitions_cha_units_spatially() {
        let slice = SprChaMeasurementSlice {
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

    fn config_collector() -> SprChaCollector {
        let package = |package_id, cpu| {
            SprChaPackage::new(
                UncoreScope {
                    die_group_id: None,
                    die_id: None,
                    package_id,
                },
                [0, 2, 59].map(|id| SprChaUnit { cpu, id }).to_vec(),
            )
        };

        SprChaCollector::from_packages(vec![package(0, 0), package(1, 56)], |_| Ok(())).unwrap()
    }

    #[test]
    fn validates_die_and_unit_ids_before_writable_probes() {
        super::super::assert_cha_topology(|inputs, probe| {
            let packages = inputs
                .into_iter()
                .map(|(scope, cpu, ids)| {
                    SprChaPackage::new(
                        scope,
                        ids.into_iter().map(|id| SprChaUnit { cpu, id }).collect(),
                    )
                })
                .collect();
            let collector = SprChaCollector::from_packages(packages, |u| probe(u.cpu, u.id))?;
            Ok((collector.config_units(), collector.topology.get(3, 5)?.cpu))
        });
    }

    #[test]
    fn programs_a_config_group_on_one_cha() {
        // UNC_CHA_TOR_INSERTS.IO_MISS_ITOM as the spec programs it.
        let group = config::fixtures::group(
            0,
            0,
            &[59],
            &[(CounterSlot::General(1), 0x00cc_43fe_0000_0435)],
        );
        let unit = SprChaUnit { cpu: 3, id: 59 };

        let controls = SPR_EMR_CHA_EVENT_GROUPS[17]
            .events
            .map(SprChaEventSpec::control);
        assert_eq!(
            unit.reset_writes().collect::<Vec<_>>(),
            [(0x23b0, 0x101), (0x23b0, 0x201)]
        );
        assert_eq!(
            unit.event_writes(controls).collect::<Vec<_>>(),
            [
                (0x23be, 0),
                (0x23b2, 0x00cc_43fe_0000_0436),
                (0x23b3, 0x00cc_43fe_0000_0435),
                (0x23b4, 1),
                (0x23b5, 0),
            ]
        );
        assert_eq!(
            unit.config_writes(&group),
            [
                (0x23b0, 0x101),
                (0x23b0, 0x201),
                (0x23be, 0),
                (0x23b2, 0),
                (0x23b3, 0x00cc_43fe_0000_0435),
                (0x23b4, 0),
                (0x23b5, 0),
            ]
        );
    }

    #[test]
    fn runs_cha_configs_on_discovered_chas() {
        super::super::assert_config_targets(
            super::super::ChaCollector::Spr(config_collector()),
            "CHA",
            None,
            1,
        );
        let units = BTreeMap::from([
            (0, BTreeSet::from([0, 2, 59])),
            (1, BTreeSet::from([0, 2, 59])),
        ]);
        for collector in [
            crate::metrics::cha::ChaCollector::Spr(config_collector()),
            crate::metrics::cha::ChaCollector::Emr(config_collector()),
        ] {
            let mut collector = collector;
            config::fixtures::assert_runs_configs(
                &mut collector,
                BoxType::Cha,
                units.clone(),
                CHA_COUNTER_COUNT,
                false,
            );
        }
    }

    #[test]
    fn schedules_cha_config_groups() {
        config::fixtures::assert_config_schedule(BoxType::Cha);
    }
}
