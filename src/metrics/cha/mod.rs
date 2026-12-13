//! Default CHA and CBo samples sum rates from each unit's enabled interval.
//! Config samples keep raw cumulative counts. Package/group time accumulates
//! the mean enabled seconds of the participating units in each slice, so a
//! summed count delta divided by that time delta approximates the sum of rates.
//! For precise box-mode rates, divide each unit's count delta by its own time
//! delta before summing. Compare snapshots with the same config ID and start.

mod cbo;
mod filtered;
pub mod hsx;
mod hsx_skx;
pub mod icx;
mod icx_spr;
mod prometheus;
mod sampling;
pub mod skx;
pub mod snb;
pub mod spr;
pub(crate) mod tor;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;
use tokio::sync::mpsc;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::{pci, topology};
use crate::metrics::common::{BYTES_PER_CACHE_LINE, queue_residency_seconds_f64, ratio_f64};
use crate::metrics::uncore::config::ConfigTopology;
use crate::metrics::uncore::skx::UncoreScope;
use crate::metrics::uncore::spr::scope_from_local_cpus;
use crate::metrics::{
    ConfigurableCollector, EventProfile, InfoMetadata, MetricEvent, MetricUpdate,
    run_configurable_collector,
};
use crate::pmu_config::types::{CountAccumulator, PmuConfig, UncoreCounts};
use crate::runtime::pmu_control::ConfigRequests;

pub const CHA_COUNTER_COUNT: usize = 4;
const LINUX_UNCORE_EVENT_SOURCE_ROOT: &str = "/sys/bus/event_source/devices";

fn active_config(config: &mut Option<CountAccumulator>) -> Result<&mut CountAccumulator, String> {
    config
        .as_mut()
        .ok_or_else(|| "CHA collector has no PMU config to sample".to_string())
}

/// Validate all readable candidates before the first writable probe. An
/// unwritable box must then be omitted from both default and config samples.
fn probe_units<'a, U: Copy + 'a>(
    name: &'static str,
    scopes: impl Iterator<Item = (UncoreScope, &'a mut Vec<U>)>,
    id: impl Fn(U) -> usize,
    mut probe: impl FnMut(U) -> Result<(), String>,
) -> Result<ConfigTopology<U>, String> {
    let mut scopes = scopes.collect::<Vec<_>>();
    let topology = |scopes: &[(UncoreScope, &mut Vec<U>)]| {
        ConfigTopology::from_units(
            name,
            scopes
                .iter()
                .map(|(scope, units)| (*scope, units.as_slice())),
            &id,
        )
    };
    let checked = topology(&scopes)?;
    let mut skipped = false;
    for (scope, units) in &mut scopes {
        units.retain(|&unit| match probe(unit) {
            Ok(()) => true,
            Err(error) => {
                eprintln!(
                    "ocellus: skipping {name} {} in {scope:?}: {error}",
                    id(unit)
                );
                skipped = true;
                false
            }
        });
        if units.is_empty() {
            return Err(format!("no writable {name} units in {scope:?}"));
        }
    }
    if skipped {
        topology(&scopes)
    } else {
        Ok(checked)
    }
}

pub(crate) fn linux_uncore_unit_ids(
    prefixes: &[&str],
    max_count: usize,
) -> Result<Vec<usize>, String> {
    let mut ids = Vec::new();

    for entry in std::fs::read_dir(LINUX_UNCORE_EVENT_SOURCE_ROOT).map_err(|error| {
        format!(
            "failed to read Linux uncore PMU devices from {LINUX_UNCORE_EVENT_SOURCE_ROOT}: {error}"
        )
    })? {
        let entry =
            entry.map_err(|error| format!("failed to read Linux uncore PMU device: {error}"))?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };

        if let Some(id) =
            linux_uncore_unit_id_from_event_source_name(file_name, prefixes, max_count)
        {
            ids.push(id);
        }
    }

    ids.sort_unstable();
    ids.dedup();

    if ids.is_empty() {
        return Err(format!(
            "Linux uncore PMU exposes no units matching {:?}",
            prefixes
        ));
    }

    Ok(ids)
}

pub(crate) fn linux_uncore_unit_id_from_event_source_name(
    name: &str,
    prefixes: &[&str],
    max_count: usize,
) -> Option<usize> {
    for prefix in prefixes {
        let Some(id) = name.strip_prefix(prefix) else {
            continue;
        };
        let Ok(id) = id.parse::<usize>() else {
            continue;
        };

        if id < max_count {
            return Some(id);
        }
    }

    None
}

pub(crate) fn pci_location_for_cpu(
    cpu: u32,
    locations: &[pci::PciLocation],
    device_name: &str,
) -> Result<pci::PciLocation, String> {
    pci_location_for_cpu_with_local_cpus(
        cpu,
        locations,
        device_name,
        &topology::cpu_topologies()?,
        pci::local_cpus,
    )
}

