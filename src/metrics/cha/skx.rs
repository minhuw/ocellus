use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use super::filtered;
use super::hsx_skx as msrs;
use super::prometheus::{self, ChaScopeLabels};
use super::sampling::{MeasurementSlice, Partition, SamplingPhase};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metal::pci;
use crate::metrics::EventProfile;
use crate::metrics::cha::{
    CHA_COUNTER_COUNT, ChaEventKind, ChaEventMeasurement, ChaMeasurementAccumulator,
    ChaRequestLocality, ChaTransactionLabel, LLC_LOOKUP_STATES, event_rate, ha_request_metrics,
    linux_uncore_unit_ids, llc_lookup_metrics_for_states, llc_victim_metrics, pci_location_for_cpu,
    request_queue_metrics, required_measurement, sf_eviction_metrics, transaction_metrics,
};
pub use crate::metrics::cha::{
    ChaCacheState, ChaEvictionMetrics, ChaHaRequestLocality, ChaHaRequestMetrics,
    ChaLlcLookupMetrics, ChaLlcVictimMetrics, ChaLookupOperation, ChaMultiplexMode,
    ChaNoCreditDirection, ChaNoCreditMetrics, ChaRequestOperation, ChaRequestQueueMetrics,
    ChaRequestSource, ChaRxcMetrics, ChaRxcQueue, ChaScopeMetrics, ChaSfEvictionMetrics,
    ChaTorInsertMetrics, ChaTorOpcode, ChaTorResult, ChaTransactionMetrics, ChaTransactionResult,
    ChaTransactionResultMetrics,
};
use crate::metrics::common::{BYTES_PER_CACHE_LINE, ratio_f64, topology_label};
use crate::metrics::uncore;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::skx::{UncoreScope, uncore_leaders};
use crate::pmu_config::types::{
    ChaFilters, CountAccumulator, CounterSlot, PmuConfig, ProgrammedGroup, UncoreCounts,
};

const SKX_CHA_EVENT_GROUP_COUNT: usize = 37;
const SKX_CAPID6_OFFSET: u64 = 0x9c;
const SKX_CAPID_DEVICE_ID: u16 = 0x2083;
const SKX_CHA_CAPID6_MASK: u32 = (1_u32 << SKX_MAX_CHA_COUNT) - 1;
const SKX_MAX_CHA_COUNT: usize = 28;

const BOXES: &str = "Skylake-SP CHA boxes";

pub(crate) const CHA_FILTER0_STATE_SHIFT: u32 = 17;
pub(crate) const CHA_FILTER1_REMOTE_BIT: u32 = 1 << 0;
pub(crate) const CHA_FILTER1_LOCAL_BIT: u32 = 1 << 1;
pub(crate) const CHA_FILTER1_ALL_OPCODE_BIT: u32 = 1 << 3;
pub(crate) const CHA_FILTER1_NEAR_MEMORY_BIT: u32 = 1 << 4;
pub(crate) const CHA_FILTER1_NOT_NEAR_MEMORY_BIT: u32 = 1 << 5;
pub(crate) const CHA_FILTER1_OPCODE0_SHIFT: u32 = 9;
pub(crate) const CHA_FILTER1_OPCODE1_SHIFT: u32 = 19;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum ChaTransactionKind {
    IaClFlush,
    IaDrd,
    IaItoM,
    IaRfo,
    IaWbMtoI,
    IoClFlush,
    IoItoM,
    IoItoMCacheNear,
    IoPciRdCur,
    IoWbMtoI,
}

impl ChaTransactionKind {
    const fn label(self) -> ChaTransactionLabel {
        match self {
            Self::IaClFlush => ChaTransactionLabel::new("ia_clflush"),
            Self::IaWbMtoI => ChaTransactionLabel::new("ia_wbmtoi"),
            Self::IaDrd => ChaTransactionLabel::new("ia_drd"),
            Self::IaItoM => ChaTransactionLabel::new("ia_itom"),
            Self::IaRfo => ChaTransactionLabel::new("ia_rfo"),
            Self::IoClFlush => ChaTransactionLabel::new("io_clflush"),
            Self::IoItoM => ChaTransactionLabel::new("io_itom"),
            Self::IoItoMCacheNear => ChaTransactionLabel::new("io_itomcachenear"),
            Self::IoPciRdCur => ChaTransactionLabel::new("io_pcirdcur"),
            Self::IoWbMtoI => ChaTransactionLabel::new("io_wbmtoi"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChaFilter0 {
    state: u16,
}

impl ChaFilter0 {
    const fn none() -> Self {
        Self { state: 0 }
    }

    const fn llc_lookup_state(state: ChaCacheState) -> Self {
        Self {
            state: state.filter0_bits(),
        }
    }

    #[cfg(test)]
    const fn llc_lookup_any_state() -> Self {
        Self {
            state: ChaCacheState::llc_lookup_any_state_bits(),
        }
    }

    const fn value(self) -> u32 {
        (self.state as u32) << CHA_FILTER0_STATE_SHIFT
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChaFilter1 {
    local: bool,
    opcode0: u16,
    opcode1: u16,
    remote: bool,
}

impl ChaFilter1 {
    const fn total_all_opcodes() -> Self {
        Self {
            local: true,
            opcode0: 0,
            opcode1: 0,
            remote: true,
        }
    }

    const fn total_opcode(opcode0: u16) -> Self {
        Self {
            local: true,
            opcode0,
            opcode1: 0,
            remote: true,
        }
    }

    const fn with_locality(self, locality: ChaRequestLocality) -> Self {
        match locality {
            ChaRequestLocality::All => self,
            ChaRequestLocality::Local => Self {
                local: true,
                remote: false,
                ..self
            },
        }
    }

    const fn value(self) -> u32 {
        let remote = if self.remote {
            CHA_FILTER1_REMOTE_BIT
        } else {
            0
        };
        let local = if self.local { CHA_FILTER1_LOCAL_BIT } else { 0 };
        let all_opcodes = if self.opcode0 == 0 && self.opcode1 == 0 {
            CHA_FILTER1_ALL_OPCODE_BIT
        } else {
            0
        };

        remote
            | local
            | all_opcodes
            | CHA_FILTER1_NEAR_MEMORY_BIT
            | CHA_FILTER1_NOT_NEAR_MEMORY_BIT
            | ((self.opcode0 as u32) << CHA_FILTER1_OPCODE0_SHIFT)
            | ((self.opcode1 as u32) << CHA_FILTER1_OPCODE1_SHIFT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChaEventSpec {
    event: u8,
    kind: ChaEventKind,
    umask: u8,
}

impl ChaEventSpec {
    const fn sum(kind: ChaEventKind, event: u8, umask: u8) -> Self {
        Self { event, kind, umask }
    }

    const fn clockticks(kind: ChaEventKind) -> Self {
        Self::sum(kind, 0x00, 0x00)
    }

    const fn unused() -> Self {
        Self::sum(ChaEventKind::Unused, 0x00, 0x00)
    }
}

/// Stable identity of a CHA event group, exported as the `group` label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ChaGroupId {
    Eviction,
    HaRequests,
    LlcLookup(ChaCacheState),
    LlcVictims,
    LlcVictimsLocal,
    NoCredits,
    RequestQueue(ChaRequestSource),
    Rxc(ChaRxcQueue),
    SfEvictions,
    Tor(ChaTorOpcode),
    Transaction(ChaTransactionKind, ChaTransactionResult),
}

impl ChaGroupId {
    fn label(self) -> String {
        match self {
            Self::Eviction => "eviction".to_string(),
            Self::HaRequests => "ha_requests".to_string(),
            Self::LlcLookup(state) => format!("llc_lookup_{}", state.label()),
            Self::LlcVictims => "llc_victims".to_string(),
            Self::LlcVictimsLocal => "llc_victims_local".to_string(),
            Self::NoCredits => "no_credits".to_string(),
            Self::RequestQueue(source) => format!("request_queue_{}", source.label()),
            Self::Rxc(queue) => format!("rxc_{}", queue.label()),
            Self::SfEvictions => "sf_evictions".to_string(),
            Self::Tor(opcode) => format!("tor_{}", opcode.label()),
            Self::Transaction(transaction, result) => {
                format!("trx_{}_{}", transaction.label().as_str(), result.label())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChaEventGroup {
    events: [ChaEventSpec; CHA_COUNTER_COUNT],
    filter0: ChaFilter0,
    filter1: ChaFilter1,
    id: ChaGroupId,
}

impl ChaEventGroup {
    const fn eviction() -> Self {
        Self {
            id: ChaGroupId::Eviction,
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(ChaEventKind::EvictionOccupancy, 0x36, 0x32),
                ChaEventSpec::sum(ChaEventKind::EvictionInsert, 0x35, 0x32),
                ChaEventSpec::clockticks(ChaEventKind::EvictionClockticks),
                ChaEventSpec::unused(),
            ],
        }
    }

    const fn ha_requests() -> Self {
        Self {
            id: ChaGroupId::HaRequests,
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(
                    ChaEventKind::HaRequest(ChaHaRequestLocality::Local, ChaRequestOperation::Read),
                    0x50,
                    0x01,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::HaRequest(
                        ChaHaRequestLocality::Remote,
                        ChaRequestOperation::Read,
                    ),
                    0x50,
                    0x02,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::HaRequest(
                        ChaHaRequestLocality::Local,
                        ChaRequestOperation::Write,
                    ),
                    0x50,
                    0x04,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::HaRequest(
                        ChaHaRequestLocality::Remote,
                        ChaRequestOperation::Write,
                    ),
                    0x50,
                    0x08,
                ),
            ],
        }
    }

    const fn llc_lookup(state: ChaCacheState) -> Self {
        Self {
            id: ChaGroupId::LlcLookup(state),
            filter0: ChaFilter0::llc_lookup_state(state),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::Read),
                    0x34,
                    0x03,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::Write),
                    0x34,
                    0x05,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::RemoteSnoop),
                    0x34,
                    0x09,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::LlcLookup(state, ChaLookupOperation::Any),
                    0x34,
                    0x11,
                ),
            ],
        }
    }

    const fn llc_victims() -> Self {
        Self {
            id: ChaGroupId::LlcVictims,
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::M), 0x37, 0x01),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::E), 0x37, 0x02),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::S), 0x37, 0x04),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::F), 0x37, 0x08),
            ],
        }
    }

    /// LLC victims of local lines (LOCAL_M/E/S/F), as peacock counted them.
    const fn llc_victims_local() -> Self {
        Self {
            id: ChaGroupId::LlcVictimsLocal,
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::M), 0x37, 0x21),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::E), 0x37, 0x22),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::S), 0x37, 0x24),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::F), 0x37, 0x28),
            ],
        }
    }

    const fn no_credits() -> Self {
        Self {
            id: ChaGroupId::NoCredits,
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(
                    ChaEventKind::NoCredits(ChaNoCreditDirection::Read),
                    0x58,
                    0x3f,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::NoCredits(ChaNoCreditDirection::Write),
                    0x5a,
                    0x3f,
                ),
                ChaEventSpec::clockticks(ChaEventKind::NoCreditsClockticks),
                ChaEventSpec::unused(),
            ],
        }
    }

    const fn request_queue(source: ChaRequestSource) -> Self {
        Self {
            id: ChaGroupId::RequestQueue(source),
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(
                    ChaEventKind::RequestQueueOccupancy(source),
                    0x36,
                    source.all_umask(),
                ),
                ChaEventSpec::sum(
                    ChaEventKind::RequestQueueInsert(source),
                    0x35,
                    source.all_umask(),
                ),
                ChaEventSpec::clockticks(ChaEventKind::RequestQueueClockticks(source)),
                ChaEventSpec::unused(),
            ],
        }
    }

    const fn rxc(queue: ChaRxcQueue) -> Self {
        let umask = queue.umask();

        Self {
            id: ChaGroupId::Rxc(queue),
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(ChaEventKind::RxcOccupancy(queue), 0x11, umask),
                ChaEventSpec::sum(ChaEventKind::RxcInsert(queue), 0x13, umask),
                ChaEventSpec::clockticks(ChaEventKind::RxcClockticks(queue)),
                ChaEventSpec::unused(),
            ],
        }
    }

    const fn sf_evictions() -> Self {
        Self {
            id: ChaGroupId::SfEvictions,
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_all_opcodes(),
            events: [
                ChaEventSpec::sum(ChaEventKind::SfEviction(ChaCacheState::M), 0x3d, 0x01),
                ChaEventSpec::sum(ChaEventKind::SfEviction(ChaCacheState::E), 0x3d, 0x02),
                ChaEventSpec::sum(ChaEventKind::SfEviction(ChaCacheState::S), 0x3d, 0x04),
                ChaEventSpec::unused(),
            ],
        }
    }

    const fn transaction(
        transaction: ChaTransactionKind,
        result: ChaTransactionResult,
        source: ChaRequestSource,
        opcode0: u16,
    ) -> Self {
        let id = ChaGroupId::Transaction(transaction, result);
        let umask = source.result_umask(result);
        let transaction = transaction.label();

        Self {
            id,
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_opcode(opcode0),
            events: [
                ChaEventSpec::sum(
                    ChaEventKind::TransactionOccupancy(transaction, result),
                    0x36,
                    umask,
                ),
                ChaEventSpec::sum(
                    ChaEventKind::TransactionInsert(transaction, result),
                    0x35,
                    umask,
                ),
                ChaEventSpec::clockticks(ChaEventKind::TransactionClockticks(transaction, result)),
                ChaEventSpec::unused(),
            ],
        }
    }

    /// TOR inserts of one opcode: IO and IA, all and misses, in one time slice.
    const fn tor(opcode: ChaTorOpcode) -> Self {
        Self {
            id: ChaGroupId::Tor(opcode),
            filter0: ChaFilter0::none(),
            filter1: ChaFilter1::total_opcode(skx_tor_opcode(opcode)),
            events: [
                ChaEventSpec::sum(
                    ChaEventKind::TorInsert(opcode, ChaRequestSource::Io, ChaTorResult::All),
                    0x35,
                    ChaRequestSource::Io.all_umask(),
                ),
                ChaEventSpec::sum(
                    ChaEventKind::TorInsert(opcode, ChaRequestSource::Io, ChaTorResult::Miss),
                    0x35,
                    ChaRequestSource::Io.result_umask(ChaTransactionResult::Miss),
                ),
                ChaEventSpec::sum(
                    ChaEventKind::TorInsert(opcode, ChaRequestSource::Ia, ChaTorResult::All),
                    0x35,
                    ChaRequestSource::Ia.all_umask(),
                ),
                ChaEventSpec::sum(
                    ChaEventKind::TorInsert(opcode, ChaRequestSource::Ia, ChaTorResult::Miss),
                    0x35,
                    ChaRequestSource::Ia.result_umask(ChaTransactionResult::Miss),
                ),
            ],
        }
    }
}

