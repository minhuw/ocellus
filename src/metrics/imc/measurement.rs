//! Default IMC events share a fixed DCLK and one running interval per channel.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::metrics::common::{
    BYTES_PER_CACHE_LINE, average_f64, average_u64, queue_residency_seconds_f64, ratio_f64,
    scale_to_enabled_f64,
};
use crate::metrics::uncore::timing::mean_seconds;

#[derive(Clone, Copy, Debug)]
pub(super) struct ChannelReading {
    pub counters: [u64; 4],
    pub ticks: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Aggregate {
    Average,
    Sum,
}

#[derive(Debug, Default)]
struct ChannelCounts {
    value: u64,
    ticks: u64,
    running: Duration,
}

#[derive(Debug)]
pub(super) struct EventMeasurement {
    aggregate: Aggregate,
    // The channel's position in the collector is stable across all rounds.
    channels: BTreeMap<usize, ChannelCounts>,
}

impl EventMeasurement {
    fn new(aggregate: Aggregate) -> Self {
        Self {
            aggregate,
            channels: BTreeMap::new(),
        }
    }

    fn add(&mut self, channel: usize, value: u64, ticks: u64, running: Duration) {
        let counts = self.channels.entry(channel).or_default();
        counts.value += value;
        counts.ticks += ticks;
        counts.running += running;
    }

    // Combine repeated rounds before scaling each channel to the same window.
    // A one-second window gives the rate regardless of the requested dwell.
    fn events_over(&self, window: Duration) -> f64 {
        let values = self
            .channels
            .values()
            .map(|counts| scale_to_enabled_f64(counts.value, window, counts.running));
        match self.aggregate {
            Aggregate::Average => average_f64(values),
            Aggregate::Sum => values.sum(),
        }
    }

    fn mean_ticks_over(&self, window: Duration) -> f64 {
        average_f64(
            self.channels
                .values()
                .map(|counts| scale_to_enabled_f64(counts.ticks, window, counts.running)),
        )
    }

    pub(super) fn rate(&self) -> f64 {
        self.events_over(Duration::from_secs(1))
    }

    pub(super) fn bytes_per_second(&self) -> f64 {
        self.rate() * BYTES_PER_CACHE_LINE
    }

    pub(super) fn frequency_hz(&self) -> f64 {
        self.mean_ticks_over(Duration::from_secs(1))
    }

    // Queue cycle events use the mean channel rate. Occupancy events use
    // the sum, so the result is entries across the whole scope.
    pub(super) fn per_cycle(&self) -> f64 {
        ratio_f64(self.rate(), self.frequency_hz())
    }

    fn mean_running(&self) -> Duration {
        let times = self
            .channels
            .values()
            .map(|counts| counts.running)
            .filter(|time| !time.is_zero());
        // The integer mean sums nanoseconds in u64 before dividing.
        let limit = u128::from(u64::MAX) / self.channels.len().max(1) as u128;
        if times.clone().any(|time| time.as_nanos() > limit) {
            return Duration::from_secs_f64(mean_seconds(times));
        }
        Duration::from_nanos(average_u64(times.map(|time| time.as_nanos() as u64)))
    }

    pub(super) fn residency_seconds(&self, inserts: &Self) -> f64 {
        // Occupancy and inserts can run in different groups. Express both
        // totals and mean DCLK over the same measured insert window. Only
        // this reference duration is rounded to whole nanoseconds. Its length
        // cancels out of the result, and the scaled counts stay fractional.
        let window = inserts.mean_running();
        queue_residency_seconds_f64(
            self.events_over(window),
            inserts.events_over(window),
            self.mean_ticks_over(window),
            window,
        )
    }

