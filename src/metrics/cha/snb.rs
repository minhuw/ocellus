use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;

pub use super::CommonSample as SnbChaMetrics;
pub(crate) use super::cbo::llc_lookup_state_bits as snb_llc_lookup_state_bits;
use super::cbo::{self, TorCounterKind as SnbTorCounterKind, counter_control};
use super::filtered;
use super::sampling::{MeasurementSlice, SamplingPhase};
use crate::arch::Architecture;
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metal::topology::TopologyLevelKind;
use crate::metrics::cha::{
    CHA_COUNTER_COUNT, ChaCacheState, ChaLookupOperation, ChaMultiplexMode, ChaTransactionLabel,
    LLC_LOOKUP_OPERATIONS, ScopeMeasurements, linux_uncore_unit_ids,
};
use crate::metrics::uncore;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::hsx::HsxUncoreScope;
use crate::metrics::uncore::snb::SnbArchitecture as SnbChaArchitecture;
use crate::pmu_config::types::{
    ChaFilters, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const SNB_CBO_EVENT_GROUP_COUNT: usize = 27;
pub(crate) const EVENT_GROUP_COUNT: usize = SNB_CBO_EVENT_GROUP_COUNT;
const SNB_CBO_EXPORTED_TRANSACTION_COUNT: usize = 7;
const SNB_MAX_CBO_COUNT: usize = 32;
const BOXES: &str = "Sandy/Ivy Bridge-EP CBos";

const CBO_COUNTER_BASE: u64 = 0x0d16;
const CBO_CONTROL_BASE: u64 = 0x0d10;
const CBO_FILTER0_BASE: u64 = 0x0d14;
const CBO_FILTER1_BASE: u64 = 0x0d1a;
const CBO_UNIT_CONTROL_BASE: u64 = 0x0d04;
const CBO_UNIT_STRIDE: u64 = 0x20;

const CBO_PCIE_REQUEST_TID: u16 = 0x1e;
const TOR_INSERTS_EVENT: u8 = 0x35;
const TOR_OCCUPANCY_EVENT: u8 = 0x36;
const TOR_OPCODE_UMASK: u8 = 0x01;
const TOR_MISS_OPCODE_UMASK: u8 = 0x03;

const SNB_LLC_LOOKUP_OPERATIONS: [ChaLookupOperation; 3] = [
    ChaLookupOperation::Read,
    ChaLookupOperation::Write,
    ChaLookupOperation::RemoteSnoop,
];
const SNB_IVB_LLC_VICTIM_STATES: [ChaCacheState; 3] =
    [ChaCacheState::M, ChaCacheState::E, ChaCacheState::S];

const SNB_CBO_EXPORTED_TRANSACTIONS: [SnbTransactionKind; SNB_CBO_EXPORTED_TRANSACTION_COUNT] = [
    SnbTransactionKind::IoPciRdCur,
    SnbTransactionKind::IoPciItoM,
    SnbTransactionKind::PciRfo,
    SnbTransactionKind::PciItoM,
    SnbTransactionKind::IaRfo,
    SnbTransactionKind::IaDrd,
    SnbTransactionKind::IaItoM,
];

const SNB_CBO_EVENT_GROUPS: [SnbChaEventGroup; SNB_CBO_EVENT_GROUP_COUNT] = [
    SnbChaEventGroup::frequency(),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Snb, ChaCacheState::I),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Snb, ChaCacheState::I),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Snb, ChaCacheState::S),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Snb, ChaCacheState::S),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Snb, ChaCacheState::E),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Snb, ChaCacheState::E),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Snb, ChaCacheState::M),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Snb, ChaCacheState::M),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Snb, ChaCacheState::F),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Snb, ChaCacheState::F),
    SnbChaEventGroup::llc_victims_m_e(),
    SnbChaEventGroup::llc_victims_s(),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::TotalRfo,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::TotalRfo,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::IaDrd,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::IaDrd,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::TotalItoM,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::TotalItoM,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::PciRfo,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::PciRfo,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::PciItoM,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::PciItoM,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::IoPciRdCur,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::IoPciRdCur,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::IoPciItoM,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Snb,
        SnbTransactionKind::IoPciItoM,
        SnbTorCounterKind::Miss,
    ),
];

const IVB_CBO_EVENT_GROUPS: [SnbChaEventGroup; SNB_CBO_EVENT_GROUP_COUNT] = [
    SnbChaEventGroup::frequency(),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Ivb, ChaCacheState::I),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Ivb, ChaCacheState::I),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Ivb, ChaCacheState::S),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Ivb, ChaCacheState::S),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Ivb, ChaCacheState::E),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Ivb, ChaCacheState::E),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Ivb, ChaCacheState::M),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Ivb, ChaCacheState::M),
    SnbChaEventGroup::llc_lookup_read_write(SnbChaArchitecture::Ivb, ChaCacheState::F),
    SnbChaEventGroup::llc_lookup_remote_any(SnbChaArchitecture::Ivb, ChaCacheState::F),
    SnbChaEventGroup::llc_victims_m_e(),
    SnbChaEventGroup::llc_victims_s(),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::TotalRfo,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::TotalRfo,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::IaDrd,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::IaDrd,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::TotalItoM,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::TotalItoM,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::PciRfo,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::PciRfo,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::PciItoM,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::PciItoM,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::IoPciRdCur,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::IoPciRdCur,
        SnbTorCounterKind::Miss,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::IoPciItoM,
        SnbTorCounterKind::Total,
    ),
    SnbChaEventGroup::transaction(
        SnbChaArchitecture::Ivb,
        SnbTransactionKind::IoPciItoM,
        SnbTorCounterKind::Miss,
    ),
];

impl SnbChaArchitecture {
    const fn event_groups(self) -> &'static [SnbChaEventGroup] {
        match self {
            Self::Ivb => &IVB_CBO_EVENT_GROUPS,
            Self::Snb => &SNB_CBO_EVENT_GROUPS,
        }
    }

    const fn filter_spec(self) -> SnbChaFilterSpec {
        match self {
            Self::Ivb => SnbChaFilterSpec {
                opcode_shift: 52,
                state_shift: 17,
                thread_id_shift: 0,
            },
            Self::Snb => SnbChaFilterSpec {
                opcode_shift: 23,
                state_shift: 18,
                thread_id_shift: 0,
            },
        }
    }

    const fn has_filter1(self) -> bool {
        matches!(self, Self::Ivb)
    }

    fn single_filter_model(self) -> Option<&'static str> {
        (!self.has_filter1()).then_some(self.name())
    }

    const fn llc_lookup_operations(self) -> &'static [ChaLookupOperation] {
        match self {
            Self::Ivb => &LLC_LOOKUP_OPERATIONS,
            Self::Snb => &SNB_LLC_LOOKUP_OPERATIONS,
        }
    }
}

fn from_measurements(
    architecture: SnbChaArchitecture,
    measurements: BTreeMap<HsxUncoreScope, ScopeMeasurements>,
) -> Result<SnbChaMetrics, String> {
    cbo::from_measurements(
        measurements,
        architecture.llc_lookup_operations(),
        &SNB_IVB_LLC_VICTIM_STATES,
        &SNB_CBO_EXPORTED_TRANSACTIONS.map(SnbTransactionKind::label),
    )
}

