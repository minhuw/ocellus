//! Stack metrics supported by both Ice Lake and Sapphire/Emerald Rapids.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use super::registration::{self, StackLabels};
use super::sampling::StackScope;
use super::{EventMeasurement, pcie_inbound_write_latency_seconds, required_measurement};
use crate::metrics::uncore::skx::UncoreScope;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StackEvent {
    AllHitM,
    Clockticks,
    FafFull,
    FafInserts,
    FafOccupancy,
    LostFwd,
    TotalIrpOccupancy,
    WriteInserts,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct StackMetrics<S> {
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub all_hit_m_snoop_responses_per_second: f64,
    pub faf_full_ratio: f64,
    pub faf_occupancy_entries: f64,
    pub pcie_inbound_reads_per_second: f64,
    pub frequency_hz: f64,
    pub io_write_conflict_ratio: f64,
    pub stack: S,
    pub total_irp_occupancy_entries: f64,
    pub pcie_inbound_writes_per_second: f64,
    pub pcie_inbound_write_latency_seconds: f64,
}

impl<S> StackMetrics<S> {
    pub(super) fn from_measurements<K: From<StackEvent> + Ord + std::fmt::Debug>(
        stack_scope: StackScope<S>,
        measurements: &BTreeMap<K, EventMeasurement>,
    ) -> Result<Self, String> {
        let required = |kind: StackEvent| required_measurement(measurements, kind.into());
        let optional =
            |kind: StackEvent| measurements.get(&kind.into()).copied().unwrap_or_default();
        let clockticks = required(StackEvent::Clockticks)?;
        let total = required(StackEvent::TotalIrpOccupancy)?;
        let writes = required(StackEvent::WriteInserts)?;
        let faf = optional(StackEvent::FafOccupancy);

        Ok(Self {
            scope: stack_scope.scope,
            stack: stack_scope.stack,
            all_hit_m_snoop_responses_per_second: optional(StackEvent::AllHitM).rate(),
            faf_full_ratio: optional(StackEvent::FafFull).ratio_to(clockticks),
            faf_occupancy_entries: faf.ratio_to(clockticks),
            pcie_inbound_reads_per_second: optional(StackEvent::FafInserts).rate(),
            frequency_hz: clockticks.rate(),
            io_write_conflict_ratio: optional(StackEvent::LostFwd).ratio_to(writes),
            total_irp_occupancy_entries: total.ratio_to(clockticks),
            pcie_inbound_writes_per_second: writes.rate(),
            pcie_inbound_write_latency_seconds: pcie_inbound_write_latency_seconds(
                total, &faf, writes, clockticks,
            ),
        })
    }
}

pub(super) type StackGauge = Family<StackLabels, Gauge<f64, AtomicU64>>;

#[derive(Debug)]
pub(super) struct StackGauges {
    all_hit_m_snoop_responses_per_second: StackGauge,
    faf_full_ratio: StackGauge,
    faf_occupancy_entries: StackGauge,
    pcie_inbound_reads_per_second: StackGauge,
    frequency_hz: StackGauge,
    io_write_conflict_ratio: StackGauge,
    total_irp_occupancy_entries: StackGauge,
    pcie_inbound_writes_per_second: StackGauge,
    pcie_inbound_write_latency_seconds: StackGauge,
}

impl StackGauges {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            all_hit_m_snoop_responses_per_second: registration::ALL_HIT_M.register(registry),
            faf_full_ratio: registration::FAF_FULL.register(registry),
            faf_occupancy_entries: registration::FAF_OCCUPANCY.register(registry),
            pcie_inbound_reads_per_second: registration::INBOUND_READS.register(registry),
            frequency_hz: registration::FREQUENCY.register(registry),
            io_write_conflict_ratio: registration::LOST_FORWARDS.register(registry),
            total_irp_occupancy_entries: registration::TOTAL_OCCUPANCY.register(registry),
            pcie_inbound_writes_per_second: registration::INBOUND_WRITES.register(registry),
            pcie_inbound_write_latency_seconds: registration::WRITE_LATENCY.register(registry),
        }
    }

    pub fn update<S>(&self, labels: &StackLabels, scope: StackMetrics<S>) {
        self.all_hit_m_snoop_responses_per_second
            .get_or_create(labels)
            .set(scope.all_hit_m_snoop_responses_per_second);
        self.faf_full_ratio
            .get_or_create(labels)
            .set(scope.faf_full_ratio);
        self.faf_occupancy_entries
            .get_or_create(labels)
            .set(scope.faf_occupancy_entries);
        self.pcie_inbound_reads_per_second
            .get_or_create(labels)
            .set(scope.pcie_inbound_reads_per_second);
        self.frequency_hz
            .get_or_create(labels)
            .set(scope.frequency_hz);
        self.io_write_conflict_ratio
            .get_or_create(labels)
            .set(scope.io_write_conflict_ratio);
        self.total_irp_occupancy_entries
            .get_or_create(labels)
            .set(scope.total_irp_occupancy_entries);
        self.pcie_inbound_writes_per_second
            .get_or_create(labels)
            .set(scope.pcie_inbound_writes_per_second);
        self.pcie_inbound_write_latency_seconds
            .get_or_create(labels)
            .set(scope.pcie_inbound_write_latency_seconds);
    }
}
