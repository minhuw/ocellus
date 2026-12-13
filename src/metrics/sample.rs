use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

/// Actual wall-clock bounds reported by the collector. Scheduling targets
/// can differ from these times due to startup, a config switch or jitter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleWindow {
    pub start: SystemTime,
    pub end: SystemTime,
}

impl SampleWindow {
    pub fn since(start: SystemTime) -> Self {
        Self {
            start,
            end: SystemTime::now(),
        }
    }
}

/// The first window at startup or after a config request can be shorter or longer
/// than a full interval. Subsequent samples target consecutive boundaries,
/// with ordinary scheduling jitter visible in the actual timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleMetadata {
    pub sequence: u64,
    pub window: SampleWindow,
    pub partial: bool,
}

impl SampleMetadata {
    pub fn new(sequence: u64, window: SampleWindow, first: bool, interval: Duration) -> Self {
        let partial = first && until_next_boundary(window.start, interval) != interval;
        Self {
            sequence,
            window,
            partial,
        }
    }
}

/// Time until the next whole multiple of `interval` since the Unix epoch
/// that is at least half an interval away. This is a target for the end of
/// the sample. An off-grid start is never rounded to a boundary.
pub fn until_next_boundary(now: SystemTime, interval: Duration) -> Duration {
    let now = now
        .duration_since(UNIX_EPOCH)
        .expect("system clock must be after Unix epoch")
        .as_nanos();
    let interval = interval.as_nanos();
    let boundary = (now + interval / 2).div_ceil(interval) * interval;

    Duration::from_nanos(u64::try_from(boundary - now).expect("intervals fit in u64 nanoseconds"))
}

/// The index of the sample that ends on `boundary`, a whole multiple of
/// `interval` since the Unix epoch: which multiple it is. Collectors that
/// sample to the same boundary get the same index.
pub fn cycle_index(boundary: SystemTime, interval: Duration) -> u64 {
    let boundary = boundary
        .duration_since(UNIX_EPOCH)
        .expect("system clock must be after Unix epoch")
        .as_nanos();

    u64::try_from(boundary / interval.as_nanos()).expect("cycle indices fit in u64")
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct SampleLabels {
    collector: String,
}

#[derive(Debug)]
pub struct SamplePrometheusMetrics {
    samples: Family<SampleLabels, Counter>,
    stopped: Family<SampleLabels, Gauge>,
    window_partial: Family<SampleLabels, Gauge>,
    window_end_timestamp_seconds: Family<SampleLabels, Gauge<f64, AtomicU64>>,
    window_start_timestamp_seconds: Family<SampleLabels, Gauge<f64, AtomicU64>>,
}

impl SamplePrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        let metrics = Self {
            samples: Family::<SampleLabels, Counter>::default(),
            stopped: Family::<SampleLabels, Gauge>::default(),
            window_partial: Family::default(),
            window_end_timestamp_seconds: Family::<SampleLabels, Gauge<f64, AtomicU64>>::default(),
            window_start_timestamp_seconds: Family::<SampleLabels, Gauge<f64, AtomicU64>>::default(
            ),
        };

        registry.register(
            "ocellus_samples",
            "Completed samples per collector since startup. Faster scrapes can repeat a sequence and slower scrapes can see jumps",
            metrics.samples.clone(),
        );
        registry.register(
            "ocellus_collector_stopped",
            "1 when an RDT runtime error has stopped the collector and removed its measurements. Individual scopes can recover while RDT runs. Other collector runtime failures stop the sampler",
            metrics.stopped.clone(),
        );
        registry.register(
            "ocellus_sample_window_partial",
            "1 for an off-grid first sample at startup or after a config request, including a rejected one. It can be shorter or longer than one interval. See actual window timestamps for jitter",
            metrics.window_partial.clone(),
        );
        registry.register(
            "ocellus_sample_window_end_timestamp_seconds",
            "Unix time the collector's exported sample ended",
            metrics.window_end_timestamp_seconds.clone(),
        );
        registry.register(
            "ocellus_sample_window_start_timestamp_seconds",
            "Unix time the collector's exported sample started",
            metrics.window_start_timestamp_seconds.clone(),
        );

        metrics
    }

    pub fn advance(&self, collector: &str, sequence: u64) -> bool {
        let samples = self.samples.get_or_create(&SampleLabels {
            collector: collector.to_string(),
        });
        let exported = samples.get();
        if sequence <= exported {
            return false;
        }
        samples.inc_by(sequence - exported);
        true
    }

    pub fn update(&self, collector: &str, sample: SampleMetadata) -> bool {
        let SampleMetadata {
            sequence,
            window,
            partial,
        } = sample;
        if !self.advance(collector, sequence) {
            return false;
        }
        let labels = SampleLabels {
            collector: collector.to_string(),
        };
        self.window_partial
            .get_or_create(&labels)
            .set(i64::from(partial));
        self.window_start_timestamp_seconds
            .get_or_create(&labels)
            .set(unix_seconds(window.start));
        self.window_end_timestamp_seconds
            .get_or_create(&labels)
            .set(unix_seconds(window.end));
        true
    }

    pub fn stop(&self, collector: &str) {
        self.stopped
            .get_or_create(&SampleLabels {
                collector: collector.to_string(),
            })
            .set(1);
        self.clear_window(collector);
    }

    pub fn clear_window(&self, collector: &str) {
        let labels = SampleLabels {
            collector: collector.to_string(),
        };
        self.window_partial.remove(&labels);
        self.window_start_timestamp_seconds.remove(&labels);
        self.window_end_timestamp_seconds.remove(&labels);
    }

    #[cfg(test)]
    pub fn sequence(&self, collector: &str) -> u64 {
        self.samples
            .get_or_create(&SampleLabels {
                collector: collector.to_string(),
            })
            .get()
    }
}