fn pci_location_for_cpu_with_local_cpus(
    cpu: u32,
    locations: &[pci::PciLocation],
    device_name: &str,
    topologies: &[topology::CpuTopology],
    mut local_cpus: impl FnMut(pci::PciLocation) -> Result<Vec<u32>, String>,
) -> Result<pci::PciLocation, String> {
    if locations.is_empty() {
        return Err(format!("failed to find {device_name} PCI device"));
    }
    let target = scope_from_local_cpus(&[cpu], topologies)
        .map_err(|error| format!("{device_name} CPU {cpu}: {error}"))?;
    let mut devices = BTreeMap::new();
    for &location in locations {
        let scope = local_cpus(location)
            .and_then(|cpus| scope_from_local_cpus(&cpus, topologies))
            .map_err(|error| format!("{device_name} PCI {location} affinity: {error}"))?;
        if let Some(other) = devices.insert(scope, location) {
            return Err(format!(
                "{device_name} PCI devices {other} and {location} both map to {scope:?}"
            ));
        }
    }
    devices.get(&target).copied().ok_or_else(|| {
        let candidates = devices
            .iter()
            .map(|(scope, location)| format!("{location} on {scope:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "failed to map CPU {cpu} ({target:?}) to a {device_name} PCI device among {candidates}"
        )
    })
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaCacheState {
    All,
    E,
    F,
    I,
    M,
    S,
    SfE,
    SfH,
    SfS,
}

impl ChaCacheState {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::E => "e",
            Self::F => "f",
            Self::I => "i",
            Self::M => "m",
            Self::S => "s",
            Self::SfE => "sf_e",
            Self::SfH => "sf_h",
            Self::SfS => "sf_s",
        }
    }

    pub(crate) const fn filter0_bits(self) -> u16 {
        match self {
            Self::All => 0x00,
            Self::I => 0x01,
            Self::SfS => 0x02,
            Self::SfE => 0x04,
            Self::SfH => 0x08,
            Self::S => 0x10,
            Self::E => 0x20,
            Self::M => 0x40,
            Self::F => 0x80,
        }
    }

    #[cfg(test)]
    pub(crate) const fn llc_lookup_any_state_bits() -> u16 {
        0x01 | 0x02 | 0x04 | 0x08 | 0x10 | 0x20 | 0x40 | 0x80
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaLookupOperation {
    Any,
    Read,
    RemoteSnoop,
    Rfo,
    Write,
}

impl ChaLookupOperation {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Read => "read",
            Self::RemoteSnoop => "remote_snoop",
            Self::Rfo => "rfo",
            Self::Write => "write",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaHaRequestLocality {
    Local,
    Remote,
}

impl ChaHaRequestLocality {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaNoCreditDirection {
    Read,
    Write,
}

impl ChaNoCreditDirection {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaRequestOperation {
    Read,
    Write,
}

impl ChaRequestOperation {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaRequestSource {
    Ia,
    Io,
}

impl ChaRequestSource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ia => "ia",
            Self::Io => "io",
        }
    }

    /// Source selection for ICX and SPR/EMR TOR events and request queue occupancy.
    pub(crate) const fn tor_umask(self) -> u8 {
        match self {
            Self::Ia => 0x01,
            Self::Io => 0x04,
        }
    }

    pub(crate) const fn all_umask(self) -> u8 {
        match self {
            Self::Ia => 0x31,
            Self::Io => 0x34,
        }
    }

    pub(crate) const fn result_umask(self, result: ChaTransactionResult) -> u8 {
        match (self, result) {
            (Self::Ia, ChaTransactionResult::Hit) => 0x11,
            (Self::Io, ChaTransactionResult::Hit) => 0x14,
            (Self::Ia, ChaTransactionResult::Miss) => 0x21,
            (Self::Io, ChaTransactionResult::Miss) => 0x24,
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaRxcQueue {
    Irq,
    Prq,
}

impl ChaRxcQueue {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Irq => "irq",
            Self::Prq => "prq",
        }
    }

    pub(crate) const fn umask(self) -> u8 {
        match self {
            Self::Irq => 0x01,
            Self::Prq => 0x10,
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaTransactionResult {
    Hit,
    Miss,
}

impl ChaTransactionResult {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
        }
    }
}

/// The request opcode a TOR insert group matches, for both IA and IO.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaTorOpcode {
    ItoM,
    RdCur,
    Rfo,
    WbMtoI,
}

impl ChaTorOpcode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::ItoM => "itom",
            Self::RdCur => "rdcur",
            Self::Rfo => "rfo",
            Self::WbMtoI => "wbmtoi",
        }
    }
}

/// Whether a TOR insert count covers all lookups of an opcode or only misses.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChaTorResult {
    All,
    Miss,
}

impl ChaTorResult {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Miss => "miss",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChaTransactionLabel(&'static str);

impl ChaTransactionLabel {
    pub const fn new(label: &'static str) -> Self {
        Self(label)
    }

    pub(crate) const fn as_str(self) -> &'static str {
        self.0
    }
}

impl serde::Serialize for ChaTransactionLabel {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ChaEventKind {
    EvictionClockticks,
    EvictionInsert,
    EvictionOccupancy,
    HaRequest(ChaHaRequestLocality, ChaRequestOperation),
    LlcLookup(ChaCacheState, ChaLookupOperation),
    LlcVictim(ChaCacheState),
    NoCredits(ChaNoCreditDirection),
    NoCreditsClockticks,
    RequestQueueClockticks(ChaRequestSource),
    RequestQueueInsert(ChaRequestSource),
    RequestQueueOccupancy(ChaRequestSource),
    RxcClockticks(ChaRxcQueue),
    RxcInsert(ChaRxcQueue),
    RxcOccupancy(ChaRxcQueue),
    SfEviction(ChaCacheState),
    TorInsert(ChaTorOpcode, ChaRequestSource, ChaTorResult),
    TransactionClockticks(ChaTransactionLabel, ChaTransactionResult),
    TransactionInsert(ChaTransactionLabel, ChaTransactionResult),
    TransactionOccupancy(ChaTransactionLabel, ChaTransactionResult),
    Unused,
}

/// Only clock averaging and unused slots depend on the event vocabulary.
trait MeasurementKind: Copy + Ord {
    const UNUSED: Self;
    fn is_clockticks(self) -> bool;
}

impl MeasurementKind for ChaEventKind {
    const UNUSED: Self = Self::Unused;