#[derive(Debug)]
pub struct SnbChaPrometheusMetrics(super::prometheus::CommonMetrics);

impl SnbChaPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self(super::prometheus::CommonMetrics::register_cbo(
            registry,
            "Sandy/Ivy Bridge CBo LLC victims per second by state (M, E or S)",
        ))
    }

    pub fn update(&self, metrics: SnbChaMetrics) {
        self.0.update(metrics);
    }
}

#[derive(Debug)]
pub struct SnbChaCollector {
    architecture: SnbChaArchitecture,
    /// The PMU config counted instead of the built-in groups, with its counts
    /// so far.
    config: Option<CountAccumulator>,
    phase: SamplingPhase,
    packages: Vec<SnbChaPackage>,
    topology: config::ConfigTopology<SnbChaUnit>,
}

impl SnbChaCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        let architecture = SnbChaArchitecture::from_model(model).ok_or_else(|| {
            format!("Sandy/Ivy Bridge-EP CHA collection is not supported for {model:?}")
        })?;
        let packages = discover_packages(architecture)?;
        let collector = Self::from_packages(architecture, packages, |unit| {
            unit.probe_writable()?;
            probe_unit_groups(architecture, unit)
        })?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(
        architecture: SnbChaArchitecture,
        mut packages: Vec<SnbChaPackage>,
        probe: impl FnMut(SnbChaUnit) -> Result<(), String>,
    ) -> Result<Self, String> {
        let topology = super::probe_units(
            "Sandy/Ivy Bridge-EP CBo",
            packages.iter_mut().map(|p| (p.scope.into(), &mut p.units)),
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
            "Sandy/Ivy Bridge-EP CHA",
            "CBo",
            self.packages.iter().map(|p| (p.scope, p.units.len())),
        );
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SnbChaMetrics, String> {
        if interval.is_zero() {
            return Err("Sandy/Ivy Bridge-EP CHA measure interval must be non-zero".to_string());
        }

        let mut measurements = SnbChaMeasurementAccumulator::default();
        let slices = self.schedule(interval);
        let measured_slice_count = slices.len();

        for slice in slices {
            let partitions = slice
                .measure(
                    self.packages
                        .iter()
                        .map(|package| (package.scope, package.units.as_slice())),
                    SnbChaUnit::freeze_and_reset,
                    SnbChaUnit::program,
                )
                .await?;
            for partition in partitions {
                measurements
                    .add_partition(&partition, partition.group.events.map(|event| event.kind));
            }
        }

        let metrics = from_measurements(self.architecture, export_measurements(measurements))?;
        self.phase
            .advance(self.architecture.event_groups().len(), measured_slice_count);
        Ok(metrics)
    }

    fn schedule(&self, interval: Duration) -> Vec<SnbChaMeasurementSlice> {
        self.phase
            .schedule(self.architecture.event_groups(), interval)
    }
}

impl SnbChaCollector {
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
        self.config = filtered::prepare_config(
            &self.topology,
            config,
            "CBo",
            BOXES,
            self.architecture.single_filter_model(),
        )?;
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
            return Err("Sandy/Ivy Bridge-EP CHA measure interval must be non-zero".to_string());
        }
        self.topology.sample(accumulator, interval, cycle).await
    }
}

#[derive(Clone, Copy, Debug)]
struct SnbChaUnit {
    architecture: SnbChaArchitecture,
    cpu: u32,
    id: usize,
}

impl SnbChaUnit {
    fn freeze(self) -> Result<(), String> {
        self.write_unit_control(self.architecture.unit_freeze())
    }

    fn freeze_and_reset(self) -> Result<(), String> {
        self.write_unit_control(self.architecture.unit_freeze_and_reset())
    }

    fn program(self, group: SnbChaEventGroup) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.event_writes(group))
    }

    fn event_writes(self, group: SnbChaEventGroup) -> impl Iterator<Item = (u64, u64)> {
        let controls = group
            .events
            .map(|event| counter_control(event.event, event.umask, event.thread_filter));
        cbo_event_writes(self.architecture, self.id, group.filter.values(), controls)
    }

    fn unfreeze(self) -> Result<(), String> {
        self.write_unit_control(self.architecture.unit_unfreeze())
    }

    fn read_counter(self, counter_index: usize) -> Result<u64, String> {
        Msr::open_readonly(self.cpu)?.read(cbo_counter_offset(self.id, counter_index))
    }

    fn write_unit_control(self, value: u32) -> Result<(), String> {
        Msr::open(self.cpu)?.write(cbo_unit_control_offset(self.id), u64::from(value))
    }

    fn probe_writable(self) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;

        msr.write(
            cbo_unit_control_offset(self.id),
            u64::from(self.architecture.unit_freeze()),
        )?;
        msr.write(cbo_filter0_offset(self.id), 0)?;
        if self.architecture.has_filter1() {
            msr.write(cbo_filter1_offset(self.id), 0)?;
        }
        msr.write(cbo_control_offset(self.id, 0), 0)?;
        Ok(())
    }

    fn probe_group(self, group: SnbChaEventGroup) -> Result<(), String> {
        self.freeze_and_reset()?;
        self.program(group)
    }
}

#[derive(Debug)]
struct SnbChaPackage {
    scope: HsxUncoreScope,
    units: Vec<SnbChaUnit>,
}

