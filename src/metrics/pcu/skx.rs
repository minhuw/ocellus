use std::collections::BTreeMap;
use std::time::Duration;

use prometheus_client::registry::Registry;

use super::multiplexed::{
    EventGroup as SkxPcuEventGroup, EventKind as SkxPcuEventKind, EventSpec as SkxPcuEventSpec,
    Families, Metrics, Package, Unit, counter_control, read_counters, sample_groups,
};
use super::{
    PcuCoreCState, PcuFrequencyLimitReason, PcuScope, PcuScopeCStateLabels,
    PcuScopeFrequencyLimitLabels, PcuScopeLabels, PcuScopeThermalThrottleLabels,
    PcuThermalThrottleSource,
};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon::PLAIN_UNIT as UNIT;
use crate::metal::msr::Msr;
use crate::metrics::uncore::skx::uncore_leaders;
use crate::metrics::uncore::{counter_writes, write_msrs};

const PCU_COUNTER_BASE: u64 = 0x717;
const PCU_CONTROL_BASE: u64 = 0x711;
const PCU_BOX_CONTROL: u64 = 0x710;
const PCU_FILTER: u64 = 0x715;

const SKX_PCU_EVENT_GROUPS: [SkxPcuEventGroup; 5] = [
    SkxPcuEventGroup {
        events: [
            SkxPcuEventSpec::new(SkxPcuEventKind::Clockticks, 0x00),
            SkxPcuEventSpec::occupancy(PcuCoreCState::C0, 0x40),
            SkxPcuEventSpec::occupancy(PcuCoreCState::C3, 0x80),
            SkxPcuEventSpec::occupancy(PcuCoreCState::C6, 0xc0),
        ],
    },
    SkxPcuEventGroup {
        events: [
            SkxPcuEventSpec::new(
                SkxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Power),
                0x05,
            ),
            SkxPcuEventSpec::new(
                SkxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Thermal),
                0x04,
            ),
            SkxPcuEventSpec::new(
                SkxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::IoP),
                0x73,
            ),
            SkxPcuEventSpec::unused(),
        ],
    },
    SkxPcuEventGroup {
        events: [
            SkxPcuEventSpec::new(SkxPcuEventKind::FrequencyTransition, 0x74),
            SkxPcuEventSpec::new(SkxPcuEventKind::MemoryPhaseShedding, 0x2f),
            SkxPcuEventSpec::new(
                SkxPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::InternalProchot),
                0x09,
            ),
            SkxPcuEventSpec::new(
                SkxPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::ExternalProchot),
                0x0a,
            ),
        ],
    },
    SkxPcuEventGroup {
        events: [
            SkxPcuEventSpec::new(
                SkxPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::VrHot),
                0x42,
            ),
            SkxPcuEventSpec::unused(),
            SkxPcuEventSpec::unused(),
            SkxPcuEventSpec::unused(),
        ],
    },
    SkxPcuEventGroup {
        events: [
            SkxPcuEventSpec::new(SkxPcuEventKind::PackageCState(PcuCoreCState::C0), 0x2a),
            SkxPcuEventSpec::new(SkxPcuEventKind::PackageCState(PcuCoreCState::C3), 0x2c),
            SkxPcuEventSpec::new(SkxPcuEventKind::PackageCState(PcuCoreCState::C6), 0x2d),
            SkxPcuEventSpec::unused(),
        ],
    },
];

pub type SkxPcuMetrics = Metrics<PcuScope>;

#[derive(Debug)]
pub struct SkxPcuCollector {
    next_group: usize,
    packages: Vec<Package<PcuScope, SkxPcuUnit>>,
}

impl SkxPcuCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        if !matches!(model, IntelServerCpuModel::SkylakeXeon) {
            return Err(format!("PCU collection is not supported for {model:?}"));
        }
        let mut packages = Vec::new();
        for leader in uncore_leaders()? {
            let unit = SkxPcuUnit { cpu: leader.cpu };
            unit.probe_writable()?;
            packages.push(Package {
                scope: PcuScope::from_uncore_scope(leader.scope),
                unit,
            });
        }

        Ok(Self {
            next_group: 0,
            packages,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SkxPcuMetrics, String> {
        if interval.is_zero() {
            return Err("Skylake/Cascade Lake PCU measure interval must be non-zero".to_string());
        }
        sample_groups(
            &self.packages,
            &SKX_PCU_EVENT_GROUPS,
            &mut self.next_group,
            interval,
        )
        .await
    }
}

#[derive(Clone, Copy, Debug)]
struct SkxPcuUnit {
    cpu: u32,
}

impl SkxPcuUnit {
    fn program_writes(group: SkxPcuEventGroup) -> impl Iterator<Item = (u64, u64)> {
        [
            (PCU_BOX_CONTROL, u64::from(UNIT.freeze_and_reset)),
            (PCU_FILTER, 0),
        ]
        .into_iter()
        .chain(counter_writes(
            PCU_CONTROL_BASE,
            group.events.map(counter_control),
        ))
    }

    fn probe_writable(self) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;
        msr.write(PCU_BOX_CONTROL, u64::from(UNIT.freeze))?;
        msr.write(PCU_FILTER, 0)?;
        msr.write(PCU_CONTROL_BASE, 0)?;
        Ok(())
    }
}

impl Unit for SkxPcuUnit {
    type Group = SkxPcuEventGroup;

    fn freeze(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(PCU_BOX_CONTROL, u64::from(UNIT.freeze))
    }

    fn program(&self, group: SkxPcuEventGroup) -> Result<(), String> {
        write_msrs(self.cpu, Self::program_writes(group))
    }