/// Skylake-SP IDI opcodes (uncore guide table 3-1) for the TOR insert groups.
const fn skx_tor_opcode(opcode: ChaTorOpcode) -> u16 {
    match opcode {
        ChaTorOpcode::ItoM => 0x248,
        ChaTorOpcode::RdCur => 0x21e,
        ChaTorOpcode::Rfo => 0x200,
        ChaTorOpcode::WbMtoI => 0x244,
    }
}

const CHA_TOR_OPCODES: [ChaTorOpcode; 4] = [
    ChaTorOpcode::ItoM,
    ChaTorOpcode::Rfo,
    ChaTorOpcode::RdCur,
    ChaTorOpcode::WbMtoI,
];

const CHA_TRANSACTIONS: [ChaTransactionKind; 10] = [
    ChaTransactionKind::IoPciRdCur,
    ChaTransactionKind::IoItoM,
    ChaTransactionKind::IoItoMCacheNear,
    ChaTransactionKind::IoWbMtoI,
    ChaTransactionKind::IaDrd,
    ChaTransactionKind::IaRfo,
    ChaTransactionKind::IaItoM,
    ChaTransactionKind::IaClFlush,
    ChaTransactionKind::IaWbMtoI,
    ChaTransactionKind::IoClFlush,
];

const SKX_CHA_EVENT_GROUPS: [ChaEventGroup; SKX_CHA_EVENT_GROUP_COUNT] = [
    ChaEventGroup::eviction(),
    ChaEventGroup::llc_lookup(ChaCacheState::SfS),
    ChaEventGroup::llc_lookup(ChaCacheState::SfE),
    ChaEventGroup::llc_lookup(ChaCacheState::SfH),
    ChaEventGroup::llc_lookup(ChaCacheState::I),
    ChaEventGroup::llc_lookup(ChaCacheState::S),
    ChaEventGroup::llc_lookup(ChaCacheState::E),
    ChaEventGroup::llc_lookup(ChaCacheState::M),
    ChaEventGroup::llc_lookup(ChaCacheState::F),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoPciRdCur,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x21e,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoPciRdCur,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x21e,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoM,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x248,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoM,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x248,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoWbMtoI,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x244,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoWbMtoI,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x244,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaWbMtoI,
        ChaTransactionResult::Hit,
        ChaRequestSource::Ia,
        0x244,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaWbMtoI,
        ChaTransactionResult::Miss,
        ChaRequestSource::Ia,
        0x244,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaClFlush,
        ChaTransactionResult::Hit,
        ChaRequestSource::Ia,
        0x218,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaClFlush,
        ChaTransactionResult::Miss,
        ChaRequestSource::Ia,
        0x218,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoClFlush,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x218,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoClFlush,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x218,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoMCacheNear,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x200,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoMCacheNear,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x200,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaDrd,
        ChaTransactionResult::Hit,
        ChaRequestSource::Ia,
        0x202,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaDrd,
        ChaTransactionResult::Miss,
        ChaRequestSource::Ia,
        0x202,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaItoM,
        ChaTransactionResult::Hit,
        ChaRequestSource::Ia,
        0x248,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaItoM,
        ChaTransactionResult::Miss,
        ChaRequestSource::Ia,
        0x248,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaRfo,
        ChaTransactionResult::Hit,
        ChaRequestSource::Ia,
        0x200,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaRfo,
        ChaTransactionResult::Miss,
        ChaRequestSource::Ia,
        0x200,
    ),
    ChaEventGroup::request_queue(ChaRequestSource::Ia),
    ChaEventGroup::request_queue(ChaRequestSource::Io),
    ChaEventGroup::rxc(ChaRxcQueue::Irq),
    ChaEventGroup::rxc(ChaRxcQueue::Prq),
    ChaEventGroup::llc_victims(),
    ChaEventGroup::no_credits(),
    ChaEventGroup::ha_requests(),
    ChaEventGroup::sf_evictions(),
];

/// mem-io two-type write hit (E1): one TOR insert group per opcode the
/// `ItoM_M`/`ItoM_SF_E` subtractions use, plus the M and SF_E lookups.
const SKX_MEM_IO_2HIT_CHA_EVENT_GROUPS: [ChaEventGroup; 6] = [
    ChaEventGroup::tor(ChaTorOpcode::ItoM),
    ChaEventGroup::tor(ChaTorOpcode::Rfo),
    ChaEventGroup::tor(ChaTorOpcode::RdCur),
    ChaEventGroup::tor(ChaTorOpcode::WbMtoI),
    ChaEventGroup::llc_lookup(ChaCacheState::M),
    ChaEventGroup::llc_lookup(ChaCacheState::SfE),
];

/// mem-io limited/special way experiments (E2, E3): ItoM hit rate only.
const SKX_MEM_IO_ITOM_CHA_EVENT_GROUPS: [ChaEventGroup; 1] =
    [ChaEventGroup::tor(ChaTorOpcode::ItoM)];

/// mem-io BASIC metric list (E6-E10): the twelve groups of peacock 3565bd2,
/// in its order, so each group gets the same time slice as the original.
const SKX_MEM_IO_BASIC_CHA_EVENT_GROUPS: [ChaEventGroup; 12] = [
    ChaEventGroup::eviction(),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoPciRdCur,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x21e,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoPciRdCur,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x21e,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoM,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x248,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoM,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x248,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoWbMtoI,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x244,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoMCacheNear,
        ChaTransactionResult::Hit,
        ChaRequestSource::Io,
        0x200,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IoItoMCacheNear,
        ChaTransactionResult::Miss,
        ChaRequestSource::Io,
        0x200,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaDrd,
        ChaTransactionResult::Hit,
        ChaRequestSource::Ia,
        0x202,
    ),
    ChaEventGroup::transaction(
        ChaTransactionKind::IaDrd,
        ChaTransactionResult::Miss,
        ChaRequestSource::Ia,
        0x202,
    ),
    ChaEventGroup::llc_victims_local(),
    ChaEventGroup::ha_requests(),
];

fn skx_cha_event_groups(profile: EventProfile) -> &'static [ChaEventGroup] {
    match profile {
        EventProfile::Default => &SKX_CHA_EVENT_GROUPS,
        EventProfile::MemIo2Hit => &SKX_MEM_IO_2HIT_CHA_EVENT_GROUPS,
        EventProfile::MemIoBasic => &SKX_MEM_IO_BASIC_CHA_EVENT_GROUPS,
        EventProfile::MemIoItom => &SKX_MEM_IO_ITOM_CHA_EVENT_GROUPS,
    }
}

pub(crate) fn event_group_count(profile: EventProfile) -> usize {
    skx_cha_event_groups(profile).len()
}

#[derive(Clone, Copy, Debug)]
struct ChaUnit {
    cpu: u32,
    id: usize,
}

impl ChaUnit {
    fn freeze(self) -> Result<(), String> {
        self.write_unit_control(u64::from(pmon::UNIT_FREEZE))
    }

    fn freeze_and_reset(self) -> Result<(), String> {
        self.write_unit_control(u64::from(pmon::UNIT_FREEZE_AND_RESET))
    }

    fn program(self, group: ChaEventGroup, locality: ChaRequestLocality) -> Result<(), String> {
        let filters = ChaFilters {
            filter0: u64::from(group.filter0.value()),
            filter1: u64::from(programmed_filter1(group, locality)),
        };
        let controls = group
            .events
            .map(|event| u64::from(pmon::counter_control(event.event, event.umask, true)));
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
}

#[derive(Debug)]
struct ChaPackage {
    scope: UncoreScope,
    units: Vec<ChaUnit>,
}

impl ChaPackage {
    fn new(scope: UncoreScope, units: Vec<ChaUnit>) -> Self {
        Self { scope, units }
    }

