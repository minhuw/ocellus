use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use crate::metal::msr::Msr;
use crate::metrics::common::{average_f64, events_per_second, ratio_f64};
use crate::metrics::pcu::{
    PcuClockMetrics, PcuCoreCState, PcuCoreCStateMetrics, PcuScope, PcuScopeCStateLabels,
    PcuScopeLabels, register_frequency,
};
use crate::metrics::uncore::skx::{UncoreLeader, uncore_leaders};
use crate::metrics::uncore::spr::{
    UncoreBoxDiscovery, UncoreDiscoverySocketBoxes, discover_uncore_boxes, msr_boxes_by_leader,
};
use crate::metrics::uncore::spr_pmon::{self, RESET_SEQUENCE};
use crate::metrics::uncore::timing::measure_units;
use crate::metrics::uncore::{self, wrapping_delta};

const COUNTER_COUNT: usize = 4;
const PCU_DISCOVERY_BOX_TYPE: u16 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SprPcuEventKind {
    Clockticks,
    CoreCState(PcuCoreCState),
    Unused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SprPcuEventSpec {
    event: u8,
    kind: SprPcuEventKind,
}

impl SprPcuEventSpec {
    const fn new(kind: SprPcuEventKind, event: u8) -> Self {
        Self { event, kind }
    }

    const fn unused() -> Self {
        Self::new(SprPcuEventKind::Unused, 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SprPcuEventGroup {
    events: [SprPcuEventSpec; COUNTER_COUNT],
}

const SPR_PCU_EVENT_GROUP: SprPcuEventGroup = SprPcuEventGroup {
    events: [
        SprPcuEventSpec::new(SprPcuEventKind::Clockticks, 0x01),
        SprPcuEventSpec::new(SprPcuEventKind::CoreCState(PcuCoreCState::C0), 0x35),
        SprPcuEventSpec::new(SprPcuEventKind::CoreCState(PcuCoreCState::C6), 0x37),
        SprPcuEventSpec::unused(),
    ],
};

#[derive(Clone, Debug, serde::Serialize)]
pub struct SprPcuMetrics {
    pub clocks: Vec<PcuClockMetrics<PcuScope>>,
    pub core_c_states: Vec<PcuCoreCStateMetrics<PcuScope>>,
}

impl SprPcuMetrics {
    fn from_measurements(
        measurements: BTreeMap<PcuScope, Vec<SprPcuReading>>,
    ) -> Result<Self, String> {
        let mut clocks = Vec::new();
        let mut core_c_states = Vec::new();

        for (scope, readings) in measurements {
            // Several boxes can share a scope. Weight occupancy by PCLK ticks
            // over a common window, independent of each box's enabled time.
            let mut frequencies = Vec::new();
            let mut occupancy = BTreeMap::<PcuCoreCState, f64>::new();
            for reading in readings {
                let ticks = reading
                    .counters
                    .get(&SprPcuEventKind::Clockticks)
                    .ok_or_else(|| {
                        format!("PCU clockticks measurement is missing for {scope:?}")
                    })?;
                frequencies.push(events_per_second(*ticks, reading.running));
                for (kind, value) in reading.counters {
                    if let SprPcuEventKind::CoreCState(state) = kind {
                        *occupancy.entry(state).or_default() +=
                            events_per_second(value, reading.running);
                    }
                }
            }
            let total_hz = frequencies.iter().sum();
            clocks.push(PcuClockMetrics {
                frequency_hz: average_f64(frequencies.into_iter()),
                scope,
            });
            for (c_state, rate) in occupancy {
                core_c_states.push(PcuCoreCStateMetrics {
                    average_cores: ratio_f64(rate, total_hz),
                    c_state,
                    scope,
                });
            }
        }

        Ok(Self {
            clocks,
            core_c_states,
        })
    }
}

#[derive(Debug)]
pub struct SprPcuCollector {
    packages: Vec<SprPcuPackage>,
}

impl SprPcuCollector {
    pub fn new() -> Result<Self, String> {
        let packages = discover_packages()?;
        probe_writable_msrs(&packages)?;

        Ok(Self { packages })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<SprPcuMetrics, String> {
        if interval.is_zero() {
            return Err("SPR/EMR PCU measure interval must be non-zero".to_string());
        }

        program_packages(&self.packages)?;

        let running = measure_units(
            &self.packages,
            interval,
            |package| package.unit.unfreeze(),
            |package| package.unit.freeze(),
        )
        .await?;
        let readings = read_packages(&self.packages, running, |unit, index| {
            Msr::open_readonly(unit.cpu)?.read(unit.counter_address(index))
        })?;
        SprPcuMetrics::from_measurements(readings)
    }
}

fn slot_offset(first: u8, index: usize) -> u64 {
    u64::from(first) + index as u64
}

pub(crate) fn validate_registers(
    unit: UncoreBoxDiscovery,
    mut claim: impl FnMut(&'static str, u64, u64) -> Result<(), String>,
) -> Result<(), String> {
    unit.check_layout(COUNTER_COUNT, 1..=64)?;
    claim("unit control", 0, 1)?;
    // Programming clears even unused controls. Only enabled counters are read.
    for (index, event) in SPR_PCU_EVENT_GROUP.events.iter().enumerate() {
        claim("control", slot_offset(unit.control_offset, index), 1)?;
        if event.kind != SprPcuEventKind::Unused {
            claim("counter", slot_offset(unit.counter_offset, index), 1)?;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct SprPcuUnit {
    control_offset: u8,
    counter_offset: u8,
    counter_width: u32,
    cpu: u32,
    unit_control: u64,
}

impl SprPcuUnit {
    fn new(cpu: u32, box_pmu: UncoreBoxDiscovery) -> Self {
        Self {
            control_offset: box_pmu.control_offset,
            counter_offset: box_pmu.counter_offset,
            counter_width: u32::from(box_pmu.bit_width),
            cpu,
            unit_control: box_pmu.box_control,
        }
    }

    fn freeze(&self) -> Result<(), String> {
        self.write_unit_control(spr_pmon::UNIT_FREEZE)
    }

    fn freeze_and_reset(&self) -> Result<(), String> {
        spr_pmon::write_sequence(&RESET_SEQUENCE, |word| self.write_unit_control(word))
    }

    fn program(&self) -> Result<(), String> {
        uncore::write_msrs(self.cpu, self.event_writes())
    }

    fn event_writes(&self) -> impl Iterator<Item = (u64, u64)> {
        uncore::counter_writes(
            self.control_address(0),
            SPR_PCU_EVENT_GROUP
                .events
                .map(|event| u64::from(counter_control(event))),
        )
    }

    fn unfreeze(&self) -> Result<(), String> {
        self.write_unit_control(spr_pmon::UNIT_UNFREEZE)
    }

    fn write_unit_control(&self, value: u32) -> Result<(), String> {
        Msr::open(self.cpu)?.write(self.unit_control, u64::from(value))
    }

    fn control_address(&self, counter_index: usize) -> u64 {
        self.unit_control + slot_offset(self.control_offset, counter_index)
    }

    fn counter_address(&self, counter_index: usize) -> u64 {
        self.unit_control + slot_offset(self.counter_offset, counter_index)
    }
}

#[derive(Debug)]
struct SprPcuPackage {
    scope: PcuScope,
    unit: SprPcuUnit,
}

#[derive(Debug)]
struct SprPcuReading {
    running: Duration,
    counters: BTreeMap<SprPcuEventKind, u64>,
}

#[derive(Debug)]
pub struct SprPcuPrometheusMetrics {
    core_c_state_average_cores: Family<PcuScopeCStateLabels, Gauge<f64, AtomicU64>>,
    frequency: Family<PcuScopeLabels, Gauge<f64, AtomicU64>>,
}

impl SprPcuPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        let metrics = Self {
            core_c_state_average_cores: Family::default(),
            frequency: register_frequency(
                registry,
                "Mean PCLK frequency in hertz across PCU boxes in this scope, each measured over its own enabled time",
            ),
        };

        registry.register(
            "ocellus_pcu_core_c_state_average_cores",
            "Average cores in the C-state, computed as the sum of PCU occupancy rates divided by the sum of PCLK frequencies in this scope",
            metrics.core_c_state_average_cores.clone(),
        );

        metrics
    }

    pub fn update(&self, metrics: SprPcuMetrics) {
        for metric in metrics.clocks {
            self.frequency
                .get_or_create(&PcuScopeLabels::new(metric.scope))
                .set(metric.frequency_hz);
        }
        for metric in metrics.core_c_states {
            self.core_c_state_average_cores
                .get_or_create(&PcuScopeCStateLabels::new(metric.scope, metric.c_state))
                .set(metric.average_cores);
        }
    }
}

fn counter_control(event: SprPcuEventSpec) -> u32 {
    if matches!(event.kind, SprPcuEventKind::Unused) {
        return 0;
    }

    spr_pmon::counter_control(event.event, 0)
}

fn discover_packages() -> Result<Vec<SprPcuPackage>, String> {
    let sockets = discover_uncore_boxes(PCU_DISCOVERY_BOX_TYPE)?;
    pcu_packages(uncore_leaders()?, sockets)
}

fn pcu_packages(
    leaders: Vec<UncoreLeader>,
    sockets: Vec<UncoreDiscoverySocketBoxes>,
) -> Result<Vec<SprPcuPackage>, String> {
    let mut packages = Vec::new();
    for (leader, boxes) in msr_boxes_by_leader("PCU", leaders, sockets)? {
        for box_pmu in boxes {
            packages.push(SprPcuPackage {
                scope: PcuScope::from_uncore_scope(leader.scope),
                unit: SprPcuUnit::new(leader.cpu, box_pmu),
            });
        }
    }
    Ok(packages)
}

fn probe_writable_msrs(packages: &[SprPcuPackage]) -> Result<(), String> {
    for package in packages {
        package.unit.freeze_and_reset()?;
    }
    Ok(())
}

fn program_packages(packages: &[SprPcuPackage]) -> Result<(), String> {
    for package in packages {
        package.unit.freeze_and_reset()?;
        package.unit.program()?;
    }
    Ok(())
}

fn read_packages(
    packages: &[SprPcuPackage],
    running: Vec<Duration>,
    read: impl Fn(&SprPcuUnit, usize) -> Result<u64, String>,
) -> Result<BTreeMap<PcuScope, Vec<SprPcuReading>>, String> {
    let mut readings = BTreeMap::new();
    for (package, running) in packages.iter().zip(running) {
        let mut counters = BTreeMap::new();
        for (index, event) in SPR_PCU_EVENT_GROUP.events.iter().enumerate() {
            if event.kind != SprPcuEventKind::Unused {
                let raw = read(&package.unit, index)?;
                counters.insert(
                    event.kind,
                    wrapping_delta(0, raw, package.unit.counter_width),
                );
            }
        }
        readings
            .entry(package.scope)
            .or_insert_with(Vec::new)
            .push(SprPcuReading { running, counters });
    }
    Ok(readings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::uncore::mask_counter;

    #[test]
    fn mainline_spr_emr_events_are_clockticks_c0_and_c6() {
        assert_eq!(SPR_PCU_EVENT_GROUP.events[0].event, 0x01);
        assert_eq!(SPR_PCU_EVENT_GROUP.events[1].event, 0x35);
        assert_eq!(SPR_PCU_EVENT_GROUP.events[2].event, 0x37);
        assert!(matches!(
            SPR_PCU_EVENT_GROUP.events[3].kind,
            SprPcuEventKind::Unused
        ));
    }

    #[test]
    fn spr_emr_msr_counter_control_uses_raw_event_config() {
        assert_eq!(
            SPR_PCU_EVENT_GROUP.events.map(counter_control),
            [0x01, 0x35, 0x37, 0]
        );
        assert_eq!(
            counter_control(SprPcuEventSpec::new(SprPcuEventKind::Unused, 0x35)),
            0
        );
    }

    #[test]
    fn matches_all_pcu_msr_boxes_to_exact_cpu_scopes() {
        let [a, b] = [0, 1].map(|die| UncoreLeader {
            cpu: 8 * die,
            scope: crate::metrics::uncore::skx::UncoreScope {
                package_id: 2,
                die_id: Some(die),
                die_group_id: None,
            },
        });
        let pcu = |id: u64| {
            UncoreBoxDiscovery::from_words([
                4 | (2 << 8) | (48 << 16) | (8 << 24),
                0x1c00 + id * 0x10,
                u64::from(PCU_DISCOVERY_BOX_TYPE) | (id << 16),
            ])
        };
        let mmio = UncoreBoxDiscovery {
            access_type: 1,
            ..pcu(2)
        };
        let first = UncoreDiscoverySocketBoxes {
            scope: a.scope,
            boxes: vec![pcu(0), mmio, pcu(1)],
        };
        let mut second = UncoreDiscoverySocketBoxes {
            scope: b.scope,
            boxes: vec![pcu(0)],
        };
        let packages = pcu_packages(vec![a, b], vec![second.clone(), first.clone()]).unwrap();
        assert_eq!(
            packages
                .iter()
                .map(|p| (p.unit.cpu, p.scope.die_id, p.unit.unit_control))
                .collect::<Vec<_>>(),
            [
                (0, Some(0), 0x1c00),
                (0, Some(0), 0x1c10),
                (8, Some(1), 0x1c00)
            ]
        );
        assert!(
            pcu_packages(vec![a], vec![first.clone(), second.clone()])
                .unwrap_err()
                .contains("no CPU leader")
        );
        assert!(
            pcu_packages(vec![a, b], vec![first.clone()])
                .unwrap_err()
                .contains("CPU 8")
        );
        for boxes in [vec![], vec![mmio]] {
            second.boxes = boxes;
            let error = pcu_packages(vec![a, b], vec![first.clone(), second.clone()]).unwrap_err();
            assert!(
                error.contains("PCU") && error.contains("die_id: Some(1)"),
                "{error}"
            );
        }
    }

    #[test]
    fn spr_emr_msr_addresses_use_discovered_box_control_base() {
        let unit = SprPcuUnit {
            control_offset: 0x20,
            counter_offset: 0x08,
            counter_width: 48,
            cpu: 0,
            unit_control: 0x1c00,
        };

        assert_eq!(
            unit.event_writes().collect::<Vec<_>>(),
            [(0x1c20, 1), (0x1c21, 0x35), (0x1c22, 0x37), (0x1c23, 0)]
        );
        assert_eq!(unit.control_address(0), 0x1c20);
        assert_eq!(unit.control_address(3), 0x1c23);
        assert_eq!(unit.counter_address(0), 0x1c08);
        assert_eq!(unit.counter_address(3), 0x1c0b);
    }

    #[test]
    fn masks_discovered_counter_widths() {
        assert_eq!(mask_counter(u64::MAX, 64), u64::MAX);
        assert_eq!(mask_counter((1_u64 << 50) | 7, 48), 7);
    }

    #[test]
    fn computes_counter_delta_for_discovered_widths() {
        assert_eq!(wrapping_delta(u64::MAX - 4, 2, 64), 7);
        assert_eq!(wrapping_delta((1_u64 << 48) - 4, 2, 48), 6);
    }

    #[test]
    fn combines_box_rates_only_within_each_die() {
        let packages = [(0, 48, 0x1c00), (1, 64, 0x1c00), (0, 48, 0x1c10)].map(
            |(die, width, unit_control)| SprPcuPackage {
                scope: PcuScope {
                    die_group_id: None,
                    die_id: Some(die),
                    package_id: 0,
                },
                unit: SprPcuUnit {
                    control_offset: 2,
                    counter_offset: 8,
                    counter_width: width,
                    cpu: die,
                    unit_control,
                },
            },
        );
        let ms = Duration::from_millis;
        let raw = [1 << 63, 0, 1 << 62];
        let readings = read_packages(&packages, vec![ms(250), ms(1000), ms(500)], |unit, slot| {
            Ok(match (unit.cpu, unit.unit_control) {
                (0, 0x1c00) => (1 << 48) | [1, 1, 0][slot],
                (0, 0x1c10) => [4, 0, 2][slot],
                (1, _) => raw[slot],
                _ => unreachable!(),
            })
        })
        .unwrap();
        let metrics = SprPcuMetrics::from_measurements(readings).unwrap();
        assert_eq!(metrics.clocks.len(), 2);
        assert_eq!(metrics.clocks[0].frequency_hz, 6.0);
        assert_eq!(metrics.clocks[1].frequency_hz, raw[0] as f64);
        assert_eq!(metrics.core_c_states.len(), 4);
        assert_eq!(metrics.core_c_states[0].average_cores, 1.0 / 3.0);
        assert_eq!(metrics.core_c_states[1].average_cores, 1.0 / 3.0);
        assert_eq!(metrics.core_c_states[3].average_cores, 0.5);
    }

    #[test]
    fn derives_core_c_state_average() {
        let scope = PcuScope {
            die_group_id: None,
            die_id: None,
            package_id: 0,
        };
        let metrics = SprPcuMetrics::from_measurements(BTreeMap::from([(
            scope,
            vec![SprPcuReading {
                running: Duration::from_secs(1),
                counters: BTreeMap::from([
                    (SprPcuEventKind::Clockticks, 100),
                    (SprPcuEventKind::CoreCState(PcuCoreCState::C6), 300),
                ]),
            }],
        )]))
        .unwrap();

        assert_eq!(metrics.clocks[0].frequency_hz, 100.0);
        assert_eq!(metrics.core_c_states[0].average_cores, 3.0);
    }
}
