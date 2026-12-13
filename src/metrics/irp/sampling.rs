//! Rotation of default IRP groups and sampling of two-counter MSR stacks.

use std::collections::BTreeMap;
use std::time::Duration;

use super::{EventMeasurement, record_events};
use crate::metrics::common::measurement_schedule;
use crate::metrics::uncore::config::ConfigBox;
use crate::metrics::uncore::skx::{UncoreScope, mask_counter};
use crate::metrics::uncore::timing::measure_units;
use crate::pmu_config::types::CounterSlot;

#[derive(Debug)]
pub(super) struct Schedule<G: 'static> {
    groups: &'static [G],
    first: usize,
}

impl<G: Copy> Schedule<G> {
    pub fn new(groups: &'static [G]) -> Self {
        Self { groups, first: 0 }
    }

    pub fn slices(&self, interval: Duration) -> impl ExactSizeIterator<Item = (G, Duration)> {
        measurement_schedule(self.groups, self.first, interval)
    }

    pub fn rotate(&mut self) {
        self.first = (self.first + 1) % self.groups.len();
    }

    #[cfg(test)]
    pub fn scheduled_groups(&self, interval: Duration) -> Vec<G> {
        self.slices(interval).map(|(group, _)| group).collect()
    }
}

pub(super) const COUNTER_COUNT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventSpec<K> {
    pub event: u8,
    pub kind: K,
    pub umask: u8,
}

