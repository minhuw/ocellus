use std::collections::BTreeMap;
use std::time::Duration;

pub use super::multiplexed::PackagePrometheusMetrics as SnbPcuPrometheusMetrics;
use super::multiplexed::{
    EventKind as SnbPcuEventKind, Metrics, Package, Unit, package_leaders, read_counters,
    sample_groups,
};
use super::{PcuCoreCState, PcuFrequencyLimitReason, PcuPackageScope, PcuThermalThrottleSource};
use crate::arch::Architecture;
use crate::metal::arch::skx::pmon;
use crate::metal::msr::Msr;
use crate::metrics::uncore::snb::SnbArchitecture as SnbPcuArchitecture;

const COUNTER_COUNT: usize = 4;
const PCU_COUNTER_BASE: u64 = 0xc36;
const PCU_CONTROL_BASE: u64 = 0xc30;
const PCU_BOX_CONTROL: u64 = 0xc24;
const PCU_FILTER: u64 = 0xc34;

impl SnbPcuArchitecture {
    fn pcu_event_groups(self) -> &'static [SnbPcuEventGroup] {
        match self {
            Self::Ivb => &IVB_PCU_EVENT_GROUPS,
            Self::Snb => &SNB_PCU_EVENT_GROUPS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnbPcuEventSpec {
    event: u8,
    ext_sel: bool,
    kind: SnbPcuEventKind,
    occ_sel: u8,
}

impl SnbPcuEventSpec {
    const fn new(kind: SnbPcuEventKind, event: u8) -> Self {
        Self {
            event,
            ext_sel: false,
            kind,
            occ_sel: 0,
        }
    }

    const fn ext(kind: SnbPcuEventKind, event: u8) -> Self {
        Self {
            event,
            ext_sel: true,
            kind,
            occ_sel: 0,
        }
    }

    const fn occupancy(c_state: PcuCoreCState, occ_sel: u8) -> Self {
        Self {
            event: 0x80,
            ext_sel: false,
            kind: SnbPcuEventKind::CoreCState(c_state),
            occ_sel,
        }
    }

    const fn unused() -> Self {
        Self::new(SnbPcuEventKind::Unused, 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnbPcuEventGroup {
    events: [SnbPcuEventSpec; COUNTER_COUNT],
}

const SNB_PCU_EVENT_GROUPS: [SnbPcuEventGroup; 4] = [
    SnbPcuEventGroup {
        events: [
            SnbPcuEventSpec::new(SnbPcuEventKind::Clockticks, 0x00),
            SnbPcuEventSpec::occupancy(PcuCoreCState::C0, 0x01),
            SnbPcuEventSpec::occupancy(PcuCoreCState::C3, 0x02),
            SnbPcuEventSpec::occupancy(PcuCoreCState::C6, 0x03),
        ],
    },
    SnbPcuEventGroup {
        events: [
            SnbPcuEventSpec::new(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Power),
                0x05,
            ),
            SnbPcuEventSpec::new(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Thermal),
                0x04,
            ),
            SnbPcuEventSpec::new(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Os),
                0x06,
            ),
            SnbPcuEventSpec::new(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Current),
                0x07,
            ),
        ],
    },
    SnbPcuEventGroup {
        events: [
            SnbPcuEventSpec::ext(SnbPcuEventKind::FrequencyTransition, 0x00),
            SnbPcuEventSpec::ext(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::IoP),
                0x01,
            ),
            SnbPcuEventSpec::ext(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::PerfP),
                0x02,
            ),
            SnbPcuEventSpec::new(SnbPcuEventKind::MemoryPhaseShedding, 0x2f),
        ],
    },
    SnbPcuEventGroup {
        events: [
            SnbPcuEventSpec::new(
                SnbPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::InternalProchot),
                0x09,
            ),
            SnbPcuEventSpec::new(
                SnbPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::ExternalProchot),
                0x0a,
            ),
            SnbPcuEventSpec::new(
                SnbPcuEventKind::ThermalThrottle(PcuThermalThrottleSource::VrHot),
                0x32,
            ),
            SnbPcuEventSpec::unused(),
        ],
    },
];

const IVB_PCU_EVENT_GROUPS: [SnbPcuEventGroup; 5] = [
    SNB_PCU_EVENT_GROUPS[0],
    SNB_PCU_EVENT_GROUPS[1],
    SnbPcuEventGroup {
        events: [
            SnbPcuEventSpec::new(SnbPcuEventKind::FrequencyTransition, 0x60),
            SnbPcuEventSpec::new(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::IoP),
                0x61,
            ),
            SnbPcuEventSpec::new(
                SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::PerfP),
                0x62,
            ),
            SnbPcuEventSpec::new(SnbPcuEventKind::MemoryPhaseShedding, 0x2f),
        ],
    },
    SNB_PCU_EVENT_GROUPS[3],
    SnbPcuEventGroup {
        events: [
            // IvyTown hardware and Linux perf encode these without PCU ev_sel_ext.
            SnbPcuEventSpec::new(SnbPcuEventKind::PackageCState(PcuCoreCState::C0), 0x2a),
            SnbPcuEventSpec::new(SnbPcuEventKind::PackageCState(PcuCoreCState::C3), 0x2c),
            SnbPcuEventSpec::new(SnbPcuEventKind::PackageCState(PcuCoreCState::C6), 0x2d),
            SnbPcuEventSpec::unused(),
        ],
    },
];

