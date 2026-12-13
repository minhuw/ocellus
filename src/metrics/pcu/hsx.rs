use std::collections::BTreeMap;
use std::time::Duration;

pub use super::multiplexed::PackagePrometheusMetrics as HsxPcuPrometheusMetrics;
use super::multiplexed::{
    EventGroup as HsxPcuEventGroup, EventKind as HsxPcuEventKind, EventSpec as HsxPcuEventSpec,
    Metrics, Package, Unit, counter_control, package_leaders, read_counters, sample_groups,
};
use super::{PcuCoreCState, PcuFrequencyLimitReason, PcuPackageScope, PcuThermalThrottleSource};
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon::FREEZE_ENABLE_UNIT as UNIT;
use crate::metal::msr::Msr;
use crate::metrics::uncore::{counter_writes, write_msrs};

const PCU_COUNTER_BASE: u64 = 0x717;
const PCU_CONTROL_BASE: u64 = 0x711;
const PCU_BOX_CONTROL: u64 = 0x710;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HsxPcuArchitecture {
    Bdx,
    BdxDe,
    Hsx,
}

impl HsxPcuArchitecture {
    fn from_model(model: IntelServerCpuModel) -> Option<Self> {
        match model {
            IntelServerCpuModel::BroadwellDe => Some(Self::BdxDe),
            IntelServerCpuModel::BroadwellXeon => Some(Self::Bdx),
            IntelServerCpuModel::HaswellXeon => Some(Self::Hsx),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Bdx => "Broadwell",
            Self::BdxDe => "Broadwell-DE",
            Self::Hsx => "Haswell",
        }
    }
}

const HSX_PCU_EVENT_GROUPS: [HsxPcuEventGroup; 5] = [
    HsxPcuEventGroup {
        events: [
            HsxPcuEventSpec::new(HsxPcuEventKind::Clockticks, 0x00),
            HsxPcuEventSpec::occupancy(PcuCoreCState::C0, 0x40),
            HsxPcuEventSpec::occupancy(PcuCoreCState::C3, 0x80),
            HsxPcuEventSpec::occupancy(PcuCoreCState::C6, 0xc0),
        ],
    },
    HsxPcuEventGroup {
        events: [
            HsxPcuEventSpec::new(
                HsxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Power),
                0x05,
            ),
            HsxPcuEventSpec::new(
                HsxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Thermal),
                0x04,
            ),
            HsxPcuEventSpec::new(
                HsxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Os),
                0x06,
            ),
            HsxPcuEventSpec::new(
                HsxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::IoP),
                0x73,
            ),
        ],
    },
    HsxPcuEventGroup {
        events: [
            HsxPcuEventSpec::new(HsxPcuEventKind::FrequencyTransition, 0x74),
            HsxPcuEventSpec::new(HsxPcuEventKind::MemoryPhaseShedding, 0x2f),
            HsxPcuEventSpec::new(
                HsxPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::InternalProchot),
                0x09,
            ),
            HsxPcuEventSpec::new(
                HsxPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::ExternalProchot),
                0x0a,
            ),
        ],
    },
    HsxPcuEventGroup {
        events: [
            HsxPcuEventSpec::new(
                HsxPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::VrHot),
                0x42,
            ),
            HsxPcuEventSpec::unused(),
            HsxPcuEventSpec::unused(),
            HsxPcuEventSpec::unused(),
        ],
    },
    HsxPcuEventGroup {
        events: [
            HsxPcuEventSpec::new(HsxPcuEventKind::PackageCState(PcuCoreCState::C0), 0x2a),
            HsxPcuEventSpec::new(HsxPcuEventKind::PackageCState(PcuCoreCState::C3), 0x2c),
            HsxPcuEventSpec::new(HsxPcuEventKind::PackageCState(PcuCoreCState::C6), 0x2d),
            HsxPcuEventSpec::unused(),
        ],
    },
];

pub type HsxPcuMetrics = Metrics<PcuPackageScope>;

#[derive(Debug)]
pub struct HsxPcuCollector {
    architecture: HsxPcuArchitecture,
    next_group: usize,
    packages: Vec<Package<PcuPackageScope, HsxPcuUnit>>,
}

