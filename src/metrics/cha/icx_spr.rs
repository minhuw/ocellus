//! Default CHA event groups and aggregation shared by ICX and SPR/EMR.
//! Collectors select the clock, LLC request class, SF totals and controls.

use super::sampling::Partition;
use super::tor::{self, Transaction};
use super::{
    CHA_COUNTER_COUNT, ChaCacheState, ChaEventKind, ChaHaRequestLocality, ChaLlcLookupMetrics,
    ChaLookupOperation, ChaMeasurementAccumulator, ChaRequestOperation, ChaRequestSource,
    ChaSample, ChaSfEvictionMetrics, ChaTransactionResult, DirectEvent, LLC_LOOKUP_STATES,
    ScopeMeasurements, ha_request_metrics, llc_victim_metrics, request_queue_metrics,
    scope_metrics, transaction_metrics,
};
use crate::metrics::uncore::counter_writes;
use crate::metrics::uncore::skx::UncoreScope;
use crate::metrics::uncore::spr_pmon;

/// Both layouts clear the filter before writing all four controls. The
/// collector supplies its register map and any per-counter reset bits.
pub(super) fn event_writes(
    filter: u64,
    first_control: u64,
    controls: [u64; CHA_COUNTER_COUNT],
) -> impl Iterator<Item = (u64, u64)> {
    std::iter::once((filter, 0)).chain(counter_writes(first_control, controls))
}