pub type SnbPcuMetrics = Metrics<PcuPackageScope>;

#[derive(Debug)]
pub struct SnbPcuCollector {
    architecture: SnbPcuArchitecture,
    next_group: usize,
    packages: Vec<Package<PcuPackageScope, SnbPcuUnit>>,
}

impl SnbPcuCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        let architecture = SnbPcuArchitecture::from_model(model).ok_or_else(|| {
            format!("Sandy/Ivy Bridge-EP PCU collection is not supported for {model:?}")
        })?;
        let mut packages = Vec::new();
        for (scope, cpu) in package_leaders()? {
            let unit = SnbPcuUnit { architecture, cpu };
            unit.probe_writable()?;
            packages.push(Package { scope, unit });
        }

        Ok(Self {
            architecture,
            next_group: 0,
            packages,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SnbPcuMetrics, String> {
        if interval.is_zero() {
            return Err(format!(
                "{} PCU measure interval must be non-zero",
                self.architecture.name()
            ));
        }
        sample_groups(
            &self.packages,
            self.architecture.pcu_event_groups(),
            &mut self.next_group,
            interval,
        )
        .await
    }
}

#[derive(Clone, Copy, Debug)]
struct SnbPcuUnit {
    architecture: SnbPcuArchitecture,
    cpu: u32,
}

impl SnbPcuUnit {
    fn probe_writable(self) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;
        msr.write(PCU_BOX_CONTROL, u64::from(self.architecture.unit_freeze()))?;
        msr.write(PCU_FILTER, 0)?;
        msr.write(PCU_CONTROL_BASE, 0)?;
        Ok(())
    }
}

impl Unit for SnbPcuUnit {
    type Group = SnbPcuEventGroup;

    fn freeze(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(PCU_BOX_CONTROL, u64::from(self.architecture.unit_freeze()))
    }

    fn program(&self, group: SnbPcuEventGroup) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;
        msr.write(
            PCU_BOX_CONTROL,
            u64::from(self.architecture.unit_freeze_and_reset()),
        )?;
        msr.write(PCU_FILTER, 0)?;
        for (counter_index, event) in group.events.into_iter().enumerate() {
            msr.write(
                PCU_CONTROL_BASE + counter_index as u64,
                counter_control(event),
            )?;
        }
        Ok(())
    }

    fn read(&self, group: SnbPcuEventGroup) -> Result<BTreeMap<SnbPcuEventKind, u64>, String> {
        let msr = Msr::open_readonly(self.cpu)?;
        read_counters(group.events.map(|event| event.kind), |index| {
            msr.read(PCU_COUNTER_BASE + index as u64)
        })
    }

    fn unfreeze(&self) -> Result<(), String> {
        Msr::open(self.cpu)?.write(
            PCU_BOX_CONTROL,
            u64::from(self.architecture.unit_unfreeze()),
        )
    }
}