impl SnbChaPackage {
    fn new(scope: HsxUncoreScope, units: Vec<SnbChaUnit>) -> Self {
        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnbChaFilterSpec {
    opcode_shift: u32,
    state_shift: u32,
    thread_id_shift: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnbChaEventSpec {
    event: u8,
    kind: SnbChaEventKind,
    thread_filter: bool,
    umask: u8,
}

impl SnbChaEventSpec {
    const fn new(kind: SnbChaEventKind, event: u8, umask: u8) -> Self {
        Self {
            event,
            kind,
            thread_filter: false,
            umask,
        }
    }

    const fn new_with_thread_filter(
        kind: SnbChaEventKind,
        event: u8,
        umask: u8,
        thread_filter: bool,
    ) -> Self {
        Self {
            event,
            kind,
            thread_filter,
            umask,
        }
    }

    const fn clockticks() -> Self {
        Self::new(SnbChaEventKind::Clockticks, 0x00, 0x00)
    }

    const fn transaction_clockticks(
        transaction: SnbTransactionKind,
        counter_kind: SnbTorCounterKind,
    ) -> Self {
        Self::new(
            SnbChaEventKind::TransactionClockticks(transaction, counter_kind),
            0x00,
            0x00,
        )
    }

    const fn unused() -> Self {
        Self::new(SnbChaEventKind::Unused, 0x00, 0x00)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnbChaEventGroup {
    events: [SnbChaEventSpec; CHA_COUNTER_COUNT],
    filter: SnbChaFilter,
}

impl SnbChaEventGroup {
    const fn frequency() -> Self {
        Self {
            events: [
                SnbChaEventSpec::clockticks(),
                SnbChaEventSpec::unused(),
                SnbChaEventSpec::unused(),
                SnbChaEventSpec::unused(),
            ],
            filter: SnbChaFilter::none(),
        }
    }

    const fn llc_lookup_read_write(architecture: SnbChaArchitecture, state: ChaCacheState) -> Self {
        Self {
            events: [
                SnbChaEventSpec::new(
                    SnbChaEventKind::LlcLookup(state, ChaLookupOperation::Read),
                    0x34,
                    0x03,
                ),
                SnbChaEventSpec::new(
                    SnbChaEventKind::LlcLookup(state, ChaLookupOperation::Write),
                    0x34,
                    0x05,
                ),
                SnbChaEventSpec::unused(),
                SnbChaEventSpec::unused(),
            ],
            filter: SnbChaFilter::llc_lookup_state(architecture, state),
        }
    }

    const fn llc_lookup_remote_any(architecture: SnbChaArchitecture, state: ChaCacheState) -> Self {
        let any = if matches!(architecture, SnbChaArchitecture::Ivb) {
            SnbChaEventSpec::new(
                SnbChaEventKind::LlcLookup(state, ChaLookupOperation::Any),
                0x34,
                0x11,
            )
        } else {
            SnbChaEventSpec::unused()
        };

        Self {
            events: [
                SnbChaEventSpec::new(
                    SnbChaEventKind::LlcLookup(state, ChaLookupOperation::RemoteSnoop),
                    0x34,
                    0x09,
                ),
                any,
                SnbChaEventSpec::unused(),
                SnbChaEventSpec::unused(),
            ],
            filter: SnbChaFilter::llc_lookup_state(architecture, state),
        }
    }

    const fn llc_victims_m_e() -> Self {
        Self {
            events: [
                SnbChaEventSpec::new(SnbChaEventKind::LlcVictim(ChaCacheState::M), 0x37, 0x01),
                SnbChaEventSpec::new(SnbChaEventKind::LlcVictim(ChaCacheState::E), 0x37, 0x02),
                SnbChaEventSpec::unused(),
                SnbChaEventSpec::unused(),
            ],
            filter: SnbChaFilter::none(),
        }
    }

    const fn llc_victims_s() -> Self {
        Self {
            events: [
                SnbChaEventSpec::new(SnbChaEventKind::LlcVictim(ChaCacheState::S), 0x37, 0x04),
                SnbChaEventSpec::unused(),
                SnbChaEventSpec::unused(),
                SnbChaEventSpec::unused(),
            ],
            filter: SnbChaFilter::none(),
        }
    }

    const fn transaction(
        architecture: SnbChaArchitecture,
        transaction: SnbTransactionKind,
        counter_kind: SnbTorCounterKind,
    ) -> Self {
        let umask = match counter_kind {
            SnbTorCounterKind::Total => TOR_OPCODE_UMASK,
            SnbTorCounterKind::Miss => TOR_MISS_OPCODE_UMASK,
        };

        let thread_filter = transaction.uses_pcie_thread_filter();

        Self {
            events: [
                SnbChaEventSpec::new_with_thread_filter(
                    SnbChaEventKind::TransactionOccupancy(transaction, counter_kind),
                    TOR_OCCUPANCY_EVENT,
                    umask,
                    thread_filter,
                ),
                SnbChaEventSpec::new_with_thread_filter(
                    SnbChaEventKind::TransactionInsert(transaction, counter_kind),
                    TOR_INSERTS_EVENT,
                    umask,
                    thread_filter,
                ),
                SnbChaEventSpec::transaction_clockticks(transaction, counter_kind),
                SnbChaEventSpec::unused(),
            ],
            filter: SnbChaFilter::transaction(architecture, transaction),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnbChaFilter {
    opcode: u16,
    spec: SnbChaFilterSpec,
    state: u16,
    thread_id: u16,
}

impl SnbChaFilter {
    const fn none() -> Self {
        Self {
            opcode: 0,
            spec: SnbChaFilterSpec {
                opcode_shift: 0,
                state_shift: 0,
                thread_id_shift: 0,
            },
            state: 0,
            thread_id: 0,
        }
    }

    const fn llc_lookup_state(architecture: SnbChaArchitecture, state: ChaCacheState) -> Self {
        Self {
            opcode: 0,
            spec: architecture.filter_spec(),
            state: snb_llc_lookup_state_bits(state),
            thread_id: 0,
        }
    }

    #[cfg(test)]
    const fn opcode(architecture: SnbChaArchitecture, opcode: u16) -> Self {
        Self {
            opcode,
            spec: architecture.filter_spec(),
            state: 0,
            thread_id: 0,
        }
    }

    const fn transaction(
        architecture: SnbChaArchitecture,
        transaction: SnbTransactionKind,
    ) -> Self {
        Self {
            opcode: transaction.opcode(),
            spec: architecture.filter_spec(),
            state: 0,
            thread_id: if transaction.uses_pcie_thread_filter() {
                CBO_PCIE_REQUEST_TID
            } else {
                0
            },
        }
    }

    const fn value(self) -> u64 {
        ((self.thread_id as u64) << self.spec.thread_id_shift)
            | ((self.state as u64) << self.spec.state_shift)
            | ((self.opcode as u64) << self.spec.opcode_shift)
    }

    const fn values(self) -> ChaFilters {
        let value = self.value();

        ChaFilters {
            filter0: value & 0xffff_ffff,
            filter1: value >> 32,
        }
    }
}

type SnbChaEventKind = cbo::EventKind<SnbTransactionKind>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SnbTransactionKind {
    IaDrd,
    IaItoM,
    IaRfo,
    IoPciItoM,
    IoPciRdCur,
    PciItoM,
    PciRfo,
    TotalItoM,
    TotalRfo,
}

impl SnbTransactionKind {
    const fn label(self) -> ChaTransactionLabel {
        match self {
            Self::IaDrd => ChaTransactionLabel::new("ia_drd"),
            Self::IaItoM => ChaTransactionLabel::new("ia_itom"),
            Self::IaRfo => ChaTransactionLabel::new("ia_rfo"),
            Self::IoPciItoM => ChaTransactionLabel::new("io_pciitom"),
            Self::IoPciRdCur => ChaTransactionLabel::new("io_pcirdcur"),
            Self::PciItoM => ChaTransactionLabel::new("pcie_itom"),
            Self::PciRfo => ChaTransactionLabel::new("pcie_rfo"),
            Self::TotalItoM => ChaTransactionLabel::new("total_itom"),
            Self::TotalRfo => ChaTransactionLabel::new("total_rfo"),
        }
    }

    const fn opcode(self) -> u16 {
        match self {
            Self::IaDrd => 0x182,
            Self::IaItoM => 0x1c8,
            Self::IaRfo => 0x180,
            Self::IoPciItoM => 0x19c,
            Self::IoPciRdCur => 0x19e,
            Self::PciItoM | Self::TotalItoM => 0x1c8,
            Self::PciRfo | Self::TotalRfo => 0x180,
        }
    }

    const fn uses_pcie_thread_filter(self) -> bool {
        matches!(self, Self::PciItoM | Self::PciRfo)
    }
}

type SnbChaMeasurementSlice = MeasurementSlice<SnbChaEventGroup>;

type SnbChaMeasurementAccumulator = cbo::Measurements<SnbTransactionKind>;

fn export_measurements(
    measurements: SnbChaMeasurementAccumulator,
) -> BTreeMap<HsxUncoreScope, ScopeMeasurements> {
    use SnbTransactionKind::*;
    measurements.export(
        &SNB_CBO_EXPORTED_TRANSACTIONS,
        SnbTransactionKind::label,
        |transaction| match transaction {
            IaRfo => (TotalRfo, Some(PciRfo)),
            IaItoM => (TotalItoM, Some(PciItoM)),
            other => (other, None),
        },
    )
}

fn discover_packages(architecture: SnbChaArchitecture) -> Result<Vec<SnbChaPackage>, String> {
    let mut packages = Vec::new();

    for (scope, cpu) in package_leaders(architecture)? {
        packages.push(SnbChaPackage::new(
            scope,
            discover_units(architecture, cpu)?,
        ));
    }

    if packages.is_empty() {
        return Err("failed to discover any Sandy/Ivy Bridge-EP CHA packages".to_string());
    }

    Ok(packages)
}

fn package_leaders(architecture: SnbChaArchitecture) -> Result<Vec<(HsxUncoreScope, u32)>, String> {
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
        return Err(format!(
            "failed to discover any {} CHA package leaders",
            architecture.name()
        ));
    }

    Ok(leaders.into_iter().collect())
}

fn discover_units(architecture: SnbChaArchitecture, cpu: u32) -> Result<Vec<SnbChaUnit>, String> {
    let msr = Msr::open_readonly(cpu)?;
    let mut units = Vec::new();

    for id in snb_cbo_unit_ids(architecture)? {
        if msr.read(cbo_unit_control_offset(id)).is_ok()
            && msr.read(cbo_counter_offset(id, 0)).is_ok()
            && msr.read(cbo_control_offset(id, 0)).is_ok()
            && msr.read(cbo_filter0_offset(id)).is_ok()
            && (!architecture.has_filter1() || msr.read(cbo_filter1_offset(id)).is_ok())
        {
            units.push(SnbChaUnit {
                architecture,
                cpu,
                id,
            });
        }
    }

    if units.is_empty() {
        return Err(format!(
            "failed to discover any {} CBo units on CPU {cpu}",
            architecture.name()
        ));
    }

    Ok(units)
}

fn snb_cbo_unit_ids(architecture: SnbChaArchitecture) -> Result<Vec<usize>, String> {
    match linux_uncore_unit_ids(&["uncore_cbox_"], SNB_MAX_CBO_COUNT) {
        Ok(ids) => Ok(ids),
        Err(error) => {
            eprintln!(
                "ocellus: falling back to MSR probing for {} CBo discovery: {error}",
                architecture.name()
            );
            Ok((0..SNB_MAX_CBO_COUNT).collect())
        }
    }
}

fn probe_unit_groups(architecture: SnbChaArchitecture, unit: SnbChaUnit) -> Result<(), String> {
    for group in architecture.event_groups() {
        unit.probe_group(*group)?;
    }

    Ok(())
}

fn probe_writable_msrs(packages: &[SnbChaPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

fn cbo_control_offset(cbo_id: usize, counter_index: usize) -> u64 {
    cbo_unit_offset(CBO_CONTROL_BASE, cbo_id) + counter_index as u64
}

fn cbo_counter_offset(cbo_id: usize, counter_index: usize) -> u64 {
    cbo_unit_offset(CBO_COUNTER_BASE, cbo_id) + counter_index as u64
}

fn cbo_filter0_offset(cbo_id: usize) -> u64 {
    cbo_unit_offset(CBO_FILTER0_BASE, cbo_id)
}

fn cbo_filter1_offset(cbo_id: usize) -> u64 {
    cbo_unit_offset(CBO_FILTER1_BASE, cbo_id)
}

fn cbo_unit_control_offset(cbo_id: usize) -> u64 {
    cbo_unit_offset(CBO_UNIT_CONTROL_BASE, cbo_id)
}

fn cbo_unit_offset(base: u64, cbo_id: usize) -> u64 {
    base + CBO_UNIT_STRIDE * cbo_id as u64
}

impl ConfigBox for SnbChaUnit {
    const WIDTH: u32 = 44;

    fn program_group(&self, group: &ProgrammedGroup) -> Result<(), String> {
        uncore::write_msrs(
            self.cpu,
            cbo_config_unit_writes(self.architecture, self.id, group)?,
        )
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

fn cbo_event_writes(
    architecture: SnbChaArchitecture,
    id: usize,
    filters: ChaFilters,
    controls: [u64; CHA_COUNTER_COUNT],
) -> impl Iterator<Item = (u64, u64)> {
    std::iter::once((cbo_filter0_offset(id), filters.filter0))
        .chain(
            architecture
                .has_filter1()
                .then(|| (cbo_filter1_offset(id), filters.filter1)),
        )
        .chain(uncore::counter_writes(cbo_control_offset(id, 0), controls))
}

/// The MSR writes, as (address, value), that program `group` on CBo `cbo_id`:
/// freeze and reset the unit as the default groups do, then set its filters
/// (FILTER1 on Ivy Bridge-EP only) and its counter controls with the reset
/// bit. Unused counters get 0.
fn cbo_config_unit_writes(
    architecture: SnbChaArchitecture,
    cbo_id: usize,
    group: &ProgrammedGroup,
) -> Result<Vec<(u64, u64)>, String> {
    let filters = filtered::validate_group(group, BOXES, architecture.single_filter_model())?;
    let controls = std::array::from_fn(|index| {
        config::general_control(group, index, u64::from(pmon::COUNTER_RESET))
    });
    let reset = (
        cbo_unit_control_offset(cbo_id),
        u64::from(architecture.unit_freeze_and_reset()),
    );
    Ok(std::iter::once(reset)
        .chain(cbo_event_writes(architecture, cbo_id, filters, controls))
        .collect())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::arch::IntelServerCpuModel;
    use crate::metrics::ConfigurableCollector;
    use crate::metrics::cha::{ChaEventKind, ChaEventMeasurement, ChaTransactionResult};
    use crate::metrics::uncore::config::{
        ConfigSlice, UnitReading, config_schedule, config_targets, fold_timed_readings,
    };
    use crate::metrics::uncore::skx::mask_counter;
    use crate::pmu_config::types::{
        Aggregate, BoxType, CountUnit, EventLabels, Grouping, PmuTopology, ProgrammedBoxType,
        ProgrammedCounter, TemporalStart,
    };

    const COUNTER_OVERFLOW_ENABLE_BIT: u64 = 1 << 20;
    const CBO_TID_ENABLE_BIT: u64 = 1 << 19;

    #[test]
    fn computes_snb_cha_metrics() {
        let scope = HsxUncoreScope { package_id: 0 };
        let metrics = from_measurements(
            SnbChaArchitecture::Snb,
            BTreeMap::from([(scope, test_measurements(SnbChaArchitecture::Snb))]),
        )
        .unwrap();

        assert_eq!(metrics.scopes[0].frequency_hz, 10_000.0);
        assert_eq!(metrics.llc_lookups.len(), 15);
        assert!(
            metrics
                .llc_lookups
                .iter()
                .any(|metric| metric.state == ChaCacheState::I)
        );
        assert!(
            metrics
                .llc_lookups
                .iter()
                .any(|metric| metric.state == ChaCacheState::F)
        );
        assert_eq!(metrics.llc_lookups[0].bytes_per_second, 320_000.0);
        assert_eq!(metrics.llc_victims.len(), 3);
        assert_eq!(metrics.llc_victims[0].per_second, 400.0);
        assert_eq!(
            metrics.transaction_results.len(),
            SNB_CBO_EXPORTED_TRANSACTIONS.len() * 2
        );
        assert_eq!(metrics.transaction_results[0].inserts_per_second, 3_000.0);
        assert_eq!(
            metrics.transactions.len(),
            SNB_CBO_EXPORTED_TRANSACTIONS.len()
        );
        assert!((metrics.transactions[0].hit_rate - (1.0 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn computes_ivb_cha_metrics_with_any_llc_lookup() {
        let scope = HsxUncoreScope { package_id: 0 };
        let metrics = from_measurements(
            SnbChaArchitecture::Ivb,
            BTreeMap::from([(scope, test_measurements(SnbChaArchitecture::Ivb))]),
        )
        .unwrap();

        assert_eq!(metrics.llc_lookups.len(), 20);
        assert!(
            metrics
                .llc_lookups
                .iter()
                .any(|metric| metric.operation == ChaLookupOperation::Any)
        );
    }

    #[test]
    fn derives_snb_hits_from_total_minus_miss() {
        let scope = HsxUncoreScope { package_id: 0 };
        let mut measurements = SnbChaMeasurementAccumulator::default();
        let measurement = |value: u64| ChaEventMeasurement {
            represented_unit_count: 1,
            running_seconds: 0.1,
            value: value as f64,
        };

        measurements.add(
            scope,
            SnbChaEventKind::TransactionInsert(SnbTransactionKind::IaDrd, SnbTorCounterKind::Total),
            measurement(1_000),
        );
        measurements.add(
            scope,
            SnbChaEventKind::TransactionInsert(SnbTransactionKind::IaDrd, SnbTorCounterKind::Miss),
            measurement(250),
        );
        measurements.add(
            scope,
            SnbChaEventKind::TransactionOccupancy(
                SnbTransactionKind::IaDrd,
                SnbTorCounterKind::Total,
            ),
            measurement(2_000),
        );
        measurements.add(
            scope,
            SnbChaEventKind::TransactionOccupancy(
                SnbTransactionKind::IaDrd,
                SnbTorCounterKind::Miss,
            ),
            measurement(700),
        );
        measurements.add(
            scope,
            SnbChaEventKind::TransactionClockticks(
                SnbTransactionKind::IaDrd,
                SnbTorCounterKind::Total,
            ),
            measurement(1_000),
        );
        measurements.add(
            scope,
            SnbChaEventKind::TransactionClockticks(
                SnbTransactionKind::IaDrd,
                SnbTorCounterKind::Miss,
            ),
            measurement(1_000),
        );

        let measurements = export_measurements(measurements).remove(&scope).unwrap();

        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                SnbTransactionKind::IaDrd.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            750.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                SnbTransactionKind::IaDrd.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            1_300.0
        );
    }

    #[test]
    fn derives_ia_transactions_from_total_and_pcie_transactions() {
        let scope = HsxUncoreScope { package_id: 0 };
        let mut measurements = SnbChaMeasurementAccumulator::default();
        let measurement = |value: u64| ChaEventMeasurement {
            represented_unit_count: 1,
            running_seconds: 0.1,
            value: value as f64,
        };

        for (transaction, total_insert, miss_insert, total_occupancy, miss_occupancy) in [
            (SnbTransactionKind::TotalRfo, 1_000, 600, 1_500, 900),
            (SnbTransactionKind::PciRfo, 250, 100, 500, 400),
            (SnbTransactionKind::TotalItoM, 2_000, 1_200, 3_000, 1_800),
            (SnbTransactionKind::PciItoM, 500, 200, 700, 300),
        ] {
            measurements.add(
                scope,
                SnbChaEventKind::TransactionInsert(transaction, SnbTorCounterKind::Total),
                measurement(total_insert),
            );
            measurements.add(
                scope,
                SnbChaEventKind::TransactionInsert(transaction, SnbTorCounterKind::Miss),
                measurement(miss_insert),
            );
            measurements.add(
                scope,
                SnbChaEventKind::TransactionOccupancy(transaction, SnbTorCounterKind::Total),
                measurement(total_occupancy),
            );
            measurements.add(
                scope,
                SnbChaEventKind::TransactionOccupancy(transaction, SnbTorCounterKind::Miss),
                measurement(miss_occupancy),
            );
            measurements.add(
                scope,
                SnbChaEventKind::TransactionClockticks(transaction, SnbTorCounterKind::Total),
                measurement(1_000),
            );
            measurements.add(
                scope,
                SnbChaEventKind::TransactionClockticks(transaction, SnbTorCounterKind::Miss),
                measurement(1_000),
            );
        }

        let measurements = export_measurements(measurements).remove(&scope).unwrap();

        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                SnbTransactionKind::IaRfo.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            250.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                SnbTransactionKind::IaRfo.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                SnbTransactionKind::IaRfo.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                SnbTransactionKind::IaRfo.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                SnbTransactionKind::IaItoM.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            500.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionInsert(
                SnbTransactionKind::IaItoM.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            1_000.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                SnbTransactionKind::IaItoM.label(),
                ChaTransactionResult::Hit,
            )]
                .value,
            800.0
        );
        assert_eq!(
            measurements[&ChaEventKind::TransactionOccupancy(
                SnbTransactionKind::IaItoM.label(),
                ChaTransactionResult::Miss,
            )]
                .value,
            1_500.0
        );
    }

    #[test]
    fn encodes_snb_and_ivb_cbo_filters() {
        assert_eq!(SnbChaFilter::none().value(), 0);
        assert_eq!(
            SnbChaFilter::llc_lookup_state(SnbChaArchitecture::Snb, ChaCacheState::M).value(),
            0x08 << 18
        );
        assert_eq!(
            SnbChaFilter::llc_lookup_state(SnbChaArchitecture::Ivb, ChaCacheState::M).value(),
            0x08 << 17
        );
        assert_eq!(
            SnbChaFilter::opcode(SnbChaArchitecture::Snb, 0x182).value(),
            0x182 << 23
        );
        assert_eq!(
            SnbChaFilter::opcode(SnbChaArchitecture::Ivb, 0x182).value(),
            0x182_u64 << 52
        );
        assert_eq!(
            SnbChaFilter::opcode(SnbChaArchitecture::Snb, 0x182).values(),
            ChaFilters {
                filter0: 0x182 << 23,
                filter1: 0,
            }
        );
        assert_eq!(
            SnbChaFilter::opcode(SnbChaArchitecture::Ivb, 0x182).values(),
            ChaFilters {
                filter0: 0,
                filter1: 0x182 << 20,
            }
        );
        assert_eq!(
            SnbChaFilter::transaction(SnbChaArchitecture::Snb, SnbTransactionKind::PciRfo).values(),
            ChaFilters {
                filter0: (0x180 << 23) | CBO_PCIE_REQUEST_TID as u64,
                filter1: 0,
            }
        );
        assert_eq!(
            SnbChaFilter::transaction(SnbChaArchitecture::Ivb, SnbTransactionKind::PciItoM)
                .values(),
            ChaFilters {
                filter0: CBO_PCIE_REQUEST_TID as u64,
                filter1: 0x1c8 << 20,
            }
        );
    }

    #[test]
    fn uses_snb_cbo_address_map() {
        assert_eq!(cbo_unit_control_offset(0), 0x0d04);
        assert_eq!(cbo_control_offset(0, 0), 0x0d10);
        assert_eq!(cbo_filter0_offset(0), 0x0d14);
        assert_eq!(cbo_filter1_offset(0), 0x0d1a);
        assert_eq!(cbo_counter_offset(0, 0), 0x0d16);

        assert_eq!(cbo_unit_control_offset(7), 0x0de4);
        assert_eq!(cbo_control_offset(7, 3), 0x0df3);
        assert_eq!(cbo_filter1_offset(7), 0x0dfa);
        assert_eq!(cbo_counter_offset(7, 3), 0x0df9);
    }

    #[test]
    fn uses_documented_snb_ivb_event_encodings() {
        let group = SnbChaEventGroup::transaction(
            SnbChaArchitecture::Snb,
            SnbTransactionKind::IaDrd,
            SnbTorCounterKind::Miss,
        );

        assert_eq!(
            group.events,
            [
                SnbChaEventSpec::new(
                    SnbChaEventKind::TransactionOccupancy(
                        SnbTransactionKind::IaDrd,
                        SnbTorCounterKind::Miss,
                    ),
                    0x36,
                    0x03,
                ),
                SnbChaEventSpec::new(
                    SnbChaEventKind::TransactionInsert(
                        SnbTransactionKind::IaDrd,
                        SnbTorCounterKind::Miss,
                    ),
                    0x35,
                    0x03,
                ),
                SnbChaEventSpec::transaction_clockticks(
                    SnbTransactionKind::IaDrd,
                    SnbTorCounterKind::Miss,
                ),
                SnbChaEventSpec::unused(),
            ]
        );

        assert_eq!(
            SnbChaEventGroup::transaction(
                SnbChaArchitecture::Ivb,
                SnbTransactionKind::IoPciRdCur,
                SnbTorCounterKind::Total,
            )
            .filter,
            SnbChaFilter::opcode(SnbChaArchitecture::Ivb, 0x19e)
        );
        assert_eq!(
            SnbChaEventGroup::transaction(
                SnbChaArchitecture::Ivb,
                SnbTransactionKind::IoPciItoM,
                SnbTorCounterKind::Total,
            )
            .filter,
            SnbChaFilter::opcode(SnbChaArchitecture::Ivb, 0x19c)
        );
        assert_eq!(
            SnbTransactionKind::IoPciRdCur.label(),
            ChaTransactionLabel::new("io_pcirdcur")
        );
        assert_eq!(
            SnbTransactionKind::IoPciItoM.label(),
            ChaTransactionLabel::new("io_pciitom")
        );

        let pcie_group = SnbChaEventGroup::transaction(
            SnbChaArchitecture::Ivb,
            SnbTransactionKind::PciRfo,
            SnbTorCounterKind::Miss,
        );
        assert_eq!(
            pcie_group.filter,
            SnbChaFilter::transaction(SnbChaArchitecture::Ivb, SnbTransactionKind::PciRfo)
        );
        assert_eq!(
            pcie_group.events,
            [
                SnbChaEventSpec::new_with_thread_filter(
                    SnbChaEventKind::TransactionOccupancy(
                        SnbTransactionKind::PciRfo,
                        SnbTorCounterKind::Miss,
                    ),
                    0x36,
                    0x03,
                    true,
                ),
                SnbChaEventSpec::new_with_thread_filter(
                    SnbChaEventKind::TransactionInsert(
                        SnbTransactionKind::PciRfo,
                        SnbTorCounterKind::Miss,
                    ),
                    0x35,
                    0x03,
                    true,
                ),
                SnbChaEventSpec::transaction_clockticks(
                    SnbTransactionKind::PciRfo,
                    SnbTorCounterKind::Miss,
                ),
                SnbChaEventSpec::unused(),
            ]
        );
        assert_eq!(
            counter_control(TOR_INSERTS_EVENT, TOR_OPCODE_UMASK, true),
            counter_control(TOR_INSERTS_EVENT, TOR_OPCODE_UMASK, false) | CBO_TID_ENABLE_BIT
        );
    }

    #[test]
    fn programs_snb_tor_occupancy_only_on_counter_zero() {
        for architecture in [SnbChaArchitecture::Snb, SnbChaArchitecture::Ivb] {
            for group in architecture.event_groups() {
                for (counter, event) in group.events.iter().enumerate() {
                    if event.event == TOR_OCCUPANCY_EVENT {
                        assert_eq!(counter, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn schedules_short_interval_once_per_group() {
        let collector = test_collector(SnbChaArchitecture::Snb);
        let slices = collector.schedule(Duration::from_millis(100));

        assert_eq!(slices.len(), SNB_CBO_EVENT_GROUP_COUNT);
        assert_eq!(slices[0].groups[0], Some(SNB_CBO_EVENT_GROUPS[0]));
    }

    /// Every default group, as a config request by raw event and named
    /// filter fields, validates to the filters and controls the default
    /// collector programs, less the reset bit and the overflow enable (bit
    /// 20, reserved in both guides) it adds, and writes the same registers;
    /// counters the group leaves unused get 0, not clockticks.
    #[test]
    fn config_mode_programs_the_default_groups_alike() {
        for (architecture, model) in [
            (SnbChaArchitecture::Snb, IntelServerCpuModel::SandyBridgeEp),
            (SnbChaArchitecture::Ivb, IntelServerCpuModel::IvyTown),
        ] {
            for &group in architecture.event_groups() {
                let request = default_group_request(group);
                let programmed = validated_group(model, &request);
                let values = group.filter.values();

                assert_eq!(
                    programmed.filters,
                    Some(ChaFilters {
                        filter0: values.filter0,
                        filter1: values.filter1,
                    }),
                    "{architecture:?} {request}"
                );
                let mut expected = vec![
                    (
                        cbo_unit_control_offset(3),
                        u64::from(architecture.unit_freeze_and_reset()),
                    ),
                    (cbo_filter0_offset(3), values.filter0),
                ];
                if architecture.has_filter1() {
                    expected.push((cbo_filter1_offset(3), values.filter1));
                }
                expected.extend(group.events.into_iter().enumerate().map(|(index, event)| {
                    let control = if event.kind == SnbChaEventKind::Unused {
                        0
                    } else {
                        counter_control(event.event, event.umask, event.thread_filter)
                            & !COUNTER_OVERFLOW_ENABLE_BIT
                    };
                    (cbo_control_offset(3, index), control)
                }));
                assert_eq!(
                    cbo_config_unit_writes(architecture, 3, &programmed).unwrap(),
                    expected,
                    "{architecture:?} {request}"
                );
            }
        }
    }

    #[test]
    fn default_cbo_writes_keep_the_model_filters_and_all_four_controls() {
        for (architecture, mut expected) in [
            (SnbChaArchitecture::Snb, vec![(0x0db4, 0xe400_001e)]),
            (
                SnbChaArchitecture::Ivb,
                vec![(0x0db4, 0x1e), (0x0dba, 0x1c80_0000)],
            ),
        ] {
            let unit = SnbChaUnit {
                architecture,
                cpu: 0,
                id: 5,
            };
            let group = SnbChaEventGroup::transaction(
                architecture,
                SnbTransactionKind::PciItoM,
                SnbTorCounterKind::Total,
            );
            expected.extend([
                (0x0db0, 0x5a_0136),
                (0x0db1, 0x5a_0135),
                (0x0db2, 0x52_0000),
                (0x0db3, 0x52_0000),
            ]);
            assert_eq!(unit.event_writes(group).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn programs_a_tid_filtered_tor_config_group_on_cbo_5_of_each_model() {
        let mut group = config_group(0, &[5], &[0, 1, 3]);
        group.counters[0].control = 0x48_0136;
        group.counters[1].control = 0x48_0135;
        group.counters[2].control = 0x40_0000;
        let controls = [
            (0x0db0, 0x4a_0136),
            (0x0db1, 0x4a_0135),
            (0x0db2, 0),
            (0x0db3, 0x42_0000),
        ];

        // C5_MSR_PMON_BOX_CTL 0xda4 and C5_MSR_PMON_BOX_FILTER 0xdb4 (Intel
        // 327043 Table 2-8), with the freeze enable bit 16.
        group.filters = Some(ChaFilters {
            filter0: 0xe400_001e,
            filter1: 0,
        });
        let mut expected = vec![(0x0da4, 0x1_0103), (0x0db4, 0xe400_001e)];
        expected.extend(controls);
        assert_eq!(
            cbo_config_unit_writes(SnbChaArchitecture::Snb, 5, &group).unwrap(),
            expected
        );

        // C5_MSR_PMON_BOX_FILTER1 0xdba (Intel 329468 Table 2-12).
        group.filters = Some(ChaFilters {
            filter0: 0x1e,
            filter1: 0x1c80_0000,
        });
        let mut expected = vec![(0x0da4, 0x103), (0x0db4, 0x1e), (0x0dba, 0x1c80_0000)];
        expected.extend(controls);
        assert_eq!(
            cbo_config_unit_writes(SnbChaArchitecture::Ivb, 5, &group).unwrap(),
            expected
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
        let units = |cpu: u32| {
            (0..6)
                .map(|id| SnbChaUnit {
                    architecture: SnbChaArchitecture::Ivb,
                    cpu,
                    id,
                })
                .collect()
        };
        let packages = vec![
            SnbChaPackage::new(HsxUncoreScope { package_id: 0 }, units(3)),
            SnbChaPackage::new(HsxUncoreScope { package_id: 1 }, units(30)),
        ];
        let collector =
            SnbChaCollector::from_packages(SnbChaArchitecture::Ivb, packages, |_| Ok(())).unwrap();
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
    fn folds_44_bit_config_readings_per_box_or_summed() {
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
                config_reading(1, 0, &[(0, 10), (2, (1 << 44) | 7)]),
                config_reading(2, 0, &[(0, 5), (2, 1)]),
                config_reading(4, 1, &[(1, 3)]),
            ];
            for rounds in 1..=2 {
                fold_timed_readings(&mut accumulator, &readings, &times, |raw| {
                    mask_counter(raw, SnbChaUnit::WIDTH)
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
            }

            let counts = accumulator.counts();
            let values = counts
                .counts
                .iter()
                .map(|count| (count.unit, count.group, count.slot, count.value))
                .collect::<Vec<_>>();
            let general = CounterSlot::General;
            match aggregate {
                Aggregate::Box => assert_eq!(
                    values,
                    vec![
                        (CountUnit::Box(1), 0, general(0), 20),
                        (CountUnit::Box(1), 0, general(2), 14),
                        (CountUnit::Box(2), 0, general(0), 10),
                        (CountUnit::Box(2), 0, general(2), 2),
                        (CountUnit::Box(4), 1, general(1), 6),
                    ]
                ),
                Aggregate::Sum => assert_eq!(
                    values,
                    vec![
                        (CountUnit::Sum, 0, general(0), 30),
                        (CountUnit::Sum, 0, general(2), 16),
                        (CountUnit::Sum, 1, general(1), 6),
                    ]
                ),
            }
            let running = counts
                .running
                .iter()
                .map(|running| (running.package, running.group, running.seconds))
                .collect::<Vec<_>>();
            assert_eq!(running, vec![(0, 0, 0.2), (0, 1, 0.2)]);
        }
    }

    #[test]
    fn reports_discovered_cbos_as_config_units() {
        let mut packages = config_collector(SnbChaArchitecture::Snb, 3).packages;
        packages.push(SnbChaPackage::new(
            HsxUncoreScope { package_id: 1 },
            [0, 2]
                .into_iter()
                .map(|id| SnbChaUnit {
                    architecture: SnbChaArchitecture::Snb,
                    cpu: 30,
                    id,
                })
                .collect(),
        ));
        let collector =
            SnbChaCollector::from_packages(SnbChaArchitecture::Snb, packages, |_| Ok(())).unwrap();

        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(0, BTreeSet::from([0, 1, 2])), (1, BTreeSet::from([0, 2]))])
        );
        super::super::assert_config_targets(
            super::super::ChaCollector::Snb(collector),
            "CBo",
            config_group(9, &[0], &[3]).filters,
            1,
        );
    }

    #[test]
    fn rejects_wide_packages_before_probing_cbos() {
        for architecture in [SnbChaArchitecture::Snb, SnbChaArchitecture::Ivb] {
            let mut packages = test_collector(architecture).packages;
            packages.push(SnbChaPackage::new(
                HsxUncoreScope { package_id: 65536 },
                vec![SnbChaUnit {
                    architecture,
                    cpu: 30,
                    id: 0,
                }],
            ));
            let error = SnbChaCollector::from_packages(architecture, packages, |_| {
                panic!("unexpected probe")
            })
            .unwrap_err();
            assert!(error.contains("package ID 65536"), "{error}");
        }
    }

    #[test]
    fn rejects_configs_the_cbo_collector_cannot_run() {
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
        let mut filter1 = valid();
        filter1.groups[0].filters = Some(ChaFilters {
            filter0: 0,
            filter1: 0x1c80_0000,
        });

        for architecture in [SnbChaArchitecture::Snb, SnbChaArchitecture::Ivb] {
            let mut collector = config_collector(architecture, 6);
            let mut cases = vec![
                (imc.clone(), "cannot run imc configs"),
                (other_package.clone(), "package 1, which this host lacks"),
                (other_unit.clone(), "CBo 6, which package 0 lacks"),
                (fixed_slot.clone(), "no counter slot fixed"),
                (fifth_slot.clone(), "no counter slot 4"),
                (no_filters.clone(), "has no filters"),
            ];
            if architecture == SnbChaArchitecture::Snb {
                cases.push((
                    filter1.clone(),
                    "CHA config group 0 sets filter1 0x1c800000, but Sandy Bridge-EP CBos have one filter register",
                ));
            }
            for (program, error) in cases {
                let result = collector.set_config(Some(test_config(program)));
                assert!(
                    result
                        .as_ref()
                        .is_err_and(|message| message.contains(error)),
                    "{architecture:?}: {result:?}"
                );
                assert!(!collector.has_config());
            }
            collector.set_config(Some(test_config(valid()))).unwrap();
            assert!(collector.has_config());
            if architecture == SnbChaArchitecture::Ivb {
                collector
                    .set_config(Some(test_config(filter1.clone())))
                    .unwrap();
            }
        }
    }

    #[test]
    fn setting_a_config_restarts_counts_from_zero() {
        let mut collector = config_collector(SnbChaArchitecture::Ivb, 6);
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
            |collector: &mut SnbChaCollector, program: &ProgrammedBoxType, slot: u8| {
                let slice = config_schedule(program, Duration::from_secs(1), 0).remove(0);
                fold_timed_readings(
                    collector.config.as_mut().unwrap(),
                    &[config_reading(1, 0, &[(slot, 9)])],
                    &[slice.duration],
                    |raw| mask_counter(raw, SnbChaUnit::WIDTH),
                )
                .unwrap();
            };
        let counts = |collector: &SnbChaCollector| {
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

        // An invalid config leaves the current one and its counts alone.
        let mut elsewhere = second.clone();
        elsewhere.groups[0].units = BTreeMap::from([(0, BTreeSet::from([9]))]);
        assert!(collector.set_config(Some(test_config(elsewhere))).is_err());
        assert_eq!(counts(&collector), (CounterSlot::General(3), 9, 1.0));

        collector.set_config(Some(test_config(second))).unwrap();
        assert_eq!(counts(&collector), (CounterSlot::General(3), 0, 0.0));

        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
    }

    #[test]
    fn routes_configs_through_the_cha_dispatcher() {
        let program = config_program(
            Grouping::Fixed,
            Aggregate::Sum,
            vec![config_group(0, &[1, 2], &[0])],
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        for mut collector in [
            super::super::ChaCollector::Snb(config_collector(SnbChaArchitecture::Snb, 3)),
            super::super::ChaCollector::Ivb(config_collector(SnbChaArchitecture::Ivb, 3)),
        ] {
            assert_eq!(
                ConfigurableCollector::config_units(&collector),
                BTreeMap::from([(0, BTreeSet::from([0, 1, 2]))])
            );
            collector
                .set_config(Some(test_config(program.clone())))
                .unwrap();
            assert!(collector.has_config());
            collector.set_config(None).unwrap();
            assert!(!collector.has_config());

            assert_eq!(
                runtime.block_on(collector.sample_config(Duration::from_secs(1), 0)),
                Err("CHA collector has no PMU config to sample".to_string())
            );
        }
    }

    /// A config request for one default group: its events by raw code and
    /// umask, its filter fields by name or value.
    fn default_group_request(group: SnbChaEventGroup) -> Value {
        let filter = group.filter;
        let mut request = json!({
            "events": group.events.map(|event| (event.kind != SnbChaEventKind::Unused).then(|| {
                json!({"event": event.event, "umask": event.umask, "tid_en": event.thread_filter})
            })),
        });
        if filter.state != 0 || filter.thread_id != 0 {
            let mut filter0 = serde_json::Map::new();
            if filter.state != 0 {
                let states = [
                    (0x01, "I"),
                    (0x02, "S"),
                    (0x04, "E"),
                    (0x08, "M"),
                    (0x10, "F"),
                ]
                .into_iter()
                .filter(|(bit, _)| filter.state & bit != 0)
                .map(|(_, name)| name)
                .collect::<Vec<_>>();
                filter0.insert("states".to_string(), json!(states));
            }
            if filter.thread_id != 0 {
                filter0.insert("tid".to_string(), json!(filter.thread_id));
            }
            request["filter0"] = Value::Object(filter0);
        }
        if filter.opcode != 0 {
            request["filter1"] = json!({"opcodes": [filter.opcode]});
        }

        request
    }

    /// `group` as `model`'s config validation programs it on CBo 3.
    fn validated_group(model: IntelServerCpuModel, group: &Value) -> ProgrammedGroup {
        let request =
            serde_json::from_value(json!({"pmus": {"cha": {"groups": [group]}}})).unwrap();
        let topology = PmuTopology {
            units: BTreeMap::from([(BoxType::Cha, BTreeMap::from([(0, BTreeSet::from([3]))]))]),
        };

        crate::pmu_config::spec::validate(request, &topology, model)
            .unwrap_or_else(|error| panic!("{model:?} {group}: {error}"))
            .remove(0)
            .program
            .groups
            .remove(0)
    }

    fn config_collector(architecture: SnbChaArchitecture, unit_count: usize) -> SnbChaCollector {
        SnbChaCollector::from_packages(
            architecture,
            vec![SnbChaPackage::new(
                HsxUncoreScope { package_id: 0 },
                (0..unit_count)
                    .map(|id| SnbChaUnit {
                        architecture,
                        cpu: 0,
                        id,
                    })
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
                filter0: 0xc110_0000,
                filter1: 0,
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

    fn test_collector(architecture: SnbChaArchitecture) -> SnbChaCollector {
        config_collector(architecture, CHA_COUNTER_COUNT)
    }

    fn test_measurements(
        architecture: SnbChaArchitecture,
    ) -> BTreeMap<ChaEventKind, ChaEventMeasurement> {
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
            ]);

            if architecture == SnbChaArchitecture::Ivb {
                measurements.insert(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::Any),
                    ChaEventMeasurement {
                        running_seconds: Duration::from_millis(100).as_secs_f64(),
                        represented_unit_count: 1,
                        value: 800.0,
                    },
                );
            }
        }

        for (state, value) in [
            (ChaCacheState::M, 40),
            (ChaCacheState::E, 20),
            (ChaCacheState::S, 30),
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

        for transaction in SNB_CBO_EXPORTED_TRANSACTIONS {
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