impl HsxPcuCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        let architecture = HsxPcuArchitecture::from_model(model)
            .ok_or_else(|| format!("HSX/BDX PCU collection is not supported for {model:?}"))?;
        let mut packages = Vec::new();
        for (scope, cpu) in package_leaders()? {
            let unit = HsxPcuUnit { cpu };
            unit.probe_writable()?;
            packages.push(Package { scope, unit });
        }

        Ok(Self {
            architecture,
            next_group: 0,
            packages,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<HsxPcuMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} PCU measure interval must be non-zero",
                self.architecture.name()
            ));
        }
        sample_groups(
            &self.packages,
            &HSX_PCU_EVENT_GROUPS,
            &mut self.next_group,
            interval,
        )
        .await
    }
}

#[derive(Clone, Copy, Debug)]
struct HsxPcuUnit {
    cpu: u32,
}

impl HsxPcuUnit {
    fn program_writes(group: HsxPcuEventGroup) -> impl Iterator<Item = (u64, u64)> {
        std::iter::once((PCU_BOX_CONTROL, u64::from(UNIT.freeze_and_reset))).chain(counter_writes(
            PCU_CONTROL_BASE,
            group.events.map(counter_control),
        ))
    }

    fn probe_writable(self) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;
        msr.write(PCU_BOX_CONTROL, u64::from(UNIT.freeze))?;
        msr.write(PCU_CONTROL_BASE, 0)?;
        Ok(())
    }
}

impl Unit for HsxPcuUnit {
    type Group = HsxPcuEventGroup;

    fn freeze(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(PCU_BOX_CONTROL, u64::from(UNIT.freeze))
    }

    fn program(&self, group: HsxPcuEventGroup) -> Result<(), String> {
        write_msrs(self.cpu, Self::program_writes(group))
    }

    fn read(&self, group: HsxPcuEventGroup) -> Result<BTreeMap<HsxPcuEventKind, u64>, String> {
        let msr = Msr::open_readonly(self.cpu)?;
        read_counters(group.events.map(|event| event.kind), |index| {
            msr.read(PCU_COUNTER_BASE + index as u64)
        })
    }

    fn unfreeze(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(PCU_BOX_CONTROL, u64::from(UNIT.unfreeze))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::pcu::multiplexed::Measurement;

    #[test]
    fn keeps_freeze_enable_and_clears_unused_slots_without_a_filter() {
        assert_eq!(UNIT.freeze, 0x10100);
        assert_eq!(UNIT.unfreeze, 0x10000);
        assert_eq!(
            HsxPcuUnit::program_writes(HSX_PCU_EVENT_GROUPS[3]).collect::<Vec<_>>(),
            [
                (0x710, 0x10103),
                (0x711, 0x52_0042),
                (0x712, 0),
                (0x713, 0),
                (0x714, 0),
            ]
        );
    }

    #[test]
    fn occupancy_events_encode_umask() {
        let c6 = HSX_PCU_EVENT_GROUPS[0].events[3];

        assert_eq!(c6.event, 0x80);
        assert_eq!((counter_control(c6) >> 8) & 0xff, 0xc0);
    }

    #[test]
    fn haswell_broadwell_do_not_include_current_limit_event() {
        assert!(!HSX_PCU_EVENT_GROUPS.iter().any(|group| {
            group.events.iter().any(|event| {
                matches!(
                    event.kind,
                    HsxPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Current)
                )
            })
        }));
    }

    #[test]
    fn clock_estimate_scales_ticks_to_other_slices() {
        let estimate = Measurement {
            running: Duration::from_millis(20),
            value: 20_000_000,
        };

        assert_eq!(estimate.ticks_for(Duration::from_millis(10)), 10_000_000.0);
        assert_eq!(estimate.ticks_for(Duration::from_millis(40)), 40_000_000.0);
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
        let metrics = HsxPcuMetrics::from_measurements(BTreeMap::from([(
            PcuPackageScope { package_id: 0 },
            BTreeMap::from([
                (
                    HsxPcuEventKind::Clockticks,
                    Measurement {
                        running: Duration::from_secs(1),
                        value: 100,
                    },
                ),
                (
                    HsxPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::VrHot),
                    Measurement {
                        running: Duration::from_secs(1),
                        value: 40,
                    },
                ),
            ]),
        )]))
        .unwrap();

        assert_eq!(metrics.clocks[0].frequency_hz, 100.0);
        assert_eq!(metrics.thermal_throttles[0].ratio, 0.4);
    }
}
