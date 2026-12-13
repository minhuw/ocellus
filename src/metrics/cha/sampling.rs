//! Spatial and temporal sampling shared by the CHA and CBo event tables.

use std::time::Duration;

use super::{CHA_COUNTER_COUNT, ChaEventMeasurement, ChaMultiplexMode};
use crate::metrics::common::{events_per_second, measurement_positions, ratio_f64};
use crate::metrics::uncore::config::ConfigBox;
use crate::metrics::uncore::skx::mask_counter;
use crate::metrics::uncore::timing::measure_units;
use crate::pmu_config::types::CounterSlot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MeasurementSlice<G> {
    pub duration: Duration,
    pub groups: [Option<G>; CHA_COUNTER_COUNT],
    pub partition_offset: usize,
    pub partition_width: usize,
}

fn validate_partitions<S: std::fmt::Debug>(
    partitions: usize,
    unit_name: &str,
    packages: impl IntoIterator<Item = (S, usize)>,
) -> Result<(), String> {
    if !(1..=CHA_COUNTER_COUNT).contains(&partitions) {
        return Err(format!(
            "CHA spatial partitions must be between 1 and {CHA_COUNTER_COUNT}"
        ));
    }
    for (scope, count) in packages {
        if partitions > count {
            return Err(format!(
                "CHA spatial partitions ({partitions}) exceed discovered {unit_name} units ({count}) for package {scope:?}"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(super) struct SamplingPhase {
    pub mode: ChaMultiplexMode,
    next_group: usize,
    next_partition_offset: usize,
}

impl SamplingPhase {
    pub fn set_mode<S: std::fmt::Debug>(
        &mut self,
        mode: ChaMultiplexMode,
        collector: impl std::fmt::Display,
        unit_name: &str,
        packages: impl IntoIterator<Item = (S, usize)>,
    ) {
        self.mode = match validate_partitions(mode.partitions(), unit_name, packages) {
            Ok(()) => mode,
            Err(error) => {
                eprintln!("ocellus: disabling {collector} spatial multiplexing: {error}");
                ChaMultiplexMode::Temporal
            }
        };
    }

    pub fn restart_groups(&mut self) {
        self.next_group = 0;
    }

    /// Commit one successful sample. Groups advance by one batch, while
    /// physical units rotate once per slice, including repeated rounds.
    pub fn advance(&mut self, group_count: usize, measured_slices: usize) {
        self.next_group = (self.next_group + self.mode.partitions()) % group_count;
        self.next_partition_offset = self.next_partition_offset.wrapping_add(measured_slices);
    }

    pub fn schedule<G: Copy>(&self, groups: &[G], interval: Duration) -> Vec<MeasurementSlice<G>> {
        let partitions = self.mode.partitions();
        let per_round = groups.len().div_ceil(partitions);
        measurement_positions(per_round, 0, interval)
            .enumerate()
            .map(|(index, (batch, duration))| {
                let first = batch * partitions;
                MeasurementSlice {
                    duration,
                    groups: std::array::from_fn(|partition| {
                        let offset = first + partition;
                        (partition < partitions && offset < groups.len())
                            .then(|| groups[(self.next_group + offset) % groups.len()])
                    }),
                    partition_offset: self.next_partition_offset.wrapping_add(index),
                    partition_width: partitions,
                }
            })
            .collect()
    }
}

impl<G: Copy> MeasurementSlice<G> {
    pub fn partition(&self, unit_index: usize, unit_count: usize) -> usize {
        let rotated = (unit_index + self.partition_offset % unit_count) % unit_count;
        rotated * self.partition_width / unit_count
    }

    /// Keep the same ordered list through programming, activation and reads.
    /// A short final slice leaves some spatial partitions unused.
    pub async fn measure<'a, S: Copy, U: ConfigBox + Copy + 'a>(
        &self,
        packages: impl Iterator<Item = (S, &'a [U])>,
        reset: impl Fn(U) -> Result<(), String>,
        program: impl Fn(U, G) -> Result<(), String>,
    ) -> Result<Vec<Partition<S, G>>, String> {
        let mut partitions = Vec::new();
        let mut targets = Vec::new();
        for (scope, units) in packages {
            let indices = self.groups.map(|group| {
                group.map(|group| {
                    let index = partitions.len();
                    partitions.push(Partition::new(scope, group, units.len()));
                    index
                })
            });
            for (index, &unit) in units.iter().enumerate() {
                if let Some(partition) = indices[self.partition(index, units.len())] {
                    targets.push((unit, partition));
                }
            }
        }
        for &(unit, _) in &targets {
            reset(unit)?;
        }
        for &(unit, index) in &targets {
            program(unit, partitions[index].group)?;
        }
        let times = measure_units(
            &targets,
            self.duration,
            |(unit, _)| unit.unfreeze_box(),
            |(unit, _)| unit.freeze_box(),
        )
        .await?;
        for ((unit, index), running) in targets.into_iter().zip(times) {
            let mut counters = [0; CHA_COUNTER_COUNT];
            for (slot, count) in counters.iter_mut().enumerate() {
                let raw = unit.read_slot(CounterSlot::General(slot as u8))?;
                *count = mask_counter(raw, U::WIDTH);
            }
            partitions[index].add(counters, running);
        }
        Ok(partitions)
    }
}

/// One scope and group in a slice. Each unit contributes its own rate.
#[derive(Debug)]
pub(super) struct Partition<S, G> {
    pub scope: S,
    pub group: G,
    represented: usize,
    pub participants: usize,
    pub unit_seconds: f64,
    rates: [f64; CHA_COUNTER_COUNT],
}

impl<S, G> Partition<S, G> {
    pub fn new(scope: S, group: G, represented: usize) -> Self {
        Self {
            scope,
            group,
            represented,
            participants: 0,
            unit_seconds: 0.0,
            rates: [0.0; CHA_COUNTER_COUNT],
        }
    }

    pub fn add(&mut self, counters: [u64; CHA_COUNTER_COUNT], running: Duration) {
        self.participants += 1;
        self.unit_seconds += running.as_secs_f64();
        for (rate, count) in self.rates.iter_mut().zip(counters) {
            *rate += events_per_second(count, running);
        }
    }

    pub fn measurement(&self, slot: usize, clockticks: bool) -> ChaEventMeasurement {
        // A clock is averaged across participants. Other counters estimate
        // the sum over the represented units. Weight repeated observations
        // by this slice's mean enabled time, including when partitions rotate.
        let running_seconds = ratio_f64(self.unit_seconds, self.participants as f64);
        let mean_rate = ratio_f64(self.rates[slot], self.participants as f64);
        let rate = if clockticks {
            mean_rate
        } else {
            mean_rate * self.represented as f64
        };
        ChaEventMeasurement {
            running_seconds,
            represented_unit_count: self.represented as u64,
            value: rate * running_seconds,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::pmu_config::types::ProgrammedGroup;

    #[derive(Clone, Copy)]
    struct Unit<'a> {
        id: usize,
        log: &'a RefCell<Vec<String>>,
        failure: &'a str,
    }

    impl Unit<'_> {
        fn action(self, action: &str) -> Result<(), String> {
            let entry = format!("{action} {}", self.id);
            self.log.borrow_mut().push(entry.clone());
            if entry == self.failure {
                Err(entry)
            } else {
                Ok(())
            }
        }
    }

    impl ConfigBox for Unit<'_> {
        const WIDTH: u32 = 44;

        fn program_group(&self, _: &ProgrammedGroup) -> Result<(), String> {
            unreachable!()
        }

        fn unfreeze_box(&self) -> Result<(), String> {
            self.action("start")
        }

        fn freeze_box(&self) -> Result<(), String> {
            self.action("freeze")
        }

        fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
            self.action(&format!("read{}", slot.label()))?;
            Ok(1 << 44)
        }
    }

    #[test]
    fn partition_limits_apply_to_each_scope_in_discovery_order() {
        let layout = [(8, 7), (3, 4)];
        for width in [0, 5, usize::MAX] {
            assert_eq!(
                validate_partitions(width, "CHA", layout),
                Err("CHA spatial partitions must be between 1 and 4".into())
            );
        }
        for width in 1..=4 {
            assert_eq!(validate_partitions(width, "CHA", layout), Ok(()));
        }
        for unit in ["CBo", "CHA"] {
            for (width, count) in [(1, 0), (4, 3)] {
                assert_eq!(
                    validate_partitions(width, unit, [(8, 7), (3, count), (1, 0)]),
                    Err(format!(
                        "CHA spatial partitions ({width}) exceed discovered {unit} units ({count}) for package 3"
                    ))
                );
            }
        }
    }

    #[test]
    fn partial_batches_repeat_while_partition_offsets_keep_advancing() {
        let mut phase = SamplingPhase {
            mode: ChaMultiplexMode::spatial(2),
            next_group: 4,
            next_partition_offset: usize::MAX,
        };
        let slices = phase.schedule(&[0, 1, 2, 3, 4], Duration::from_nanos(300_000_004));
        let batches = [
            [Some(4), Some(0), None, None],
            [Some(1), Some(2), None, None],
            [Some(3), None, None, None],
        ];
        assert_eq!(slices.len(), 6);
        for (index, slice) in slices.iter().enumerate() {
            assert_eq!(slice.groups, batches[index % 3]);
            assert_eq!(slice.duration, Duration::from_nanos(50_000_001));
            assert_eq!(slice.partition_width, 2);
            assert_eq!(slice.partition_offset, index.wrapping_sub(1));
        }

        // usize::MAX is a multiple of five on x86_64. Adding a nonzero unit
        // index before reducing the offset would overflow or skip a unit.
        let positions = |slice: &MeasurementSlice<i32>, count| {
            (0..count)
                .map(|i| slice.partition(i, count))
                .collect::<Vec<_>>()
        };
        assert_eq!(positions(&slices[0], 5), [0, 0, 0, 1, 1]);
        assert_eq!(positions(&slices[0], 7), [0, 0, 0, 1, 1, 1, 0]);
        phase.advance(5, slices.len());
        let next = phase.schedule(&[0, 1, 2, 3, 4], Duration::ZERO);
        assert_eq!(next[0].groups, [Some(1), Some(2), None, None]);
        assert_eq!(next[0].partition_offset, 5);
        assert_eq!(positions(&next[0], 5), [0, 0, 0, 1, 1]);
        assert_eq!(positions(&next[0], 7), [1, 1, 0, 0, 0, 0, 1]);
    }

    #[tokio::test]
    async fn short_rotated_slice_touches_only_participants_and_stops_before_reads() {
        let phase = SamplingPhase {
            mode: ChaMultiplexMode::spatial(2),
            ..Default::default()
        };
        let slices = phase.schedule(&[0, 1, 2], Duration::ZERO);
        let slice = &slices[1];
        for failure in ["", "start 1", "freeze 1", "read1 0"] {
            let log = RefCell::new(Vec::new());
            let units = [0, 1, 2, 3, 4].map(|id| Unit {
                id,
                log: &log,
                failure,
            });
            let result = slice
                .measure(
                    std::iter::once((7, units.as_slice())),
                    |unit| unit.action("reset"),
                    |unit, group| {
                        assert_eq!(group, 2);
                        unit.action("program")
                    },
                )
                .await;
            let log = log.into_inner();
            assert_eq!(
                &log[..6],
                [
                    "reset 0",
                    "reset 1",
                    "reset 4",
                    "program 0",
                    "program 1",
                    "program 4"
                ]
            );
            let actions = &log[6..];
            if failure.is_empty() {
                let partitions = result.unwrap();
                assert_eq!(partitions.len(), 1);
                assert_eq!(partitions[0].scope, 7);
                assert_eq!(partitions[0].participants, 3);
                assert_eq!(partitions[0].rates, [0.0; 4]);
                assert_eq!(
                    &actions[6..],
                    [
                        "read0 0", "read1 0", "read2 0", "read3 0", "read0 1", "read1 1",
                        "read2 1", "read3 1", "read0 4", "read1 4", "read2 4", "read3 4",
                    ]
                );
            } else {
                let error = result.unwrap_err();
                assert!(error.contains(failure), "{error}");
                if failure == "freeze 1" {
                    assert!(error.contains("cleanup freeze unit 1"), "{error}");
                }
            }
            match failure {
                "start 1" => assert_eq!(actions, ["start 0", "start 1", "freeze 0", "freeze 1"]),
                "freeze 1" => assert_eq!(
                    actions,
                    [
                        "start 0", "start 1", "start 4", "freeze 0", "freeze 1", "freeze 1",
                        "freeze 4"
                    ]
                ),
                _ => assert_eq!(
                    &actions[..6],
                    [
                        "start 0", "start 1", "start 4", "freeze 0", "freeze 1", "freeze 4"
                    ]
                ),
            }
        }
    }

    #[tokio::test]
    async fn cancelling_a_default_slice_freezes_every_participant_despite_cleanup_failure() {
        let log = RefCell::new(Vec::new());
        let units = [0, 1, 2].map(|id| Unit {
            id,
            log: &log,
            failure: "freeze 1",
        });
        let slice = SamplingPhase::default().schedule(&[0], Duration::from_millis(100))[0];
        let mut future = Box::pin(slice.measure(
            std::iter::once((7, units.as_slice())),
            |_| Ok(()),
            |_, _| Ok(()),
        ));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
        drop(future);
        assert_eq!(
            log.into_inner(),
            [
                "start 0", "start 1", "start 2", "freeze 0", "freeze 1", "freeze 2"
            ]
        );
    }
}