    fn cpu(&self) -> u32 {
        self.units.first().map(|unit| unit.cpu).unwrap_or(0)
    }
}

type ChaMeasurementSlice = MeasurementSlice<ChaEventGroup>;

/// Sum of each slice's mean enabled seconds over the group's participating CHAs.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ChaEventGroupTiming {
    pub group: String,
    pub running_seconds: f64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SkxChaMetrics {
    pub event_groups: Vec<ChaEventGroupTiming>,
    pub evictions: Vec<ChaEvictionMetrics>,
    pub ha_requests: Vec<ChaHaRequestMetrics>,
    pub llc_lookups: Vec<ChaLlcLookupMetrics>,
    pub llc_victims: Vec<ChaLlcVictimMetrics>,
    pub no_credits: Vec<ChaNoCreditMetrics>,
    pub request_queues: Vec<ChaRequestQueueMetrics>,
    pub rxc: Vec<ChaRxcMetrics>,
    pub sample_window_seconds: f64,
    pub scopes: Vec<ChaScopeMetrics>,
    pub sf_evictions: Vec<ChaSfEvictionMetrics>,
    pub tor_inserts: Vec<ChaTorInsertMetrics>,
    pub transaction_results: Vec<ChaTransactionResultMetrics>,
    pub transactions: Vec<ChaTransactionMetrics>,
}

impl SkxChaMetrics {
    /// Derives the metrics of the event groups in `groups`. Metrics whose
    /// groups are not in the profile are omitted; a measurement missing from
    /// a group that is in the profile is still an error.
    fn from_measurements(
        groups: &[ChaEventGroup],
        measurements: BTreeMap<UncoreScope, BTreeMap<ChaEventKind, ChaEventMeasurement>>,
        event_groups: Vec<ChaEventGroupTiming>,
        sample_window: Duration,
    ) -> Result<Self, String> {
        let measured = measured_event_kinds(groups);
        let lookup_states = LLC_LOOKUP_STATES
            .into_iter()
            .filter(|&state| {
                measured.contains(&ChaEventKind::LlcLookup(state, ChaLookupOperation::Any))
            })
            .collect::<Vec<_>>();
        let request_queue_sources = [ChaRequestSource::Ia, ChaRequestSource::Io]
            .into_iter()
            .filter(|&source| measured.contains(&ChaEventKind::RequestQueueOccupancy(source)))
            .collect::<Vec<_>>();
        let rxc_queues = [ChaRxcQueue::Irq, ChaRxcQueue::Prq]
            .into_iter()
            .filter(|&queue| measured.contains(&ChaEventKind::RxcOccupancy(queue)))
            .collect::<Vec<_>>();
        let tor_opcodes = CHA_TOR_OPCODES
            .into_iter()
            .filter(|&opcode| {
                measured.contains(&ChaEventKind::TorInsert(
                    opcode,
                    ChaRequestSource::Io,
                    ChaTorResult::All,
                ))
            })
            .collect::<Vec<_>>();

        let mut evictions = Vec::new();
        let mut ha_requests = Vec::new();
        let mut llc_lookups = Vec::new();
        let mut llc_victims = Vec::new();
        let mut no_credits = Vec::new();
        let mut request_queues = Vec::new();
        let mut rxc = Vec::new();
        let mut scopes = Vec::with_capacity(measurements.len());
        let mut sf_evictions = Vec::new();
        let mut tor_inserts = Vec::new();
        let mut transaction_results = Vec::new();
        let mut transactions = Vec::new();

        for (scope, scope_measurements) in measurements {
            if measured.contains(&ChaEventKind::EvictionClockticks) {
                scopes.push(super::scope_metrics(scope, &scope_measurements)?);
                evictions.push(eviction_metrics(scope, &scope_measurements)?);
            }
            if measured.contains(&ChaEventKind::HaRequest(
                ChaHaRequestLocality::Local,
                ChaRequestOperation::Read,
            )) {
                ha_requests.push(ha_request_metrics(scope, &scope_measurements)?);
            }
            llc_lookups.extend(llc_lookup_metrics_for_states(
                scope,
                &scope_measurements,
                &lookup_states,
            )?);
            if measured.contains(&ChaEventKind::LlcVictim(ChaCacheState::M)) {
                llc_victims.extend(llc_victim_metrics(
                    scope,
                    &scope_measurements,
                    &[
                        ChaCacheState::M,
                        ChaCacheState::E,
                        ChaCacheState::S,
                        ChaCacheState::F,
                    ],
                )?);
            }
            if measured.contains(&ChaEventKind::NoCreditsClockticks) {
                no_credits.extend(no_credit_metrics(scope, &scope_measurements)?);
            }
            request_queues.extend(request_queue_metrics(
                scope,
                &scope_measurements,
                &request_queue_sources,
            )?);
            rxc.extend(rxc_metrics(scope, &scope_measurements, &rxc_queues)?);
            if measured.contains(&ChaEventKind::SfEviction(ChaCacheState::M)) {
                sf_evictions.extend(sf_eviction_metrics(scope, &scope_measurements)?);
            }
            tor_inserts.extend(tor_insert_metrics(
                scope,
                &scope_measurements,
                &tor_opcodes,
            )?);

            let transaction_scope_metrics = transaction_metrics(
                scope,
                &scope_measurements,
                CHA_TRANSACTIONS.map(ChaTransactionKind::label),
                Some(&measured),
            )?;
            transaction_results.extend(transaction_scope_metrics.results);
            transactions.extend(transaction_scope_metrics.totals);
        }

        Ok(Self {
            event_groups,
            evictions,
            ha_requests,
            llc_lookups,
            llc_victims,
            no_credits,
            request_queues,
            rxc,
            sample_window_seconds: sample_window.as_secs_f64(),
            scopes,
            sf_evictions,
            tor_inserts,
            transaction_results,
            transactions,
        })
    }
}

fn measured_event_kinds(groups: &[ChaEventGroup]) -> BTreeSet<ChaEventKind> {
    groups
        .iter()
        .flat_map(|group| group.events)
        .map(|event| event.kind)
        .filter(|&kind| kind != ChaEventKind::Unused)
        .collect()
}

fn record_slice(
    partitions: &[Partition<UncoreScope, ChaEventGroup>],
    measurements: &mut ChaMeasurementAccumulator,
    group_running: &mut BTreeMap<ChaGroupId, f64>,
) {
    // Group timing has no package label. Weight each physical CHA equally
    // even when packages have different numbers of participants.
    let mut times = BTreeMap::new();
    for partition in partitions {
        let (seconds, participants) = times.entry(partition.group.id).or_insert((0.0, 0));
        *seconds += partition.unit_seconds;
        *participants += partition.participants;
        measurements.add_partition(partition, partition.group.events.map(|event| event.kind));
    }
    for (group, (seconds, participants)) in times {
        *group_running.entry(group).or_default() += ratio_f64(seconds, participants as f64);
    }
}

fn event_group_timings(
    groups: &[ChaEventGroup],
    group_running: &BTreeMap<ChaGroupId, f64>,
) -> Vec<ChaEventGroupTiming> {
    groups
        .iter()
        .map(|group| ChaEventGroupTiming {
            group: group.id.label(),
            running_seconds: group_running.get(&group.id).copied().unwrap_or_default(),
        })
        .collect()
}

#[derive(Debug)]
pub struct SkxChaCollector {
    /// The PMU config counted instead of `groups`, with its counts so far.
    config: Option<CountAccumulator>,
    groups: &'static [ChaEventGroup],
    phase: SamplingPhase,
    packages: Vec<ChaPackage>,
    request_locality: ChaRequestLocality,
    topology: config::ConfigTopology<ChaUnit>,
}

impl SkxChaCollector {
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
        self.config = filtered::prepare_config(&self.topology, config, "CHA", BOXES, None)?;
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
            return Err("CHA measure interval must be non-zero".to_string());
        }
        self.topology.sample(accumulator, interval, cycle).await
    }
}