    #[cfg(test)]
    pub(super) fn single(value: u64, ticks: u64, running: Duration) -> Self {
        let mut measurement = Self::new(Aggregate::Sum);
        measurement.add(0, value, ticks, running);
        measurement
    }
}

/// Combine both occupancy slots on ICX and SPR/EMR before recording the
/// physical channel's time and DCLK once for the event.
pub(super) fn record_channel<K: Ord>(
    measurements: &mut BTreeMap<K, EventMeasurement>,
    channel: usize,
    events: [(Option<K>, Aggregate); 4],
    reading: ChannelReading,
    running: Duration,
) {
    let mut values = BTreeMap::new();
    for ((kind, aggregate), value) in events.into_iter().zip(reading.counters) {
        if let Some(kind) = kind {
            let entry = values.entry(kind).or_insert((aggregate, 0));
            entry.1 += value;
        }
    }
    for (kind, (aggregate, value)) in values {
        measurements
            .entry(kind)
            .or_insert_with(|| EventMeasurement::new(aggregate))
            .add(channel, value, reading.ticks, running);
    }
}

pub(super) fn required_measurement<K: Ord + std::fmt::Debug>(
    measurements: &BTreeMap<K, EventMeasurement>,
    kind: K,
) -> Result<&EventMeasurement, String> {
    measurements
        .get(&kind)
        .ok_or_else(|| format!("IMC measurement {kind:?} is missing"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_counts_and_dclk_per_channel_before_combining_rates() {
        let mut measurement = EventMeasurement::single(100, 1_000, Duration::from_millis(100));
        measurement.add(0, 200, 2_000, Duration::from_millis(200));
        let counts = &measurement.channels[&0];
        assert_eq!((counts.value, counts.ticks), (300, 3_000));
        assert_eq!(counts.running, Duration::from_millis(300));
        measurement.add(1, 1, 2, Duration::from_millis(1));
        measurement.add(1, 0, 6, Duration::from_millis(3));
        assert_eq!(measurement.rate(), 1_250.0);
        assert_eq!(measurement.frequency_hz(), 6_000.0);
    }

    #[test]
    fn residency_aligns_fractional_counts_and_dclk_across_unequal_windows() {
        let ns = Duration::from_nanos;
        let mut occupancy = EventMeasurement::single(1, 2, ns(2));
        occupancy.add(1, 1, 2, ns(4));
        let mut inserts = EventMeasurement::single(1, 1, ns(1));
        inserts.add(1, 1, 2, ns(2));

        // The two queues hold one entry in total. The insert rate is 1.5/ns
        // even though the mean insert window is between whole nanoseconds.
        assert_eq!(occupancy.per_cycle(), 1.0);
        let residency = occupancy.residency_seconds(&inserts);
        assert!((residency * 1e9 - 1.0 / 1.5).abs() < 1e-12);
    }

    #[test]
    fn residency_does_not_overflow_when_summed_channel_nanoseconds_exceed_u64() {
        let window = Duration::from_nanos(1 << 63);
        let mut inserts = EventMeasurement::single(1, 1, window);
        inserts.add(1, 1, 1, window);
        let occupancy = EventMeasurement::single(1, 1, window);
        assert_eq!(
            occupancy.residency_seconds(&inserts),
            window.as_secs_f64() / 2.0
        );
    }

    #[test]
    fn handles_missing_time_ticks_and_inserts() {
        let ms = Duration::from_millis;
        let stopped = EventMeasurement::single(1, 2, Duration::ZERO);
        assert_eq!(stopped.rate(), 0.0);
        assert_eq!(stopped.frequency_hz(), 0.0);
        assert_eq!(stopped.per_cycle(), 0.0);
        let occupancy = EventMeasurement::single(1, 2, ms(2));
        assert_eq!(occupancy.per_cycle(), 0.5);
        assert_eq!(occupancy.residency_seconds(&stopped), 0.0);
        assert_eq!(
            occupancy.residency_seconds(&EventMeasurement::single(0, 2, ms(1))),
            0.0
        );
        assert_eq!(EventMeasurement::single(1, 0, ms(1)).per_cycle(), 0.0);
    }
}