    fn is_clockticks(self) -> bool {
        matches!(
            self,
            Self::EvictionClockticks
                | Self::NoCreditsClockticks
                | Self::RequestQueueClockticks(_)
                | Self::RxcClockticks(_)
                | Self::TransactionClockticks(_, _)
        )
    }
}

/// ICX and SPR/EMR measure hits and misses directly. Translate the hardware
/// transaction to its export label only after selecting the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectEvent<T> {
    Exported(ChaEventKind),
    TransactionClockticks(T, ChaTransactionResult),
    TransactionInsert(T, ChaTransactionResult),
    TransactionOccupancy(T, ChaTransactionResult),
    Unused,
}

impl<T: Into<ChaTransactionLabel>> From<DirectEvent<T>> for ChaEventKind {
    fn from(kind: DirectEvent<T>) -> Self {
        match kind {
            DirectEvent::Exported(kind) => kind,
            DirectEvent::TransactionClockticks(tx, result) => {
                Self::TransactionClockticks(tx.into(), result)
            }
            DirectEvent::TransactionInsert(tx, result) => {
                Self::TransactionInsert(tx.into(), result)
            }
            DirectEvent::TransactionOccupancy(tx, result) => {
                Self::TransactionOccupancy(tx.into(), result)
            }
            DirectEvent::Unused => Self::Unused,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ChaEventMeasurement {
    running_seconds: f64,
    represented_unit_count: u64,
    /// Estimated events over the accumulated mean enabled time.
    value: f64,
}

type ScopeMeasurements = BTreeMap<ChaEventKind, ChaEventMeasurement>;
type ChaMeasurementAccumulator = MeasurementAccumulator<UncoreScope, ChaEventKind>;

struct MeasurementAccumulator<S, K> {
    scopes: BTreeMap<S, BTreeMap<K, ChaEventMeasurement>>,
}

impl<S, K> Default for MeasurementAccumulator<S, K> {
    fn default() -> Self {
        Self {
            scopes: BTreeMap::new(),
        }
    }
}

impl<S: Copy + Ord, K: MeasurementKind> MeasurementAccumulator<S, K> {
    fn add_partition<G>(
        &mut self,
        partition: &sampling::Partition<S, G>,
        kinds: [K; CHA_COUNTER_COUNT],
    ) {
        for (slot, kind) in kinds.into_iter().enumerate() {
            self.add(
                partition.scope,
                kind,
                partition.measurement(slot, kind.is_clockticks()),
            );
        }
    }

    fn add(&mut self, scope: S, kind: impl Into<K>, measurement: ChaEventMeasurement) {
        let kind = kind.into();
        if kind == K::UNUSED {
            return;
        }
        self.scopes
            .entry(scope)
            .or_default()
            .entry(kind)
            .and_modify(|current| {
                current.running_seconds += measurement.running_seconds;
                current.value += measurement.value;
            })
            .or_insert(measurement);
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaEvictionMetrics {
    pub bandwidth_bytes_per_second: f64,
    pub latency_seconds: f64,
    pub occupancy_entries: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaHaRequestMetrics {
    pub local_read_bytes_per_second: f64,
    pub local_read_ratio: f64,
    pub local_write_bytes_per_second: f64,
    pub local_write_ratio: f64,
    pub remote_read_bytes_per_second: f64,
    pub remote_write_bytes_per_second: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaLlcLookupMetrics {
    pub bytes_per_second: f64,
    pub operation: ChaLookupOperation,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub state: ChaCacheState,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaLlcVictimMetrics {
    pub per_second: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub state: ChaCacheState,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaNoCreditMetrics {
    pub direction: ChaNoCreditDirection,
    pub ratio: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaRequestQueueMetrics {
    pub occupancy_entries: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub source: ChaRequestSource,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaRxcMetrics {
    pub inserts_per_second: f64,
    pub latency_seconds: f64,
    pub occupancy_entries: f64,
    pub queue: ChaRxcQueue,
    #[serde(flatten)]
    pub scope: UncoreScope,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaScopeMetrics {
    pub frequency_hz: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaSfEvictionMetrics {
    pub bytes_per_second: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub state: ChaCacheState,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaTransactionMetrics {
    pub bandwidth_bytes_per_second: f64,
    pub hit_rate: f64,
    pub latency_seconds: f64,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub transaction: ChaTransactionLabel,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaTorInsertMetrics {
    pub inserts_per_second: f64,
    pub opcode: ChaTorOpcode,
    pub result: ChaTorResult,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub source: ChaRequestSource,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ChaTransactionResultMetrics {
    pub bandwidth_bytes_per_second: f64,
    pub inserts_per_second: f64,
    pub latency_seconds: f64,
    pub occupancy_entries: f64,
    pub result: ChaTransactionResult,
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub transaction: ChaTransactionLabel,
}

/// The CBo sample and the subset of gauges common to all CHA families.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct CommonSample {
    pub llc_lookups: Vec<ChaLlcLookupMetrics>,
    pub llc_victims: Vec<ChaLlcVictimMetrics>,
    pub scopes: Vec<ChaScopeMetrics>,
    pub transaction_results: Vec<ChaTransactionResultMetrics>,
    pub transactions: Vec<ChaTransactionMetrics>,
}

/// ICX and SPR/EMR export these fields in the same order. SKX also updates
/// these gauges, alongside its profile-specific metrics.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct ChaSample {
    pub(crate) ha_requests: Vec<ChaHaRequestMetrics>,
    pub(crate) llc_lookups: Vec<ChaLlcLookupMetrics>,
    pub(crate) llc_victims: Vec<ChaLlcVictimMetrics>,
    pub(crate) request_queues: Vec<ChaRequestQueueMetrics>,
    pub(crate) scopes: Vec<ChaScopeMetrics>,
    pub(crate) sf_evictions: Vec<ChaSfEvictionMetrics>,
    pub(crate) transaction_results: Vec<ChaTransactionResultMetrics>,
    pub(crate) transactions: Vec<ChaTransactionMetrics>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChaMultiplexMode {
    #[default]
    Temporal,
    Spatial {
        partitions: usize,
    },
}

impl ChaMultiplexMode {
    pub const fn spatial(partitions: usize) -> Self {
        Self::Spatial { partitions }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Temporal => "temporal",
            Self::Spatial { .. } => "spatial",
        }
    }

    pub(crate) const fn partitions(self) -> usize {
        match self {
            Self::Temporal => 1,
            Self::Spatial { partitions } => partitions,
        }
    }
}

/// Which home node the CHA filter matches for the requested address.
///
/// Skylake-SP CHA filter1 `loc`/`rem` match the target (home) node of the
/// request's address, not the requester (uncore guide table 2-55). `All`
/// counts requests to local and remote memory; `Local` counts only requests
/// whose address is homed on the CHA's own socket, from any requester. Only
/// Skylake-SP CHA filters expose this field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChaRequestLocality {
    #[default]
    All,
    Local,
}

impl ChaRequestLocality {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Local => "local",
        }
    }
}

pub(crate) fn bytes_per_second(measurement: &ChaEventMeasurement) -> f64 {
    event_rate(measurement) * BYTES_PER_CACHE_LINE
}

pub(crate) fn event_rate(measurement: &ChaEventMeasurement) -> f64 {
    ratio_f64(measurement.value, measurement.running_seconds)
}

fn scope_metrics(
    scope: UncoreScope,
    measurements: &ScopeMeasurements,
) -> Result<ChaScopeMetrics, String> {
    let clockticks = required_measurement(measurements, ChaEventKind::EvictionClockticks)?;
    Ok(ChaScopeMetrics {
        frequency_hz: event_rate(clockticks),
        scope,
    })
}

fn ha_request_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
) -> Result<ChaHaRequestMetrics, String> {
    let bandwidth = |locality, operation| {
        required_measurement(measurements, ChaEventKind::HaRequest(locality, operation))
            .map(bytes_per_second)
    };
    let local_read = bandwidth(ChaHaRequestLocality::Local, ChaRequestOperation::Read)?;
    let local_write = bandwidth(ChaHaRequestLocality::Local, ChaRequestOperation::Write)?;
    let remote_read = bandwidth(ChaHaRequestLocality::Remote, ChaRequestOperation::Read)?;
    let remote_write = bandwidth(ChaHaRequestLocality::Remote, ChaRequestOperation::Write)?;
    Ok(ChaHaRequestMetrics {
        local_read_bytes_per_second: local_read,
        local_read_ratio: ratio_f64(local_read, local_read + remote_read),
        local_write_bytes_per_second: local_write,
        local_write_ratio: ratio_f64(local_write, local_write + remote_write),
        remote_read_bytes_per_second: remote_read,
        remote_write_bytes_per_second: remote_write,
        scope,
    })
}

fn request_queue_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    sources: &[ChaRequestSource],
) -> Result<Vec<ChaRequestQueueMetrics>, String> {
    let mut metrics = Vec::new();
    for &source in sources {
        let occupancy =
            required_measurement(measurements, ChaEventKind::RequestQueueOccupancy(source))?;
        let clockticks =
            required_measurement(measurements, ChaEventKind::RequestQueueClockticks(source))?;
        metrics.push(ChaRequestQueueMetrics {
            occupancy_entries: ratio_f64(event_rate(occupancy), event_rate(clockticks)),
            scope,
            source,
        });
    }
    Ok(metrics)
}

fn sf_eviction_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
) -> Result<Vec<ChaSfEvictionMetrics>, String> {
    let mut metrics = Vec::new();
    for state in [ChaCacheState::M, ChaCacheState::E, ChaCacheState::S] {
        metrics.push(ChaSfEvictionMetrics {
            bytes_per_second: bytes_per_second(required_measurement(
                measurements,
                ChaEventKind::SfEviction(state),
            )?),
            scope,
            state,
        });
    }
    Ok(metrics)
}

struct QueueMetrics {
    inserts_per_second: f64,
    latency_seconds: f64,
    occupancy_entries: f64,
}

fn queue_metrics(
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    clockticks: ChaEventKind,
    inserts: ChaEventKind,
    occupancy: ChaEventKind,
) -> Result<QueueMetrics, String> {
    // All three rates are counts on the same one-second basis, including
    // results derived by subtracting measurements from different windows.
    let ticks = event_rate(required_measurement(measurements, clockticks)?);
    let inserts = event_rate(required_measurement(measurements, inserts)?);
    let occupancy = event_rate(required_measurement(measurements, occupancy)?);
    Ok(QueueMetrics {
        inserts_per_second: inserts,
        latency_seconds: queue_residency_seconds_f64(
            occupancy,
            inserts,
            ticks,
            Duration::from_secs(1),
        ),
        occupancy_entries: ratio_f64(occupancy, ticks),
    })
}

struct ChaTransactionScopeMetrics {
    results: Vec<ChaTransactionResultMetrics>,
    totals: Vec<ChaTransactionMetrics>,
}

/// SKX profiles may select only one result. A selected event missing from
/// the sample is still an error. Only complete pairs contribute totals.
fn transaction_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    transactions: impl IntoIterator<Item = ChaTransactionLabel>,
    selected: Option<&BTreeSet<ChaEventKind>>,
) -> Result<ChaTransactionScopeMetrics, String> {
    let mut results = Vec::new();
    let mut totals = Vec::new();
    for transaction in transactions {
        let first = results.len();
        for result in [ChaTransactionResult::Hit, ChaTransactionResult::Miss] {
            let inserts = ChaEventKind::TransactionInsert(transaction, result);
            if selected.is_some_and(|events| !events.contains(&inserts)) {
                continue;
            }
            let queue = queue_metrics(
                measurements,
                ChaEventKind::TransactionClockticks(transaction, result),
                inserts,
                ChaEventKind::TransactionOccupancy(transaction, result),
            )?;
            results.push(ChaTransactionResultMetrics {
                bandwidth_bytes_per_second: queue.inserts_per_second * BYTES_PER_CACHE_LINE,
                inserts_per_second: queue.inserts_per_second,
                latency_seconds: queue.latency_seconds,
                occupancy_entries: queue.occupancy_entries,
                result,
                scope,
                transaction,
            });
        }
        if let [hit, miss] = &results[first..] {
            let total = hit.inserts_per_second + miss.inserts_per_second;
            totals.push(ChaTransactionMetrics {
                bandwidth_bytes_per_second: total * BYTES_PER_CACHE_LINE,
                hit_rate: ratio_f64(hit.inserts_per_second, total),
                latency_seconds: ratio_f64(
                    hit.latency_seconds * hit.inserts_per_second
                        + miss.latency_seconds * miss.inserts_per_second,
                    total,
                ),
                scope,
                transaction,
            });
        }
    }
    Ok(ChaTransactionScopeMetrics { results, totals })
}

pub(crate) fn llc_victim_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    states: &[ChaCacheState],
) -> Result<Vec<ChaLlcVictimMetrics>, String> {
    let mut metrics = Vec::new();

    for &state in states {
        metrics.push(ChaLlcVictimMetrics {
            per_second: event_rate(required_measurement(
                measurements,
                ChaEventKind::LlcVictim(state),
            )?),
            scope,
            state,
        });
    }

    Ok(metrics)
}

pub(crate) const LLC_LOOKUP_STATES: [ChaCacheState; 8] = [
    ChaCacheState::SfS,
    ChaCacheState::SfE,
    ChaCacheState::SfH,
    ChaCacheState::I,
    ChaCacheState::S,
    ChaCacheState::E,
    ChaCacheState::M,
    ChaCacheState::F,
];

pub(crate) fn llc_lookup_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
) -> Result<Vec<ChaLlcLookupMetrics>, String> {
    llc_lookup_metrics_for_states(scope, measurements, &LLC_LOOKUP_STATES)
}

const LLC_LOOKUP_OPERATIONS: [ChaLookupOperation; 4] = [
    ChaLookupOperation::Read,
    ChaLookupOperation::Write,
    ChaLookupOperation::RemoteSnoop,
    ChaLookupOperation::Any,
];

pub(crate) fn llc_lookup_metrics_for_states(
    scope: UncoreScope,
    measurements: &ScopeMeasurements,
    states: &[ChaCacheState],
) -> Result<Vec<ChaLlcLookupMetrics>, String> {
    lookup_metrics(scope, measurements, states, &LLC_LOOKUP_OPERATIONS)
}

fn lookup_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    states: &[ChaCacheState],
    operations: &[ChaLookupOperation],
) -> Result<Vec<ChaLlcLookupMetrics>, String> {
    let mut metrics = Vec::new();
    for &state in states {
        for &operation in operations {
            metrics.push(ChaLlcLookupMetrics {
                bytes_per_second: bytes_per_second(required_measurement(
                    measurements,
                    ChaEventKind::LlcLookup(state, operation),
                )?),
                operation,
                scope,
                state,
            });
        }
    }

    Ok(metrics)
}

pub(crate) fn required_measurement(
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    kind: ChaEventKind,
) -> Result<&ChaEventMeasurement, String> {
    measurements
        .get(&kind)
        .ok_or_else(|| format!("CHA measurement {kind:?} is missing"))
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "architecture")]
pub enum ChaMetrics {
    Hsx(hsx::HsxChaMetrics),
    Icx(icx::IcxChaMetrics),
    Ivb(snb::SnbChaMetrics),
    Skx(skx::SkxChaMetrics),
    Snb(snb::SnbChaMetrics),
    Emr(spr::SprChaMetrics),
    Spr(spr::SprChaMetrics),
}

#[derive(Debug)]
pub enum ChaCollector {
    Hsx(hsx::HsxChaCollector),
    Icx(icx::IcxChaCollector),
    Ivb(snb::SnbChaCollector),
    Skx(skx::SkxChaCollector),
    Snb(snb::SnbChaCollector),
    Emr(spr::SprChaCollector),
    Spr(spr::SprChaCollector),
}

impl ChaCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        match architecture.intel_server_model() {
            IntelServerCpuModel::SandyBridgeEp => {
                snb::SnbChaCollector::new(architecture).map(Self::Snb)
            }
            IntelServerCpuModel::IvyTown => snb::SnbChaCollector::new(architecture).map(Self::Ivb),
            IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon => {
                hsx::HsxChaCollector::new(architecture).map(Self::Hsx)
            }
            IntelServerCpuModel::IceLakeXeon => {
                icx::IcxChaCollector::new(architecture).map(Self::Icx)
            }
            IntelServerCpuModel::SkylakeXeon => {
                skx::SkxChaCollector::new(architecture).map(Self::Skx)
            }
            IntelServerCpuModel::SapphireRapids => spr::SprChaCollector::new().map(Self::Spr),
            IntelServerCpuModel::EmeraldRapids => spr::SprChaCollector::new().map(Self::Emr),
            model => Err(format!("CHA collection is not supported for {model:?}")),
        }
    }

    pub fn is_supported(architecture: &Architecture) -> bool {
        matches!(
            IntelServerCpuModel::from_family_model(architecture.family, architecture.model),
            Some(
                IntelServerCpuModel::SandyBridgeEp
                    | IntelServerCpuModel::IvyTown
                    | IntelServerCpuModel::HaswellXeon
                    | IntelServerCpuModel::BroadwellXeon
                    | IntelServerCpuModel::IceLakeXeon
                    | IntelServerCpuModel::SkylakeXeon
                    | IntelServerCpuModel::SapphireRapids
                    | IntelServerCpuModel::EmeraldRapids
            )
        )
    }

    /// The locality the CHA collector will actually program for `requested`.
    pub fn effective_request_locality(
        architecture: &Architecture,
        requested: ChaRequestLocality,
    ) -> ChaRequestLocality {
        if Self::supports_request_locality(architecture) {
            requested
        } else {
            ChaRequestLocality::All
        }
    }

    fn supports_request_locality(architecture: &Architecture) -> bool {
        matches!(
            IntelServerCpuModel::from_family_model(architecture.family, architecture.model),
            Some(IntelServerCpuModel::SkylakeXeon)
        )
    }

    /// How many CHA event groups the collector cycles through for `profile`.
    pub fn event_group_count(architecture: &Architecture, profile: EventProfile) -> Option<usize> {
        match IntelServerCpuModel::from_family_model(architecture.family, architecture.model)? {
            IntelServerCpuModel::SkylakeXeon => Some(skx::event_group_count(profile)),
            _ if profile != EventProfile::Default => None,
            IntelServerCpuModel::SandyBridgeEp | IntelServerCpuModel::IvyTown => {
                Some(snb::EVENT_GROUP_COUNT)
            }
            IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon => {
                Some(hsx::EVENT_GROUP_COUNT)
            }
            IntelServerCpuModel::IceLakeXeon => Some(icx::EVENT_GROUP_COUNT),
            IntelServerCpuModel::SapphireRapids | IntelServerCpuModel::EmeraldRapids => {
                Some(spr::EVENT_GROUP_COUNT)
            }
            _ => None,
        }
    }

    /// Selects the CHA event groups to measure. Only Skylake-SP has more than
    /// the default profile; `EventProfile::validate` rejects the rest at startup.
    pub fn set_event_profile(&mut self, profile: EventProfile) -> Result<(), String> {
        match self {
            Self::Skx(collector) => {
                collector.set_event_profile(profile);
                Ok(())
            }
            _ if profile == EventProfile::Default => Ok(()),
            _ => Err(format!(
                "CHA event profile {} is only supported on Skylake-SP",
                profile.label()
            )),
        }
    }

    pub fn set_request_locality(&mut self, locality: ChaRequestLocality) {
        match self {
            Self::Skx(collector) => collector.set_request_locality(locality),
            _ if locality != ChaRequestLocality::All => {
                eprintln!(
                    "ocellus: CHA request locality {} is only supported on Skylake-SP; counting all requests",
                    locality.label()
                );
            }
            _ => {}
        }
    }

    pub fn set_multiplex_mode(&mut self, mode: ChaMultiplexMode) {
        match self {
            Self::Hsx(collector) => collector.set_multiplex_mode(mode),
            Self::Icx(collector) => collector.set_multiplex_mode(mode),
            Self::Ivb(collector) => collector.set_multiplex_mode(mode),
            Self::Skx(collector) => collector.set_multiplex_mode(mode),
            Self::Snb(collector) => collector.set_multiplex_mode(mode),
            Self::Emr(collector) => collector.set_multiplex_mode(mode),
            Self::Spr(collector) => collector.set_multiplex_mode(mode),
        }
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<ChaMetrics, String> {
        match self {
            Self::Hsx(collector) => collector.sample(interval).await.map(ChaMetrics::Hsx),
            Self::Icx(collector) => collector.sample(interval).await.map(ChaMetrics::Icx),
            Self::Ivb(collector) => collector.sample(interval).await.map(ChaMetrics::Ivb),
            Self::Skx(collector) => collector.sample(interval).await.map(ChaMetrics::Skx),
            Self::Snb(collector) => collector.sample(interval).await.map(ChaMetrics::Snb),
            Self::Emr(collector) => collector.sample(interval).await.map(ChaMetrics::Emr),
            Self::Spr(collector) => collector.sample(interval).await.map(ChaMetrics::Spr),
        }
    }
}

impl ConfigurableCollector for ChaCollector {
    async fn sample_update(&mut self, interval: Duration) -> Result<MetricUpdate, String> {
        self.sample(interval)
            .await
            .map(|cha| MetricUpdate::Cha(Box::new(cha)))
    }

    fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        match self {
            Self::Hsx(collector) => collector.config_units(),
            Self::Ivb(collector) | Self::Snb(collector) => collector.config_units(),
            Self::Skx(collector) => collector.config_units(),
            Self::Icx(collector) => collector.config_units(),
            Self::Emr(collector) | Self::Spr(collector) => collector.config_units(),
        }
    }

    fn has_config(&self) -> bool {
        match self {
            Self::Hsx(collector) => collector.has_config(),
            Self::Ivb(collector) | Self::Snb(collector) => collector.has_config(),
            Self::Skx(collector) => collector.has_config(),
            Self::Icx(collector) => collector.has_config(),
            Self::Emr(collector) | Self::Spr(collector) => collector.has_config(),
        }
    }

    fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        match self {
            Self::Hsx(collector) => collector.set_config(config),
            Self::Ivb(collector) | Self::Snb(collector) => collector.set_config(config),
            Self::Icx(collector) => collector.set_config(config),
            Self::Skx(collector) => collector.set_config(config),
            Self::Emr(collector) | Self::Spr(collector) => collector.set_config(config),
        }
    }

