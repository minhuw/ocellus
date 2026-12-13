//! ICX and SPR/EMR sum two occupancy slots per queue on each channel.
//! Their event selectors and channel programming remain architecture-specific.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::ScopeGauges;
use super::control::imc_control;
use super::measurement::{
    Aggregate, ChannelReading, EventMeasurement, record_channel, required_measurement,
};
pub(super) use crate::metrics::common::measurement_schedule as schedule;
use crate::metrics::common::topology_label;
use crate::metrics::uncore::config::{self, ConfigBox};
use crate::metrics::uncore::skx::UncoreScope;
use crate::metrics::uncore::timing::measure_units;
use crate::pmu_config::types::{BoxType, CounterSlot, PmuConfig};

pub(super) const COUNTER_COUNT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind {
    Activate,
    PageMissPrecharge,
    ReadCas,
    ReadInsert,
    ReadOccupancy,
    WriteCas,
    WriteInsert,
    WriteOccupancy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventSpec {
    pub(super) event: u8,
    pub(super) kind: Option<EventKind>,
    pub(super) umask: u8,
}

impl EventSpec {
    pub const fn sum(kind: EventKind, event: u8, umask: u8) -> Self {
        Self {
            event,
            kind: Some(kind),
            umask,
        }
    }

    pub const fn disabled() -> Self {
        Self {
            event: 0,
            kind: None,
            umask: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EventGroup {
    pub events: [EventSpec; COUNTER_COUNT],
}

impl EventGroup {
    pub fn slots(self) -> [(Option<EventKind>, Aggregate); COUNTER_COUNT] {
        self.events.map(|event| (event.kind, Aggregate::Sum))
    }
}

pub(super) fn check_config(
    config: &PmuConfig,
    units: &BTreeMap<u16, BTreeSet<u16>>,
) -> Result<(), String> {
    config::check_config(config, BoxType::Imc, units, COUNTER_COUNT, true)?;
    for group in &config.program.groups {
        for counter in &group.counters {
            imc_control(counter.control)?;
        }
    }
    Ok(())
}

pub(super) trait Channel: ConfigBox {
    fn scope(&self) -> UncoreScope;
    fn freeze_and_reset(&self) -> Result<(), String>;
    fn program(&self, group: EventGroup) -> Result<(), String>;
}

pub(super) async fn sample<C: Channel>(
    channels: &[C],
    groups: &[EventGroup],
    next_group: &mut usize,
    interval: Duration,
) -> Result<Metrics<ScopeMetrics>, String> {
    let mut measurements = BTreeMap::new();
    for (group, duration) in schedule(groups, *next_group, interval) {
        for channel in channels {
            channel.freeze_and_reset()?;
        }
        for channel in channels {
            channel.program(group)?;
        }
        let running = measure_units(channels, duration, C::unfreeze_box, C::freeze_box).await?;
        for (index, (channel, time)) in channels.iter().zip(running).enumerate() {
            let mut counters = [0; COUNTER_COUNT];
            for (slot, count) in counters.iter_mut().enumerate() {
                *count = channel.read_slot(CounterSlot::General(slot as u8))?;
            }
            let ticks = channel.read_slot(CounterSlot::Fixed)?;
            record_channel(
                measurements.entry(channel.scope()).or_default(),
                index,
                group.slots(),
                ChannelReading { counters, ticks },
                time,
            );
        }
    }
    *next_group = (*next_group + 1) % groups.len();
    Metrics::from_measurements(measurements)
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ScopeMetrics {
    #[serde(flatten)]
    pub scope: UncoreScope,
    pub activate_commands_per_second: f64,
    pub frequency_hz: f64,
    pub page_miss_precharge_commands_per_second: f64,
    pub read_cas_commands_per_second: f64,
    pub read_bytes_per_second: f64,
    pub rpq_residency_seconds: f64,
    pub rpq_occupancy_entries: f64,
    pub write_cas_commands_per_second: f64,
    pub write_bytes_per_second: f64,
    pub wpq_residency_seconds: f64,
    pub wpq_occupancy_entries: f64,
}

impl ScopeMetrics {
    pub(super) fn from_measurements(
        scope: UncoreScope,
        measurements: &BTreeMap<EventKind, EventMeasurement>,
    ) -> Result<Self, String> {
        let read_insert = required_measurement(measurements, EventKind::ReadInsert)?;
        let write_insert = required_measurement(measurements, EventKind::WriteInsert)?;
        let read_occupancy = required_measurement(measurements, EventKind::ReadOccupancy)?;
        let write_occupancy = required_measurement(measurements, EventKind::WriteOccupancy)?;
        let activate = required_measurement(measurements, EventKind::Activate)?;
        let page_miss_precharge = required_measurement(measurements, EventKind::PageMissPrecharge)?;
        let read_cas = required_measurement(measurements, EventKind::ReadCas)?;
        let write_cas = required_measurement(measurements, EventKind::WriteCas)?;

        Ok(Self {
            scope,
            activate_commands_per_second: activate.rate(),
            frequency_hz: read_insert.frequency_hz(),
            page_miss_precharge_commands_per_second: page_miss_precharge.rate(),
            read_cas_commands_per_second: read_cas.rate(),
            read_bytes_per_second: read_cas.bytes_per_second(),
            rpq_residency_seconds: read_occupancy.residency_seconds(read_insert),
            rpq_occupancy_entries: read_occupancy.per_cycle(),
            write_cas_commands_per_second: write_cas.rate(),
            write_bytes_per_second: write_cas.bytes_per_second(),
            wpq_residency_seconds: write_occupancy.residency_seconds(write_insert),
            wpq_occupancy_entries: write_occupancy.per_cycle(),
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Metrics<S> {
    pub scopes: Vec<S>,
}

impl Metrics<ScopeMetrics> {
    pub(super) fn from_measurements(
        measurements: BTreeMap<UncoreScope, BTreeMap<EventKind, EventMeasurement>>,
    ) -> Result<Self, String> {
        let mut scopes = Vec::with_capacity(measurements.len());
        for (scope, events) in measurements {
            scopes.push(ScopeMetrics::from_measurements(scope, &events)?);
        }
        Ok(Self { scopes })
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(super) struct ScopeLabels {
    die: String,
    die_group: String,
    package: String,
}

impl ScopeGauges<ScopeLabels> {
    pub(super) fn update(&self, metrics: Metrics<ScopeMetrics>) {
        for scope in metrics.scopes {
            let labels = ScopeLabels {
                die: topology_label(scope.scope.die_id),
                die_group: topology_label(scope.scope.die_group_id),
                package: scope.scope.package_id.to_string(),
            };
            self.activate_commands_per_second
                .get_or_create(&labels)
                .set(scope.activate_commands_per_second);
            self.frequency_hz
                .get_or_create(&labels)
                .set(scope.frequency_hz);
            self.page_miss_precharge_commands_per_second
                .get_or_create(&labels)
                .set(scope.page_miss_precharge_commands_per_second);
            self.read_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.read_cas_commands_per_second);
            self.read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.read_bytes_per_second);
            self.rpq_residency_seconds
                .get_or_create(&labels)
                .set(scope.rpq_residency_seconds);
            self.rpq_occupancy_entries
                .get_or_create(&labels)
                .set(scope.rpq_occupancy_entries);
            self.write_cas_commands_per_second
                .get_or_create(&labels)
                .set(scope.write_cas_commands_per_second);
            self.write_bytes_per_second
                .get_or_create(&labels)
                .set(scope.write_bytes_per_second);
            self.wpq_residency_seconds
                .get_or_create(&labels)
                .set(scope.wpq_residency_seconds);
            self.wpq_occupancy_entries
                .get_or_create(&labels)
                .set(scope.wpq_occupancy_entries);
        }
    }
}

#[cfg(test)]
mod tests {
    use prometheus_client::registry::Registry;

    use super::*;
    use crate::metrics::imc::{icx, spr};

    #[test]
    fn schedules_complete_rotated_rounds_with_bounded_slices() {
        for groups in [icx::ICX_IMC_EVENT_GROUPS, spr::SPR_EMR_IMC_EVENT_GROUPS] {
            let slices = schedule(&groups, 2, Duration::from_millis(450));
            assert_eq!(
                slices.collect::<Vec<_>>(),
                [2, 0, 1, 2, 0, 1].map(|i| (groups[i], Duration::from_millis(75)))
            );
        }
    }

    fn project(groups: [EventGroup; 3]) -> Metrics<ScopeMetrics> {
        let mut measurements = BTreeMap::new();
        for (die_id, ticks, ms) in [(None, 8, 400), (Some(1), 32, 800)] {
            let scope = UncoreScope {
                die_id,
                die_group_id: Some(2),
                package_id: 7,
            };
            let readings = [[1, 1, 3, 2], [2, 1, 3, 5], [7, 9, 0, 0]];
            for (group, counters) in groups.into_iter().zip(readings) {
                record_channel(
                    measurements.entry(scope).or_default(),
                    0,
                    group.slots(),
                    ChannelReading { counters, ticks },
                    Duration::from_millis(ms),
                );
            }
        }
        Metrics::from_measurements(measurements).unwrap()
    }

    #[test]
    fn exports_the_same_fractional_rates_and_queues_per_scope() {
        let mut icx = Registry::default();
        let mut spr = Registry::default();
        icx::IcxImcPrometheusMetrics::register(&mut icx).update(project(icx::ICX_IMC_EVENT_GROUPS));
        spr::SprImcPrometheusMetrics::register(&mut spr)
            .update(project(spr::SPR_EMR_IMC_EVENT_GROUPS));

        for (registry, description) in [
            (icx, "including both occupancy counters per channel"),
            (
                spr,
                "across both pseudo-channels of every channel in this scope",
            ),
        ] {
            let mut text = String::new();
            prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
            assert_eq!(text.matches(description).count(), 4);
            for (name, values) in [
                ("activate_commands_per_second", [17.5, 8.75]),
                ("frequency_hz", [20.0, 40.0]),
                ("page_miss_precharge_commands_per_second", [22.5, 11.25]),
                ("read_cas_commands_per_second", [7.5, 3.75]),
                ("read_bytes_per_second", [480.0, 240.0]),
                ("rpq_residency_seconds", [0.05, 0.025]),
                ("rpq_occupancy_entries", [0.25, 0.0625]),
                ("write_cas_commands_per_second", [12.5, 6.25]),
                ("write_bytes_per_second", [800.0, 400.0]),
                ("wpq_residency_seconds", [0.25, 0.125]),
                ("wpq_occupancy_entries", [0.625, 0.15625]),
            ] {
                for (die, expected) in ["unknown", "1"].into_iter().zip(values) {
                    let key =
                        format!(r#"ocellus_imc_{name}{{die="{die}",die_group="2",package="7"}} "#);
                    let value = text
                        .lines()
                        .find_map(|line| line.strip_prefix(&key))
                        .unwrap_or_else(|| panic!("missing {key}"));
                    assert_eq!(value.parse::<f64>().unwrap(), expected, "{key}");
                }
            }
        }
    }
}
