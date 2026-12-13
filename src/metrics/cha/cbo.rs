//! CBo transactions on Sandy/Ivy Bridge and Haswell/Broadwell count totals
//! and misses. The event tables supply their own opcodes and PCIe filters.

use std::collections::BTreeMap;

use super::{
    ChaCacheState, ChaEventKind, ChaEventMeasurement, ChaLookupOperation, ChaTransactionLabel,
    ChaTransactionResult, CommonSample, MeasurementAccumulator, MeasurementKind, ScopeMeasurements,
    llc_victim_metrics, lookup_metrics, scope_metrics, transaction_metrics,
};
use crate::metal::arch::skx::pmon;
use crate::metrics::common::ratio_f64;
use crate::metrics::uncore::hsx::HsxUncoreScope;

pub(super) const LLC_LOOKUP_STATES: [ChaCacheState; 5] = [
    ChaCacheState::I,
    ChaCacheState::S,
    ChaCacheState::E,
    ChaCacheState::M,
    ChaCacheState::F,
];

pub(super) fn from_measurements(
    measurements: BTreeMap<HsxUncoreScope, ScopeMeasurements>,
    operations: &[ChaLookupOperation],
    victim_states: &[ChaCacheState],
    transactions: &[ChaTransactionLabel],
) -> Result<CommonSample, String> {
    let mut sample = CommonSample {
        scopes: Vec::with_capacity(measurements.len()),
        ..Default::default()
    };
    for (scope, events) in measurements {
        let scope = scope.into();
        sample.scopes.push(scope_metrics(scope, &events)?);
        sample.llc_lookups.extend(lookup_metrics(
            scope,
            &events,
            &LLC_LOOKUP_STATES,
            operations,
        )?);
        sample
            .llc_victims
            .extend(llc_victim_metrics(scope, &events, victim_states)?);
        let metrics = transaction_metrics(scope, &events, transactions.iter().copied(), None)?;
        sample.transaction_results.extend(metrics.results);
        sample.transactions.extend(metrics.totals);
    }
    Ok(sample)
}

pub(super) fn counter_control(event: u8, umask: u8, thread_filter: bool) -> u64 {
    u64::from(pmon::counter_control(event, umask, true)) | (u64::from(thread_filter) << 19)
}

pub(crate) const fn llc_lookup_state_bits(state: ChaCacheState) -> u16 {
    match state {
        ChaCacheState::I => 0x01,
        ChaCacheState::S => 0x02,
        ChaCacheState::E => 0x04,
        ChaCacheState::M => 0x08,
        ChaCacheState::F => 0x10,
        ChaCacheState::All | ChaCacheState::SfE | ChaCacheState::SfH | ChaCacheState::SfS => 0x00,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TorCounterKind {
    Miss,
    Total,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum EventKind<T> {
    Clockticks,
    LlcLookup(ChaCacheState, ChaLookupOperation),
    LlcVictim(ChaCacheState),
    TransactionClockticks(T, TorCounterKind),
    TransactionInsert(T, TorCounterKind),
    TransactionOccupancy(T, TorCounterKind),
    Unused,
}

impl<T: Copy + Ord> MeasurementKind for EventKind<T> {
    const UNUSED: Self = Self::Unused;

    fn is_clockticks(self) -> bool {
        matches!(self, Self::Clockticks | Self::TransactionClockticks(_, _))
    }
}

/// Express the excluded estimate on the total's time basis before
/// subtraction. Independent slices can give a larger estimate for a subset.
fn difference(total: ChaEventMeasurement, excluded: ChaEventMeasurement) -> ChaEventMeasurement {
    let scale = ratio_f64(total.running_seconds, excluded.running_seconds);
    ChaEventMeasurement {
        value: (total.value - excluded.value * scale).max(0.0),
        ..total
    }
}

pub(super) type Measurements<T> = MeasurementAccumulator<HsxUncoreScope, EventKind<T>>;

impl<T: Copy + Ord> Measurements<T> {
    pub fn export(
        self,
        transactions: &[T],
        label: fn(T) -> ChaTransactionLabel,
        sources: fn(T) -> (T, Option<T>),
    ) -> BTreeMap<HsxUncoreScope, ScopeMeasurements> {
        use EventKind::*;
        use TorCounterKind::{Miss, Total};

        let mut measurements = BTreeMap::new();
        for (scope, events) in self.scopes {
            let mut exported = BTreeMap::new();
            for (&kind, &measurement) in &events {
                let kind = match kind {
                    Clockticks => ChaEventKind::EvictionClockticks,
                    LlcLookup(state, operation) => ChaEventKind::LlcLookup(state, operation),
                    LlcVictim(state) => ChaEventKind::LlcVictim(state),
                    _ => continue,
                };
                exported.insert(kind, measurement);
            }
            for &transaction in transactions {
                let name = label(transaction);
                let (source, excluded) = sources(transaction);
                let count = |event: fn(T, TorCounterKind) -> EventKind<T>, kind| {
                    let total = *events.get(&event(source, kind))?;
                    Some(match excluded {
                        Some(pcie) => difference(total, *events.get(&event(pcie, kind))?),
                        None => total,
                    })
                };
                // Subtract PCIe only from inserts and occupancy, then derive
                // hits. Each result uses the clock of its own source window.
                let window = |kind| {
                    Some((
                        *events.get(&TransactionClockticks(source, kind))?,
                        count(TransactionInsert, kind)?,
                        count(TransactionOccupancy, kind)?,
                    ))
                };
                let (
                    Some((total_ticks, total_inserts, total_occupancy)),
                    Some((miss_ticks, miss_inserts, miss_occupancy)),
                ) = (window(Total), window(Miss))
                else {
                    // The profile checks for missing transactions when deriving metrics.
                    continue;
                };
                for (result, ticks, inserts, occupancy) in [
                    (
                        ChaTransactionResult::Hit,
                        total_ticks,
                        difference(total_inserts, miss_inserts),
                        difference(total_occupancy, miss_occupancy),
                    ),
                    (
                        ChaTransactionResult::Miss,
                        miss_ticks,
                        miss_inserts,
                        miss_occupancy,
                    ),
                ] {
                    exported.insert(ChaEventKind::TransactionClockticks(name, result), ticks);
                    exported.insert(ChaEventKind::TransactionInsert(name, result), inserts);
                    exported.insert(ChaEventKind::TransactionOccupancy(name, result), occupancy);
                }
            }
            measurements.insert(scope, exported);
        }
        measurements
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_legacy_llc_lookup_states_before_the_model_specific_shift() {
        for (state, bits) in [
            (ChaCacheState::I, 0x01),
            (ChaCacheState::S, 0x02),
            (ChaCacheState::E, 0x04),
            (ChaCacheState::M, 0x08),
            (ChaCacheState::F, 0x10),
            (ChaCacheState::All, 0),
            (ChaCacheState::SfE, 0),
            (ChaCacheState::SfH, 0),
            (ChaCacheState::SfS, 0),
        ] {
            assert_eq!(llc_lookup_state_bits(state), bits, "{state:?}");
        }
    }

    #[test]
    fn clamps_a_faster_subset_to_zero_even_with_a_smaller_raw_count() {
        let total = ChaEventMeasurement {
            value: 2.0,
            running_seconds: 0.5,
            represented_unit_count: 1,
        };
        let subset = ChaEventMeasurement {
            value: 1.0,
            running_seconds: 0.125,
            ..total
        };
        assert_eq!(difference(total, subset).value, 0.0);
        assert_eq!(difference(subset, total).value, 0.5);
    }
}