impl<K> EventSpec<K> {
    pub const fn sum(kind: K, event: u8, umask: u8) -> Self {
        Self { event, kind, umask }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventGroup<K> {
    pub events: [EventSpec<K>; COUNTER_COUNT],
}

#[derive(Debug)]
pub(super) struct Package<U> {
    pub scope: UncoreScope,
    pub units: Vec<U>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct StackScope<S> {
    pub scope: UncoreScope,
    pub stack: S,
}

type StackMeasurements<S, K> = BTreeMap<StackScope<S>, BTreeMap<K, EventMeasurement>>;

impl<K: Copy + Ord> EventGroup<K> {
    pub(super) fn record(
        self,
        measurements: &mut BTreeMap<K, EventMeasurement>,
        counters: [u64; COUNTER_COUNT],
        enabled: Duration,
        running: Duration,
    ) {
        let events = self.events.into_iter().map(|event| event.kind);
        record_events(measurements, events.zip(counters), enabled, running);
    }

    fn read_stacks<S: Copy + Ord, U: ConfigBox>(
        self,
        measurements: &mut StackMeasurements<S, K>,
        units: &[(StackScope<S>, &U)],
        running: &[Duration],
        interval: Duration,
    ) -> Result<(), String> {
        assert_eq!(units.len(), running.len());
        for (&(scope, unit), &time) in units.iter().zip(running) {
            let mut counters = [0; COUNTER_COUNT];
            for (index, count) in counters.iter_mut().enumerate() {
                let raw = unit.read_slot(CounterSlot::General(index as u8))?;
                *count = mask_counter(raw, U::WIDTH);
            }
            self.record(
                measurements.entry(scope).or_default(),
                counters,
                interval,
                time,
            );
        }
        Ok(())
    }
}

impl<K: Copy + Ord> Schedule<EventGroup<K>> {
    pub async fn sample_stacks<S: Copy + Ord, U: Copy + ConfigBox, M>(
        &mut self,
        interval: Duration,
        packages: &[Package<U>],
        stack: impl Fn(U) -> S,
        reset: impl Fn(U) -> Result<(), String>,
        program: impl Fn(U, EventGroup<K>) -> Result<(), String>,
        reduce: impl Fn(StackScope<S>, &BTreeMap<K, EventMeasurement>) -> Result<M, String>,
    ) -> Result<Vec<M>, String> {
        let mut measurements = BTreeMap::new();
        // Keep the same physical order from reset through timed reads.
        let mut units = Vec::new();
        for package in packages {
            for unit in &package.units {
                units.push((
                    StackScope {
                        scope: package.scope,
                        stack: stack(*unit),
                    },
                    unit,
                ));
            }
        }
        for (group, duration) in self.slices(interval) {
            for &(_, &unit) in &units {
                reset(unit)?;
            }
            for &(_, &unit) in &units {
                program(unit, group)?;
            }
            let running = measure_units(
                &units,
                duration,
                |(_, unit)| unit.unfreeze_box(),
                |(_, unit)| unit.freeze_box(),
            )
            .await?;
            group.read_stacks(&mut measurements, &units, &running, interval)?;
        }
        self.rotate();
        measurements
            .into_iter()
            .map(|(stack, events)| reduce(stack, &events))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::pmu_config::types::ProgrammedGroup;

    const GROUPS: [EventGroup<u8>; 2] = [
        EventGroup {
            events: [EventSpec::sum(0, 0, 0), EventSpec::sum(2, 2, 0)],
        },
        EventGroup {
            events: [EventSpec::sum(1, 1, 0), EventSpec::sum(2, 2, 0)],
        },
    ];
    const SCOPE: UncoreScope = UncoreScope {
        package_id: 3,
        die_id: Some(1),
        die_group_id: None,
    };

    #[derive(Clone, Copy)]
    struct Unit<'a> {
        stack: u8,
        log: &'a RefCell<Vec<(&'static str, u8)>>,
        fail: &'a Cell<bool>,
    }

    impl Unit<'_> {
        fn action(self, action: &'static str) -> Result<(), String> {
            self.log.borrow_mut().push((action, self.stack));
            Ok(())
        }
    }

    impl ConfigBox for Unit<'_> {
        const WIDTH: u32 = 8;

        fn program_group(&self, _: &ProgrammedGroup) -> Result<(), String> {
            unreachable!("default sampling uses the generation's event group")
        }

        fn freeze_box(&self) -> Result<(), String> {
            self.action("stop")
        }

        fn unfreeze_box(&self) -> Result<(), String> {
            self.action("start")
        }

        fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
            let CounterSlot::General(index) = slot else {
                unreachable!()
            };
            self.action("read")?;
            if self.fail.get() && self.stack == 1 && index == 1 {
                return Err("late read".into());
            }
            Ok(0x100 | u64::from(self.stack + index))
        }
    }

    #[test]
    fn masks_before_accumulating_and_pairs_each_stack_with_its_own_windows() {
        let ms = Duration::from_millis;
        let first = Unit {
            stack: 7,
            log: &RefCell::default(),
            fail: &Cell::new(false),
        };
        let second = Unit { stack: 1, ..first };
        let a = StackScope {
            scope: SCOPE,
            stack: first.stack,
        };
        let b = StackScope {
            scope: SCOPE,
            stack: second.stack,
        };
        let units = [(a, &first), (b, &second)];
        let mut measurements = BTreeMap::new();
        for (group, times) in GROUPS.into_iter().zip([[ms(20), ms(30)], [ms(60), ms(10)]]) {
            group
                .read_stacks(&mut measurements, &units, &times, ms(100))
                .unwrap();
        }
        assert_eq!(measurements[&a][&0].rate(), 350.0);
        assert_eq!(measurements[&a][&2].rate(), 200.0);
        assert_eq!(measurements[&b][&1].rate(), 100.0);
        assert_eq!(measurements[&b][&2].rate(), 100.0);
        assert_eq!(measurements[&b][&2].scaled(), 10.0);
    }

    #[tokio::test]
    async fn samples_in_physical_order_and_rotates_only_after_all_reads() {
        let log = RefCell::default();
        let fail = Cell::new(true);
        let packages = [Package {
            scope: SCOPE,
            units: vec![
                Unit {
                    stack: 7,
                    log: &log,
                    fail: &fail,
                },
                Unit {
                    stack: 1,
                    log: &log,
                    fail: &fail,
                },
            ],
        }];
        let mut schedule = Schedule::new(&GROUPS);
        let interval = Duration::from_millis(1);
        for failed in [true, false] {
            fail.set(failed);
            log.borrow_mut().clear();
            let result = schedule
                .sample_stacks(
                    interval,
                    &packages,
                    |unit| unit.stack,
                    |unit| unit.action("reset"),
                    |unit, group| {
                        unit.action(if group.events[0].kind == 0 {
                            "first"
                        } else {
                            "second"
                        })
                    },
                    |scope, events| Ok((scope.stack, events[&2].value)),
                )
                .await;
            let expected = [
                ("reset", 7),
                ("reset", 1),
                ("first", 7),
                ("first", 1),
                ("start", 7),
                ("start", 1),
                ("stop", 7),
                ("stop", 1),
                ("read", 7),
                ("read", 7),
                ("read", 1),
                ("read", 1),
            ];
            assert_eq!(&log.borrow()[..expected.len()], &expected);
            if failed {
                assert_eq!(result.unwrap_err(), "late read");
                assert_eq!(schedule.scheduled_groups(interval), GROUPS);
            } else {
                assert_eq!(result.unwrap(), [(1, 4), (7, 16)]);
                assert_eq!(log.borrow()[expected.len() + 2], ("second", 7));
                assert_eq!(schedule.scheduled_groups(interval), [GROUPS[1], GROUPS[0]]);
            }
        }
    }
}
