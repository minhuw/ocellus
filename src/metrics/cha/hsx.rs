use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

pub use super::CommonSample as HsxChaMetrics;
pub(crate) use super::cbo::llc_lookup_state_bits as hsx_llc_lookup_state_bits;
use super::cbo::{self, TorCounterKind as HsxTorCounterKind, counter_control};
use super::filtered;
use super::hsx_skx as msrs;
use super::sampling::{MeasurementSlice, SamplingPhase};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metal::topology::TopologyLevelKind;
use crate::metrics::cha::{
    CHA_COUNTER_COUNT, ChaCacheState, ChaLookupOperation, ChaMultiplexMode, ChaTransactionLabel,
    LLC_LOOKUP_OPERATIONS, ScopeMeasurements, linux_uncore_unit_ids,
};
use crate::metrics::uncore;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::hsx::{self, HsxUncoreScope};
use crate::pmu_config::types::{
    ChaFilters, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const HSX_CBO_EVENT_GROUP_COUNT: usize = 21;
pub(crate) const EVENT_GROUP_COUNT: usize = HSX_CBO_EVENT_GROUP_COUNT;
const HSX_CBO_EXPORTED_TRANSACTION_COUNT: usize = 7;
const HSX_MAX_CBO_COUNT: usize = 32;

const BOXES: &str = "Haswell/Broadwell CBos";

const CBO_FILTER0_STATE_SHIFT: u32 = 17;
const CBO_FILTER0_THREAD_ID_SHIFT: u32 = 0;
const CBO_FILTER1_OPCODE_SHIFT: u32 = 20;
const CBO_PCIE_REQUEST_TID: u16 = 0x3e;

const TOR_INSERTS_EVENT: u8 = 0x35;
const TOR_OCCUPANCY_EVENT: u8 = 0x36;
const TOR_OPCODE_UMASK: u8 = 0x01;
const TOR_MISS_OPCODE_UMASK: u8 = 0x03;

const HSX_CBO_EXPORTED_TRANSACTIONS: [HsxTransactionKind; HSX_CBO_EXPORTED_TRANSACTION_COUNT] = [
    HsxTransactionKind::IoPciRdCur,
    HsxTransactionKind::PciRfo,
    HsxTransactionKind::PciItoM,
    HsxTransactionKind::IaRfo,
    HsxTransactionKind::IaCrd,
    HsxTransactionKind::IaDrd,
    HsxTransactionKind::IaItoM,
];

const HSX_CBO_EVENT_GROUPS: [HsxChaEventGroup; HSX_CBO_EVENT_GROUP_COUNT] = [
    HsxChaEventGroup::frequency(),
    HsxChaEventGroup::llc_lookup(ChaCacheState::I),
    HsxChaEventGroup::llc_lookup(ChaCacheState::S),
    HsxChaEventGroup::llc_lookup(ChaCacheState::E),
    HsxChaEventGroup::llc_lookup(ChaCacheState::M),
    HsxChaEventGroup::llc_lookup(ChaCacheState::F),
    HsxChaEventGroup::transaction(HsxTransactionKind::IoPciRdCur, 0x19e, false, false),
    HsxChaEventGroup::transaction(HsxTransactionKind::IoPciRdCur, 0x19e, false, true),
    HsxChaEventGroup::transaction(HsxTransactionKind::PciRfo, 0x180, true, false),
    HsxChaEventGroup::transaction(HsxTransactionKind::PciRfo, 0x180, true, true),
    HsxChaEventGroup::transaction(HsxTransactionKind::PciItoM, 0x1c8, true, false),
    HsxChaEventGroup::transaction(HsxTransactionKind::PciItoM, 0x1c8, true, true),
    HsxChaEventGroup::transaction(HsxTransactionKind::TotalRfo, 0x180, false, false),
    HsxChaEventGroup::transaction(HsxTransactionKind::TotalRfo, 0x180, false, true),
    HsxChaEventGroup::transaction(HsxTransactionKind::IaCrd, 0x181, false, false),
    HsxChaEventGroup::transaction(HsxTransactionKind::IaCrd, 0x181, false, true),
    HsxChaEventGroup::transaction(HsxTransactionKind::IaDrd, 0x182, false, false),
    HsxChaEventGroup::transaction(HsxTransactionKind::IaDrd, 0x182, false, true),
    HsxChaEventGroup::transaction(HsxTransactionKind::TotalItoM, 0x1c8, false, false),
    HsxChaEventGroup::transaction(HsxTransactionKind::TotalItoM, 0x1c8, false, true),
    HsxChaEventGroup::llc_victims(),
];

fn from_measurements(
    measurements: BTreeMap<HsxUncoreScope, ScopeMeasurements>,
) -> Result<HsxChaMetrics, String> {
    use ChaCacheState::{E, F, M, S};
    cbo::from_measurements(
        measurements,
        &LLC_LOOKUP_OPERATIONS,
        &[M, E, S, F],
        &HSX_CBO_EXPORTED_TRANSACTIONS.map(HsxTransactionKind::label),
    )
}

#[derive(Debug)]
pub struct HsxChaPrometheusMetrics(super::prometheus::CommonMetrics);

impl HsxChaPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self(super::prometheus::CommonMetrics::register_cbo(
            registry,
            "Haswell/Broadwell CBo LLC victims per second by state (M, E, S or F)",
        ))
    }

    pub fn update(&self, metrics: HsxChaMetrics) {
        self.0.update(metrics);
    }
}

#[derive(Debug)]
pub struct HsxChaCollector {
    /// The PMU config counted instead of the built-in groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    phase: SamplingPhase,
    packages: Vec<HsxChaPackage>,
    topology: config::ConfigTopology<HsxChaUnit>,
}

impl HsxChaCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let packages = discover_packages(architecture.intel_server_model())?;
        let collector = Self::from_packages(packages, |unit| {
            unit.probe_writable()?;
            probe_unit_groups(unit)
        })?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(
        mut packages: Vec<HsxChaPackage>,
        probe: impl FnMut(HsxChaUnit) -> Result<(), String>,
    ) -> Result<Self, String> {
        let topology = super::probe_units(
            "Haswell/Broadwell CBo",
            packages.iter_mut().map(|p| (p.scope.into(), &mut p.units)),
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
            "Haswell/Broadwell CHA",
            "CBo",
            self.packages.iter().map(|p| (p.scope, p.units.len())),
        );
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<HsxChaMetrics, String> {
        if interval.is_zero() {
            return Err("Haswell/Broadwell CHA measure interval must be non-zero".to_string());
        }

        let mut measurements = HsxChaMeasurementAccumulator::default();
        let slices = self.schedule(interval);
        let measured_slice_count = slices.len();

        for slice in slices {
            let partitions = slice
                .measure(
                    self.packages
                        .iter()
                        .map(|package| (package.scope, package.units.as_slice())),
                    HsxChaUnit::freeze_and_reset,
                    HsxChaUnit::program,
                )
                .await?;
            for partition in partitions {
                measurements
                    .add_partition(&partition, partition.group.events.map(|event| event.kind));
            }
        }

        let metrics = from_measurements(export_measurements(measurements))?;
        self.phase
            .advance(HSX_CBO_EVENT_GROUPS.len(), measured_slice_count);
        Ok(metrics)
    }

    fn schedule(&self, interval: Duration) -> Vec<HsxChaMeasurementSlice> {
        self.phase.schedule(&HSX_CBO_EVENT_GROUPS, interval)
    }
}