    fn read(&self, group: SkxPcuEventGroup) -> Result<BTreeMap<SkxPcuEventKind, u64>, String> {
        let msr = Msr::open_readonly(self.cpu)?;
        read_counters(group.events.map(|event| event.kind), |index| {
            msr.read(PCU_COUNTER_BASE + index as u64)
        })
    }

    fn unfreeze(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(PCU_BOX_CONTROL, u64::from(UNIT.unfreeze))
    }
}

#[derive(Debug)]
pub struct SkxPcuPrometheusMetrics {
    families: Families<
        PcuScopeLabels,
        PcuScopeCStateLabels,
        PcuScopeFrequencyLimitLabels,
        PcuScopeThermalThrottleLabels,
    >,
}

impl SkxPcuPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            families: Families::register(registry),
        }
    }

    pub fn update(&self, metrics: SkxPcuMetrics) {
        for metric in metrics.clocks {
            self.families
                .frequency
                .get_or_create(&PcuScopeLabels::new(metric.scope))
                .set(metric.frequency_hz);
        }
        for metric in metrics.core_c_states {
            self.families
                .core_c_state_average_cores
                .get_or_create(&PcuScopeCStateLabels::new(metric.scope, metric.c_state))
                .set(metric.average_cores);
        }
        for metric in metrics.frequency_limits {
            self.families
                .frequency_limit_ratio
                .get_or_create(&PcuScopeFrequencyLimitLabels::new(
                    metric.scope,
                    metric.reason,
                ))
                .set(metric.ratio);
        }
        for metric in metrics.frequency_transition {
            self.families
                .frequency_transition_ratio
                .get_or_create(&PcuScopeLabels::new(metric.scope))
                .set(metric.ratio);
        }
        for metric in metrics.memory_phase_shedding {
            self.families
                .memory_phase_shedding_ratio
                .get_or_create(&PcuScopeLabels::new(metric.scope))
                .set(metric.ratio);
        }
        for metric in metrics.package_c_states {
            self.families
                .package_c_state_ratio
                .get_or_create(&PcuScopeCStateLabels::new(metric.scope, metric.c_state))
                .set(metric.ratio);
        }
        for metric in metrics.thermal_throttles {
            self.families
                .thermal_throttle_ratio
                .get_or_create(&PcuScopeThermalThrottleLabels::new(
                    metric.scope,
                    metric.source,
                ))
                .set(metric.ratio);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::pcu::multiplexed::Measurement;

    #[test]
    fn box_control_does_not_use_freeze_enable_bit() {
        assert_eq!(UNIT.freeze, 0x100);
        assert_eq!(UNIT.freeze_and_reset, 0x103);
        assert_eq!(UNIT.unfreeze, 0);
    }

    #[test]
    fn clears_filter_before_programming_frequency_limits() {
        assert_eq!(
            SkxPcuUnit::program_writes(SKX_PCU_EVENT_GROUPS[1]).collect::<Vec<_>>(),
            [
                (0x710, 0x103),
                (0x715, 0),
                (0x711, 0x52_0005),
                (0x712, 0x52_0004),
                (0x713, 0x52_0073),
                (0x714, 0),
            ]
        );
    }

    #[test]
    fn occupancy_events_encode_umask() {
        let c6 = SKX_PCU_EVENT_GROUPS[0].events[3];

        assert_eq!(c6.event, 0x80);
        assert_eq!((counter_control(c6) >> 8) & 0xff, 0xc0);
    }

    #[test]
    fn unverified_frequency_limit_events_are_not_collected() {
        for group in SKX_PCU_EVENT_GROUPS {
            for event in group.events {
                assert!(!matches!(
                    event.kind,
                    SkxPcuEventKind::FrequencyLimit(
                        PcuFrequencyLimitReason::Current
                            | PcuFrequencyLimitReason::Os
                            | PcuFrequencyLimitReason::PerfP
                    )
                ));
            }
        }
    }

    #[test]
    fn mcp_prochot_is_not_exported_as_os_frequency_limit() {
        for group in SKX_PCU_EVENT_GROUPS {
            for event in group.events {
                assert_ne!(event.event, 0x06);
            }
        }
    }

    #[test]
    fn clock_estimate_scales_ticks_to_other_slices() {
        let estimate = Measurement {
            running: Duration::from_millis(20),
            value: 22_000_000,
        };

        assert_eq!(estimate.ticks_for(Duration::from_millis(10)), 11_000_000.0);
        assert_eq!(estimate.ticks_for(Duration::from_millis(40)), 44_000_000.0);
    }

    #[test]
    fn zero_running_clock_estimate_returns_zero_ticks() {
        let estimate = Measurement {
            running: Duration::ZERO,
            value: 1,
        };

        assert_eq!(estimate.ticks_for(Duration::from_millis(10)), 0.0);
    }

    #[test]
    fn derives_ratios_from_measurements() {
        let scope = PcuScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        };
        let metrics = SkxPcuMetrics::from_measurements(BTreeMap::from([(
            scope,
            BTreeMap::from([
                (
                    SkxPcuEventKind::Clockticks,
                    Measurement {
                        running: Duration::from_secs(1),
                        value: 100,
                    },
                ),
                (
                    SkxPcuEventKind::CoreCState(PcuCoreCState::C0),
                    Measurement {
                        running: Duration::from_secs(1),
                        value: 250,
                    },
                ),
                (
                    SkxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::IoP),
                    Measurement {
                        running: Duration::from_secs(1),
                        value: 25,
                    },
                ),
            ]),
        )]))
        .unwrap();

        assert_eq!(metrics.clocks[0].frequency_hz, 100.0);
        assert_eq!(metrics.core_c_states[0].average_cores, 2.5);
        assert_eq!(metrics.frequency_limits[0].ratio, 0.25);
    }
}