impl SkxChaCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let collector = Self::from_packages(discover_packages(architecture.intel_server_model())?)?;
        probe_writable_msrs(&collector.packages)?;
        Ok(collector)
    }

    fn from_packages(packages: Vec<ChaPackage>) -> Result<Self, String> {
        let topology = config::ConfigTopology::from_units(
            "SKX CHA",
            packages.iter().map(|p| (p.scope, p.units.as_slice())),
            |unit| unit.id,
        )?;
        Ok(Self {
            config: None,
            groups: &SKX_CHA_EVENT_GROUPS,
            phase: SamplingPhase::default(),
            packages,
            request_locality: ChaRequestLocality::default(),
            topology,
        })
    }

    #[cfg(test)]
    fn is_supported(architecture: &Architecture) -> bool {
        matches!(
            architecture.intel_server_model(),
            IntelServerCpuModel::SkylakeXeon
        )
    }

    pub fn set_event_profile(&mut self, profile: EventProfile) {
        self.groups = skx_cha_event_groups(profile);
        self.phase.restart_groups();
    }

    pub fn set_request_locality(&mut self, locality: ChaRequestLocality) {
        self.request_locality = locality;
    }

    pub fn set_multiplex_mode(&mut self, mode: ChaMultiplexMode) {
        self.phase.set_mode(
            mode,
            "CHA",
            "CHA",
            self.packages.iter().map(|p| (p.scope, p.units.len())),
        );
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SkxChaMetrics, String> {
        if interval.is_zero() {
            return Err("CHA measure interval must be non-zero".to_string());
        }

        let mut measurements = ChaMeasurementAccumulator::default();
        let slices = self.schedule(interval);
        let measured_slice_count = slices.len();
        let mut group_running = BTreeMap::<ChaGroupId, f64>::new();
        let window_started_at = Instant::now();

        for slice in slices {
            let partitions = slice
                .measure(
                    self.packages
                        .iter()
                        .map(|package| (package.scope, package.units.as_slice())),
                    ChaUnit::freeze_and_reset,
                    |unit, group| unit.program(group, self.request_locality),
                )
                .await?;
            record_slice(&partitions, &mut measurements, &mut group_running);
        }

        let sample_window = window_started_at.elapsed();
        let metrics = SkxChaMetrics::from_measurements(
            self.groups,
            measurements.scopes,
            event_group_timings(self.groups, &group_running),
            sample_window,
        )?;
        self.phase.advance(self.groups.len(), measured_slice_count);
        Ok(metrics)
    }

    fn schedule(&self, interval: Duration) -> Vec<ChaMeasurementSlice> {
        self.phase.schedule(self.groups, interval)
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaNoCreditLabels {
    die: String,
    die_group: String,
    direction: String,
    package: String,
}

impl ChaNoCreditLabels {
    fn from_metric(metric: ChaNoCreditMetrics) -> Self {
        Self {
            die: topology_label(metric.scope.die_id),
            die_group: topology_label(metric.scope.die_group_id),
            direction: metric.direction.label().to_string(),
            package: metric.scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaRxcLabels {
    die: String,
    die_group: String,
    package: String,
    queue: String,
}

impl ChaRxcLabels {
    fn from_metric(metric: ChaRxcMetrics) -> Self {
        Self {
            die: topology_label(metric.scope.die_id),
            die_group: topology_label(metric.scope.die_group_id),
            package: metric.scope.package_id.to_string(),
            queue: metric.queue.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaEventGroupLabels {
    group: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaTorInsertLabels {
    die: String,
    die_group: String,
    opcode: String,
    package: String,
    result: String,
    source: String,
}

impl ChaTorInsertLabels {
    fn from_metric(metric: ChaTorInsertMetrics) -> Self {
        Self {
            die: topology_label(metric.scope.die_id),
            die_group: topology_label(metric.scope.die_group_id),
            opcode: metric.opcode.label().to_string(),
            package: metric.scope.package_id.to_string(),
            result: metric.result.label().to_string(),
            source: metric.source.label().to_string(),
        }
    }
}

#[derive(Debug)]
pub struct SkxChaPrometheusMetrics {
    cha: prometheus::Metrics,
    eviction_bandwidth_bytes_per_second: Family<ChaScopeLabels, Gauge<f64, AtomicU64>>,
    eviction_latency_seconds: Family<ChaScopeLabels, Gauge<f64, AtomicU64>>,
    eviction_occupancy_entries: Family<ChaScopeLabels, Gauge<f64, AtomicU64>>,
    group_running_seconds: Family<ChaEventGroupLabels, Gauge<f64, AtomicU64>>,
    no_credit_ratio: Family<ChaNoCreditLabels, Gauge<f64, AtomicU64>>,
    rxc_inserts_per_second: Family<ChaRxcLabels, Gauge<f64, AtomicU64>>,
    rxc_latency_seconds: Family<ChaRxcLabels, Gauge<f64, AtomicU64>>,
    rxc_occupancy_entries: Family<ChaRxcLabels, Gauge<f64, AtomicU64>>,
    sample_window_seconds: Gauge<f64, AtomicU64>,
    tor_inserts_per_second: Family<ChaTorInsertLabels, Gauge<f64, AtomicU64>>,
}

impl SkxChaPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        let metrics = Self {
            cha: prometheus::Metrics::register(
                registry,
                "Skylake-SP LLC victims per second by state (M, E, S or F). The default profile counts local and remote lines unless restricted to local requests. The mem-io-basic profile selects local lines only",
                prometheus::SF_COMPONENTS_HELP,
            ),
            eviction_bandwidth_bytes_per_second: Family::default(),
            eviction_latency_seconds: Family::default(),
            eviction_occupancy_entries: Family::default(),
            group_running_seconds: Family::default(),
            no_credit_ratio: Family::default(),
            rxc_inserts_per_second: Family::default(),
            rxc_latency_seconds: Family::default(),
            rxc_occupancy_entries: Family::default(),
            sample_window_seconds: Gauge::default(),
            tor_inserts_per_second: Family::default(),
        };

        registry.register(
            "ocellus_cha_eviction_bandwidth_bytes_per_second",
            "Interval-derived CHA eviction bandwidth in bytes per second",
            metrics.eviction_bandwidth_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_cha_eviction_latency_seconds",
            "Interval-derived CHA eviction residency latency in seconds",
            metrics.eviction_latency_seconds.clone(),
        );
        registry.register(
            "ocellus_cha_eviction_occupancy_entries",
            "Time-average of aggregate eviction occupancy in entries across represented CHAs",
            metrics.eviction_occupancy_entries.clone(),
        );
        registry.register(
            "ocellus_cha_group_running_seconds",
            "Sum of per-slice mean enabled seconds across participating CHAs for each group in the last sample. Divide by ocellus_cha_sample_window_seconds for its duty cycle",
            metrics.group_running_seconds.clone(),
        );
        registry.register(
            "ocellus_cha_no_credit_ratio",
            "Average CHA no-credit cycles ratio",
            metrics.no_credit_ratio.clone(),
        );
        registry.register(
            "ocellus_cha_rxc_inserts_per_second",
            "Interval-derived CHA RxC queue inserts per second",
            metrics.rxc_inserts_per_second.clone(),
        );
        registry.register(
            "ocellus_cha_rxc_latency_seconds",
            "Interval-derived CHA RxC queue residency latency in seconds",
            metrics.rxc_latency_seconds.clone(),
        );
        registry.register(
            "ocellus_cha_rxc_occupancy_entries",
            "Time-average of aggregate RxC queue occupancy in entries across represented CHAs",
            metrics.rxc_occupancy_entries.clone(),
        );
        registry.register(
            "ocellus_cha_sample_window_seconds",
            "Wall time in seconds of the last CHA sample including programming and reads, independent of scrape cadence",
            metrics.sample_window_seconds.clone(),
        );
        registry.register(
            "ocellus_cha_tor_inserts_per_second",
            "CHA TOR inserts per second by opcode. The four counts of one opcode share a slice. All includes misses",
            metrics.tor_inserts_per_second.clone(),
        );

        metrics
    }

    pub fn update(&self, metrics: SkxChaMetrics) {
        for timing in metrics.event_groups {
            self.group_running_seconds
                .get_or_create(&ChaEventGroupLabels {
                    group: timing.group,
                })
                .set(timing.running_seconds);
        }
        self.sample_window_seconds
            .set(metrics.sample_window_seconds);

        for metric in metrics.tor_inserts {
            self.tor_inserts_per_second
                .get_or_create(&ChaTorInsertLabels::from_metric(metric))
                .set(metric.inserts_per_second);
        }

        self.cha.update(super::ChaSample {
            scopes: metrics.scopes,
            llc_lookups: metrics.llc_lookups,
            llc_victims: metrics.llc_victims,
            transaction_results: metrics.transaction_results,
            transactions: metrics.transactions,
            ha_requests: metrics.ha_requests,
            request_queues: metrics.request_queues,
            sf_evictions: metrics.sf_evictions,
        });

        for metric in metrics.evictions {
            let labels = ChaScopeLabels::from_scope(metric.scope);

            self.eviction_bandwidth_bytes_per_second
                .get_or_create(&labels)
                .set(metric.bandwidth_bytes_per_second);
            self.eviction_latency_seconds
                .get_or_create(&labels)
                .set(metric.latency_seconds);
            self.eviction_occupancy_entries
                .get_or_create(&labels)
                .set(metric.occupancy_entries);
        }

        for metric in metrics.no_credits {
            self.no_credit_ratio
                .get_or_create(&ChaNoCreditLabels::from_metric(metric))
                .set(metric.ratio);
        }

        for metric in metrics.rxc {
            let labels = ChaRxcLabels::from_metric(metric);

            self.rxc_inserts_per_second
                .get_or_create(&labels)
                .set(metric.inserts_per_second);
            self.rxc_latency_seconds
                .get_or_create(&labels)
                .set(metric.latency_seconds);
            self.rxc_occupancy_entries
                .get_or_create(&labels)
                .set(metric.occupancy_entries);
        }
    }
}

fn discover_packages(model: IntelServerCpuModel) -> Result<Vec<ChaPackage>, String> {
    if !matches!(model, IntelServerCpuModel::SkylakeXeon) {
        return Err(format!("CHA collection is not supported for {model:?}"));
    }

    let mut packages = Vec::new();

    for leader in uncore_leaders()? {
        packages.push(ChaPackage::new(leader.scope, discover_units(leader.cpu)?));
    }

    if packages.is_empty() {
        return Err("failed to discover any CHA packages".to_string());
    }

    Ok(packages)
}

fn discover_units(cpu: u32) -> Result<Vec<ChaUnit>, String> {
    let msr = Msr::open_readonly(cpu)?;
    let mut units = Vec::new();

    for id in skx_cha_unit_ids(cpu)? {
        if msr.read(msrs::unit_control_offset(id)).is_ok()
            && msr.read(msrs::counter_offset(id, 0)).is_ok()
            && msr.read(msrs::control_offset(id, 0)).is_ok()
            && msr.read(msrs::filter0_offset(id)).is_ok()
            && msr.read(msrs::filter1_offset(id)).is_ok()
        {
            units.push(ChaUnit { cpu, id });
        }
    }

    if units.is_empty() {
        return Err(format!("failed to discover any CHA units on CPU {cpu}"));
    }

    Ok(units)
}

fn skx_cha_unit_ids(cpu: u32) -> Result<Vec<usize>, String> {
    match skx_cha_unit_ids_from_linux_uncore_pmu() {
        Ok(ids) => Ok(ids),
        Err(error) => {
            eprintln!("ocellus: falling back to SKX CAPID6 for CHA discovery: {error}");
            match skx_cha_unit_ids_from_capid_pci(cpu) {
                Ok(ids) => Ok(ids),
                Err(error) => {
                    eprintln!(
                        "ocellus: falling back to MSR probing for SKX CHA discovery: {error}"
                    );
                    Ok(skx_cha_unit_ids_for_msr_probe())
                }
            }
        }
    }
}

fn skx_cha_unit_ids_from_linux_uncore_pmu() -> Result<Vec<usize>, String> {
    linux_uncore_unit_ids(&["uncore_cha_"], SKX_MAX_CHA_COUNT)
}

fn skx_cha_unit_ids_from_capid_pci(cpu: u32) -> Result<Vec<usize>, String> {
    let locations = pci::find_intel_devices_matching_device_id(SKX_CAPID_DEVICE_ID)?;
    let location = pci_location_for_cpu(cpu, &locations, "SKX CAPID")?;
    let device = pci::PciDevice::open_readonly(location)?;
    let capid6 = device.read_u32(SKX_CAPID6_OFFSET)?;

    skx_cha_unit_ids_from_capid6(capid6)
}

fn skx_cha_unit_ids_from_capid6(capid6: u32) -> Result<Vec<usize>, String> {
    let count = (capid6 & SKX_CHA_CAPID6_MASK).count_ones() as usize;
    if count == 0 {
        return Err("SKX CAPID6 reports zero available CHAs".to_string());
    }

    Ok((0..count).collect())
}

fn skx_cha_unit_ids_for_msr_probe() -> Vec<usize> {
    (0..SKX_MAX_CHA_COUNT).collect()
}

fn eviction_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
) -> Result<ChaEvictionMetrics, String> {
    let queue = super::queue_metrics(
        measurements,
        ChaEventKind::EvictionClockticks,
        ChaEventKind::EvictionInsert,
        ChaEventKind::EvictionOccupancy,
    )?;
    Ok(ChaEvictionMetrics {
        bandwidth_bytes_per_second: queue.inserts_per_second * BYTES_PER_CACHE_LINE,
        latency_seconds: queue.latency_seconds,
        occupancy_entries: queue.occupancy_entries,
        scope,
    })
}

fn no_credit_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
) -> Result<Vec<ChaNoCreditMetrics>, String> {
    let clockticks = required_measurement(measurements, ChaEventKind::NoCreditsClockticks)?;
    let ticks_per_second = event_rate(clockticks);
    let mut metrics = Vec::new();

    for direction in [ChaNoCreditDirection::Read, ChaNoCreditDirection::Write] {
        let no_credit_cycles = event_rate(required_measurement(
            measurements,
            ChaEventKind::NoCredits(direction),
        )?);

        metrics.push(ChaNoCreditMetrics {
            direction,
            ratio: ratio_f64(
                no_credit_cycles,
                ticks_per_second * clockticks.represented_unit_count as f64,
            ),
            scope,
        });
    }

    Ok(metrics)
}

fn rxc_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    queues: &[ChaRxcQueue],
) -> Result<Vec<ChaRxcMetrics>, String> {
    let mut metrics = Vec::new();

    for &queue in queues {
        let values = super::queue_metrics(
            measurements,
            ChaEventKind::RxcClockticks(queue),
            ChaEventKind::RxcInsert(queue),
            ChaEventKind::RxcOccupancy(queue),
        )?;
        metrics.push(ChaRxcMetrics {
            inserts_per_second: values.inserts_per_second,
            latency_seconds: values.latency_seconds,
            occupancy_entries: values.occupancy_entries,
            queue,
            scope,
        });
    }
    Ok(metrics)
}

fn tor_insert_metrics(
    scope: UncoreScope,
    measurements: &BTreeMap<ChaEventKind, ChaEventMeasurement>,
    opcodes: &[ChaTorOpcode],
) -> Result<Vec<ChaTorInsertMetrics>, String> {
    let mut metrics = Vec::new();

    for &opcode in opcodes {
        for source in [ChaRequestSource::Io, ChaRequestSource::Ia] {
            for result in [ChaTorResult::All, ChaTorResult::Miss] {
                metrics.push(ChaTorInsertMetrics {
                    inserts_per_second: event_rate(required_measurement(
                        measurements,
                        ChaEventKind::TorInsert(opcode, source, result),
                    )?),
                    opcode,
                    result,
                    scope,
                    source,
                });
            }
        }
    }

    Ok(metrics)
}

fn probe_writable_msrs(packages: &[ChaPackage]) -> Result<(), String> {
    for package in packages {
        Msr::open(package.cpu())?;
    }

    Ok(())
}

/// The filter1 value programmed for `group`. Locality applies to every group,
/// so one setting covers the TOR and LLC lookup events alike.
fn programmed_filter1(group: ChaEventGroup, locality: ChaRequestLocality) -> u32 {
    group.filter1.with_locality(locality).value()
}

impl ConfigBox for ChaUnit {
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
    use crate::metrics::uncore::config::{
        ConfigSlice, UnitReading, config_schedule, config_targets, fold_timed_readings,
    };
    use crate::metrics::uncore::skx::mask_counter;
    use crate::pmu_config::types::{
        Aggregate, BoxType, CountUnit, EventLabels, Grouping, ProgrammedBoxType, ProgrammedCounter,
        TemporalStart,
    };

    #[test]
    fn exports_skx_llc_lookup_state_08_as_sf_h() {
        let labels: Vec<_> = SKX_CHA_EVENT_GROUPS
            .iter()
            .filter(|group| group.filter0.state == 0x08)
            .flat_map(|group| group.events)
            .filter_map(|event| match event.kind {
                ChaEventKind::LlcLookup(state, _) => Some(state.label()),
                _ => None,
            })
            .collect();

        assert_eq!(labels, ["sf_h"; 4]);
        assert!(
            LLC_LOOKUP_STATES
                .iter()
                .any(|state| state.filter0_bits() == 0x08 && state.label() == "sf_h")
        );
    }

    #[test]
    fn normalizes_each_cha_before_extrapolating_queue_and_no_credit_metrics() {
        let groups = [
            ChaEventGroup::eviction(),
            ChaEventGroup::no_credits(),
            ChaEventGroup::rxc(ChaRxcQueue::Irq),
            ChaEventGroup::request_queue(ChaRequestSource::Ia),
            ChaEventGroup::ha_requests(),
        ];
        let mut measurements = ChaMeasurementAccumulator::default();
        let mut times = BTreeMap::new();
        for group in groups {
            // This partition samples two of three CHAs. One tick in 2 ms
            // and three in 4 ms give a mean frequency of 625 Hz.
            let mut partition = Partition::new(test_scope(), group, 3);
            let (first, second) = match group.id {
                ChaGroupId::NoCredits => ([1, 0, 1, 0], [0, 1, 3, 0]),
                ChaGroupId::HaRequests => ([1, 0, 0, 0], [0, 1, 0, 0]),
                _ => ([1, 1, 1, 0], [1, 0, 3, 0]),
            };
            partition.add(first, Duration::from_millis(2));
            partition.add(second, Duration::from_millis(4));
            record_slice(&[partition], &mut measurements, &mut times);
        }
        let sample = SkxChaMetrics::from_measurements(
            &groups,
            measurements.scopes,
            event_group_timings(&groups, &times),
            Duration::from_millis(30),
        )
        .unwrap();
        assert!(
            sample
                .event_groups
                .iter()
                .all(|g| g.running_seconds == 0.003)
        );
        assert_eq!(sample.scopes[0].frequency_hz, 625.0);
        assert_eq!(sample.no_credits[0].ratio, 0.4);
        assert_eq!(sample.no_credits[1].ratio, 0.2);
        assert_eq!(sample.ha_requests[0].local_read_ratio, 2.0 / 3.0);
        assert_eq!(sample.ha_requests[0].local_write_ratio, 0.0);
        assert_eq!(sample.evictions[0].bandwidth_bytes_per_second, 48_000.0);
        assert_eq!(sample.rxc[0].inserts_per_second, 750.0);
        assert_eq!(sample.request_queues[0].occupancy_entries, 1.8);
        assert_eq!(sample.evictions[0].occupancy_entries, 1.8);
        assert_eq!(sample.rxc[0].occupancy_entries, 1.8);
        assert!((sample.rxc[0].latency_seconds - 0.0024).abs() < 1e-12);
        assert!((sample.evictions[0].latency_seconds - 0.0024).abs() < 1e-12);
    }

    #[test]
    fn weights_repeated_rounds_by_scope_time_and_group_time_by_participants() {
        let group = ChaEventGroup::eviction();
        let mut measurements = ChaMeasurementAccumulator::default();
        let mut times = BTreeMap::new();
        let other = UncoreScope {
            package_id: 1,
            ..test_scope()
        };
        for (first, second, other_ms) in [(125, 250, 375), (250, 250, 250)] {
            let mut local = Partition::new(test_scope(), group, 2);
            local.add([0, 1, 1, 0], Duration::from_millis(first));
            local.add([0, 3, 1, 0], Duration::from_millis(second));
            let mut remote = Partition::new(other, group, 1);
            remote.add([0, 1, 1, 0], Duration::from_millis(other_ms));
            record_slice(&[local, remote], &mut measurements, &mut times);
        }
        assert_eq!(times[&group.id], 0.5);
        let inserts = |scope| measurements.scopes[&scope][&ChaEventKind::EvictionInsert];
        // The first scope sees 20/s for 187.5 ms, then 16/s for 250 ms.
        assert_eq!(inserts(test_scope()).running_seconds, 0.4375);
        assert_eq!(event_rate(&inserts(test_scope())), 124.0 / 7.0);
        assert_eq!(inserts(other).running_seconds, 0.625);
        assert_eq!(event_rate(&inserts(other)), 3.2);
    }

    #[test]
    fn computes_cha_metrics() {
        let scope = test_scope();
        let metrics = SkxChaMetrics::from_measurements(
            &SKX_CHA_EVENT_GROUPS,
            BTreeMap::from([(scope, test_measurements())]),
            Vec::new(),
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(metrics.scopes[0].frequency_hz, 10_000.0);
        assert_eq!(metrics.evictions[0].bandwidth_bytes_per_second, 128_000.0);
        assert_eq!(metrics.evictions[0].latency_seconds, 0.0002);
        assert_eq!(metrics.evictions[0].occupancy_entries, 0.4);
        assert_eq!(metrics.llc_lookups.len(), 32);
        assert_eq!(metrics.llc_lookups[0].bytes_per_second, 320_000.0);
        assert_eq!(metrics.llc_victims.len(), 4);
        assert_eq!(metrics.llc_victims[0].per_second, 400.0);
        assert_eq!(metrics.no_credits.len(), 2);
        assert_eq!(metrics.no_credits[0].ratio, 0.1);
        assert_eq!(
            no_credit_metrics(
                test_scope(),
                &BTreeMap::from([
                    (
                        ChaEventKind::NoCredits(ChaNoCreditDirection::Read),
                        ChaEventMeasurement {
                            running_seconds: Duration::from_millis(100).as_secs_f64(),
                            represented_unit_count: 4,
                            value: 400.0
                        },
                    ),
                    (
                        ChaEventKind::NoCredits(ChaNoCreditDirection::Write),
                        ChaEventMeasurement {
                            running_seconds: Duration::from_millis(100).as_secs_f64(),
                            represented_unit_count: 4,
                            value: 800.0
                        },
                    ),
                    (
                        ChaEventKind::NoCreditsClockticks,
                        ChaEventMeasurement {
                            running_seconds: Duration::from_millis(100).as_secs_f64(),
                            represented_unit_count: 4,
                            value: 1_000.0
                        },
                    ),
                ]),
            )
            .unwrap()[0]
                .ratio,
            0.1
        );
        assert_eq!(metrics.request_queues.len(), 2);
        assert_eq!(metrics.request_queues[0].occupancy_entries, 0.4);
        assert_eq!(metrics.rxc.len(), 2);
        assert_eq!(metrics.rxc[0].inserts_per_second, 2_000.0);
        assert_eq!(metrics.rxc[0].latency_seconds, 0.0002);
        assert_eq!(metrics.rxc[0].occupancy_entries, 0.4);
        assert_eq!(metrics.sf_evictions.len(), 3);
        assert_eq!(metrics.sf_evictions[0].bytes_per_second, 2_560.0);
        assert_eq!(
            metrics.transaction_results.len(),
            CHA_TRANSACTIONS.len() * 2
        );
        assert_eq!(metrics.transaction_results[0].inserts_per_second, 2_000.0);
        assert_eq!(metrics.transaction_results[0].latency_seconds, 0.0002);
        assert_eq!(metrics.transaction_results[0].occupancy_entries, 0.4);
        assert_eq!(metrics.transactions.len(), CHA_TRANSACTIONS.len());
        assert_eq!(
            metrics.transactions[0].bandwidth_bytes_per_second,
            192_000.0
        );
        assert!((metrics.transactions[0].hit_rate - (2.0 / 3.0)).abs() < 1e-9);
        assert!((metrics.transactions[0].latency_seconds - 0.0003).abs() < 1e-12);
    }

    #[test]
    fn encodes_skx_cha_filters() {
        assert_eq!(ChaFilter0::none().value(), 0);
        assert_eq!(ChaFilter0::llc_lookup_any_state().value(), 0xff << 17);
        assert_eq!(ChaFilter1::total_all_opcodes().value(), 0x3b);
        assert_eq!(ChaFilter1::total_opcode(0x202).value(), 0x40433);
    }

    #[test]
    fn uses_counting_eviction_tor_events() {
        let eviction_group = SKX_CHA_EVENT_GROUPS[0];

        assert_eq!(eviction_group.filter0, ChaFilter0::none());
        assert_eq!(eviction_group.filter1, ChaFilter1::total_all_opcodes());
        assert_eq!(
            eviction_group.events,
            [
                ChaEventSpec::sum(ChaEventKind::EvictionOccupancy, 0x36, 0x32),
                ChaEventSpec::sum(ChaEventKind::EvictionInsert, 0x35, 0x32),
                ChaEventSpec::clockticks(ChaEventKind::EvictionClockticks),
                ChaEventSpec::unused(),
            ]
        );
    }

    #[test]
    fn uses_documented_llc_victim_events() {
        let victim_group = SKX_CHA_EVENT_GROUPS[33];

        assert_eq!(
            victim_group.events,
            [
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::M), 0x37, 0x01),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::E), 0x37, 0x02),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::S), 0x37, 0x04),
                ChaEventSpec::sum(ChaEventKind::LlcVictim(ChaCacheState::F), 0x37, 0x08),
            ]
        );
    }

    #[test]
    fn uses_separate_ia_and_io_clflush_events() {
        assert_transaction_group(
            SKX_CHA_EVENT_GROUPS[17],
            ChaTransactionKind::IaClFlush,
            ChaTransactionResult::Hit,
            0x11,
        );
        assert_transaction_group(
            SKX_CHA_EVENT_GROUPS[18],
            ChaTransactionKind::IaClFlush,
            ChaTransactionResult::Miss,
            0x21,
        );
        assert_transaction_group(
            SKX_CHA_EVENT_GROUPS[19],
            ChaTransactionKind::IoClFlush,
            ChaTransactionResult::Hit,
            0x14,
        );
        assert_transaction_group(
            SKX_CHA_EVENT_GROUPS[20],
            ChaTransactionKind::IoClFlush,
            ChaTransactionResult::Miss,
            0x24,
        );
    }

    #[test]
    fn uses_documented_skx_transaction_filters() {
        let cases = [
            (
                9,
                ChaTransactionKind::IoPciRdCur,
                ChaTransactionResult::Hit,
                ChaRequestSource::Io,
                0x21e,
            ),
            (
                10,
                ChaTransactionKind::IoPciRdCur,
                ChaTransactionResult::Miss,
                ChaRequestSource::Io,
                0x21e,
            ),
            (
                11,
                ChaTransactionKind::IoItoM,
                ChaTransactionResult::Hit,
                ChaRequestSource::Io,
                0x248,
            ),
            (
                12,
                ChaTransactionKind::IoItoM,
                ChaTransactionResult::Miss,
                ChaRequestSource::Io,
                0x248,
            ),
            (
                13,
                ChaTransactionKind::IoWbMtoI,
                ChaTransactionResult::Hit,
                ChaRequestSource::Io,
                0x244,
            ),
            (
                14,
                ChaTransactionKind::IoWbMtoI,
                ChaTransactionResult::Miss,
                ChaRequestSource::Io,
                0x244,
            ),
            (
                15,
                ChaTransactionKind::IaWbMtoI,
                ChaTransactionResult::Hit,
                ChaRequestSource::Ia,
                0x244,
            ),
            (
                16,
                ChaTransactionKind::IaWbMtoI,
                ChaTransactionResult::Miss,
                ChaRequestSource::Ia,
                0x244,
            ),
            (
                17,
                ChaTransactionKind::IaClFlush,
                ChaTransactionResult::Hit,
                ChaRequestSource::Ia,
                0x218,
            ),
            (
                18,
                ChaTransactionKind::IaClFlush,
                ChaTransactionResult::Miss,
                ChaRequestSource::Ia,
                0x218,
            ),
            (
                19,
                ChaTransactionKind::IoClFlush,
                ChaTransactionResult::Hit,
                ChaRequestSource::Io,
                0x218,
            ),
            (
                20,
                ChaTransactionKind::IoClFlush,
                ChaTransactionResult::Miss,
                ChaRequestSource::Io,
                0x218,
            ),
            (
                21,
                ChaTransactionKind::IoItoMCacheNear,
                ChaTransactionResult::Hit,
                ChaRequestSource::Io,
                0x200,
            ),
            (
                22,
                ChaTransactionKind::IoItoMCacheNear,
                ChaTransactionResult::Miss,
                ChaRequestSource::Io,
                0x200,
            ),
            (
                23,
                ChaTransactionKind::IaDrd,
                ChaTransactionResult::Hit,
                ChaRequestSource::Ia,
                0x202,
            ),
            (
                24,
                ChaTransactionKind::IaDrd,
                ChaTransactionResult::Miss,
                ChaRequestSource::Ia,
                0x202,
            ),
            (
                25,
                ChaTransactionKind::IaItoM,
                ChaTransactionResult::Hit,
                ChaRequestSource::Ia,
                0x248,
            ),
            (
                26,
                ChaTransactionKind::IaItoM,
                ChaTransactionResult::Miss,
                ChaRequestSource::Ia,
                0x248,
            ),
            (
                27,
                ChaTransactionKind::IaRfo,
                ChaTransactionResult::Hit,
                ChaRequestSource::Ia,
                0x200,
            ),
            (
                28,
                ChaTransactionKind::IaRfo,
                ChaTransactionResult::Miss,
                ChaRequestSource::Ia,
                0x200,
            ),
        ];

        for (index, transaction, result, source, opcode) in cases {
            let group = SKX_CHA_EVENT_GROUPS[index];
            assert_eq!(group.filter1, ChaFilter1::total_opcode(opcode));
            assert_transaction_group(group, transaction, result, source.result_umask(result));
        }
    }

    #[test]
    fn uses_skx_cha_group_count() {
        assert_eq!(SKX_CHA_EVENT_GROUPS.len(), SKX_CHA_EVENT_GROUP_COUNT);
    }

    const PROFILES: [EventProfile; 4] = [
        EventProfile::Default,
        EventProfile::MemIo2Hit,
        EventProfile::MemIoBasic,
        EventProfile::MemIoItom,
    ];

    #[test]
    fn sizes_event_profiles() {
        assert_eq!(event_group_count(EventProfile::Default), 37);
        assert_eq!(event_group_count(EventProfile::MemIo2Hit), 6);
        assert_eq!(event_group_count(EventProfile::MemIoBasic), 12);
        assert_eq!(event_group_count(EventProfile::MemIoItom), 1);
    }

    #[test]
    fn gives_every_group_of_a_profile_a_unique_id() {
        for profile in PROFILES {
            let groups = skx_cha_event_groups(profile);
            let ids = groups.iter().map(|group| group.id).collect::<BTreeSet<_>>();

            assert_eq!(ids.len(), groups.len(), "{profile:?}");
        }
    }

    #[test]
    fn orders_mem_io_groups_like_the_spec() {
        let ids = |profile| {
            skx_cha_event_groups(profile)
                .iter()
                .map(|group| group.id.label())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids(EventProfile::MemIo2Hit),
            [
                "tor_itom",
                "tor_rfo",
                "tor_rdcur",
                "tor_wbmtoi",
                "llc_lookup_m",
                "llc_lookup_sf_e",
            ]
        );
        assert_eq!(ids(EventProfile::MemIoItom), ["tor_itom"]);
        // peacock 3565bd2 order: Eviction, PCIe Read Hit/Miss, Full Write
        // Hit/Miss, Writeback, Partial Write Hit/Miss, DRD Hit/Miss, LLC
        // Victims, HA Request.
        assert_eq!(
            ids(EventProfile::MemIoBasic),
            [
                "eviction",
                "trx_io_pcirdcur_hit",
                "trx_io_pcirdcur_miss",
                "trx_io_itom_hit",
                "trx_io_itom_miss",
                "trx_io_wbmtoi_hit",
                "trx_io_itomcachenear_hit",
                "trx_io_itomcachenear_miss",
                "trx_ia_drd_hit",
                "trx_ia_drd_miss",
                "llc_victims_local",
                "ha_requests",
            ]
        );
    }

    #[test]
    fn counts_local_llc_victims_in_mem_io_basic() {
        let victims = skx_cha_event_groups(EventProfile::MemIoBasic)
            .iter()
            .find(|group| group.id == ChaGroupId::LlcVictimsLocal)
            .unwrap();

        // peacock 3565bd2 "LLC Victims": UNC_CHA_LLC_VICTIMS.LOCAL_{M,E,S,F}.
        assert_eq!(
            victims.events.map(|event| (event.event, event.umask)),
            [(0x37, 0x21), (0x37, 0x22), (0x37, 0x24), (0x37, 0x28)]
        );
        assert_eq!(victims.filter1, ChaFilter1::total_all_opcodes());
    }

    #[test]
    fn encodes_tor_insert_groups() {
        for (opcode, value) in [
            (ChaTorOpcode::ItoM, 0x248),
            (ChaTorOpcode::Rfo, 0x200),
            (ChaTorOpcode::RdCur, 0x21e),
            (ChaTorOpcode::WbMtoI, 0x244),
        ] {
            let group = ChaEventGroup::tor(opcode);

            assert_eq!(group.filter0, ChaFilter0::none());
            assert_eq!(group.filter1, ChaFilter1::total_opcode(value));
            assert_eq!(
                group.events.map(|event| (event.event, event.umask)),
                [(0x35, 0x34), (0x35, 0x24), (0x35, 0x31), (0x35, 0x21)]
            );
        }

        // peacock programs TOR groups with filter1 (opc << 9) | 0x32.
        assert_eq!(
            programmed_filter1(
                ChaEventGroup::tor(ChaTorOpcode::ItoM),
                ChaRequestLocality::Local
            ),
            (0x248 << 9) | 0x32
        );
    }

    #[test]
    fn schedules_every_mem_io_group_equally_within_one_second() {
        for (profile, rounds) in [
            (EventProfile::MemIo2Hit, 2),
            (EventProfile::MemIoBasic, 1),
            (EventProfile::MemIoItom, 10),
        ] {
            let mut collector = test_collector();
            collector.set_event_profile(profile);
            let groups = skx_cha_event_groups(profile);
            let slices = collector.schedule(Duration::from_secs(1));
            let slice_duration = Duration::from_secs(1).div_f64(slices.len() as f64);

            assert_eq!(slices.len(), groups.len() * rounds, "{profile:?}");
            assert!(slices.iter().all(|slice| slice.duration == slice_duration));
            let scheduled = slice_groups(slices);
            for group in groups {
                assert_eq!(
                    scheduled
                        .iter()
                        .filter(|slice| slice.id == group.id)
                        .count(),
                    rounds,
                    "{profile:?} {:?}",
                    group.id
                );
            }
        }
    }

    #[test]
    fn computes_only_mem_io_2hit_metrics() {
        let groups = skx_cha_event_groups(EventProfile::MemIo2Hit);
        let metrics = SkxChaMetrics::from_measurements(
            groups,
            BTreeMap::from([(test_scope(), measurements_for(groups))]),
            event_group_timings(groups, &BTreeMap::new()),
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(metrics.tor_inserts.len(), 4 * 2 * 2);
        assert!(
            metrics
                .tor_inserts
                .iter()
                .all(|metric| metric.inserts_per_second == 1_000.0)
        );
        assert_eq!(metrics.llc_lookups.len(), 2 * 4);
        assert!(
            metrics
                .llc_lookups
                .iter()
                .all(|metric| matches!(metric.state, ChaCacheState::M | ChaCacheState::SfE))
        );
        assert_eq!(metrics.event_groups.len(), 6);
        assert!(metrics.scopes.is_empty());
        assert!(metrics.evictions.is_empty());
        assert!(metrics.ha_requests.is_empty());
        assert!(metrics.llc_victims.is_empty());
        assert!(metrics.no_credits.is_empty());
        assert!(metrics.request_queues.is_empty());
        assert!(metrics.rxc.is_empty());
        assert!(metrics.sf_evictions.is_empty());
        assert!(metrics.transaction_results.is_empty());
        assert!(metrics.transactions.is_empty());
    }

    #[test]
    fn computes_mem_io_basic_metrics() {
        let groups = skx_cha_event_groups(EventProfile::MemIoBasic);
        let metrics = SkxChaMetrics::from_measurements(
            groups,
            BTreeMap::from([(test_scope(), measurements_for(groups))]),
            Vec::new(),
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(metrics.scopes.len(), 1);
        assert_eq!(metrics.evictions.len(), 1);
        assert_eq!(metrics.ha_requests.len(), 1);
        assert_eq!(metrics.llc_victims.len(), 4);
        // Writeback measures only its hit group, so it has no total.
        assert_eq!(metrics.transaction_results.len(), 9);
        assert_eq!(
            metrics
                .transactions
                .iter()
                .map(|metric| metric.transaction.as_str())
                .collect::<Vec<_>>(),
            ["io_pcirdcur", "io_itom", "io_itomcachenear", "ia_drd"]
        );
        assert!(metrics.tor_inserts.is_empty());
        assert!(metrics.llc_lookups.is_empty());
        assert!(metrics.no_credits.is_empty());
        assert!(metrics.request_queues.is_empty());
        assert!(metrics.rxc.is_empty());
        assert!(metrics.sf_evictions.is_empty());
    }

    #[test]
    fn rejects_missing_measurement_of_a_profile_group() {
        let groups = skx_cha_event_groups(EventProfile::MemIoItom);
        let mut measurements = measurements_for(groups);
        measurements.remove(&ChaEventKind::TorInsert(
            ChaTorOpcode::ItoM,
            ChaRequestSource::Io,
            ChaTorResult::Miss,
        ));

        assert!(
            SkxChaMetrics::from_measurements(
                groups,
                BTreeMap::from([(test_scope(), measurements)]),
                Vec::new(),
                Duration::from_secs(1),
            )
            .is_err()
        );
    }

    #[test]
    fn reports_running_time_of_every_profile_group() {
        let timings = event_group_timings(
            skx_cha_event_groups(EventProfile::MemIo2Hit),
            &BTreeMap::from([(ChaGroupId::Tor(ChaTorOpcode::ItoM), 0.16)]),
        );

        assert_eq!(timings.len(), 6);
        assert_eq!(timings[0].group, "tor_itom");
        assert_eq!(timings[0].running_seconds, 0.16);
        assert!(
            timings[1..]
                .iter()
                .all(|timing| timing.running_seconds == 0.0)
        );
    }

    #[test]
    fn filters_local_and_remote_requests_by_default() {
        let itom = ChaEventGroup::transaction(
            ChaTransactionKind::IoItoM,
            ChaTransactionResult::Miss,
            ChaRequestSource::Io,
            0x248,
        );
        let lookup = ChaEventGroup::llc_lookup(ChaCacheState::M);

        // 0x49033 is the Filter1 value perfmon lists for UNC_CHA_TOR_INSERTS.IO_MISS_ITOM.
        assert_eq!(programmed_filter1(itom, ChaRequestLocality::All), 0x49033);
        assert_eq!(programmed_filter1(lookup, ChaRequestLocality::All), 0x3b);
        assert_eq!(test_collector().request_locality, ChaRequestLocality::All);
    }

    #[test]
    fn filters_only_local_requests_when_requested() {
        let itom = ChaEventGroup::transaction(
            ChaTransactionKind::IoItoM,
            ChaTransactionResult::Miss,
            ChaRequestSource::Io,
            0x248,
        );
        let lookup = ChaEventGroup::llc_lookup(ChaCacheState::M);

        assert_eq!(programmed_filter1(itom, ChaRequestLocality::Local), 0x49032);
        assert_eq!(programmed_filter1(lookup, ChaRequestLocality::Local), 0x3a);
    }

    #[test]
    fn local_request_locality_clears_only_the_remote_bit_of_every_group() {
        for group in SKX_CHA_EVENT_GROUPS {
            let all = programmed_filter1(group, ChaRequestLocality::All);
            let local = programmed_filter1(group, ChaRequestLocality::Local);

            assert_ne!(all & CHA_FILTER1_REMOTE_BIT, 0);
            assert_eq!(local, all & !CHA_FILTER1_REMOTE_BIT);
            assert_ne!(local & CHA_FILTER1_LOCAL_BIT, 0);
        }
    }

    #[test]
    fn stores_requested_locality() {
        let mut collector = test_collector();

        collector.set_request_locality(ChaRequestLocality::Local);

        assert_eq!(collector.request_locality, ChaRequestLocality::Local);
    }

    #[test]
    fn uses_full_skx_cha_address_map() {
        assert_eq!(msrs::unit_control_offset(0), 0x0e00);
        assert_eq!(msrs::control_offset(0, 0), 0x0e01);
        assert_eq!(msrs::filter0_offset(0), 0x0e05);
        assert_eq!(msrs::filter1_offset(0), 0x0e06);
        assert_eq!(msrs::counter_offset(0, 0), 0x0e08);

        assert_eq!(msrs::unit_control_offset(27), 0x0fb0);
        assert_eq!(msrs::control_offset(27, 3), 0x0fb4);
        assert_eq!(msrs::counter_offset(27, 3), 0x0fbb);
    }

    #[test]
    fn decodes_skx_cha_count_from_capid6() {
        assert_eq!(
            skx_cha_unit_ids_from_capid6(0x000f).unwrap(),
            (0..4).collect::<Vec<usize>>()
        );
        assert_eq!(
            skx_cha_unit_ids_from_capid6(0xf0f0).unwrap(),
            (0..8).collect::<Vec<usize>>()
        );
        assert_eq!(skx_cha_unit_ids_from_capid6(0xf000_0001).unwrap(), vec![0]);
        assert_eq!(
            skx_cha_unit_ids_from_capid6(0x03d2_f4f4).unwrap(),
            (0..16).collect::<Vec<usize>>()
        );
        assert_eq!(
            skx_cha_unit_ids_from_capid6(0x02e9_eb74).unwrap(),
            (0..16).collect::<Vec<usize>>()
        );
        assert!(skx_cha_unit_ids_from_capid6(0).is_err());
    }

    #[test]
    fn falls_back_to_full_skx_cha_msr_probe_range() {
        assert_eq!(
            skx_cha_unit_ids_for_msr_probe(),
            (0..SKX_MAX_CHA_COUNT).collect::<Vec<usize>>()
        );
    }

    #[test]
    fn rotates_starting_event_group() {
        let mut collector = test_collector();

        assert_eq!(
            slice_groups(collector.schedule(Duration::from_millis(100))),
            SKX_CHA_EVENT_GROUPS.to_vec()
        );

        collector.phase.advance(collector.groups.len(), 1);
        let mut expected = SKX_CHA_EVENT_GROUPS.to_vec();
        expected.rotate_left(1);
        assert_eq!(
            slice_groups(collector.schedule(Duration::from_millis(100))),
            expected
        );
    }

    #[test]
    fn spatial_multiplexing_groups_events_deterministically() {
        let mut collector = test_collector();
        collector.set_multiplex_mode(ChaMultiplexMode::spatial(4));

        let slices = collector.schedule(Duration::from_millis(100));
        assert_eq!(slices.len(), SKX_CHA_EVENT_GROUP_COUNT.div_ceil(4));
        assert_eq!(
            slice_group_partitions(slices)[0],
            SKX_CHA_EVENT_GROUPS[0..4].to_vec()
        );

        collector.phase.advance(collector.groups.len(), 1);
        let rotated_groups = slice_group_partitions(collector.schedule(Duration::from_millis(100)));
        let flattened_groups: Vec<ChaEventGroup> =
            rotated_groups.iter().flatten().copied().collect();
        let mut expected = SKX_CHA_EVENT_GROUPS.to_vec();
        expected.rotate_left(4);
        assert_eq!(rotated_groups[0], SKX_CHA_EVENT_GROUPS[4..8].to_vec());
        assert_eq!(flattened_groups, expected);
    }

    #[test]
    fn spatial_multiplexing_uses_contiguous_partition_offsets() {
        let mut collector = test_collector_with_units(SKX_MAX_CHA_COUNT);
        collector.set_multiplex_mode(ChaMultiplexMode::spatial(4));

        let slices = collector.schedule(Duration::from_secs(2));
        let partition_offsets: Vec<usize> =
            slices.iter().map(|slice| slice.partition_offset).collect();

        assert_eq!(partition_offsets, (0..slices.len()).collect::<Vec<usize>>());
    }

    #[test]
    fn spatial_multiplexing_advances_sampled_units_after_full_sample() {
        let mut collector = test_collector_with_units(SKX_MAX_CHA_COUNT);
        collector.set_multiplex_mode(ChaMultiplexMode::spatial(4));
        let group = SKX_CHA_EVENT_GROUPS[0];
        let mut sampled_units = Vec::new();

        for _ in 0..3 {
            let slices = collector.schedule(Duration::from_millis(100));
            sampled_units.push(sampled_units_for_group(&slices, group, SKX_MAX_CHA_COUNT));
            collector
                .phase
                .advance(collector.groups.len(), slices.len());
        }

        assert_ne!(sampled_units[1], sampled_units[2]);
    }

    #[tokio::test]
    async fn spatial_phase_tracks_each_die_and_the_selected_profile() {
        let mut packages = test_collector_with_units(5).packages;
        packages.push(ChaPackage::new(
            UncoreScope {
                die_id: Some(2),
                ..test_scope()
            },
            [6, 8, 11, 13].map(|id| ChaUnit { cpu: 30, id }).to_vec(),
        ));
        let mut collector = SkxChaCollector::from_packages(packages).unwrap();
        collector.set_multiplex_mode(ChaMultiplexMode::spatial(4));
        let interval = Duration::from_millis(100);
        let spatial = collector.schedule(interval);
        assert_eq!(spatial.len(), 10);
        assert!(collector.sample(Duration::ZERO).await.is_err());
        assert_eq!(collector.schedule(interval), spatial);
        collector
            .phase
            .advance(collector.groups.len(), spatial.len());

        // Changing profile restarts the group order but retains the unit offset.
        collector.set_multiplex_mode(ChaMultiplexMode::Temporal);
        collector.set_event_profile(EventProfile::MemIo2Hit);
        let groups = skx_cha_event_groups(EventProfile::MemIo2Hit);
        for (round, start) in [0, 1, 2, 3, 4, 5, 0].into_iter().enumerate() {
            let slices = collector.schedule(interval);
            assert_eq!(slices.len(), 6);
            assert_eq!(slices[0].partition_offset, 10 + round * 6);
            assert_eq!(slices[0].groups[0], Some(groups[start]));
            collector
                .phase
                .advance(collector.groups.len(), slices.len());
        }
        collector.set_event_profile(EventProfile::MemIoItom);
        let slices = collector.schedule(interval);
        assert_eq!(slices[0].partition_offset, 52);
        assert_eq!(slices[0].groups[0].unwrap().id.label(), "tor_itom");
        assert_eq!(slices[0].groups[1..], [None; 3]);
    }

    #[test]
    fn spatial_multiplexing_falls_back_when_partitions_exceed_cha_units() {
        let mut collector = test_collector_with_units(3);
        collector.set_multiplex_mode(ChaMultiplexMode::spatial(4));

        assert_eq!(collector.phase.mode, ChaMultiplexMode::Temporal);
        assert_eq!(
            slice_groups(collector.schedule(Duration::from_millis(100))),
            SKX_CHA_EVENT_GROUPS.to_vec()
        );
    }

    #[test]
    fn supports_only_skylake_xeon_uncore_spec() {
        assert!(SkxChaCollector::is_supported(&test_architecture(0x55)));
        assert!(!SkxChaCollector::is_supported(&test_architecture(0xcf)));
    }

    #[test]
    fn programs_a_config_group_on_one_cha() {
        let mut group = config_group(0, &[5], &[0, 2]);
        group.counters[0].control = 0x40_0035;
        group.counters[1].control = 0x40_0f36;

        assert_eq!(
            msrs::config_writes(5, &group, BOXES).unwrap(),
            vec![
                (0x0e50, 0x3_0103),
                (0x0e55, 0x1fe_0000),
                (0x0e56, 0x3b),
                (0x0e51, 0x42_0035),
                (0x0e52, 0),
                (0x0e53, 0x42_0f36),
                (0x0e54, 0),
            ]
        );
    }

    #[test]
    fn programs_a_tid_filtered_config_group_on_one_cha() {
        let mut group = config_group(0, &[5], &[0, 1, 2]);
        group.counters[0].control = 0x58_1135;
        group.counters[1].control = 0x58_2135;
        group.counters[2].control = 0x50_3135;
        group.filters = Some(ChaFilters {
            filter0: 0x8,
            filter1: 0x4_0033,
        });

        assert_eq!(
            msrs::config_writes(5, &group, BOXES).unwrap(),
            vec![
                (0x0e50, 0x3_0103),
                (0x0e55, 0x8),
                (0x0e56, 0x4_0033),
                (0x0e51, 0x5a_1135),
                (0x0e52, 0x5a_2135),
                (0x0e53, 0x52_3135),
                (0x0e54, 0),
            ]
        );
    }

    #[test]
    fn programs_thresholded_counters_with_their_control_bits() {
        let mut group = config_group(0, &[5], &[0, 1, 2, 3]);
        for (counter, control) in
            group
                .counters
                .iter_mut()
                .zip([0x50_2436, 0x0154_001f, 0x1350_001f, 0x1450_001f])
        {
            counter.control = control;
        }

        assert_eq!(
            msrs::config_writes(5, &group, BOXES).unwrap()[3..],
            [
                (0x0e51, 0x52_2436),
                (0x0e52, 0x0156_001f),
                (0x0e53, 0x1352_001f),
                (0x0e54, 0x1452_001f),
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
    fn programs_only_the_chas_of_a_slices_groups() {
        let packages = vec![
            ChaPackage::new(
                test_scope(),
                (0..6).map(|id| ChaUnit { cpu: 3, id }).collect(),
            ),
            ChaPackage::new(
                UncoreScope {
                    package_id: 1,
                    ..test_scope()
                },
                (0..6).map(|id| ChaUnit { cpu: 30, id }).collect(),
            ),
        ];
        let collector = SkxChaCollector::from_packages(packages).unwrap();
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
                    mask_counter(raw, ChaUnit::WIDTH)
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
                |raw| mask_counter(raw, ChaUnit::WIDTH),
            )
            .unwrap();
        }

        assert_eq!(
            running_seconds(&accumulator.counts()),
            vec![(0, 0, 0.06), (0, 1, 0.07), (1, 0, 0.06), (1, 1, 0.07)]
        );
    }

    #[test]
    fn reports_discovered_chas_as_config_units() {
        let mut packages = test_collector_with_units(3).packages;
        packages.push(ChaPackage::new(
            UncoreScope {
                package_id: 1,
                ..test_scope()
            },
            vec![ChaUnit { cpu: 30, id: 0 }, ChaUnit { cpu: 30, id: 2 }],
        ));
        let collector = SkxChaCollector::from_packages(packages).unwrap();

        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(0, BTreeSet::from([0, 1, 2])), (1, BTreeSet::from([0, 2]))])
        );
        super::super::assert_config_targets(
            super::super::ChaCollector::Skx(collector),
            "CHA",
            config_group(9, &[0], &[3]).filters,
            1,
        );
    }

    #[test]
    fn checks_ids_across_dies_before_exposing_chas() {
        let other = UncoreScope {
            die_id: Some(3),
            ..test_scope()
        };
        for (id, reason) in [(0, "duplicate SKX CHA 0"), (65536, "ID 65536")] {
            let mut packages = test_collector_with_units(2).packages;
            packages.push(ChaPackage::new(other, vec![ChaUnit { cpu: 30, id }]));
            let error = SkxChaCollector::from_packages(packages).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        let mut packages = test_collector_with_units(2).packages;
        packages.push(ChaPackage::new(other, vec![ChaUnit { cpu: 30, id: 5 }]));
        let mut collector = SkxChaCollector::from_packages(packages).unwrap();
        assert_eq!(collector.config_units()[&0], BTreeSet::from([0, 1, 5]));
        assert_eq!(collector.topology.get(0, 5).unwrap().cpu, 30);

        // The config sees three CHAs, but the second die has just one.
        collector.set_multiplex_mode(ChaMultiplexMode::spatial(2));
        assert_eq!(collector.phase.mode, ChaMultiplexMode::Temporal);
    }

    #[test]
    fn rejects_configs_the_cha_collector_cannot_run() {
        let mut collector = test_collector_with_units(6);
        let valid = || {
            config_program(
                Grouping::Fixed,
                Aggregate::Sum,
                vec![config_group(0, &[1, 2], &[0])],
            )
        };
        let mut iio = valid();
        iio.box_type = BoxType::Iio;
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
            (iio, "cannot run iio configs"),
            (other_package, "package 1, which this host lacks"),
            (other_unit, "CHA 6, which package 0 lacks"),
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
            |collector: &mut SkxChaCollector, program: &ProgrammedBoxType, slot: u8| {
                let slice = config_schedule(program, Duration::from_secs(1), 0).remove(0);
                fold_timed_readings(
                    collector.config.as_mut().unwrap(),
                    &[config_reading(1, 0, &[(slot, 9)])],
                    &[slice.duration],
                    |raw| mask_counter(raw, ChaUnit::WIDTH),
                )
                .unwrap();
            };
        let counts = |collector: &SkxChaCollector| {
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
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        assert!(
            runtime
                .block_on(collector.sample_config(Duration::from_secs(1), 0))
                .is_err()
        );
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
                filter0: 0x1fe_0000,
                filter1: 0x3b,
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

    fn measurements_for(groups: &[ChaEventGroup]) -> BTreeMap<ChaEventKind, ChaEventMeasurement> {
        measured_event_kinds(groups)
            .into_iter()
            .map(|kind| measurement(kind, 100, 100))
            .collect()
    }

    fn slice_groups(slices: Vec<ChaMeasurementSlice>) -> Vec<ChaEventGroup> {
        slices
            .into_iter()
            .map(|slice| slice.groups[0].expect("slice should have primary group"))
            .collect()
    }

    fn slice_group_partitions(slices: Vec<ChaMeasurementSlice>) -> Vec<Vec<ChaEventGroup>> {
        slices
            .into_iter()
            .map(|slice| slice.groups.into_iter().flatten().collect())
            .collect()
    }

    fn sampled_units_for_group(
        slices: &[ChaMeasurementSlice],
        group: ChaEventGroup,
        unit_count: usize,
    ) -> Vec<usize> {
        let slice = slices
            .iter()
            .find(|slice| slice.groups.contains(&Some(group)))
            .expect("group should be scheduled");
        let partition = slice
            .groups
            .iter()
            .position(|candidate| *candidate == Some(group))
            .expect("group should be assigned to a partition");

        (0..unit_count)
            .filter(|unit_index| slice.partition(*unit_index, unit_count) == partition)
            .collect()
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

    fn assert_transaction_group(
        group: ChaEventGroup,
        transaction: ChaTransactionKind,
        result: ChaTransactionResult,
        umask: u8,
    ) {
        let transaction = transaction.label();

        assert_eq!(
            group.events,
            [
                ChaEventSpec::sum(
                    ChaEventKind::TransactionOccupancy(transaction, result),
                    0x36,
                    umask
                ),
                ChaEventSpec::sum(
                    ChaEventKind::TransactionInsert(transaction, result),
                    0x35,
                    umask
                ),
                ChaEventSpec::clockticks(ChaEventKind::TransactionClockticks(transaction, result)),
                ChaEventSpec::unused(),
            ]
        );
    }

    fn test_collector() -> SkxChaCollector {
        test_collector_with_units(CHA_COUNTER_COUNT)
    }

    fn test_collector_with_units(unit_count: usize) -> SkxChaCollector {
        SkxChaCollector::from_packages(vec![ChaPackage::new(
            test_scope(),
            (0..unit_count).map(|id| ChaUnit { cpu: 0, id }).collect(),
        )])
        .unwrap()
    }

    fn test_measurements() -> BTreeMap<ChaEventKind, ChaEventMeasurement> {
        let mut measurements = BTreeMap::from([
            measurement(ChaEventKind::EvictionClockticks, 1_000, 100),
            measurement(ChaEventKind::EvictionInsert, 200, 100),
            measurement(ChaEventKind::EvictionOccupancy, 400, 100),
            measurement(
                ChaEventKind::HaRequest(ChaHaRequestLocality::Local, ChaRequestOperation::Read),
                100,
                100,
            ),
            measurement(
                ChaEventKind::HaRequest(ChaHaRequestLocality::Remote, ChaRequestOperation::Read),
                50,
                100,
            ),
            measurement(
                ChaEventKind::HaRequest(ChaHaRequestLocality::Local, ChaRequestOperation::Write),
                80,
                100,
            ),
            measurement(
                ChaEventKind::HaRequest(ChaHaRequestLocality::Remote, ChaRequestOperation::Write),
                20,
                100,
            ),
            measurement(
                ChaEventKind::NoCredits(ChaNoCreditDirection::Read),
                100,
                100,
            ),
            measurement(
                ChaEventKind::NoCredits(ChaNoCreditDirection::Write),
                200,
                100,
            ),
            measurement(ChaEventKind::NoCreditsClockticks, 1_000, 100),
            measurement(
                ChaEventKind::RequestQueueClockticks(ChaRequestSource::Ia),
                1_000,
                100,
            ),
            measurement(
                ChaEventKind::RequestQueueClockticks(ChaRequestSource::Io),
                1_000,
                100,
            ),
            measurement(
                ChaEventKind::RequestQueueInsert(ChaRequestSource::Ia),
                200,
                100,
            ),
            measurement(
                ChaEventKind::RequestQueueInsert(ChaRequestSource::Io),
                100,
                100,
            ),
            measurement(
                ChaEventKind::RequestQueueOccupancy(ChaRequestSource::Ia),
                400,
                100,
            ),
            measurement(
                ChaEventKind::RequestQueueOccupancy(ChaRequestSource::Io),
                500,
                100,
            ),
        ]);

        for state in [
            ChaCacheState::SfS,
            ChaCacheState::SfE,
            ChaCacheState::SfH,
            ChaCacheState::I,
            ChaCacheState::S,
            ChaCacheState::E,
            ChaCacheState::M,
            ChaCacheState::F,
        ] {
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

        for (state, value) in [
            (ChaCacheState::M, 4),
            (ChaCacheState::E, 2),
            (ChaCacheState::S, 3),
        ] {
            measurements.insert(
                ChaEventKind::SfEviction(state),
                ChaEventMeasurement {
                    running_seconds: Duration::from_millis(100).as_secs_f64(),
                    represented_unit_count: 1,
                    value: value as f64,
                },
            );
        }

        for transaction in CHA_TRANSACTIONS {
            let transaction = transaction.label();

            measurements.extend([
                measurement(
                    ChaEventKind::TransactionClockticks(transaction, ChaTransactionResult::Hit),
                    1_000,
                    100,
                ),
                measurement(
                    ChaEventKind::TransactionClockticks(transaction, ChaTransactionResult::Miss),
                    1_000,
                    100,
                ),
                measurement(
                    ChaEventKind::TransactionInsert(transaction, ChaTransactionResult::Hit),
                    200,
                    100,
                ),
                measurement(
                    ChaEventKind::TransactionInsert(transaction, ChaTransactionResult::Miss),
                    100,
                    100,
                ),
                measurement(
                    ChaEventKind::TransactionOccupancy(transaction, ChaTransactionResult::Hit),
                    400,
                    100,
                ),
                measurement(
                    ChaEventKind::TransactionOccupancy(transaction, ChaTransactionResult::Miss),
                    500,
                    100,
                ),
            ]);
        }

        for queue in [ChaRxcQueue::Irq, ChaRxcQueue::Prq] {
            measurements.extend([
                measurement(ChaEventKind::RxcClockticks(queue), 1_000, 100),
                measurement(ChaEventKind::RxcInsert(queue), 200, 100),
                measurement(ChaEventKind::RxcOccupancy(queue), 400, 100),
            ]);
        }

        measurements
    }

    fn test_scope() -> UncoreScope {
        UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        }
    }
}