fn counter_control(event: SnbPcuEventSpec) -> u64 {
    if matches!(event.kind, SnbPcuEventKind::Unused) {
        return 0;
    }

    u64::from(pmon::counter_control(event.event, 0, true))
        | (u64::from(event.occ_sel) << 14)
        | (u64::from(event.ext_sel) << 21)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::metrics::pcu::multiplexed::{Measurement, read_group};

    #[derive(Default)]
    struct FakeUnit {
        active: Cell<bool>,
        programmed: RefCell<Vec<usize>>,
        fail_read: Cell<Option<usize>>,
        fail_start: Cell<bool>,
        fail_freeze: Cell<bool>,
    }

    fn group_index(group: SnbPcuEventGroup) -> usize {
        SNB_PCU_EVENT_GROUPS
            .iter()
            .position(|&g| g == group)
            .unwrap()
    }

    impl Unit for FakeUnit {
        type Group = SnbPcuEventGroup;

        fn program(&self, group: Self::Group) -> Result<(), String> {
            assert!(!self.active.get());
            self.programmed.borrow_mut().push(group_index(group));
            Ok(())
        }

        fn unfreeze(&self) -> Result<(), String> {
            assert!(!self.active.replace(true));
            if self.fail_start.get() {
                return Err("failed start".into());
            }
            Ok(())
        }

        fn freeze(&self) -> Result<(), String> {
            if self.fail_freeze.replace(false) {
                return Err("failed stop".into());
            }
            assert!(self.active.replace(false));
            Ok(())
        }

        fn read(&self, group: Self::Group) -> Result<BTreeMap<SnbPcuEventKind, u64>, String> {
            assert!(!self.active.get());
            let index = group_index(group);
            if self.fail_read.get() == Some(index) {
                return Err("failed read".into());
            }
            let slots: &[u64] = match index {
                // A failed attempt has a distinctive C0 count to detect stale data on retry.
                0 if self.fail_read.get().is_some() => &[3, 9, 0, 0],
                0 => &[3, 1, 0, 0],
                1 => &[1, 0, 0, 0],
                2 => &[1, 1, 2, 1],
                3 => &[0, 0, 1], // Slot 3 is disabled.
                _ => unreachable!(),
            };
            read_counters(group.events.map(|event| event.kind), |slot| {
                Ok((1 << 48) | slots[slot])
            })
        }
    }

    fn fake_packages() -> [Package<PcuPackageScope, FakeUnit>; 2] {
        [1, 0].map(|package_id| Package {
            scope: PcuPackageScope { package_id },
            unit: FakeUnit::default(),
        })
    }

    #[test]
    fn scales_package_clocks_to_each_reason_group_window() {
        let packages = fake_packages();
        let mut measurements = BTreeMap::new();
        for (group, times) in
            SNB_PCU_EVENT_GROUPS
                .into_iter()
                .zip([[500, 250], [250, 375], [750, 250], [1000, 500]])
        {
            read_group(
                &packages,
                group,
                times.map(Duration::from_millis).to_vec(),
                &mut measurements,
            )
            .unwrap();
        }
        let metrics = SnbPcuMetrics::from_measurements(measurements).unwrap();
        assert_eq!(metrics.clocks[0].scope.package_id, 0);
        assert_eq!(metrics.clocks[0].frequency_hz, 12.0);
        assert_eq!(metrics.clocks[1].frequency_hz, 6.0);
        assert_eq!(metrics.core_c_states[0].average_cores, 1.0 / 3.0);
        let limit = |package, reason| {
            metrics
                .frequency_limits
                .iter()
                .find(|metric| metric.scope.package_id == package && metric.reason == reason)
                .unwrap()
                .ratio
        };
        assert_eq!(limit(0, PcuFrequencyLimitReason::Power), 1.0 / 4.5);
        assert_eq!(limit(1, PcuFrequencyLimitReason::Power), 1.0 / 1.5);
        assert_eq!(limit(0, PcuFrequencyLimitReason::IoP), 1.0 / 3.0);
        assert_eq!(limit(1, PcuFrequencyLimitReason::PerfP), 2.0 / 4.5);
        assert_eq!(metrics.frequency_transition[1].ratio, 1.0 / 4.5);
        assert_eq!(metrics.memory_phase_shedding[0].ratio, 1.0 / 3.0);
        assert_eq!(metrics.thermal_throttles[2].ratio, 1.0 / 6.0);
        assert!(metrics.package_c_states.is_empty());

        let mut registry = prometheus_client::registry::Registry::default();
        SnbPcuPrometheusMetrics::register(&mut registry).update(metrics);
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
        let help = text
            .lines()
            .find(|line| line.starts_with("# HELP ocellus_pcu_frequency_limit_ratio "))
            .unwrap();
        for term in ["io_p", "perf_p", "minimum-frequency"] {
            assert!(help.contains(term), "{help}");
        }
    }

    #[tokio::test]
    async fn failed_group_discards_sample_and_preserves_rotation() {
        let packages = fake_packages();
        let mut next = 1;
        let interval = Duration::from_millis(4);
        packages[1].unit.fail_read.set(Some(3));
        let error = sample_groups(&packages, &SNB_PCU_EVENT_GROUPS, &mut next, interval)
            .await
            .unwrap_err();
        assert_eq!(error, "failed read");
        assert_eq!(next, 1);
        assert!(packages.iter().all(|p| !p.unit.active.get()));
        packages[1].unit.fail_read.set(None);
        let metrics = sample_groups(&packages, &SNB_PCU_EVENT_GROUPS, &mut next, interval)
            .await
            .unwrap();
        assert_eq!(next, 2);
        for package in &packages {
            assert_eq!(*package.unit.programmed.borrow(), [0, 2, 3, 0, 2, 3, 1]);
        }
        assert_eq!(metrics.frequency_limits.len(), 12);
        assert_eq!(metrics.core_c_states[0].scope.package_id, 0);
        assert_eq!(metrics.core_c_states[0].average_cores, 1.0 / 3.0);
    }

    #[tokio::test]
    async fn uncertain_start_reports_cleanup_failure_and_still_stops_last_unit() {
        let packages = fake_packages();
        packages[0].unit.fail_freeze.set(true);
        packages[1].unit.fail_start.set(true);
        let mut next = 0;
        let error = sample_groups(
            &packages,
            &SNB_PCU_EVENT_GROUPS,
            &mut next,
            Duration::from_millis(4),
        )
        .await
        .unwrap_err();
        assert!(error.contains("failed start"), "{error}");
        assert!(error.contains("failed stop"), "{error}");
        assert!(!packages[1].unit.active.get());
        assert_eq!(next, 0);
    }

    #[tokio::test]
    async fn dropping_pcu_sample_attempts_every_freeze_after_a_failure() {
        let packages = fake_packages();
        packages[0].unit.fail_freeze.set(true);
        let mut next = 1;
        let mut sample = Box::pin(sample_groups(
            &packages,
            &SNB_PCU_EVENT_GROUPS,
            &mut next,
            Duration::from_secs(60),
        ));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(sample.as_mut().poll(&mut context), Poll::Pending));
        assert!(packages.iter().all(|p| p.unit.active.get()));
        drop(sample);
        assert!(!packages[0].unit.fail_freeze.get());
        assert!(!packages[1].unit.active.get());
        assert_eq!(next, 1);
    }

    #[test]
    fn sandy_bridge_box_control_keeps_freeze_enable_bit() {
        assert_eq!(SnbPcuArchitecture::Snb.unit_freeze(), 0x10100);
        assert_eq!(SnbPcuArchitecture::Snb.unit_freeze_and_reset(), 0x10103);
        assert_eq!(SnbPcuArchitecture::Snb.unit_unfreeze(), 0x10000);
    }

    #[test]
    fn ivy_bridge_box_control_drops_freeze_enable_bit() {
        assert_eq!(SnbPcuArchitecture::Ivb.unit_freeze(), 0x100);
        assert_eq!(SnbPcuArchitecture::Ivb.unit_freeze_and_reset(), 0x103);
        assert_eq!(SnbPcuArchitecture::Ivb.unit_unfreeze(), 0);
    }

    #[test]
    fn sandy_bridge_frequency_transition_uses_ext_select() {
        let event = SNB_PCU_EVENT_GROUPS[2].events[0];

        assert_eq!(event.event, 0x00);
        assert!(event.ext_sel);
        assert_ne!(counter_control(event) & (1 << 21), 0);
    }

    #[test]
    fn ivy_bridge_frequency_transition_uses_native_event() {
        let event = IVB_PCU_EVENT_GROUPS[2].events[0];

        assert_eq!(event.event, 0x60);
        assert!(!event.ext_sel);
        assert_eq!(counter_control(event) & (1 << 21), 0);
    }

    #[test]
    fn occupancy_events_encode_occ_sel() {
        let c6 = SNB_PCU_EVENT_GROUPS[0].events[3];

        assert_eq!(c6.event, 0x80);
        assert_eq!((counter_control(c6) >> 14) & 0x03, 0x03);
    }

    #[test]
    fn sandy_bridge_does_not_collect_package_c_states() {
        for group in SNB_PCU_EVENT_GROUPS {
            for event in group.events {
                assert!(!matches!(event.kind, SnbPcuEventKind::PackageCState(_)));
            }
        }
    }

    #[test]
    fn ivy_bridge_package_c_states_do_not_use_ext_select() {
        let group = IVB_PCU_EVENT_GROUPS[4];

        for event in &group.events[..3] {
            assert!(matches!(event.kind, SnbPcuEventKind::PackageCState(_)));
            assert!(!event.ext_sel);
            assert_eq!(counter_control(*event) & (1 << 21), 0);
        }
        assert_eq!(group.events[0].event, 0x2a);
        assert_eq!(group.events[1].event, 0x2c);
        assert_eq!(group.events[2].event, 0x2d);
    }

    #[test]
    fn clock_estimate_scales_ticks_to_other_slices() {
        let estimate = Measurement {
            running: Duration::from_millis(20),
            value: 16_000_000,
        };

        assert_eq!(estimate.ticks_for(Duration::from_millis(10)), 8_000_000.0);
        assert_eq!(estimate.ticks_for(Duration::from_millis(40)), 32_000_000.0);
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
        let metrics = SnbPcuMetrics::from_measurements(BTreeMap::from([(
            PcuPackageScope { package_id: 0 },
            BTreeMap::from([
                (
                    SnbPcuEventKind::Clockticks,
                    Measurement {
                        running: Duration::from_secs(1),
                        value: 100,
                    },
                ),
                (
                    SnbPcuEventKind::CoreCState(PcuCoreCState::C0),
                    Measurement {
                        running: Duration::from_secs(1),
                        value: 250,
                    },
                ),
                (
                    SnbPcuEventKind::FrequencyLimit(PcuFrequencyLimitReason::Power),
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
