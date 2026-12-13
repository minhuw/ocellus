//! Free-running PCIe counters are read one direction at a time, in stack order.

use std::time::Instant;

use super::IIO_COUNTER_COUNT;
use crate::metal::msr::Msr;
use crate::metrics::common::events_per_second_f64;
use crate::metrics::uncore::config::{ConfigBox, ConfigTopology};
use crate::metrics::uncore::skx::{UncoreScope, mask_counter, wrapping_delta};
use crate::pmu_config::types::{BoxType, CountAccumulator, PmuConfig};

type Reading = (Instant, Vec<u64>);

#[derive(Debug)]
pub(super) struct IioFreeRunningCounters {
    pub cpu: u32,
    pub previous: Option<Reading>,
}

impl IioFreeRunningCounters {
    pub fn new(cpu: u32) -> Self {
        Self {
            cpu,
            previous: None,
        }
    }
}

/// The free-running counters keep counting across config changes. Only an
/// accepted config (including restored defaults) starts a new PCIe window.
pub(super) fn set_config<'a, U: ConfigBox + Copy>(
    topology: &ConfigTopology<U>,
    active: &mut Option<CountAccumulator>,
    config: Option<PmuConfig>,
    counters: impl Iterator<Item = &'a mut IioFreeRunningCounters>,
) -> Result<(), String> {
    *active = topology.prepare_config(config, BoxType::Iio, IIO_COUNTER_COUNT, "stack")?;
    discard_readings(counters);
    Ok(())
}

pub(super) fn discard_readings<'a>(counters: impl Iterator<Item = &'a mut IioFreeRunningCounters>) {
    for counter in counters {
        counter.previous = None;
    }
}

pub(super) struct PcieCounters<S, P, const DIRECTIONS: usize> {
    pub ports_per_stack: usize,
    pub width: u32,
    pub bytes_per_count: f64,
    pub offsets: [fn(S, usize) -> u64; DIRECTIONS],
    pub port: fn(UncoreScope, S, u32, [f64; DIRECTIONS]) -> P,
}

impl<S: Copy, P, const DIRECTIONS: usize> PcieCounters<S, P, DIRECTIONS> {
    pub fn read(
        &self,
        stacks: &[S],
        mut read: impl FnMut(u64) -> Result<u64, String>,
    ) -> Result<Vec<u64>, String> {
        let mut values = Vec::with_capacity(stacks.len() * self.ports_per_stack * DIRECTIONS);
        for offset in self.offsets {
            for &stack in stacks {
                for port in 0..self.ports_per_stack {
                    values.push(mask_counter(read(offset(stack, port))?, self.width));
                }
            }
        }
        Ok(values)
    }

    pub fn sample(
        &self,
        counters: &mut IioFreeRunningCounters,
        scope: UncoreScope,
        stacks: &[S],
    ) -> Result<Vec<P>, String> {
        let start = Instant::now();
        let values = self.read(stacks, |address| {
            Msr::open_readonly(counters.cpu)?.read(address)
        })?;
        self.advance(counters, scope, stacks, (start, values))
    }

    pub fn advance(
        &self,
        counters: &mut IioFreeRunningCounters,
        scope: UncoreScope,
        stacks: &[S],
        current: Reading,
    ) -> Result<Vec<P>, String> {
        let ports = match &counters.previous {
            Some(previous) => self.metrics(scope, stacks, previous, &current),
            None => Ok(Vec::new()),
        };
        counters.previous = Some(current);
        ports
    }

    pub fn metrics(
        &self,
        scope: UncoreScope,
        stacks: &[S],
        previous: &Reading,
        current: &Reading,
    ) -> Result<Vec<P>, String> {
        let port_count = stacks.len() * self.ports_per_stack;
        let expected = port_count * DIRECTIONS;
        if previous.1.len() != expected || current.1.len() != expected {
            return Err("IIO PCIe reading length does not match counter count".to_string());
        }
        let elapsed = current
            .0
            .checked_duration_since(previous.0)
            .ok_or_else(|| "IIO PCIe sample timestamp moved backwards".to_string())?;
        if elapsed.is_zero() {
            return Err("IIO PCIe sample elapsed time is zero".to_string());
        }

        let mut ports = Vec::with_capacity(port_count);
        for &stack in stacks {
            for port in 0..self.ports_per_stack {
                let rates = std::array::from_fn(|direction| {
                    let index = direction * port_count + ports.len();
                    let delta = wrapping_delta(previous.1[index], current.1[index], self.width);
                    events_per_second_f64(delta as f64 * self.bytes_per_count, elapsed)
                });
                ports.push((self.port)(scope, stack, port as u32, rates));
            }
        }
        Ok(ports)
    }
}
