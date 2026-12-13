use std::time::Duration;

use super::{EventMeasurements, IIO_COUNTER_COUNT, IioEventMeasurement};
use crate::metal::msr::Msr;
use crate::metrics::uncore::config;
use crate::pmu_config::types::ProgrammedGroup;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum IioEventKind {
    Clockticks,
    // ICX counts this subset of clockticks alongside completion occupancy.
    CompletionClockticks,
    CompletionInserts,
    CompletionOccupancy,
    InboundReadDwords,
    InboundReadTransactions,
    InboundWriteDwords,
    InboundWriteTransactions,
    L1Miss,
    L2Miss,
    L3Miss,
    TlbHit,
    TlbMiss,
    Unused,
    VtdAccess,
    VtdClockticks,
    VtdOccupancy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IioEventSpec<M = u16> {
    pub channel_mask: M,
    pub event: u8,
    pub function_class_mask: u8,
    pub kind: IioEventKind,
    pub umask: u8,
}

impl<M> IioEventSpec<M> {
    pub const fn sum(
        kind: IioEventKind,
        event: u8,
        umask: u8,
        channel_mask: M,
        function_class_mask: u8,
    ) -> Self {
        Self {
            channel_mask,
            event,
            function_class_mask,
            kind,
            umask,
        }
    }
}

pub(super) const UNUSED: IioEventSpec = IioEventSpec::sum(IioEventKind::Unused, 0, 0, 0, 0);
pub(super) const CLOCKTICKS: IioEventSpec =
    IioEventSpec::sum(IioEventKind::Clockticks, 0x01, 0, 0, 0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IioEventGroup<M = u16> {
    pub events: [IioEventSpec<M>; IIO_COUNTER_COUNT],
}

impl IioEventGroup {
    pub const fn inbound_dwords(third: IioEventSpec) -> Self {
        Self {
            events: [
                IioEventSpec::sum(IioEventKind::InboundWriteDwords, 0x83, 0x01, 0x00ff, 0x07),
                IioEventSpec::sum(IioEventKind::InboundReadDwords, 0x83, 0x04, 0x00ff, 0x07),
                third,
                CLOCKTICKS,
            ],
        }
    }

    pub const fn inbound_transactions(third: IioEventSpec) -> Self {
        Self {
            events: [
                IioEventSpec::sum(
                    IioEventKind::InboundWriteTransactions,
                    0x84,
                    0x01,
                    0x00ff,
                    0x07,
                ),
                IioEventSpec::sum(
                    IioEventKind::InboundReadTransactions,
                    0x84,
                    0x04,
                    0x00ff,
                    0x07,
                ),
                third,
                CLOCKTICKS,
            ],
        }
    }
}

impl<M> IioEventGroup<M> {
    pub fn controls(self, encode: impl Fn(u8, u8, M, u8, bool) -> u64) -> [u64; IIO_COUNTER_COUNT] {
        self.events.map(|event| {
            if event.kind == IioEventKind::Unused {
                0
            } else {
                encode(
                    event.event,
                    event.umask,
                    event.channel_mask,
                    event.function_class_mask,
                    true,
                )
            }
        })
    }
}

pub(super) fn program_controls(
    cpu: u32,
    base: u64,
    controls: [u64; IIO_COUNTER_COUNT],
) -> Result<(), String> {
    let msr = Msr::open(cpu)?;
    for (index, control) in controls.into_iter().enumerate() {
        msr.write(base + index as u64, control)?;
    }
    Ok(())
}

/// Unit reset sequences differ, but the four counter controls are consecutive.
pub(super) fn config_writes(
    group: &ProgrammedGroup,
    unit: u64,
    base: u64,
    unit_controls: &[u32],
    counter_reset: u32,
) -> Vec<(u64, u64)> {
    unit_controls
        .iter()
        .map(|&control| (unit, u64::from(control)))
        .chain((0..IIO_COUNTER_COUNT).map(|index| {
            let control = config::general_control(group, index, u64::from(counter_reset));
            (base + index as u64, control)
        }))
        .collect()
}

pub(super) fn record_group<M>(
    measurements: &mut EventMeasurements,
    group: IioEventGroup<M>,
    counters: [u64; IIO_COUNTER_COUNT],
    running: Duration,
) {
    for (event, value) in group.events.into_iter().zip(counters) {
        if event.kind != IioEventKind::Unused {
            measurements
                .entry(event.kind)
                .or_default()
                .add(value, running);
        }
    }
}

pub(super) fn required_measurement(
    measurements: &EventMeasurements,
    kind: IioEventKind,
) -> Result<&IioEventMeasurement, String> {
    measurements
        .get(&kind)
        .ok_or_else(|| format!("IIO measurement {kind:?} is missing"))
}

pub(super) struct InboundRates {
    pub read_bytes_per_second: f64,
    pub reads_per_second: f64,
    pub write_bytes_per_second: f64,
    pub writes_per_second: f64,
}

impl InboundRates {
    pub fn from_measurements(measurements: &EventMeasurements) -> Result<Self, String> {
        let rate = |kind| required_measurement(measurements, kind).map(IioEventMeasurement::rate);
        Ok(Self {
            read_bytes_per_second: rate(IioEventKind::InboundReadDwords)? * 4.0,
            reads_per_second: rate(IioEventKind::InboundReadTransactions)?,
            write_bytes_per_second: rate(IioEventKind::InboundWriteDwords)? * 4.0,
            writes_per_second: rate(IioEventKind::InboundWriteTransactions)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_each_event_over_only_its_measured_windows() {
        let mut events = EventMeasurements::new();
        let data = IioEventGroup::inbound_dwords(UNUSED);
        let transactions = IioEventGroup::inbound_transactions(UNUSED);
        for (group, counts, ms) in [
            (data, [2, 1, 99, 10], 100),
            (transactions, [5, 3, 99, 20], 250),
            (data, [7, 2, 99, 40], 400),
        ] {
            record_group(&mut events, group, counts, Duration::from_millis(ms));
        }
        assert!(!events.contains_key(&IioEventKind::Unused));
        let ticks = events[&IioEventKind::Clockticks];
        assert_eq!(
            (ticks.value, ticks.running),
            (70, Duration::from_millis(750))
        );
        let rates = InboundRates::from_measurements(&events).unwrap();
        assert_eq!(rates.read_bytes_per_second, 24.0);
        assert_eq!(rates.write_bytes_per_second, 72.0);
        assert_eq!(rates.reads_per_second, 12.0);
        assert_eq!(rates.writes_per_second, 20.0);
    }
}
