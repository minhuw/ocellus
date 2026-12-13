//! Timing and synchronous cleanup of one slice of physical PMU units.

use std::ops::Range;
use std::time::{Duration, Instant};

/// Start in input order, dwell once, then freeze in the same order. Each
/// interval starts just after that unit's unfreeze and ends just before its
/// freeze. The returned durations have the same order as `units`.
pub(crate) async fn measure_units<T>(
    units: &[T],
    duration: Duration,
    unfreeze: impl FnMut(&T) -> Result<(), String>,
    freeze: impl FnMut(&T) -> Result<(), String>,
) -> Result<Vec<Duration>, String> {
    measure_with_clock(
        units,
        duration,
        unfreeze,
        freeze,
        Instant::now,
        tokio::time::sleep,
    )
    .await
}

async fn measure_with_clock<T, S: Future<Output = ()>>(
    units: &[T],
    duration: Duration,
    mut unfreeze: impl FnMut(&T) -> Result<(), String>,
    freeze: impl FnMut(&T) -> Result<(), String>,
    now: impl Fn() -> Instant,
    sleep: impl FnOnce(Duration) -> S,
) -> Result<Vec<Duration>, String> {
    let mut starts = Vec::with_capacity(units.len());
    let mut running = Vec::with_capacity(units.len());
    let mut guard = ActiveUnits {
        units,
        active: 0..0,
        freeze,
    };
    for (index, unit) in units.iter().enumerate() {
        // A failed write may still have reached the device.
        guard.active.end = index + 1;
        if let Err(error) = unfreeze(unit) {
            return Err(guard.cleanup(format!("unfreeze unit {index}: {error}")));
        }
        starts.push(now());
    }

    sleep(duration).await;
    for (index, start) in starts.into_iter().enumerate() {
        let end = now();
        if let Err(error) = (guard.freeze)(&units[index]) {
            return Err(guard.cleanup(format!("freeze unit {index}: {error}")));
        }
        guard.active.start = index + 1;
        running.push(end.duration_since(start));
    }
    Ok(running)
}

/// Starts grow the active prefix and successful freezes consume its front.
/// Draining the range also disarms Drop after an explicit cleanup.
struct ActiveUnits<'a, T, F: FnMut(&T) -> Result<(), String>> {
    units: &'a [T],
    active: Range<usize>,
    freeze: F,
}

impl<T, F: FnMut(&T) -> Result<(), String>> ActiveUnits<'_, T, F> {
    fn cleanup(&mut self, mut error: String) -> String {
        for index in self.active.by_ref() {
            if let Err(failure) = (self.freeze)(&self.units[index]) {
                error.push_str(&format!("; cleanup freeze unit {index}: {failure}"));
            }
        }
        error
    }
}

impl<T, F: FnMut(&T) -> Result<(), String>> Drop for ActiveUnits<'_, T, F> {
    fn drop(&mut self) {
        if !self.active.is_empty() {
            let failures = self.cleanup(String::new());
            if !failures.is_empty() {
                eprintln!("ocellus: PMU slice cancelled{failures}");
            }
        }
    }
}

/// Mean enabled seconds of just the units in a scope, without rounding
/// fractional nanoseconds back to a `Duration`.
pub(crate) fn mean_seconds(durations: impl IntoIterator<Item = Duration>) -> f64 {
    crate::metrics::common::average_f64(durations.into_iter().map(|d| d.as_secs_f64()))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::task::{Context, Poll, Waker};

    use super::*;

    #[tokio::test]
    async fn brackets_each_unit_and_sleeps_once_after_all_starts() {
        let origin = Instant::now();
        let elapsed = Cell::new(0);
        let advance = |ms| elapsed.set(elapsed.get() + ms);
        let ms = Duration::from_millis;
        let running = measure_with_clock(
            &[(30, 7), (2, 13), (3, 50)],
            ms(100),
            |&(start, _)| {
                advance(start);
                Ok(())
            },
            |&(_, stop)| {
                advance(stop);
                Ok(())
            },
            || origin + ms(elapsed.get()),
            |duration| {
                assert_eq!(elapsed.get(), 35);
                assert_eq!(duration, ms(100));
                advance(100);
                std::future::ready(())
            },
        )
        .await
        .unwrap();
        assert_eq!(running, [ms(105), ms(110), ms(120)]);
        assert_eq!(elapsed.get(), 205);
        assert!((mean_seconds(running[1..].iter().copied()) - 0.115).abs() < f64::EPSILON);
        assert_eq!(
            mean_seconds([Duration::ZERO, Duration::from_nanos(1)]),
            0.5e-9
        );
        assert_eq!(mean_seconds([]), 0.0);
    }

    #[tokio::test]
    async fn cleans_up_uncertain_start_and_reports_all_errors() {
        let mut frozen = Vec::new();
        let error = measure_units(
            &[0, 1, 2, 3],
            Duration::MAX,
            |&unit| {
                if unit == 2 {
                    Err("start".into())
                } else {
                    Ok(())
                }
            },
            |&unit| {
                frozen.push(unit);
                Err(format!("stop {unit}"))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(frozen, [0, 1, 2]);
        assert_eq!(
            error,
            "unfreeze unit 2: start; cleanup freeze unit 0: stop 0; cleanup freeze unit 1: stop 1; cleanup freeze unit 2: stop 2"
        );
    }

    #[tokio::test]
    async fn freeze_failure_retries_only_uncertain_and_remaining_units() {
        let mut frozen = Vec::new();
        let error = measure_units(
            &[0, 1, 2, 3],
            Duration::ZERO,
            |_| Ok(()),
            |&unit| {
                frozen.push(unit);
                match unit {
                    1 if frozen.len() == 2 => Err("initial".into()),
                    2 => Err("cleanup".into()),
                    _ => Ok(()),
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(frozen, [0, 1, 1, 2, 3]);
        assert_eq!(
            error,
            "freeze unit 1: initial; cleanup freeze unit 2: cleanup"
        );
    }

    #[tokio::test]
    async fn dropping_the_dwell_freezes_every_unit_even_after_an_error() {
        let frozen = RefCell::new(Vec::new());
        let mut future = Box::pin(measure_units(
            &[2, 4, 6],
            Duration::from_secs(3600),
            |_| Ok(()),
            |&unit| {
                frozen.borrow_mut().push(unit);
                if unit == 2 {
                    Err("busy".into())
                } else {
                    Ok(())
                }
            },
        ));
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(future.as_mut().poll(&mut context), Poll::Pending);
        assert!(frozen.borrow().is_empty());
        drop(future);
        assert_eq!(frozen.into_inner(), [2, 4, 6]);
    }
}