impl HsxChaCollector {
    /// The CBo ids of each package that PMU configs can program.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        self.topology.units()
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    ///
    /// The default samples need no reset: they reset and program every CBo
    /// they read in every slice.
    pub fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        self.config = filtered::prepare_config(&self.topology, config, "CBo", BOXES, None)?;
        Ok(())
    }

    /// Samples the set config for `interval`; `cycle` sets the group temporal
    /// groups start from. Its counts are cumulative since the config was set.
    pub async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        let accumulator = super::active_config(&mut self.config)?;
        if interval.is_zero() {
            return Err("Haswell/Broadwell CHA measure interval must be non-zero".to_string());
        }
        self.topology.sample(accumulator, interval, cycle).await
    }
}

#[derive(Clone, Copy, Debug)]
struct HsxChaUnit {
    cpu: u32,
    id: usize,
}

impl HsxChaUnit {
    fn freeze(self) -> Result<(), String> {
        self.write_unit_control(u64::from(pmon::UNIT_FREEZE))
    }

    fn freeze_and_reset(self) -> Result<(), String> {
        self.write_unit_control(u64::from(pmon::UNIT_FREEZE_AND_RESET))
    }

    fn program(self, group: HsxChaEventGroup) -> Result<(), String> {
        let filters = ChaFilters {
            filter0: u64::from(group.filter0.value()),
            filter1: u64::from(group.filter1.value()),
        };
        let controls = group
            .events
            .map(|event| counter_control(event.event, event.umask, event.thread_filter));
        uncore::write_msrs(self.cpu, msrs::event_writes(self.id, filters, controls))
    }

    fn unfreeze(self) -> Result<(), String> {
        self.write_unit_control(u64::from(pmon::UNIT_UNFREEZE))
    }

    fn read_counter(self, counter_index: usize) -> Result<u64, String> {
        Msr::open_readonly(self.cpu)?.read(msrs::counter_offset(self.id, counter_index))
    }

    fn write_unit_control(self, value: u64) -> Result<(), String> {
        Msr::open(self.cpu)?.write(msrs::unit_control_offset(self.id), value)
    }

    fn probe_writable(self) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;

        msr.write(
            msrs::unit_control_offset(self.id),
            u64::from(pmon::UNIT_FREEZE),
        )?;
        msr.write(msrs::filter0_offset(self.id), 0)?;
        msr.write(msrs::filter1_offset(self.id), 0)?;
        msr.write(msrs::control_offset(self.id, 0), 0)?;
        Ok(())
    }

    fn probe_group(self, group: HsxChaEventGroup) -> Result<(), String> {
        self.freeze_and_reset()?;
        self.program(group)
    }
}

#[derive(Debug)]
struct HsxChaPackage {
    scope: HsxUncoreScope,
    units: Vec<HsxChaUnit>,
}