pub fn unix_seconds(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .expect("system clock must be after Unix epoch")
        .as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(start_seconds: u64) -> SampleWindow {
        SampleWindow {
            start: UNIX_EPOCH + Duration::from_secs(start_seconds),
            end: UNIX_EPOCH + Duration::from_millis(start_seconds * 1_000 + 1_002),
        }
    }

    fn sample(sequence: u64, start: u64) -> SampleMetadata {
        SampleMetadata::new(
            sequence,
            window(start),
            sequence == 1,
            Duration::from_secs(1),
        )
    }

    #[test]
    fn exports_sequence_and_window() {
        let mut registry = Registry::default();
        let metrics = SamplePrometheusMetrics::register(&mut registry);

        metrics.update("cha", sample(1, 100));
        // A slower scrape can see a step of two.
        metrics.update("cha", sample(3, 102));
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();

        assert!(
            text.contains("ocellus_samples_total{collector=\"cha\"} 3"),
            "{text}"
        );
        assert!(
            text.contains("ocellus_sample_window_start_timestamp_seconds{collector=\"cha\"} 102.0")
        );
        assert!(
            text.contains("ocellus_sample_window_end_timestamp_seconds{collector=\"cha\"} 103.002")
        );
    }

    #[test]
    fn ends_samples_on_the_next_boundary_at_least_half_an_interval_away() {
        let at = |milliseconds: u64| UNIX_EPOCH + Duration::from_millis(milliseconds);
        let second = Duration::from_secs(1);
        let cases = [
            (at(10_300), second, Duration::from_millis(700)),
            (at(10_500), second, Duration::from_millis(500)),
            (at(10_501), second, Duration::from_millis(1_499)),
            (at(11_000), second, second),
            // A sample that ended a little after a boundary.
            (at(11_003), second, Duration::from_millis(997)),
            (
                at(1_010),
                Duration::from_millis(250),
                Duration::from_millis(240),
            ),
            (
                at(1_130),
                Duration::from_millis(250),
                Duration::from_millis(370),
            ),
        ];

        for (now, interval, expected) in cases {
            assert_eq!(until_next_boundary(now, interval), expected, "{now:?}");
        }
        let now = at(1_700_000_000_123) + Duration::from_nanos(456);
        let until = until_next_boundary(now, second);
        assert_eq!(
            (now + until)
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
            0
        );
    }

    #[test]
    fn marks_off_grid_transitions_without_changing_their_bounds_or_cycle() {
        let interval = Duration::from_secs(1);
        for (ms, first, partial, cycle) in [
            (10_000, true, false, 11),
            (10_500, true, true, 11),
            (10_501, true, true, 12),
            (11_003, false, false, 12),
        ] {
            let start = UNIX_EPOCH + Duration::from_millis(ms);
            let target = start + until_next_boundary(start, interval);
            let window = SampleWindow {
                start,
                end: target + Duration::from_millis(2),
            };
            let sample = SampleMetadata::new(7, window, first, interval);
            assert_eq!(sample.window, window);
            assert_eq!(sample.partial, partial);
            assert_eq!(cycle_index(target, interval), cycle);
        }
    }

    #[test]
    fn indexes_samples_by_the_boundary_they_end_on() {
        let at = |milliseconds: u64| UNIX_EPOCH + Duration::from_millis(milliseconds);
        let cases = [
            (at(12_000), Duration::from_secs(1), 12),
            (at(1_763_000_004_000), Duration::from_secs(1), 1_763_000_004),
            (at(1_250), Duration::from_millis(250), 5),
            (at(1_763_000_004_000), Duration::from_secs(2), 881_500_002),
        ];

        for (boundary, interval, expected) in cases {
            assert_eq!(cycle_index(boundary, interval), expected, "{boundary:?}");
        }
    }

    #[test]
    fn gives_collectors_that_sample_to_one_boundary_the_same_index() {
        let at = |milliseconds: u64| UNIX_EPOCH + Duration::from_millis(milliseconds);
        // As the collector loop computes it from when a sample starts.
        let cycle = |started_at, interval| {
            cycle_index(
                started_at + until_next_boundary(started_at, interval),
                interval,
            )
        };
        let cases = [
            (Duration::from_secs(1), [10_501, 10_900, 11_003, 11_499], 12),
            (Duration::from_millis(250), [1_130, 1_200, 1_250, 1_374], 6),
        ];

        for (interval, starts, expected) in cases {
            for start in starts {
                assert_eq!(cycle(at(start), interval), expected, "{start} ms");
            }
        }
        let started_at = at(1_763_000_003_501) + Duration::from_nanos(7);
        assert_eq!(cycle(started_at, Duration::from_secs(1)), 1_763_000_005);
    }

    #[test]
    fn never_moves_the_sequence_backwards() {
        let mut registry = Registry::default();
        let metrics = SamplePrometheusMetrics::register(&mut registry);

        metrics.update("imc", sample(5, 100));
        metrics.update("imc", sample(4, 99));

        assert_eq!(metrics.sequence("imc"), 5);
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
        assert!(
            text.contains(
                r#"ocellus_sample_window_start_timestamp_seconds{collector="imc"} 100.0"#
            )
        );
    }
}
