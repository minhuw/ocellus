//! SNB through SKX sample PCLK with core occupancy, then rotate the other groups.

use std::collections::BTreeMap;
use std::time::Duration;

use prometheus_client::registry::{Metric, Registry};

use super::{
    FREQUENCY_HELP, PcuClockMetrics, PcuCoreCState, PcuCoreCStateMetrics, PcuCycleRatioMetrics,
    PcuFamily, PcuFrequencyLimitMetrics, PcuFrequencyLimitReason, PcuPackageCStateLabels,
    PcuPackageCStateMetrics, PcuPackageFrequencyLimitLabels, PcuPackageLabels, PcuPackageScope,
    PcuPackageThermalThrottleLabels, PcuThermalThrottleSource, register_frequency,
};
use crate::metal::arch::skx::pmon;
use crate::metrics::common::{
    equal_dwell, events_per_second, ratio, ratio_f64, scale_to_enabled_f64,
};
use crate::metrics::uncore::hsx::HsxUncoreScope;
use crate::metrics::uncore::skx::mask_counter;
use crate::metrics::uncore::timing::measure_units;

const COUNTER_WIDTH: u32 = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum EventKind {
    Clockticks,
    CoreCState(PcuCoreCState),
    FrequencyLimit(PcuFrequencyLimitReason),
    FrequencyTransition,
    MemoryPhaseShedding,
    PackageCState(PcuCoreCState),
    ThermalThrottle(PcuThermalThrottleSource),
    Unused,
}

// HSX and SKX use the same event control encoding. SNB/IVB have their own
// occupancy and extended event selectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EventSpec {
    pub event: u8,
    pub kind: EventKind,
    umask: u8,
}

impl EventSpec {
    pub const fn new(kind: EventKind, event: u8) -> Self {
        Self {
            event,
            kind,
            umask: 0,
        }
    }

    pub const fn occupancy(c_state: PcuCoreCState, umask: u8) -> Self {
        Self {
            event: 0x80,
            kind: EventKind::CoreCState(c_state),
            umask,
        }
    }