impl HsxChaPackage {
    fn new(scope: HsxUncoreScope, units: Vec<HsxChaUnit>) -> Self {
        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HsxChaEventSpec {
    event: u8,
    kind: HsxChaEventKind,
    thread_filter: bool,
    umask: u8,
}

impl HsxChaEventSpec {
    const fn new(kind: HsxChaEventKind, event: u8, umask: u8, thread_filter: bool) -> Self {
        Self {
            event,
            kind,
            thread_filter,
            umask,
        }
    }

    const fn clockticks() -> Self {
        Self::new(HsxChaEventKind::Clockticks, 0x00, 0x00, false)
    }

    const fn transaction_clockticks(
        transaction: HsxTransactionKind,
        counter_kind: HsxTorCounterKind,
    ) -> Self {
        Self::new(
            HsxChaEventKind::TransactionClockticks(transaction, counter_kind),
            0x00,
            0x00,
            false,
        )
    }

    const fn unused() -> Self {
        Self::new(HsxChaEventKind::Unused, 0x00, 0x00, false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HsxChaEventGroup {
    events: [HsxChaEventSpec; CHA_COUNTER_COUNT],
    filter0: HsxChaFilter0,
    filter1: HsxChaFilter1,
}

impl HsxChaEventGroup {
    const fn frequency() -> Self {
        Self {
            events: [
                HsxChaEventSpec::clockticks(),
                HsxChaEventSpec::unused(),
                HsxChaEventSpec::unused(),
                HsxChaEventSpec::unused(),
            ],
            filter0: HsxChaFilter0::none(),
            filter1: HsxChaFilter1::none(),
        }
    }

    const fn llc_lookup(state: ChaCacheState) -> Self {
        Self {
            events: [
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcLookup(state, ChaLookupOperation::Read),
                    0x34,
                    0x03,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcLookup(state, ChaLookupOperation::Write),
                    0x34,
                    0x05,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcLookup(state, ChaLookupOperation::RemoteSnoop),
                    0x34,
                    0x09,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcLookup(state, ChaLookupOperation::Any),
                    0x34,
                    0x11,
                    false,
                ),
            ],
            filter0: HsxChaFilter0::llc_lookup_state(state),
            filter1: HsxChaFilter1::none(),
        }
    }

    const fn llc_victims() -> Self {
        Self {
            events: [
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcVictim(ChaCacheState::M),
                    0x37,
                    0x01,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcVictim(ChaCacheState::E),
                    0x37,
                    0x02,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcVictim(ChaCacheState::S),
                    0x37,
                    0x04,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::LlcVictim(ChaCacheState::F),
                    0x37,
                    0x08,
                    false,
                ),
            ],
            filter0: HsxChaFilter0::none(),
            filter1: HsxChaFilter1::none(),
        }
    }

    const fn transaction(
        transaction: HsxTransactionKind,
        opcode: u16,
        thread_filter: bool,
        miss: bool,
    ) -> Self {
        let result = if miss {
            HsxTorCounterKind::Miss
        } else {
            HsxTorCounterKind::Total
        };
        let umask = if miss {
            TOR_MISS_OPCODE_UMASK
        } else {
            TOR_OPCODE_UMASK
        };

        Self {
            events: [
                HsxChaEventSpec::new(
                    HsxChaEventKind::TransactionOccupancy(transaction, result),
                    TOR_OCCUPANCY_EVENT,
                    umask,
                    thread_filter,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::TransactionInsert(transaction, result),
                    TOR_INSERTS_EVENT,
                    umask,
                    thread_filter,
                ),
                HsxChaEventSpec::transaction_clockticks(transaction, result),
                HsxChaEventSpec::unused(),
            ],
            filter0: HsxChaFilter0::thread_filter(thread_filter),
            filter1: HsxChaFilter1::opcode(opcode),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HsxChaFilter0 {
    state: u16,
    thread_id: u16,
}

impl HsxChaFilter0 {
    const fn none() -> Self {
        Self {
            state: 0,
            thread_id: 0,
        }
    }

    const fn llc_lookup_state(state: ChaCacheState) -> Self {
        Self {
            state: hsx_llc_lookup_state_bits(state),
            thread_id: 0,
        }
    }

    const fn thread_filter(enabled: bool) -> Self {
        Self {
            state: 0,
            thread_id: if enabled { CBO_PCIE_REQUEST_TID } else { 0 },
        }
    }

    const fn value(self) -> u32 {
        ((self.state as u32) << CBO_FILTER0_STATE_SHIFT)
            | ((self.thread_id as u32) << CBO_FILTER0_THREAD_ID_SHIFT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HsxChaFilter1 {
    opcode: u16,
}

impl HsxChaFilter1 {
    const fn none() -> Self {
        Self { opcode: 0 }
    }

    const fn opcode(opcode: u16) -> Self {
        Self { opcode }
    }

    const fn value(self) -> u32 {
        (self.opcode as u32) << CBO_FILTER1_OPCODE_SHIFT
    }
}

type HsxChaEventKind = cbo::EventKind<HsxTransactionKind>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HsxTransactionKind {
    IaCrd,
    IaDrd,
    IaItoM,
    IaRfo,
    IoPciRdCur,
    PciItoM,
    PciRfo,
    TotalItoM,
    TotalRfo,
}

impl HsxTransactionKind {
    const fn label(self) -> ChaTransactionLabel {
        match self {
            Self::IaCrd => ChaTransactionLabel::new("ia_crd"),
            Self::IaDrd => ChaTransactionLabel::new("ia_drd"),
            Self::IaItoM => ChaTransactionLabel::new("ia_itom"),
            Self::IaRfo => ChaTransactionLabel::new("ia_rfo"),
            Self::IoPciRdCur => ChaTransactionLabel::new("io_pcirdcur"),
            Self::PciItoM => ChaTransactionLabel::new("pcie_itom"),
            Self::PciRfo => ChaTransactionLabel::new("pcie_rfo"),
            Self::TotalItoM => ChaTransactionLabel::new("total_itom"),
            Self::TotalRfo => ChaTransactionLabel::new("total_rfo"),
        }
    }
}

type HsxChaMeasurementSlice = MeasurementSlice<HsxChaEventGroup>;

type HsxChaMeasurementAccumulator = cbo::Measurements<HsxTransactionKind>;

fn export_measurements(
    measurements: HsxChaMeasurementAccumulator,
) -> BTreeMap<HsxUncoreScope, ScopeMeasurements> {
    use HsxTransactionKind::*;
    measurements.export(
        &HSX_CBO_EXPORTED_TRANSACTIONS,
        HsxTransactionKind::label,
        |transaction| match transaction {
            IaRfo => (TotalRfo, Some(PciRfo)),
            IaItoM => (TotalItoM, Some(PciItoM)),
            other => (other, None),
        },
    )
}

fn discover_packages(model: IntelServerCpuModel) -> Result<Vec<HsxChaPackage>, String> {
    if !matches!(
        model,
        IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon
    ) {
        return Err(format!(
            "Haswell/Broadwell CHA collection is not supported for {model:?}"
        ));
    }

    let mut packages = Vec::new();

    for (scope, cpu) in package_leaders()? {
        packages.push(HsxChaPackage::new(scope, discover_units(cpu)?));
    }

    if packages.is_empty() {
        return Err("failed to discover any Haswell/Broadwell CHA packages".to_string());
    }

    Ok(packages)
}

fn package_leaders() -> Result<Vec<(HsxUncoreScope, u32)>, String> {
    let mut leaders = BTreeMap::new();

    for topology in crate::metal::topology::cpu_topologies()? {
        let scope = HsxUncoreScope {
            package_id: topology
                .level_id(TopologyLevelKind::Package)
                .ok_or_else(|| "CPU topology is missing package level".to_string())?,
        };
        leaders.entry(scope).or_insert(topology.cpu);
    }

    if leaders.is_empty() {
        return Err("failed to discover any Haswell/Broadwell CHA package leaders".to_string());
    }

    Ok(leaders.into_iter().collect())
}

fn discover_units(cpu: u32) -> Result<Vec<HsxChaUnit>, String> {
    let msr = Msr::open_readonly(cpu)?;
    let mut units = Vec::new();

    for id in hsx_cbo_unit_ids()? {
        if msr.read(msrs::unit_control_offset(id)).is_ok()
            && msr.read(msrs::counter_offset(id, 0)).is_ok()
            && msr.read(msrs::control_offset(id, 0)).is_ok()
            && msr.read(msrs::filter0_offset(id)).is_ok()
            && msr.read(msrs::filter1_offset(id)).is_ok()
        {
            units.push(HsxChaUnit { cpu, id });
        }
    }

    if units.is_empty() {
        return Err(format!(
            "failed to discover any Haswell/Broadwell CBo units on CPU {cpu}"
        ));
    }

    Ok(units)
}

fn hsx_cbo_unit_ids() -> Result<Vec<usize>, String> {
    match linux_uncore_unit_ids(&["uncore_cbox_"], HSX_MAX_CBO_COUNT) {
        Ok(ids) => Ok(ids),
        Err(error) => {
            eprintln!(
                "ocellus: falling back to MSR probing for Haswell/Broadwell CBo discovery: {error}"
            );
            Ok((0..HSX_MAX_CBO_COUNT).collect())
        }
    }
}

fn probe_unit_groups(unit: HsxChaUnit) -> Result<(), String> {
    for group in HSX_CBO_EVENT_GROUPS {
        unit.probe_group(group)?;
    }

    Ok(())
}

fn probe_writable_msrs(packages: &[HsxChaPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

impl ConfigBox for HsxChaUnit {
    const WIDTH: u32 = hsx::COUNTER_WIDTH;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        uncore::write_msrs(self.cpu, msrs::config_writes(self.id, group, BOXES)?)
    }

    fn freeze_box(&self) -> Result<(), String> {
        self.freeze()
    }

    fn unfreeze_box(&self) -> Result<(), String> {
        self.unfreeze()
    }

    fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
        self.read_counter(filtered::counter_index(slot, BOXES)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::ConfigurableCollector;
    use crate::metrics::cha::{
        ChaEventKind, ChaEventMeasurement, ChaTransactionResult, transaction_metrics,
    };
    use crate::metrics::uncore::config::{
        ConfigSlice, UnitReading, config_schedule, config_targets, fold_timed_readings,
    };
    use crate::metrics::uncore::skx::{UncoreScope, mask_counter};
    use crate::pmu_config::types::{
        Aggregate, BoxType, CountUnit, EventLabels, Grouping, ProgrammedBoxType, ProgrammedCounter,
        TemporalStart,
    };

    #[test]
    fn computes_hsx_cha_metrics() {
        let scope = HsxUncoreScope { package_id: 0 };
        let metrics = from_measurements(BTreeMap::from([(scope, test_measurements())])).unwrap();

        assert_eq!(metrics.scopes[0].frequency_hz, 10_000.0);
        assert_eq!(metrics.llc_lookups.len(), 20);
        assert_eq!(metrics.llc_lookups[0].bytes_per_second, 320_000.0);
        assert_eq!(metrics.llc_victims.len(), 4);
        assert_eq!(metrics.llc_victims[0].per_second, 400.0);
        assert_eq!(
            metrics.transaction_results.len(),
            HSX_CBO_EXPORTED_TRANSACTIONS.len() * 2
        );
        assert_eq!(metrics.transaction_results[0].inserts_per_second, 3_000.0);
        assert_eq!(
            metrics.transactions.len(),
            HSX_CBO_EXPORTED_TRANSACTIONS.len()
        );
        assert!((metrics.transactions[0].hit_rate - (1.0 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn exports_cbo_clocks_as_means_and_transactions_as_sums() {
        let scope = HsxUncoreScope { package_id: 2 };
        let mut measurements = HsxChaMeasurementAccumulator::default();
        for (index, group) in HSX_CBO_EVENT_GROUPS.into_iter().enumerate() {
            let mut partition = crate::metrics::cha::sampling::Partition::new(scope, group, 2);
            // First transaction counts totals and misses in consecutive groups.
            let counts = match index {
                0 => [8, 0, 0, 0],
                6 => [12, 4, 8, 0],
                7 => [4, 1, 8, 0],
                _ => [0; 4],
            };
            partition.add(counts, Duration::from_secs(1));
            partition.add(counts.map(|count| count * 2), Duration::from_secs(2));
            measurements.add_partition(&partition, group.events.map(|event| event.kind));
        }
        let sample = from_measurements(export_measurements(measurements)).unwrap();
        assert_eq!(sample.scopes[0].frequency_hz, 8.0);
        assert_eq!(sample.transactions[0].hit_rate, 0.75);
        assert_eq!(sample.transaction_results[0].inserts_per_second, 6.0);
        assert_eq!(sample.transaction_results[0].occupancy_entries, 2.0);
        let mut registry = Registry::default();
        HsxChaPrometheusMetrics::register(&mut registry).update(sample);
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
        assert!(
            text.contains("Haswell/Broadwell CBo LLC victims per second by state (M, E, S or F)")
        );
        assert!(text.contains("across represented CBos"));
        assert!(text.contains(r#"ocellus_cha_transaction_bandwidth_bytes_per_second{die="unknown",die_group="unknown",package="2",transaction="io_pcirdcur"} 512.0"#));
        assert!(!text.contains("ocellus_cha_request_queue_occupancy_entries"));
    }

    #[test]
    fn subtracts_pcie_and_misses_on_matching_time_bases_without_truncation() {
        use HsxTorCounterKind::{Miss, Total};
        use HsxTransactionKind::{IaRfo, PciRfo, TotalRfo};
        let scope = HsxUncoreScope { package_id: 0 };
        let mut measurements = HsxChaMeasurementAccumulator::default();
        for (transaction, kind, ms, inserts, occupancy) in [
            (TotalRfo, Total, 2, 2, 4),
            (PciRfo, Total, 4, 1, 2),
            (TotalRfo, Miss, 2, 1, 2),
            (PciRfo, Miss, 8, 1, 2),
        ] {
            let measurement = |value: u64| ChaEventMeasurement {
                represented_unit_count: 1,
                running_seconds: Duration::from_millis(ms).as_secs_f64(),
                value: value as f64,
            };
            measurements.add(
                scope,
                HsxChaEventKind::TransactionInsert(transaction, kind),
                measurement(inserts),
            );
            measurements.add(
                scope,
                HsxChaEventKind::TransactionOccupancy(transaction, kind),
                measurement(occupancy),
            );
            measurements.add(
                scope,
                HsxChaEventKind::TransactionClockticks(transaction, kind),
                measurement(ms),
            );
        }
        let exported = export_measurements(measurements);
        let metrics = transaction_metrics(
            UncoreScope::from(scope),
            &exported[&scope],
            [IaRfo.label()],
            None,
        )
        .unwrap();
        // (1000 - 250) inserts/s in total and (500 - 125) misses/s.
        assert_eq!(metrics.totals[0].hit_rate, 0.5);
        assert_eq!(metrics.totals[0].bandwidth_bytes_per_second, 48_000.0);
        assert_eq!(metrics.totals[0].latency_seconds, 0.002);
        for result in metrics.results {
            assert_eq!(result.inserts_per_second, 375.0);
            assert_eq!(result.occupancy_entries, 0.75);
        }
    }

    #[test]
    fn derives_ia_transactions_from_total_and_pcie_transactions() {
        let scope = HsxUncoreScope { package_id: 0 };
        let mut measurements = HsxChaMeasurementAccumulator::default();
        let measurement = |value: u64| ChaEventMeasurement {
            represented_unit_count: 1,
            running_seconds: 0.1,
            value: value as f64,
        };

        for (transaction, total_insert, miss_insert, total_occupancy, miss_occupancy) in [
            (HsxTransactionKind::TotalRfo, 1_000, 600, 1_500, 900),
            (HsxTransactionKind::PciRfo, 250, 100, 500, 400),
            (HsxTransactionKind::TotalItoM, 2_000, 1_200, 3_000, 1_800),
            (HsxTransactionKind::PciItoM, 500, 200, 700, 300),
        ] {
            measurements.add(
                scope,
                HsxChaEventKind::TransactionInsert(transaction, HsxTorCounterKind::Total),
                measurement(total_insert),
            );
            measurements.add(
                scope,
                HsxChaEventKind::TransactionInsert(transaction, HsxTorCounterKind::Miss),
                measurement(miss_insert),
            );
            measurements.add(
                scope,
                HsxChaEventKind::TransactionOccupancy(transaction, HsxTorCounterKind::Total),
                measurement(total_occupancy),
            );
            measurements.add(
                scope,
                HsxChaEventKind::TransactionOccupancy(transaction, HsxTorCounterKind::Miss),
                measurement(miss_occupancy),
            );
            measurements.add(
                scope,
                HsxChaEventKind::TransactionClockticks(transaction, HsxTorCounterKind::Total),
                measurement(1_000),
            );
            measurements.add(
                scope,
                HsxChaEventKind::TransactionClockticks(transaction, HsxTorCounterKind::Miss),
                measurement(1_000),
            );
        }

        let measurements = export_measurements(measurements).remove(&scope).unwrap();

        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                HsxTransactionKind::IaRfo.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            250.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                HsxTransactionKind::IaRfo.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaRfo.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaRfo.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                HsxTransactionKind::IaItoM.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                HsxTransactionKind::IaItoM.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            1_000.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaItoM.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            800.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaItoM.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            1_500.0
        );
    }

    #[test]
    fn derives_hsx_hits_from_total_minus_miss() {
        let scope = HsxUncoreScope { package_id: 0 };
        let mut measurements = HsxChaMeasurementAccumulator::default();
        let measurement = |value: u64| ChaEventMeasurement {
            represented_unit_count: 1,
            running_seconds: 0.1,
            value: value as f64,
        };

        measurements.add(
            scope,
            HsxChaEventKind::TransactionInsert(HsxTransactionKind::IaCrd, HsxTorCounterKind::Total),
            measurement(1_000),
        );
        measurements.add(
            scope,
            HsxChaEventKind::TransactionInsert(HsxTransactionKind::IaCrd, HsxTorCounterKind::Miss),
            measurement(250),
        );
        measurements.add(
            scope,
            HsxChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaCrd,
                HsxTorCounterKind::Total,
            ),
            measurement(2_000),
        );
        measurements.add(
            scope,
            HsxChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaCrd,
                HsxTorCounterKind::Miss,
            ),
            measurement(700),
        );
        measurements.add(
            scope,
            HsxChaEventKind::TransactionClockticks(
                HsxTransactionKind::IaCrd,
                HsxTorCounterKind::Total,
            ),
            measurement(1_000),
        );
        measurements.add(
            scope,
            HsxChaEventKind::TransactionClockticks(
                HsxTransactionKind::IaCrd,
                HsxTorCounterKind::Miss,
            ),
            measurement(1_000),
        );

        let measurements = export_measurements(measurements).remove(&scope).unwrap();

        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                HsxTransactionKind::IaCrd.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            750.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                HsxTransactionKind::IaCrd.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            250.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaCrd.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            1_300.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                HsxTransactionKind::IaCrd.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            700.0
        );
    }

    #[test]
    fn encodes_hsx_cbo_filters() {
        assert_eq!(HsxChaFilter0::none().value(), 0);
        assert_eq!(
            HsxChaFilter0::llc_lookup_state(ChaCacheState::M).value(),
            0x08 << 17
        );
        assert_eq!(HsxChaFilter0::thread_filter(true).value(), 0x3e);
        assert_eq!(HsxChaFilter1::opcode(0x182).value(), 0x18200000);
    }

    #[test]
    fn uses_hsx_cbo_address_map() {
        assert_eq!(msrs::unit_control_offset(0), 0x0e00);
        assert_eq!(msrs::control_offset(0, 0), 0x0e01);
        assert_eq!(msrs::filter0_offset(0), 0x0e05);
        assert_eq!(msrs::filter1_offset(0), 0x0e06);
        assert_eq!(msrs::counter_offset(0, 0), 0x0e08);

        assert_eq!(msrs::unit_control_offset(23), 0x0f70);
        assert_eq!(msrs::control_offset(23, 3), 0x0f74);
        assert_eq!(msrs::counter_offset(23, 3), 0x0f7b);
    }

    #[test]
    fn uses_hsx_tor_event_encodings() {
        let group = HsxChaEventGroup::transaction(HsxTransactionKind::IaCrd, 0x181, false, true);

        assert_eq!(
            group.events,
            [
                HsxChaEventSpec::new(
                    HsxChaEventKind::TransactionOccupancy(
                        HsxTransactionKind::IaCrd,
                        HsxTorCounterKind::Miss,
                    ),
                    0x36,
                    0x03,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::TransactionInsert(
                        HsxTransactionKind::IaCrd,
                        HsxTorCounterKind::Miss,
                    ),
                    0x35,
                    0x03,
                    false,
                ),
                HsxChaEventSpec::new(
                    HsxChaEventKind::TransactionClockticks(
                        HsxTransactionKind::IaCrd,
                        HsxTorCounterKind::Miss,
                    ),
                    0x00,
                    0x00,
                    false,
                ),
                HsxChaEventSpec::unused(),
            ]
        );
    }

    #[test]
    fn programs_hsx_tor_occupancy_only_on_counter_zero() {
        for group in HSX_CBO_EVENT_GROUPS {
            for (counter, event) in group.events.iter().enumerate() {
                if event.event == TOR_OCCUPANCY_EVENT {
                    assert_eq!(counter, 0);
                }
            }
        }
    }

    #[test]
    fn uses_hsx_pcm_style_pcie_itom_filtering() {
        assert_eq!(
            HSX_CBO_EVENT_GROUPS[10].filter1,
            HsxChaFilter1::opcode(0x1c8)
        );
        assert_eq!(
            HSX_CBO_EVENT_GROUPS[10].filter0,
            HsxChaFilter0::thread_filter(true)
        );
        assert_eq!(
            HSX_CBO_EVENT_GROUPS[18].filter1,
            HsxChaFilter1::opcode(0x1c8)
        );
    }

    #[test]
    fn uses_documented_hsx_transaction_filters() {
        let cases = [
            (
                6,
                HsxTransactionKind::IoPciRdCur,
                0x19e,
                false,
                HsxTorCounterKind::Total,
            ),
            (
                7,
                HsxTransactionKind::IoPciRdCur,
                0x19e,
                false,
                HsxTorCounterKind::Miss,
            ),
            (
                8,
                HsxTransactionKind::PciRfo,
                0x180,
                true,
                HsxTorCounterKind::Total,
            ),
            (
                9,
                HsxTransactionKind::PciRfo,
                0x180,
                true,
                HsxTorCounterKind::Miss,
            ),
            (
                10,
                HsxTransactionKind::PciItoM,
                0x1c8,
                true,
                HsxTorCounterKind::Total,
            ),
            (
                11,
                HsxTransactionKind::PciItoM,
                0x1c8,
                true,
                HsxTorCounterKind::Miss,
            ),
            (
                12,
                HsxTransactionKind::TotalRfo,
                0x180,
                false,
                HsxTorCounterKind::Total,
            ),
            (
                13,
                HsxTransactionKind::TotalRfo,
                0x180,
                false,
                HsxTorCounterKind::Miss,
            ),
            (
                14,
                HsxTransactionKind::IaCrd,
                0x181,
                false,
                HsxTorCounterKind::Total,
            ),
            (
                15,
                HsxTransactionKind::IaCrd,
                0x181,
                false,
                HsxTorCounterKind::Miss,
            ),
            (
                16,
                HsxTransactionKind::IaDrd,
                0x182,
                false,
                HsxTorCounterKind::Total,
            ),
            (
                17,
                HsxTransactionKind::IaDrd,
                0x182,
                false,
                HsxTorCounterKind::Miss,
            ),
            (
                18,
                HsxTransactionKind::TotalItoM,
                0x1c8,
                false,
                HsxTorCounterKind::Total,
            ),
            (
                19,
                HsxTransactionKind::TotalItoM,
                0x1c8,
                false,
                HsxTorCounterKind::Miss,
            ),
        ];

        for (index, transaction, opcode, thread_filter, counter_kind) in cases {
            let group = HSX_CBO_EVENT_GROUPS[index];
            let expected_umask = match counter_kind {
                HsxTorCounterKind::Total => TOR_OPCODE_UMASK,
                HsxTorCounterKind::Miss => TOR_MISS_OPCODE_UMASK,
            };

            assert_eq!(group.filter0, HsxChaFilter0::thread_filter(thread_filter));
            assert_eq!(group.filter1, HsxChaFilter1::opcode(opcode));
            assert_eq!(
                group.events,
                [
                    HsxChaEventSpec::new(
                        HsxChaEventKind::TransactionOccupancy(transaction, counter_kind),
                        TOR_OCCUPANCY_EVENT,
                        expected_umask,
                        thread_filter,
                    ),
                    HsxChaEventSpec::new(
                        HsxChaEventKind::TransactionInsert(transaction, counter_kind),
                        TOR_INSERTS_EVENT,
                        expected_umask,
                        thread_filter,
                    ),
                    HsxChaEventSpec::transaction_clockticks(transaction, counter_kind),
                    HsxChaEventSpec::unused(),
                ]
            );
        }
    }

    #[test]
    fn tid_filters_hsx_pcie_rfo_and_itom_only() {
        for group_index in [6, 7, 12, 13, 18, 19] {
            assert_eq!(
                HSX_CBO_EVENT_GROUPS[group_index].filter0,
                HsxChaFilter0::none()
            );
            assert!(
                HSX_CBO_EVENT_GROUPS[group_index]
                    .events
                    .iter()
                    .all(|event| !event.thread_filter)
            );
        }

        for group_index in [8, 9, 10, 11] {
            assert_eq!(
                HSX_CBO_EVENT_GROUPS[group_index].filter0,
                HsxChaFilter0::thread_filter(true)
            );
            assert!(
                HSX_CBO_EVENT_GROUPS[group_index]
                    .events
                    .iter()
                    .take(2)
                    .all(|event| event.thread_filter)
            );
        }
    }

    #[test]
    fn schedules_short_interval_once_per_group() {
        let collector = test_collector();
        let slices = collector.schedule(Duration::from_millis(100));

        assert_eq!(slices.len(), HSX_CBO_EVENT_GROUP_COUNT);
        assert_eq!(slices[0].groups[0], Some(HSX_CBO_EVENT_GROUPS[0]));
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector();

        collector.phase.advance(HSX_CBO_EVENT_GROUPS.len(), 1);
        assert_eq!(
            collector.schedule(Duration::from_millis(100))[0].groups[0],
            Some(HSX_CBO_EVENT_GROUPS[1])
        );
    }

    #[test]
    fn programs_a_tid_filtered_tor_config_group_on_cbo_5() {
        let mut group = config_group(0, &[5], &[0, 1, 3]);
        group.counters[0].control = 0x48_0136;
        group.counters[1].control = 0x48_0135;
        group.counters[2].control = 0x40_0000;
        group.filters = Some(ChaFilters {
            filter0: 0x3e,
            filter1: 0x1c80_0000,
        });

        assert_eq!(
            msrs::config_writes(5, &group, BOXES).unwrap(),
            vec![
                (0x0e50, 0x3_0103),
                (0x0e55, 0x3e),
                (0x0e56, 0x1c80_0000),
                (0x0e51, 0x4a_0136),
                (0x0e52, 0x4a_0135),
                (0x0e53, 0),
                (0x0e54, 0x42_0000),
            ]
        );
    }

    #[test]
    fn programs_a_state_filtered_config_group_on_one_cbo_counter() {
        let mut group = config_group(0, &[5], &[2]);
        group.counters[0].control = 0x40_1134;
        group.filters = Some(ChaFilters {
            filter0: 0x02_0000,
            filter1: 0,
        });

        assert_eq!(
            msrs::config_writes(5, &group, BOXES).unwrap(),
            vec![
                (0x0e50, 0x3_0103),
                (0x0e55, 0x02_0000),
                (0x0e56, 0),
                (0x0e51, 0),
                (0x0e52, 0),
                (0x0e53, 0x42_1134),
                (0x0e54, 0),
            ]
        );
    }

    #[test]
    fn schedules_config_slices_by_grouping() {
        let slice = |milliseconds, groups: &[usize]| ConfigSlice {
            duration: Duration::from_millis(milliseconds),
            groups: groups.to_vec(),
        };
        let fixed = config_program(
            Grouping::Fixed,
            Aggregate::Sum,
            vec![config_group(0, &[0, 1], &[0])],
        );
        let spatial = config_program(
            Grouping::Spatial,
            Aggregate::Sum,
            vec![
                config_group(0, &[0, 1], &[0]),
                config_group(1, &[2], &[0]),
                config_group(2, &[3], &[0]),
            ],
        );
        let temporal = config_program(
            Grouping::Temporal,
            Aggregate::Sum,
            (0..3)
                .map(|index| config_group(index, &[0, 1], &[0]))
                .collect(),
        );

        assert_eq!(
            config_schedule(&fixed, Duration::from_secs(1), 0),
            vec![slice(1_000, &[0])]
        );
        assert_eq!(
            config_schedule(&spatial, Duration::from_secs(1), 0),
            vec![slice(1_000, &[0, 1, 2])]
        );
        assert_eq!(
            config_schedule(&temporal, Duration::from_millis(300), 0),
            vec![slice(100, &[0]), slice(100, &[1]), slice(100, &[2])]
        );
        assert_eq!(
            config_schedule(&temporal, Duration::from_millis(600), 0),
            vec![
                slice(100, &[0]),
                slice(100, &[1]),
                slice(100, &[2]),
                slice(100, &[0]),
                slice(100, &[1]),
                slice(100, &[2]),
            ]
        );
    }

    fn scheduled_slices(
        program: &ProgrammedBoxType,
        interval: Duration,
        cycle: u64,
    ) -> Vec<crate::metrics::testing::ScheduledSlice> {
        config_schedule(program, interval, cycle)
            .into_iter()
            .map(|slice| (slice.duration, slice.groups))
            .collect()
    }

    #[test]
    fn starts_temporal_config_groups_by_their_start_rule() {
        crate::metrics::testing::assert_temporal_schedule(BoxType::Cha, scheduled_slices);
    }

    #[test]
    fn reads_phase_locked_sources_without_bias_over_balanced_windows() {
        crate::metrics::testing::assert_unbiased_over_windows(BoxType::Cha, scheduled_slices);
    }

    #[test]
    fn programs_only_the_cbos_of_a_slices_groups() {
        let packages = vec![
            HsxChaPackage::new(
                HsxUncoreScope { package_id: 0 },
                (0..6).map(|id| HsxChaUnit { cpu: 3, id }).collect(),
            ),
            HsxChaPackage::new(
                HsxUncoreScope { package_id: 1 },
                (0..6).map(|id| HsxChaUnit { cpu: 30, id }).collect(),
            ),
        ];
        let collector = HsxChaCollector::from_packages(packages, |_| Ok(())).unwrap();
        let mut program = config_program(
            Grouping::Spatial,
            Aggregate::Sum,
            vec![config_group(0, &[1, 2], &[0]), config_group(1, &[4], &[0])],
        );
        program.groups[1].units.insert(1, BTreeSet::from([4]));
        let units = |groups: &[usize]| {
            let slice = ConfigSlice {
                duration: Duration::from_secs(1),
                groups: groups.to_vec(),
            };
            config_targets(&program, &slice)
                .into_iter()
                .map(|target| {
                    let unit = collector.topology.get(target.package, target.unit).unwrap();
                    (target.package, unit.cpu, unit.id, target.group.index)
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            units(&[0, 1]),
            vec![(0, 3, 1, 0), (0, 3, 2, 0), (0, 3, 4, 1), (1, 30, 4, 1)]
        );
        assert_eq!(units(&[1]), vec![(0, 3, 4, 1), (1, 30, 4, 1)]);
    }

    #[test]
    fn folds_masked_config_readings_per_box_or_summed() {
        for aggregate in [Aggregate::Box, Aggregate::Sum] {
            let program = config_program(
                Grouping::Spatial,
                aggregate,
                vec![
                    config_group(0, &[1, 2], &[0, 2]),
                    config_group(1, &[4], &[1]),
                ],
            );
            let mut accumulator = CountAccumulator::new(test_config(program.clone()));
            let times = [50, 150, 100].map(Duration::from_millis);
            let readings = [
                config_reading(1, 0, &[(0, 10), (2, (1 << 48) | 7)]),
                config_reading(2, 0, &[(0, 5), (2, 1)]),
                config_reading(4, 1, &[(1, 3)]),
            ];
            let mut counts = Vec::new();
            for rounds in 1..=2 {
                fold_timed_readings(&mut accumulator, &readings, &times, |raw| {
                    mask_counter(raw, HsxChaUnit::WIDTH)
                })
                .unwrap();
                let snapshot = accumulator.counts();
                if aggregate == Aggregate::Box {
                    let seconds = snapshot
                        .unit_running
                        .iter()
                        .map(|time| time.seconds)
                        .collect::<Vec<_>>();
                    assert_eq!(
                        seconds,
                        times.map(|time| time.as_secs_f64() * rounds as f64)
                    );
                } else {
                    assert!(snapshot.unit_running.is_empty());
                }
                counts.push(accumulator.counts());
            }

            let values = |counts: &UncoreCounts| {
                counts
                    .counts
                    .iter()
                    .map(|count| (count.unit, count.group, count.slot, count.value))
                    .collect::<Vec<_>>()
            };
            let general = CounterSlot::General;
            match aggregate {
                Aggregate::Box => {
                    assert_eq!(
                        values(&counts[0]),
                        vec![
                            (CountUnit::Box(1), 0, general(0), 10),
                            (CountUnit::Box(1), 0, general(2), 7),
                            (CountUnit::Box(2), 0, general(0), 5),
                            (CountUnit::Box(2), 0, general(2), 1),
                            (CountUnit::Box(4), 1, general(1), 3),
                        ]
                    );
                    assert_eq!(
                        values(&counts[1]),
                        vec![
                            (CountUnit::Box(1), 0, general(0), 20),
                            (CountUnit::Box(1), 0, general(2), 14),
                            (CountUnit::Box(2), 0, general(0), 10),
                            (CountUnit::Box(2), 0, general(2), 2),
                            (CountUnit::Box(4), 1, general(1), 6),
                        ]
                    );
                }
                Aggregate::Sum => {
                    assert_eq!(
                        values(&counts[0]),
                        vec![
                            (CountUnit::Sum, 0, general(0), 15),
                            (CountUnit::Sum, 0, general(2), 8),
                            (CountUnit::Sum, 1, general(1), 3),
                        ]
                    );
                    assert_eq!(
                        values(&counts[1]),
                        vec![
                            (CountUnit::Sum, 0, general(0), 30),
                            (CountUnit::Sum, 0, general(2), 16),
                            (CountUnit::Sum, 1, general(1), 6),
                        ]
                    );
                }
            }
            assert_eq!(running_seconds(&counts[1]), vec![(0, 0, 0.2), (0, 1, 0.2)]);
        }
    }

    #[test]
    fn gives_temporal_groups_the_running_time_of_their_own_slices() {
        let mut program = config_program(
            Grouping::Temporal,
            Aggregate::Sum,
            vec![config_group(0, &[1], &[0]), config_group(1, &[1], &[0])],
        );
        for group in &mut program.groups {
            group.units.insert(1, BTreeSet::from([1]));
        }
        let mut accumulator = CountAccumulator::new(test_config(program.clone()));

        for (group, milliseconds) in [(0, 30), (1, 70), (0, 30)] {
            let readings = [0, 1].map(|package| UnitReading {
                package,
                ..config_reading(1, group, &[(0, 0)])
            });
            fold_timed_readings(
                &mut accumulator,
                &readings,
                &[Duration::from_millis(milliseconds); 2],
                |raw| mask_counter(raw, HsxChaUnit::WIDTH),
            )
            .unwrap();
        }

        assert_eq!(
            running_seconds(&accumulator.counts()),
            vec![(0, 0, 0.06), (0, 1, 0.07), (1, 0, 0.06), (1, 1, 0.07)]
        );
    }

    #[test]
    fn reports_discovered_cbos_as_config_units() {
        let mut packages = test_collector_with_units(3).packages;
        packages.push(HsxChaPackage::new(
            HsxUncoreScope { package_id: 1 },
            vec![HsxChaUnit { cpu: 30, id: 0 }, HsxChaUnit { cpu: 30, id: 2 }],
        ));
        let collector = HsxChaCollector::from_packages(packages, |_| Ok(())).unwrap();

        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(0, BTreeSet::from([0, 1, 2])), (1, BTreeSet::from([0, 2]))])
        );
        super::super::assert_config_targets(
            super::super::ChaCollector::Hsx(collector),
            "CBo",
            config_group(9, &[0], &[3]).filters,
            1,
        );
    }

    #[test]
    fn rejects_wide_packages_before_probing_cbos() {
        let mut packages = test_collector().packages;
        packages.push(HsxChaPackage::new(
            HsxUncoreScope { package_id: 65536 },
            vec![HsxChaUnit { cpu: 30, id: 0 }],
        ));
        let error =
            HsxChaCollector::from_packages(packages, |_| panic!("unexpected probe")).unwrap_err();
        assert!(error.contains("package ID 65536"), "{error}");
    }

    #[test]
    fn rejects_configs_the_cbo_collector_cannot_run() {
        let mut collector = test_collector_with_units(6);
        let valid = || {
            config_program(
                Grouping::Fixed,
                Aggregate::Sum,
                vec![config_group(0, &[1, 2], &[0])],
            )
        };
        let mut imc = valid();
        imc.box_type = BoxType::Imc;
        let mut other_package = valid();
        other_package.groups[0].units = BTreeMap::from([(1, BTreeSet::from([1]))]);
        let mut other_unit = valid();
        other_unit.groups[0].units = BTreeMap::from([(0, BTreeSet::from([2, 6]))]);
        let mut fixed_slot = valid();
        fixed_slot.groups[0].counters[0].slot = CounterSlot::Fixed;
        let mut fifth_slot = valid();
        fifth_slot.groups[0].counters[0].slot = CounterSlot::General(4);
        let mut no_filters = valid();
        no_filters.groups[0].filters = None;

        for (program, error) in [
            (imc, "cannot run imc configs"),
            (other_package, "package 1, which this host lacks"),
            (other_unit, "CBo 6, which package 0 lacks"),
            (fixed_slot, "no counter slot fixed"),
            (fifth_slot, "no counter slot 4"),
            (no_filters, "has no filters"),
        ] {
            let result = collector.set_config(Some(test_config(program)));
            assert!(
                result
                    .as_ref()
                    .is_err_and(|message| message.contains(error)),
                "{result:?}"
            );
            assert!(!collector.has_config());
        }
        collector.set_config(Some(test_config(valid()))).unwrap();
        assert!(collector.has_config());
    }

    #[test]
    fn setting_a_config_restarts_counts_from_zero() {
        let mut collector = test_collector_with_units(6);
        let first = config_program(
            Grouping::Fixed,
            Aggregate::Box,
            vec![config_group(0, &[1], &[0])],
        );
        let second = config_program(
            Grouping::Fixed,
            Aggregate::Box,
            vec![config_group(0, &[1], &[3])],
        );
        let count_one_slice =
            |collector: &mut HsxChaCollector, program: &ProgrammedBoxType, slot: u8| {
                let slice = config_schedule(program, Duration::from_secs(1), 0).remove(0);
                fold_timed_readings(
                    collector.config.as_mut().unwrap(),
                    &[config_reading(1, 0, &[(slot, 9)])],
                    &[slice.duration],
                    |raw| mask_counter(raw, HsxChaUnit::WIDTH),
                )
                .unwrap();
            };
        let counts = |collector: &HsxChaCollector| {
            let counts = collector.config.as_ref().unwrap().counts();
            assert_eq!(counts.unit_running[0].seconds, counts.running[0].seconds);
            (
                counts.config.program.groups[0].counters[0].slot,
                counts.counts[0].value,
                counts.running[0].seconds,
            )
        };

        collector
            .set_config(Some(test_config(first.clone())))
            .unwrap();
        count_one_slice(&mut collector, &first, 0);
        assert_eq!(counts(&collector), (CounterSlot::General(0), 9, 1.0));

        collector
            .set_config(Some(test_config(second.clone())))
            .unwrap();
        assert_eq!(counts(&collector), (CounterSlot::General(3), 0, 0.0));
        count_one_slice(&mut collector, &second, 3);
        assert_eq!(counts(&collector), (CounterSlot::General(3), 9, 1.0));

        collector.set_config(Some(test_config(second))).unwrap();
        assert_eq!(counts(&collector), (CounterSlot::General(3), 0, 0.0));

        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
    }

    #[test]
    fn routes_configs_through_the_cha_dispatcher() {
        let mut collector = super::super::ChaCollector::Hsx(test_collector_with_units(3));
        let program = config_program(
            Grouping::Fixed,
            Aggregate::Sum,
            vec![config_group(0, &[1, 2], &[0])],
        );

        assert_eq!(
            ConfigurableCollector::config_units(&collector),
            BTreeMap::from([(0, BTreeSet::from([0, 1, 2]))])
        );
        collector.set_config(Some(test_config(program))).unwrap();
        assert!(collector.has_config());
        collector.set_config(None).unwrap();
        assert!(!collector.has_config());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        assert_eq!(
            runtime.block_on(collector.sample_config(Duration::from_secs(1), 0)),
            Err("CHA collector has no PMU config to sample".to_string())
        );
    }

    fn measurement(
        kind: ChaEventKind,
        value: u64,
        milliseconds: u64,
    ) -> (ChaEventKind, ChaEventMeasurement) {
        (
            kind,
            ChaEventMeasurement {
                running_seconds: Duration::from_millis(milliseconds).as_secs_f64(),
                represented_unit_count: 1,
                value: value as f64,
            },
        )
    }

    fn test_collector() -> HsxChaCollector {
        test_collector_with_units(CHA_COUNTER_COUNT)
    }

    fn test_collector_with_units(unit_count: usize) -> HsxChaCollector {
        HsxChaCollector::from_packages(
            vec![HsxChaPackage::new(
                HsxUncoreScope { package_id: 0 },
                (0..unit_count)
                    .map(|id| HsxChaUnit { cpu: 0, id })
                    .collect(),
            )],
            |_| Ok(()),
        )
        .unwrap()
    }

    fn config_group(index: u8, units: &[u16], slots: &[u8]) -> ProgrammedGroup {
        ProgrammedGroup {
            index,
            counters: slots
                .iter()
                .map(|&slot| ProgrammedCounter {
                    slot: CounterSlot::General(slot),
                    control: 0x40_0035,
                    labels: EventLabels::new(),
                })
                .collect(),
            filters: Some(ChaFilters {
                filter0: 0x10_0000,
                filter1: 0x1820_0000,
            }),
            units: BTreeMap::from([(0, units.iter().copied().collect())]),
        }
    }

    fn config_program(
        grouping: Grouping,
        aggregate: Aggregate,
        groups: Vec<ProgrammedGroup>,
    ) -> ProgrammedBoxType {
        ProgrammedBoxType {
            box_type: BoxType::Cha,
            grouping,
            temporal_start: TemporalStart::Precession,
            aggregate,
            groups,
        }
    }

    fn test_config(program: ProgrammedBoxType) -> PmuConfig {
        PmuConfig {
            config_id: 7,
            started_at: std::time::SystemTime::UNIX_EPOCH,
            program,
        }
    }

    fn config_reading(unit: u16, group: u8, counters: &[(u8, u64)]) -> UnitReading {
        UnitReading {
            package: 0,
            unit,
            group,
            counters: counters
                .iter()
                .map(|&(slot, value)| (CounterSlot::General(slot), value))
                .collect(),
        }
    }

    fn running_seconds(counts: &UncoreCounts) -> Vec<(u16, u8, f64)> {
        counts
            .running
            .iter()
            .map(|running| (running.package, running.group, running.seconds))
            .collect()
    }

    fn test_measurements() -> BTreeMap<ChaEventKind, ChaEventMeasurement> {
        let mut measurements =
            BTreeMap::from([measurement(ChaEventKind::EvictionClockticks, 1_000, 100)]);

        for state in cbo::LLC_LOOKUP_STATES {
            measurements.extend([
                measurement(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::Read),
                    500,
                    100,
                ),
                measurement(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::Write),
                    200,
                    100,
                ),
                measurement(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::RemoteSnoop),
                    100,
                    100,
                ),
                measurement(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::Any),
                    800,
                    100,
                ),
            ]);
        }

        for (state, value) in [
            (ChaCacheState::M, 40),
            (ChaCacheState::E, 20),
            (ChaCacheState::S, 30),
            (ChaCacheState::F, 10),
        ] {
            measurements.insert(
                ChaEventKind::LlcVictim(state),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: value as f64,
                },
            );
        }

        for transaction in HSX_CBO_EXPORTED_TRANSACTIONS {
            let transaction = transaction.label();

            measurements.insert(
                ChaEventKind::TransactionInsert(transaction, ChaTransactionResult::Hit),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: 300.0,
                },
            );
            measurements.insert(
                ChaEventKind::TransactionOccupancy(transaction, ChaTransactionResult::Hit),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: 400.0,
                },
            );
            measurements.insert(
                ChaEventKind::TransactionClockticks(transaction, ChaTransactionResult::Hit),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: 1_000.0,
                },
            );
            measurements.insert(
                ChaEventKind::TransactionInsert(transaction, ChaTransactionResult::Miss),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: 600.0,
                },
            );
            measurements.insert(
                ChaEventKind::TransactionOccupancy(transaction, ChaTransactionResult::Miss),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: 800.0,
                },
            );
            measurements.insert(
                ChaEventKind::TransactionClockticks(transaction, ChaTransactionResult::Miss),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: 1_000.0,
                },
            );
        }

        measurements
    }
}
