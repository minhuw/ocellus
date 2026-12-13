use std::time::Duration;

pub(crate) const BYTES_PER_CACHE_LINE: f64 = 64.0;
pub(crate) const DEFAULT_MAX_SLICE: Duration = Duration::from_millis(100);

pub(crate) fn topology_label(value: Option<u32>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) fn average_u64(values: impl Iterator<Item = u64>) -> u64 {
    let mut count = 0;
    let mut sum = 0_u64;

    for value in values {
        count += 1;
        sum += value;
    }

    sum.checked_div(count).unwrap_or(0)
}

pub(crate) fn average_f64(values: impl Iterator<Item = f64>) -> f64 {
    let mut count = 0;
    let mut sum = 0.0;
    for value in values {
        count += 1;
        sum += value;
    }
    ratio_f64(sum, f64::from(count))
}

pub(crate) fn events_per_second(events: u64, duration: Duration) -> f64 {
    events_per_second_f64(events as f64, duration)
}

pub(crate) fn events_per_second_f64(events: f64, duration: Duration) -> f64 {
    ratio_f64(events, duration.as_secs_f64())
}

/// The rounds that split `interval` into slices of at most
/// `DEFAULT_MAX_SLICE`, each round one slice per group.
pub(crate) fn measurement_round_count(interval: Duration, group_count: usize) -> usize {
    let interval_nanos = interval.as_nanos();
    let max_round_nanos = DEFAULT_MAX_SLICE.as_nanos() * group_count as u128;
    let rounds = interval_nanos.div_ceil(max_round_nanos).max(1);

    usize::try_from(rounds).unwrap_or(usize::MAX)
}

/// Divide once across all slices so uneven intervals round identically in every round.
pub(crate) fn equal_dwell(interval: Duration, slice_count: usize) -> Duration {
    interval.div_f64(slice_count as f64)
}

/// Every round starts at the same position. The caller advances the phase
/// between samples, never while consuming this iterator.
pub(crate) fn rotated_positions(
    group_count: usize,
    first: usize,
    interval: Duration,
    rounds: usize,
) -> impl ExactSizeIterator<Item = (usize, Duration)> {
    let count = group_count * rounds;
    let duration = equal_dwell(interval, count);
    (0..count).map(move |index| ((first + index) % group_count, duration))
}

/// Positions can represent individual groups or batches of spatial partitions.
pub(crate) fn measurement_positions(
    group_count: usize,
    first: usize,
    interval: Duration,
) -> impl ExactSizeIterator<Item = (usize, Duration)> {
    let rounds = measurement_round_count(interval, group_count);
    rotated_positions(group_count, first, interval, rounds)
}

pub(crate) fn measurement_schedule<G: Copy>(
    groups: &[G],
    first: usize,
    interval: Duration,
) -> impl ExactSizeIterator<Item = (G, Duration)> {
    measurement_positions(groups.len(), first, interval)
        .map(move |(i, duration)| (groups[i], duration))
}

pub(crate) fn ratio(numerator: u64, denominator: u64) -> f64 {
    ratio_f64(numerator as f64, denominator as f64)
}

pub(crate) fn ratio_f64(numerator: f64, denominator: f64) -> f64 {
    if denominator == 0.0 {
        0.0
    } else {
        numerator / denominator
    }
}

/// Estimate a count over a common window. For rates of a single raw count,
/// `events_per_second(value, running)` suffices.
pub(crate) fn scale_to_enabled_f64(value: u64, enabled: Duration, running: Duration) -> f64 {
    ratio_f64(value as f64 * enabled.as_secs_f64(), running.as_secs_f64())
}

pub(crate) fn queue_residency_seconds_f64(
    occupancy: f64,
    inserts: f64,
    ticks: f64,
    duration: Duration,
) -> f64 {
    let seconds_per_tick = ratio_f64(duration.as_secs_f64(), ticks);
    ratio_f64(seconds_per_tick * occupancy, inserts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_complete_rotated_rounds_at_the_slice_boundary() {
        let groups = ['a', 'b', 'c'];
        let ns = Duration::from_nanos;
        for (interval, rounds, dwell) in [
            (0, 1, 0),
            (1, 1, 0),
            (2, 1, 1),
            (300_000_000, 1, 100_000_000),
            (300_000_001, 2, 50_000_000),
            (600_000_008, 3, 66_666_668),
        ] {
            for first in 0..=groups.len() {
                let mut expected = groups;
                expected.rotate_left(first);
                let mut slices = measurement_schedule(&groups, first, ns(interval));
                for group in expected.repeat(rounds) {
                    let remaining = slices.len();
                    assert_eq!(slices.next(), Some((group, ns(dwell))));
                    assert_eq!(slices.len(), remaining - 1);
                }
                assert_eq!(slices.next(), None);
            }
        }
    }

    #[test]
    fn a_single_round_can_exceed_the_default_dwell_bound() {
        let interval = Duration::from_nanos(1_000_000_001);
        assert_eq!(
            rotated_positions(3, 2, interval, 1).collect::<Vec<_>>(),
            [2, 0, 1].map(|i| (i, Duration::from_nanos(333_333_334)))
        );
        assert_eq!(measurement_schedule(&[0, 1, 2], 2, interval).len(), 12);
    }

    #[test]
    fn keeps_fractional_counts_until_the_final_rate_or_ratio() {
        let bandwidth = |cas, enabled, running| {
            let scaled = scale_to_enabled_f64(cas, enabled, running);
            events_per_second_f64(scaled, enabled) * BYTES_PER_CACHE_LINE
        };
        let ms = Duration::from_millis;
        assert_eq!(scale_to_enabled_f64(100, ms(1000), ms(100)), 1_000.0);
        assert_eq!(scale_to_enabled_f64(100, ms(1000), Duration::ZERO), 0.0);
        assert_eq!(bandwidth(3, ms(1000), ms(400)), 480.0);
        assert_eq!(bandwidth(1, ms(1), ms(2)), 32_000.0);
        let scaled = |value| scale_to_enabled_f64(value, ms(1), ms(2));
        assert_eq!(ratio_f64(scaled(1), scaled(2)), 0.5);
        assert_eq!(average_f64([scaled(1), scaled(2)].into_iter()), 0.75);
        assert_eq!(
            queue_residency_seconds_f64(scaled(1), scaled(1), scaled(2), ms(1)),
            0.001
        );
        assert_eq!(bandwidth(1, ms(1), Duration::ZERO), 0.0);
        assert_eq!(bandwidth(1, Duration::ZERO, ms(1)), 0.0);
        assert_eq!(ratio_f64(1.0, 0.0), 0.0);
        assert_eq!(queue_residency_seconds_f64(1.0, 0.0, 1.0, ms(1)), 0.0);
        assert_eq!(queue_residency_seconds_f64(1.0, 1.0, 0.0, ms(1)), 0.0);
    }
}