    pub const fn unused() -> Self {
        Self::new(EventKind::Unused, 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EventGroup {
    pub events: [EventSpec; 4],
}

pub(super) fn counter_control(event: EventSpec) -> u64 {
    if event.kind == EventKind::Unused {
        return 0;
    }
    u64::from(pmon::counter_control(event.event, event.umask, true))
}

pub(super) fn package_leaders() -> Result<Vec<(PcuPackageScope, u32)>, String> {
    let mut leaders = BTreeMap::new();
    for topology in crate::metal::topology::cpu_topologies()? {
        let package_id = topology
            .level_id(crate::metal::topology::TopologyLevelKind::Package)
            .ok_or_else(|| "CPU topology is missing package level".to_string())?;
        leaders
            .entry(PcuPackageScope::from_hsx_scope(HsxUncoreScope {
                package_id,
            }))
            .or_insert(topology.cpu);
    }
    if leaders.is_empty() {
        return Err("failed to discover any CPU package leaders".to_string());
    }
    Ok(leaders.into_iter().collect())
}

#[derive(Debug)]
pub(super) struct Package<S, U> {
    pub scope: S,
    pub unit: U,
}

pub(super) trait Unit {
    type Group: Copy;

    fn program(&self, group: Self::Group) -> Result<(), String>;
    fn unfreeze(&self) -> Result<(), String>;
    fn freeze(&self) -> Result<(), String>;
    fn read(&self, group: Self::Group) -> Result<BTreeMap<EventKind, u64>, String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Measurement {
    pub running: Duration,
    pub value: u64,
}

impl Measurement {
    pub fn ticks_for(self, running: Duration) -> f64 {
        scale_to_enabled_f64(self.value, running, self.running)
    }
}

type Measurements<S> = BTreeMap<S, BTreeMap<EventKind, Measurement>>;

pub(super) fn read_counters(
    kinds: [EventKind; 4],
    read: impl Fn(usize) -> Result<u64, String>,
) -> Result<BTreeMap<EventKind, u64>, String> {
    let mut counters = BTreeMap::new();
    for (index, kind) in kinds.into_iter().enumerate() {
        if kind != EventKind::Unused {
            counters.insert(kind, mask_counter(read(index)?, COUNTER_WIDTH));
        }
    }
    Ok(counters)
}

pub(super) fn read_group<S: Copy + Ord, U: Unit>(
    packages: &[Package<S, U>],
    group: U::Group,
    running: Vec<Duration>,
    measurements: &mut Measurements<S>,
) -> Result<(), String> {
    for (package, running) in packages.iter().zip(running) {
        let events = measurements.entry(package.scope).or_default();
        for (kind, value) in package.unit.read(group)? {
            let measurement = events.entry(kind).or_default();
            measurement.value += value;
            measurement.running += running;
        }
    }
    Ok(())
}

pub(super) async fn sample_groups<S: Copy + Ord + std::fmt::Debug, U: Unit>(
    packages: &[Package<S, U>],
    groups: &[U::Group],
    next_group: &mut usize,
    interval: Duration,
) -> Result<Metrics<S>, String> {
    let mut measurements = Measurements::new();
    let duration = equal_dwell(interval, groups.len());
    let secondary = &groups[1..];
    let (before, after) = secondary.split_at(*next_group);
    for &group in groups[..1].iter().chain(after).chain(before) {
        for package in packages {
            package.unit.program(group)?;
        }
        let running = measure_units(
            packages,
            duration,
            |package| package.unit.unfreeze(),
            |package| package.unit.freeze(),
        )
        .await?;
        read_group(packages, group, running, &mut measurements)?;
    }
    let metrics = Metrics::from_measurements(measurements)?;
    *next_group = (*next_group + 1) % secondary.len();
    Ok(metrics)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Metrics<S> {
    pub clocks: Vec<PcuClockMetrics<S>>,
    pub core_c_states: Vec<PcuCoreCStateMetrics<S>>,
    pub frequency_limits: Vec<PcuFrequencyLimitMetrics<S>>,
    pub frequency_transition: Vec<PcuCycleRatioMetrics<S, &'static str>>,
    pub memory_phase_shedding: Vec<PcuCycleRatioMetrics<S, &'static str>>,
    pub package_c_states: Vec<PcuPackageCStateMetrics<S>>,
    pub thermal_throttles: Vec<PcuCycleRatioMetrics<S, PcuThermalThrottleSource>>,
}

impl<S: Copy + std::fmt::Debug> Metrics<S> {
    pub(super) fn from_measurements(measurements: Measurements<S>) -> Result<Self, String> {
        let mut clocks = Vec::new();
        let mut core_c_states = Vec::new();
        let mut frequency_limits = Vec::new();
        let mut frequency_transition = Vec::new();
        let mut memory_phase_shedding = Vec::new();
        let mut package_c_states = Vec::new();
        let mut thermal_throttles = Vec::new();

        for (scope, events) in measurements {
            let clock = events
                .get(&EventKind::Clockticks)
                .ok_or_else(|| format!("PCU clockticks measurement is missing for {scope:?}"))?;
            clocks.push(PcuClockMetrics {
                frequency_hz: events_per_second(clock.value, clock.running),
                scope,
            });
            let cycle_ratio = |kind| {
                events
                    .get(&kind)
                    .map(|event| ratio_f64(event.value as f64, clock.ticks_for(event.running)))
            };
            for c_state in [PcuCoreCState::C0, PcuCoreCState::C3, PcuCoreCState::C6] {
                if let Some(event) = events.get(&EventKind::CoreCState(c_state)) {
                    core_c_states.push(PcuCoreCStateMetrics {
                        average_cores: ratio(event.value, clock.value),
                        c_state,
                        scope,
                    });
                }
                if let Some(ratio) = cycle_ratio(EventKind::PackageCState(c_state)) {
                    package_c_states.push(PcuPackageCStateMetrics {
                        c_state,
                        ratio,
                        scope,
                    });
                }
            }
            for reason in [
                PcuFrequencyLimitReason::Power,
                PcuFrequencyLimitReason::Thermal,
                PcuFrequencyLimitReason::Os,
                PcuFrequencyLimitReason::Current,
                PcuFrequencyLimitReason::IoP,
                PcuFrequencyLimitReason::PerfP,
            ] {
                if let Some(ratio) = cycle_ratio(EventKind::FrequencyLimit(reason)) {
                    frequency_limits.push(PcuFrequencyLimitMetrics {
                        ratio,
                        reason,
                        scope,
                    });
                }
            }
            if let Some(ratio) = cycle_ratio(EventKind::FrequencyTransition) {
                frequency_transition.push(PcuCycleRatioMetrics {
                    ratio,
                    scope,
                    source: "frequency_transition",
                });
            }
            if let Some(ratio) = cycle_ratio(EventKind::MemoryPhaseShedding) {
                memory_phase_shedding.push(PcuCycleRatioMetrics {
                    ratio,
                    scope,
                    source: "memory_phase_shedding",
                });
            }
            for source in [
                PcuThermalThrottleSource::InternalProchot,
                PcuThermalThrottleSource::ExternalProchot,
                PcuThermalThrottleSource::VrHot,
            ] {
                if let Some(ratio) = cycle_ratio(EventKind::ThermalThrottle(source)) {
                    thermal_throttles.push(PcuCycleRatioMetrics {
                        ratio,
                        scope,
                        source,
                    });
                }
            }
        }
        Ok(Self {
            clocks,
            core_c_states,
            frequency_limits,
            frequency_transition,
            memory_phase_shedding,
            package_c_states,
            thermal_throttles,
        })
    }
}

#[derive(Debug)]
pub(super) struct Families<Scope, CState, Limit, Throttle> {
    pub core_c_state_average_cores: PcuFamily<CState>,
    pub frequency: PcuFamily<Scope>,
    pub frequency_limit_ratio: PcuFamily<Limit>,
    pub frequency_transition_ratio: PcuFamily<Scope>,
    pub memory_phase_shedding_ratio: PcuFamily<Scope>,
    pub package_c_state_ratio: PcuFamily<CState>,
    pub thermal_throttle_ratio: PcuFamily<Throttle>,
}

impl<Scope, CState, Limit, Throttle> Families<Scope, CState, Limit, Throttle>
where
    PcuFamily<Scope>: Metric + Clone + Default + 'static,
    PcuFamily<CState>: Metric + Clone + Default + 'static,
    PcuFamily<Limit>: Metric + Clone + Default + 'static,
    PcuFamily<Throttle>: Metric + Clone + Default + 'static,
{
    pub fn register(registry: &mut Registry) -> Self {
        let metrics = Self {
            core_c_state_average_cores: PcuFamily::default(),
            frequency: register_frequency(registry, FREQUENCY_HELP),
            frequency_limit_ratio: PcuFamily::default(),
            frequency_transition_ratio: PcuFamily::default(),
            memory_phase_shedding_ratio: PcuFamily::default(),
            package_c_state_ratio: PcuFamily::default(),
            thermal_throttle_ratio: PcuFamily::default(),
        };
        registry.register(
            "ocellus_pcu_core_c_state_average_cores",
            "Average number of cores in the PCU-observed core C-state during the PCLK measurement window",
            metrics.core_c_state_average_cores.clone(),
        );
        registry.register(
            "ocellus_pcu_frequency_limit_ratio",
            "Fraction of estimated PCLK cycles in the reason's enabled window with a processor frequency constraint. Where supported, io_p and perf_p can indicate minimum-frequency limits",
            metrics.frequency_limit_ratio.clone(),
        );
        registry.register(
            "ocellus_pcu_frequency_transition_ratio",
            "Ratio of estimated PCU cycles spent changing processor frequency during the event window",
            metrics.frequency_transition_ratio.clone(),
        );
        registry.register(
            "ocellus_pcu_memory_phase_shedding_ratio",
            "Ratio of estimated PCU cycles with memory phase shedding active during the event window",
            metrics.memory_phase_shedding_ratio.clone(),
        );
        registry.register(
            "ocellus_pcu_package_c_state_ratio",
            "Ratio of estimated PCU cycles spent in the package C-state during the event window",
            metrics.package_c_state_ratio.clone(),
        );
        registry.register(
            "ocellus_pcu_thermal_throttle_ratio",
            "Ratio of estimated PCU cycles spent under the thermal throttle source during the event window",
            metrics.thermal_throttle_ratio.clone(),
        );
        metrics
    }
}

#[derive(Debug)]
pub struct PackagePrometheusMetrics {
    families: Families<
        PcuPackageLabels,
        PcuPackageCStateLabels,
        PcuPackageFrequencyLimitLabels,
        PcuPackageThermalThrottleLabels,
    >,
}

impl PackagePrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            families: Families::register(registry),
        }
    }

    pub fn update(&self, metrics: Metrics<PcuPackageScope>) {
        for metric in metrics.clocks {
            self.families
                .frequency
                .get_or_create(&PcuPackageLabels::new(metric.scope))
                .set(metric.frequency_hz);
        }
        for metric in metrics.core_c_states {
            self.families
                .core_c_state_average_cores
                .get_or_create(&PcuPackageCStateLabels::new(metric.scope, metric.c_state))
                .set(metric.average_cores);
        }
        for metric in metrics.frequency_limits {
            self.families
                .frequency_limit_ratio
                .get_or_create(&PcuPackageFrequencyLimitLabels::new(
                    metric.scope,
                    metric.reason,
                ))
                .set(metric.ratio);
        }
        for metric in metrics.frequency_transition {
            self.families
                .frequency_transition_ratio
                .get_or_create(&PcuPackageLabels::new(metric.scope))
                .set(metric.ratio);
        }
        for metric in metrics.memory_phase_shedding {
            self.families
                .memory_phase_shedding_ratio
                .get_or_create(&PcuPackageLabels::new(metric.scope))
                .set(metric.ratio);
        }
        for metric in metrics.package_c_states {
            self.families
                .package_c_state_ratio
                .get_or_create(&PcuPackageCStateLabels::new(metric.scope, metric.c_state))
                .set(metric.ratio);
        }
        for metric in metrics.thermal_throttles {
            self.families
                .thermal_throttle_ratio
                .get_or_create(&PcuPackageThermalThrottleLabels::new(
                    metric.scope,
                    metric.source,
                ))
                .set(metric.ratio);
        }
    }
}