    async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        match self {
            Self::Hsx(collector) => collector.sample_config(interval, cycle).await,
            Self::Ivb(collector) | Self::Snb(collector) => {
                collector.sample_config(interval, cycle).await
            }
            Self::Icx(collector) => collector.sample_config(interval, cycle).await,
            Self::Skx(collector) => collector.sample_config(interval, cycle).await,
            Self::Emr(collector) | Self::Spr(collector) => {
                collector.sample_config(interval, cycle).await
            }
        }
    }
}

#[derive(Debug)]
pub struct ChaTask {
    collector: ChaCollector,
    events: mpsc::Sender<MetricEvent>,
    interval: Duration,
    requests: ConfigRequests,
}

impl ChaTask {
    pub fn new(
        collector: ChaCollector,
        interval: Duration,
        events: mpsc::Sender<MetricEvent>,
        requests: ConfigRequests,
    ) -> Self {
        Self {
            collector,
            events,
            interval,
            requests,
        }
    }

    pub async fn run(self) {
        run_configurable_collector(self.collector, self.interval, self.requests, self.events).await;
    }
}

#[derive(Debug)]
pub enum ChaPrometheusMetrics {
    Hsx(hsx::HsxChaPrometheusMetrics),
    Icx(icx::IcxChaPrometheusMetrics),
    Ivb(snb::SnbChaPrometheusMetrics),
    Skx(skx::SkxChaPrometheusMetrics),
    Snb(snb::SnbChaPrometheusMetrics),
    Emr(spr::SprChaPrometheusMetrics),
    Spr(spr::SprChaPrometheusMetrics),
}