pub(super) const TRANSACTIONS: [Transaction; 11] = [
    Transaction::IoPciRdCur,
    Transaction::IoItoM,
    Transaction::IoItoMCacheNear,
    Transaction::IoWbMtoI,
    Transaction::IaDrd,
    Transaction::IaRfo,
    Transaction::IaItoM,
    Transaction::IaSpecItoM,
    Transaction::IaClFlush,
    Transaction::IaWbMtoI,
    Transaction::IoClFlush,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EventSpec {
    pub(super) event: u8,
    pub(super) kind: DirectEvent<Transaction>,
    pub(super) umask: u8,
    pub(super) umask_ext: u32,
}

impl EventSpec {
    pub(super) const fn new(
        kind: DirectEvent<Transaction>,
        event: u8,
        umask: u8,
        umask_ext: u32,
    ) -> Self {
        Self {
            event,
            kind,
            umask,
            umask_ext,
        }
    }

    const fn exported(kind: ChaEventKind, event: u8, umask: u8, umask_ext: u32) -> Self {
        Self::new(DirectEvent::Exported(kind), event, umask, umask_ext)
    }

    pub(super) const fn transaction_clockticks(
        transaction: Transaction,
        result: ChaTransactionResult,
        clock: u8,
    ) -> Self {
        Self::new(
            DirectEvent::TransactionClockticks(transaction, result),
            clock,
            0,
            0,
        )
    }

    pub(super) const fn unused() -> Self {
        Self::new(DirectEvent::Unused, 0, 0, 0)
    }

    pub(super) fn control(self) -> u64 {
        let select = spr_pmon::counter_control(self.event, self.umask);
        spr_pmon::cha_counter_control(select, self.umask_ext)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EventGroup {
    pub(super) events: [EventSpec; CHA_COUNTER_COUNT],
}

impl EventGroup {
    const fn frequency(clock: u8) -> Self {
        Self {
            events: [
                EventSpec::exported(ChaEventKind::EvictionClockticks, clock, 0, 0),
                EventSpec::unused(),
                EventSpec::unused(),
                EventSpec::unused(),
            ],
        }
    }

    const fn ha_requests() -> Self {
        use ChaEventKind::HaRequest;
        use ChaHaRequestLocality::{Local, Remote};
        use ChaRequestOperation::{Read, Write};
        Self {
            events: [
                EventSpec::exported(HaRequest(Local, Read), 0x50, 0x01, 0),
                EventSpec::exported(HaRequest(Remote, Read), 0x50, 0x02, 0),
                EventSpec::exported(HaRequest(Local, Write), 0x50, 0x04, 0),
                EventSpec::exported(HaRequest(Remote, Write), 0x50, 0x08, 0),
            ],
        }
    }

    const fn llc_lookup(state: ChaCacheState, second: (ChaLookupOperation, u32)) -> Self {
        use ChaEventKind::LlcLookup;
        use ChaLookupOperation::{Any, Read, RemoteSnoop};
        // UMask selects coherence state and UMaskExt selects request class.
        let mask = state.filter0_bits() as u8;
        Self {
            events: [
                EventSpec::exported(LlcLookup(state, Read), 0x34, mask, 0x1bc1),
                EventSpec::exported(LlcLookup(state, second.0), 0x34, mask, second.1),
                EventSpec::exported(LlcLookup(state, RemoteSnoop), 0x34, mask, 0x1c19),
                EventSpec::exported(LlcLookup(state, Any), 0x34, mask, 0x20),
            ],
        }
    }

    const fn request_queue(clock: u8, source: ChaRequestSource) -> Self {
        Self {
            events: [
                EventSpec::exported(
                    ChaEventKind::RequestQueueOccupancy(source),
                    0x36,
                    source.tor_umask(),
                    tor::umask_ext(tor::ALL_RESULTS, None),
                ),
                EventSpec::exported(ChaEventKind::RequestQueueClockticks(source), clock, 0, 0),
                EventSpec::unused(),
                EventSpec::unused(),
            ],
        }
    }

    const fn sf_evictions() -> Self {
        use ChaEventKind::SfEviction;
        Self {
            events: [
                EventSpec::exported(SfEviction(ChaCacheState::M), 0x3d, 0x01, 0),
                EventSpec::exported(SfEviction(ChaCacheState::E), 0x3d, 0x02, 0),
                EventSpec::exported(SfEviction(ChaCacheState::S), 0x3d, 0x04, 0),
                EventSpec::unused(),
            ],
        }
    }

    const fn llc_victims() -> Self {
        use ChaEventKind::LlcVictim;
        Self {
            events: [
                EventSpec::exported(LlcVictim(ChaCacheState::All), 0x37, 0x0f, 0),
                EventSpec::exported(LlcVictim(ChaCacheState::M), 0x37, 0x01, 0),
                EventSpec::exported(LlcVictim(ChaCacheState::E), 0x37, 0x02, 0),
                EventSpec::exported(LlcVictim(ChaCacheState::S), 0x37, 0x04, 0),
            ],
        }
    }

    const fn transaction(
        clock: u8,
        transaction: Transaction,
        result: ChaTransactionResult,
    ) -> Self {
        let tor = transaction.tor_spec(result);
        Self {
            events: [
                EventSpec::new(
                    DirectEvent::TransactionOccupancy(transaction, result),
                    0x36,
                    tor.umask,
                    tor.umask_ext,
                ),
                EventSpec::new(
                    DirectEvent::TransactionInsert(transaction, result),
                    0x35,
                    tor.umask,
                    tor.umask_ext,
                ),
                EventSpec::transaction_clockticks(transaction, result, clock),
                EventSpec::unused(),
            ],
        }
    }
}

pub(super) const GROUP_COUNT: usize = 6 + LLC_LOOKUP_STATES.len() + 2 * TRANSACTIONS.len();

pub(super) const fn event_groups(
    clock: u8,
    second_lookup: (ChaLookupOperation, u32),
) -> [EventGroup; GROUP_COUNT] {
    use ChaTransactionResult::{Hit, Miss};
    let mut groups = [EventGroup::frequency(clock); GROUP_COUNT];
    groups[1] = EventGroup::ha_requests();
    let mut state = 0;
    while state < LLC_LOOKUP_STATES.len() {
        groups[2 + state] = EventGroup::llc_lookup(LLC_LOOKUP_STATES[state], second_lookup);
        state += 1;
    }
    let queue = 2 + LLC_LOOKUP_STATES.len();
    groups[queue] = EventGroup::request_queue(clock, ChaRequestSource::Ia);
    groups[queue + 1] = EventGroup::request_queue(clock, ChaRequestSource::Io);
    groups[queue + 2] = EventGroup::sf_evictions();
    groups[queue + 3] = EventGroup::llc_victims();
    let mut index = 0;
    while index < TRANSACTIONS.len() {
        let slot = queue + 4 + 2 * index;
        groups[slot] = EventGroup::transaction(clock, TRANSACTIONS[index], Hit);
        groups[slot + 1] = EventGroup::transaction(clock, TRANSACTIONS[index], Miss);
        index += 1;
    }
    groups
}

pub(super) fn record_slice(
    measurements: &mut ChaMeasurementAccumulator,
    partitions: &[Partition<UncoreScope, EventGroup>],
) {
    for partition in partitions {
        measurements.add_partition(
            partition,
            partition.group.events.map(|event| event.kind.into()),
        );
    }
}

pub(super) fn from_measurements(
    measurements: ChaMeasurementAccumulator,
    lookups: fn(UncoreScope, &ScopeMeasurements) -> Result<Vec<ChaLlcLookupMetrics>, String>,
    sf_evictions: fn(UncoreScope, &ScopeMeasurements) -> Result<Vec<ChaSfEvictionMetrics>, String>,
) -> Result<ChaSample, String> {
    use ChaCacheState::{All, E, M, S};
    use ChaRequestSource::{Ia, Io};

    let mut sample = ChaSample {
        scopes: Vec::with_capacity(measurements.scopes.len()),
        ..Default::default()
    };
    for (scope, events) in measurements.scopes {
        sample.scopes.push(scope_metrics(scope, &events)?);
        sample.ha_requests.push(ha_request_metrics(scope, &events)?);
        sample.llc_lookups.extend(lookups(scope, &events)?);
        sample
            .llc_victims
            .extend(llc_victim_metrics(scope, &events, &[All, M, E, S])?);
        sample
            .request_queues
            .extend(request_queue_metrics(scope, &events, &[Ia, Io])?);
        sample.sf_evictions.extend(sf_evictions(scope, &events)?);
        let transactions =
            transaction_metrics(scope, &events, TRANSACTIONS.map(Transaction::label), None)?;
        sample.transaction_results.extend(transactions.results);
        sample.transactions.extend(transactions.totals);
    }
    Ok(sample)
}

#[cfg(test)]
pub(super) fn assert_default_groups(
    groups: &[EventGroup; 36],
    control: impl Fn(EventSpec) -> u64,
    control_bits: u64,
    clock: u64,
    second_lookup: (ChaLookupOperation, u64),
) {
    use super::ChaCacheState::*;
    use super::ChaEventKind::*;
    use super::ChaHaRequestLocality::{Local, Remote};
    use super::ChaLookupOperation::{Any, Read, RemoteSnoop};
    use super::ChaRequestOperation as Op;
    use super::ChaRequestSource::{Ia, Io};
    use super::ChaTransactionResult::{Hit, Miss};
    use super::tor::EXPECTED_TRANSACTIONS;

    // Default ICX sampling sets legacy bits even on unused slots.
    let check = |index: usize, events: [(ChaEventKind, u64); 4]| {
        assert_eq!(
            groups[index]
                .events
                .map(|event| (event.kind.into(), control(event))),
            events.map(|(kind, word)| (kind, word | control_bits)),
            "group {index}"
        );
    };
    let unused = (Unused, 0);
    check(0, [(EvictionClockticks, clock), unused, unused, unused]);
    check(
        1,
        [
            (HaRequest(Local, Op::Read), 0x0150),
            (HaRequest(Remote, Op::Read), 0x0250),
            (HaRequest(Local, Op::Write), 0x0450),
            (HaRequest(Remote, Op::Write), 0x0850),
        ],
    );
    for (index, (state, word)) in [
        (SfS, 0x0234),
        (SfE, 0x0434),
        (SfH, 0x0834),
        (I, 0x0134),
        (S, 0x1034),
        (E, 0x2034),
        (M, 0x4034),
        (F, 0x8034),
    ]
    .into_iter()
    .enumerate()
    {
        check(
            index + 2,
            [
                (LlcLookup(state, Read), 0x1bc1_0000_0000 | word),
                (LlcLookup(state, second_lookup.0), second_lookup.1 | word),
                (LlcLookup(state, RemoteSnoop), 0x1c19_0000_0000 | word),
                (LlcLookup(state, Any), 0x0020_0000_0000 | word),
            ],
        );
    }
    for (index, source, word) in [
        (10, Ia, 0x00c0_01ff_0000_0136),
        (11, Io, 0x00c0_01ff_0000_0436),
    ] {
        check(
            index,
            [
                (RequestQueueOccupancy(source), word),
                (RequestQueueClockticks(source), clock),
                unused,
                unused,
            ],
        );
    }
    check(
        12,
        [
            (SfEviction(M), 0x013d),
            (SfEviction(E), 0x023d),
            (SfEviction(S), 0x043d),
            unused,
        ],
    );
    check(
        13,
        [
            (LlcVictim(All), 0x0f37),
            (LlcVictim(M), 0x0137),
            (LlcVictim(E), 0x0237),
            (LlcVictim(S), 0x0437),
        ],
    );
    let mut index = 14;
    for (_, label, mask, [hit, miss]) in EXPECTED_TRANSACTIONS {
        let label = super::ChaTransactionLabel::new(label);
        for (result, ext) in [(Hit, hit), (Miss, miss)] {
            let masks = (u64::from(ext) << 32) | (u64::from(mask) << 8);
            check(
                index,
                [
                    (TransactionOccupancy(label, result), masks | 0x36),
                    (TransactionInsert(label, result), masks | 0x35),
                    (TransactionClockticks(label, result), clock),
                    unused,
                ],
            );
            index += 1;
        }
    }
}