impl ChaPrometheusMetrics {
    pub fn register(registry: &mut Registry, metadata: &InfoMetadata) -> Option<Self> {
        match IntelServerCpuModel::from_family_model(
            metadata.processor.family,
            metadata.processor.model,
        ) {
            Some(IntelServerCpuModel::SandyBridgeEp) => {
                Some(Self::Snb(snb::SnbChaPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::IvyTown) => {
                Some(Self::Ivb(snb::SnbChaPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon) => {
                Some(Self::Hsx(hsx::HsxChaPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::IceLakeXeon) => {
                Some(Self::Icx(icx::IcxChaPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SkylakeXeon) => {
                Some(Self::Skx(skx::SkxChaPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SapphireRapids) => {
                Some(Self::Spr(spr::SprChaPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::EmeraldRapids) => {
                Some(Self::Emr(spr::SprChaPrometheusMetrics::register(registry)))
            }
            _ => None,
        }
    }

    pub fn update(&self, metrics: ChaMetrics) {
        match (self, metrics) {
            (Self::Hsx(prometheus), ChaMetrics::Hsx(metrics)) => prometheus.update(metrics),
            (Self::Icx(prometheus), ChaMetrics::Icx(metrics)) => prometheus.update(metrics),
            (Self::Ivb(prometheus), ChaMetrics::Ivb(metrics)) => prometheus.update(metrics),
            (Self::Skx(prometheus), ChaMetrics::Skx(metrics)) => prometheus.update(metrics),
            (Self::Snb(prometheus), ChaMetrics::Snb(metrics)) => prometheus.update(metrics),
            (Self::Emr(prometheus), ChaMetrics::Emr(metrics)) => prometheus.update(metrics),
            (Self::Spr(prometheus), ChaMetrics::Spr(metrics)) => prometheus.update(metrics),
            (prometheus, metrics) => {
                debug_assert!(
                    false,
                    "mismatched CHA Prometheus updater {prometheus:?} for metrics {metrics:?}"
                );
            }
        }
    }
}

#[cfg(test)]
fn assert_config_targets(
    mut collector: ChaCollector,
    unit_name: &str,
    filters: Option<crate::pmu_config::types::ChaFilters>,
    missing: u16,
) {
    use crate::metrics::uncore::config::fixtures::{config, group};
    use crate::pmu_config::types::{BoxType, CounterSlot, Grouping};

    let mut first = group(9, 1, &[0], &[(CounterSlot::General(3), 0x40_0035)]);
    first.filters = filters;
    let mut temporal = config(BoxType::Cha, first.clone());
    temporal.program.grouping = Grouping::Temporal;
    let mut second = first;
    second.index = 2;
    temporal.program.groups.push(second);
    collector.set_config(Some(temporal.clone())).unwrap();

    let mut spatial = temporal.clone();
    spatial.program.grouping = Grouping::Spatial;
    assert_eq!(
        collector.set_config(Some(spatial)),
        Err(format!(
            "CHA package 1 {unit_name} 0 assigned twice in one slice"
        ))
    );
    let mut repeated = temporal.clone();
    let group = &mut repeated.program.groups[1];
    group.counters.push(group.counters[0].clone());
    assert_eq!(
        collector.set_config(Some(repeated)),
        Err("CHA package 1 group 2 unit 0 repeats slot 3".into())
    );
    let (package_error, unit_error) = if filters.is_some() {
        (
            "CHA config group 2 runs in package 7, which this host lacks",
            format!("CHA config group 2 runs on {unit_name} {missing}, which package 1 lacks"),
        )
    } else {
        (
            "cha config 1 group 2: package 7 has no cha boxes",
            format!("cha config 1 group 2: unit {missing} does not exist in package 1"),
        )
    };
    for (package, unit, error) in [(7, 0, package_error.to_string()), (1, missing, unit_error)] {
        let mut invalid = temporal.clone();
        invalid.program.groups[1].units = BTreeMap::from([(package, BTreeSet::from([unit]))]);
        assert_eq!(collector.set_config(Some(invalid)), Err(error));
        assert!(collector.has_config());
    }
}

#[cfg(test)]
fn assert_cha_topology(
    build: impl Fn(
        Vec<(UncoreScope, u32, Vec<usize>)>,
        &mut dyn FnMut(u32, usize) -> Result<(), String>,
    ) -> Result<(BTreeMap<u16, BTreeSet<u16>>, u32), String>,
) {
    let a = UncoreScope {
        package_id: 3,
        die_id: Some(1),
        die_group_id: None,
    };
    let b = UncoreScope {
        die_id: Some(7),
        ..a
    };
    let wide = UncoreScope {
        package_id: 65536,
        ..b
    };
    for (scope, ids, reason) in [
        (b, vec![5, 2], "duplicate"),
        (b, vec![5, 5], "duplicate"),
        (b, vec![65536], "ID 65536"),
        (wide, vec![5], "package ID 65536"),
    ] {
        let inputs = vec![(a, 4, vec![0, 2]), (scope, 9, ids)];
        let error = build(inputs, &mut |_, _| panic!("unexpected probe")).unwrap_err();
        assert!(
            error.contains(reason) && error.contains(&format!("{scope:?}")),
            "{error}"
        );
    }

    let mut inputs = vec![(a, 4, vec![0, 2]), (b, 9, vec![5, 8])];
    for _ in 0..2 {
        inputs.reverse();
        let (units, cpu) = build(inputs.clone(), &mut |_, id| {
            if id == 8 {
                Err("unwritable".into())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(units, BTreeMap::from([(3, BTreeSet::from([0, 2, 5]))]));
        assert_eq!(cpu, 9);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two CHAs count for 2 and 4 ms respectively, twice as long for misses.
    pub(super) fn direct_measurements(
        groups: [icx_spr::EventGroup; icx_spr::GROUP_COUNT],
    ) -> ChaMeasurementAccumulator {
        let scope = UncoreScope {
            package_id: 3,
            die_id: Some(2),
            die_group_id: None,
        };
        let mut measurements = ChaMeasurementAccumulator::default();
        for group in groups {
            let kinds = group.events.map(|event| ChaEventKind::from(event.kind));
            let ms = if matches!(
                kinds[1],
                ChaEventKind::TransactionInsert(_, ChaTransactionResult::Miss)
            ) {
                4
            } else {
                2
            };
            let mut partition = sampling::Partition::new(scope, group, 2);
            let first = kinds.map(|kind| if kind.is_clockticks() { 2 } else { 1 });
            let second = kinds.map(|kind| match kind {
                ChaEventKind::RequestQueueOccupancy(_)
                | ChaEventKind::TransactionOccupancy(_, _) => 2,
                _ if kind.is_clockticks() => 4,
                _ => 0,
            });
            partition.add(first, Duration::from_millis(ms));
            partition.add(second, Duration::from_millis(2 * ms));
            icx_spr::record_slice(&mut measurements, &[partition]);
        }
        measurements
    }

    fn distinct_counters(
        groups: [icx_spr::EventGroup; icx_spr::GROUP_COUNT],
    ) -> ChaMeasurementAccumulator {
        let scope = UncoreScope {
            package_id: 3,
            die_id: Some(2),
            die_group_id: Some(1),
        };
        let mut measurements = ChaMeasurementAccumulator::default();
        for (index, group) in groups.into_iter().enumerate() {
            // One second per default group. The victim total includes a fourth bit.
            let counts = match index {
                0 => [8, 0, 0, 0],
                1 => [3, 1, 2, 6],
                2..=9 => [1, 2, 3, 4],
                10 => [12, 4, 0, 0],
                11 => [20, 4, 0, 0],
                12 => [2, 3, 5, 0],
                13 => [19, 4, 2, 1],
                _ if index % 2 == 0 => [16, 3, 8, 0],
                _ => [8, 1, 8, 0],
            };
            let mut partition = sampling::Partition::new(scope, group, 1);
            partition.add(counts, Duration::from_secs(1));
            icx_spr::record_slice(&mut measurements, &[partition]);
        }
        measurements
    }

    #[test]
    fn direct_samples_preserve_json_and_prometheus_outputs() {
        use serde_json::json;
        let icx = icx::from_measurements(distinct_counters(icx::ICX_CHA_EVENT_GROUPS)).unwrap();
        let spr = spr::from_measurements(distinct_counters(spr::SPR_EMR_CHA_EVENT_GROUPS)).unwrap();
        for (sample, model, architecture, second, sf_states) in [
            (
                ChaMetrics::Icx(icx),
                0x6a,
                "icx",
                "write",
                &["m", "e", "s"][..],
            ),
            (
                ChaMetrics::Spr(spr.clone()),
                0x8f,
                "spr",
                "rfo",
                &["m", "e", "s", "all"],
            ),
            (
                ChaMetrics::Emr(spr),
                0xcf,
                "emr",
                "rfo",
                &["m", "e", "s", "all"],
            ),
        ] {
            let data = serde_json::to_value(&sample).unwrap();
            assert_eq!(data.as_object().unwrap().len(), 9);
            assert_eq!(data["architecture"], architecture);
            assert_eq!(
                data["scopes"],
                json!([{"frequency_hz": 8.0, "die_group_id": 1, "die_id": 2, "package_id": 3}])
            );
            assert_eq!(
                data["ha_requests"],
                json!([{
                    "local_read_bytes_per_second": 192.0, "local_read_ratio": 0.75,
                    "local_write_bytes_per_second": 128.0, "local_write_ratio": 0.25,
                    "remote_read_bytes_per_second": 64.0, "remote_write_bytes_per_second": 384.0,
                    "die_group_id": 1, "die_id": 2, "package_id": 3
                }])
            );
            let column = |family: &str, key: &str| {
                data[family]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row[key].clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                column("llc_lookups", "operation"),
                ["read", second, "remote_snoop", "any"].repeat(8)
            );
            assert_eq!(column("llc_victims", "state"), ["all", "m", "e", "s"]);
            assert_eq!(column("llc_victims", "per_second"), [19.0, 4.0, 2.0, 1.0]);
            assert_eq!(column("request_queues", "source"), ["ia", "io"]);
            assert_eq!(column("request_queues", "occupancy_entries"), [3.0, 5.0]);
            assert_eq!(column("sf_evictions", "state"), sf_states);
            assert_eq!(
                column("transaction_results", "result"),
                ["hit", "miss"].repeat(11)
            );
            assert_eq!(
                column("transactions", "transaction"),
                tor::EXPECTED_TRANSACTIONS.map(|(_, label, _, _)| label)
            );
            assert_eq!(
                data["transactions"][0],
                json!({
                    "bandwidth_bytes_per_second": 256.0, "hit_rate": 0.75, "latency_seconds": 0.75,
                    "transaction": "io_pcirdcur", "die_group_id": 1, "die_id": 2, "package_id": 3
                })
            );

            let mut registry = Registry::default();
            let mut metadata = crate::metrics::testing::info_metadata();
            metadata.processor.model = model;
            ChaPrometheusMetrics::register(&mut registry, &metadata)
                .unwrap()
                .update(sample);
            let mut text = String::new();
            prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
            for line in [
                r#"frequency_hz{die="2",die_group="1",package="3"} 8.0"#,
                r#"ha_request_bandwidth_bytes_per_second{die="2",die_group="1",locality="remote",operation="write",package="3"} 384.0"#,
                r#"ha_request_local_ratio{die="2",die_group="1",operation="write",package="3"} 0.25"#,
                r#"llc_victims_per_second{die="2",die_group="1",package="3",state="all"} 19.0"#,
                r#"request_queue_occupancy_entries{die="2",die_group="1",package="3",source="io"} 5.0"#,
                r#"transaction_bandwidth_bytes_per_second{die="2",die_group="1",package="3",transaction="io_pcirdcur"} 256.0"#,
                r#"transaction_result_occupancy_entries{die="2",die_group="1",package="3",result="hit",transaction="io_pcirdcur"} 2.0"#,
            ] {
                assert!(
                    text.contains(&format!("ocellus_cha_{line}\n")),
                    "{architecture}: {line}"
                );
            }
            assert!(text.contains(&format!(r#"ocellus_cha_llc_lookup_bytes_per_second{{die="2",die_group="1",operation="{second}",package="3",state="sf_s"}} 128.0"#)));
            let total = r#"ocellus_cha_sf_eviction_bytes_per_second{die="2",die_group="1",package="3",state="all"} 640.0"#;
            assert_eq!(text.contains(total), architecture != "icx");
            assert_eq!(
                text.matches("ocellus_cha_sf_eviction_bytes_per_second{")
                    .count(),
                sf_states.len()
            );
            assert_eq!(text.contains("all = M + E + S"), architecture != "icx");
            assert_eq!(text.contains("by state (M, E or S)"), architecture == "icx");
            assert!(text.contains("Use all (hardware mask 0x0f) alone for the total"));
        }
    }

    #[test]
    fn direct_samples_require_the_scheduled_lookup_before_victims() {
        let mut events = distinct_counters(icx::ICX_CHA_EVENT_GROUPS);
        events
            .scopes
            .values_mut()
            .next()
            .unwrap()
            .remove(&ChaEventKind::LlcVictim(ChaCacheState::All));
        assert_eq!(
            spr::from_measurements(events).unwrap_err(),
            "CHA measurement LlcLookup(SfS, Rfo) is missing"
        );
        let events = distinct_counters(spr::SPR_EMR_CHA_EVENT_GROUPS);
        assert_eq!(
            icx::from_measurements(events).unwrap_err(),
            "CHA measurement LlcLookup(SfS, Write) is missing"
        );
    }

    #[test]
    fn supports_all_cha_architectures() {
        assert!(ChaCollector::is_supported(&test_architecture(0x2d)));
        assert!(ChaCollector::is_supported(&test_architecture(0x3e)));
        assert!(ChaCollector::is_supported(&test_architecture(0x3f)));
        assert!(ChaCollector::is_supported(&test_architecture(0x4f)));
        assert!(ChaCollector::is_supported(&test_architecture(0x55)));
        assert!(ChaCollector::is_supported(&test_architecture(0x6a)));
        assert!(!ChaCollector::is_supported(&test_architecture(0x6c)));
        assert!(ChaCollector::is_supported(&test_architecture(0x8f)));
        assert!(ChaCollector::is_supported(&test_architecture(0xcf)));
    }

    #[test]
    fn counts_event_groups_per_profile() {
        let skx = test_architecture(0x55);

        assert_eq!(
            ChaCollector::event_group_count(&skx, EventProfile::Default),
            Some(37)
        );
        assert_eq!(
            ChaCollector::event_group_count(&skx, EventProfile::MemIoBasic),
            Some(12)
        );
        assert_eq!(
            ChaCollector::event_group_count(&test_architecture(0x4f), EventProfile::Default),
            Some(21)
        );
        assert_eq!(
            ChaCollector::event_group_count(&test_architecture(0x4f), EventProfile::MemIoItom),
            None
        );
    }

    #[test]
    fn applies_local_request_locality_only_on_skylake_sp() {
        let local = ChaRequestLocality::Local;

        assert_eq!(
            ChaCollector::effective_request_locality(&test_architecture(0x55), local),
            ChaRequestLocality::Local
        );
        for model in [0x2d, 0x3e, 0x3f, 0x4f, 0x6a, 0x8f, 0xcf] {
            assert_eq!(
                ChaCollector::effective_request_locality(&test_architecture(model), local),
                ChaRequestLocality::All
            );
        }
    }

    #[test]
    fn parses_linux_uncore_cha_event_source_names() {
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cha_0", &["uncore_cha_"], 28),
            Some(0)
        );
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cha_27", &["uncore_cha_"], 28),
            Some(27)
        );
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cha_28", &["uncore_cha_"], 28),
            None
        );
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_iio_0", &["uncore_cha_"], 28),
            None
        );
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cha", &["uncore_cha_"], 28),
            None
        );
    }

    #[test]
    fn parses_linux_uncore_cbox_event_source_names() {
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cbox_0", &["uncore_cbox_"], 32),
            Some(0)
        );
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cbox_31", &["uncore_cbox_"], 32),
            Some(31)
        );
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cbox_32", &["uncore_cbox_"], 32),
            None
        );
        assert_eq!(
            linux_uncore_unit_id_from_event_source_name("uncore_cha_0", &["uncore_cbox_"], 32),
            None
        );
    }

    #[test]
    fn maps_cpu_to_socket_local_pci_location() {
        let locations = [
            crate::metal::pci::PciLocation {
                bus: 0,
                device: 0x1e,
                function: 3,
                group: 0,
            },
            crate::metal::pci::PciLocation {
                bus: 1,
                device: 0x1e,
                function: 3,
                group: 0,
            },
        ];

        let cpus = [(0, 0), (2, 0), (1, 3), (12, 3)].map(|(cpu, id)| topology::CpuTopology {
            cpu,
            levels: vec![topology::TopologyLevel {
                kind: topology::TopologyLevelKind::Package,
                id,
                shift: 4,
            }],
            x2apic_id: cpu,
        });
        for order in [locations, [locations[1], locations[0]]] {
            let selected =
                pci_location_for_cpu_with_local_cpus(12, &order, "test CAPID", &cpus, |location| {
                    Ok(if location.bus == 0 {
                        vec![0, 2]
                    } else {
                        vec![1, 12]
                    })
                });
            assert_eq!(selected, Ok(locations[1]));
        }
        let select = |devices: &[pci::PciLocation], affinity: Result<Vec<u32>, String>| {
            pci_location_for_cpu_with_local_cpus(12, devices, "test CAPID", &cpus, |location| {
                if location.bus == 0 {
                    affinity.clone()
                } else {
                    Ok(vec![12])
                }
            })
        };
        assert_eq!(
            select(&[], Ok(vec![])).unwrap_err(),
            "failed to find test CAPID PCI device"
        );
        let error = select(&locations[..1], Ok(vec![0])).unwrap_err();
        assert!(
            error.contains("failed to map CPU 12") && error.contains("0000:00:1e.3"),
            "{error}"
        );
        for (affinity, reason) in [
            (Ok(vec![]), "empty"),
            (Ok(vec![99]), "no CPU topology"),
            (Ok(vec![0, 12]), "ambiguous"),
            (Ok(vec![12, 0]), "ambiguous"),
            (Err("permission denied".to_string()), "permission denied"),
        ] {
            for devices in [&locations[..1], &[locations[1], locations[0]]] {
                let error = select(devices, affinity.clone()).unwrap_err();
                assert!(
                    error.contains("test CAPID")
                        && error.contains("0000:00:1e.3")
                        && error.contains(reason),
                    "{error}"
                );
            }
        }
        for affinity in [vec![12], vec![1]] {
            let error = select(&locations, Ok(affinity)).unwrap_err();
            assert!(
                error.contains("both map")
                    && error.contains("0000:00:1e.3")
                    && error.contains("0000:01:1e.3"),
                "{error}"
            );
        }
    }

    fn test_architecture(model: u8) -> Architecture {
        Architecture {
            brand: "test".to_string(),
            family: 6,
            features: crate::arch::ArchitectureFeatures::default(),
            model,
            vendor: "GenuineIntel".to_string(),
        }
    }
}
