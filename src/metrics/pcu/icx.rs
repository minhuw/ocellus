use std::sync::atomic::AtomicU64;
use std::time::Duration;

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon::{self, PLAIN_UNIT as UNIT};
use crate::metal::msr::Msr;
use crate::metrics::common::events_per_second;
use crate::metrics::pcu::{
    FREQUENCY_HELP, PcuClockMetrics, PcuScope, PcuScopeLabels, register_frequency,
};
use crate::metrics::uncore::skx::{UncoreScope, mask_counter, uncore_leaders};
use crate::metrics::uncore::timing::measure_units;

const COUNTER_WIDTH: u32 = 48;
const PCU_COUNTER_BASE: u64 = 0x717;
const PCU_CONTROL_BASE: u64 = 0x711;
const PCU_BOX_CONTROL: u64 = 0x710;

#[derive(Clone, Debug, serde::Serialize)]
pub struct IcxPcuMetrics {
    pub clocks: Vec<PcuClockMetrics<PcuScope>>,
}

impl IcxPcuMetrics {
    fn from_readings(readings: Vec<IcxPcuReading>) -> Self {
        Self {
            clocks: readings
                .into_iter()
                .map(|reading| PcuClockMetrics {
                    frequency_hz: events_per_second(reading.ticks, reading.running),
                    scope: PcuScope::from_uncore_scope(reading.scope),
                })
                .collect(),
        }
    }
}

#[derive(Debug)]
pub struct IcxPcuCollector {
    packages: Vec<IcxPcuPackage>,
}

impl IcxPcuCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        let model = architecture.intel_server_model();
        if !matches!(model, IntelServerCpuModel::IceLakeXeon) {
            return Err(format!(
                "Ice Lake PCU collection is not supported for {model:?}"
            ));
        }

        let packages = discover_packages()?;
        probe_writable_msrs(&packages)?;

        Ok(Self { packages })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<IcxPcuMetrics, String> {
        if interval.is_zero() {
            return Err("Ice Lake PCU measure interval must be non-zero".to_string());
        }

        program_packages(&self.packages)?;

        let running = measure_units(
            &self.packages,
            interval,
            |package| package.unit.unfreeze(),
            |package| package.unit.freeze(),
        )
        .await?;
        let readings = read_packages(&self.packages, running, |unit| unit.read())?;

        Ok(IcxPcuMetrics::from_readings(readings))
    }
}

#[derive(Clone, Copy, Debug)]
struct IcxPcuUnit {
    cpu: u32,
}

impl IcxPcuUnit {
    fn freeze(self) -> Result<(), String> {
        self.write_unit_control(UNIT.freeze)
    }

    fn program_writes() -> [(u64, u64); 2] {
        [
            (PCU_BOX_CONTROL, u64::from(UNIT.freeze_and_reset)),
            (
                PCU_CONTROL_BASE,
                u64::from(pmon::counter_control(0x00, 0, true)),
            ),
        ]
    }

    fn read(self) -> Result<u64, String> {
        Msr::open_readonly(self.cpu)?.read(PCU_COUNTER_BASE)
    }

    fn unfreeze(self) -> Result<(), String> {
        self.write_unit_control(UNIT.unfreeze)
    }

    fn write_unit_control(self, value: u32) -> Result<(), String> {
        Msr::open(self.cpu)?.write(PCU_BOX_CONTROL, u64::from(value))
    }

    fn probe_writable(self) -> Result<(), String> {
        let msr = Msr::open(self.cpu)?;
        msr.write(PCU_BOX_CONTROL, u64::from(UNIT.freeze))?;
        msr.write(PCU_CONTROL_BASE, 0)?;
        Ok(())
    }
}

#[derive(Debug)]
struct IcxPcuPackage {
    scope: UncoreScope,
    unit: IcxPcuUnit,
}

#[derive(Clone, Copy, Debug)]
struct IcxPcuReading {
    running: Duration,
    scope: UncoreScope,
    ticks: u64,
}

#[derive(Debug)]
pub struct IcxPcuPrometheusMetrics {
    frequency: Family<PcuScopeLabels, Gauge<f64, AtomicU64>>,
}

impl IcxPcuPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        Self {
            frequency: register_frequency(registry, FREQUENCY_HELP),
        }
    }

    pub fn update(&self, metrics: IcxPcuMetrics) {
        for metric in metrics.clocks {
            self.frequency
                .get_or_create(&PcuScopeLabels::new(metric.scope))
                .set(metric.frequency_hz);
        }
    }
}

fn discover_packages() -> Result<Vec<IcxPcuPackage>, String> {
    let packages = uncore_leaders()?
        .into_iter()
        .map(|leader| IcxPcuPackage {
            scope: leader.scope,
            unit: IcxPcuUnit { cpu: leader.cpu },
        })
        .collect::<Vec<_>>();

    if packages.is_empty() {
        return Err("failed to discover any Ice Lake PCU packages".to_string());
    }

    Ok(packages)
}

fn probe_writable_msrs(packages: &[IcxPcuPackage]) -> Result<(), String> {
    for package in packages {
        package.unit.probe_writable()?;
    }
    Ok(())
}

fn program_packages(packages: &[IcxPcuPackage]) -> Result<(), String> {
    for package in packages {
        for (address, value) in IcxPcuUnit::program_writes() {
            Msr::open(package.unit.cpu)?.write(address, value)?;
        }
    }
    Ok(())
}

fn read_packages(
    packages: &[IcxPcuPackage],
    running: Vec<Duration>,
    read: impl Fn(IcxPcuUnit) -> Result<u64, String>,
) -> Result<Vec<IcxPcuReading>, String> {
    packages
        .iter()
        .zip(running)
        .map(|(package, running)| {
            Ok(IcxPcuReading {
                running,
                scope: package.scope,
                ticks: mask_counter(read(package.unit)?, COUNTER_WIDTH),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_control_does_not_use_freeze_enable_bit() {
        assert_eq!(UNIT.freeze, 0x100);
        assert_eq!(UNIT.freeze_and_reset, 0x103);
        assert_eq!(UNIT.unfreeze, 0);
    }

    #[test]
    fn programs_only_clockticks() {
        assert_eq!(
            IcxPcuUnit::program_writes(),
            [(0x710, 0x103), (0x711, 0x0052_0000)]
        );
    }

    #[test]
    fn enabled_pcu_controls_match_all_event_codes() {
        for event in 0..=u8::MAX {
            assert_eq!(
                pmon::counter_control(event, 0, true),
                0x0052_0000 | u32::from(event)
            );
        }
    }

    #[test]
    fn masks_and_times_each_die_independently() {
        let packages = [1, 0].map(|die| IcxPcuPackage {
            scope: UncoreScope {
                die_group_id: None,
                die_id: Some(die),
                package_id: 0,
            },
            unit: IcxPcuUnit { cpu: die },
        });
        let times = vec![Duration::from_millis(400), Duration::from_millis(2)];
        let readings = read_packages(&packages, times, |unit| {
            Ok((1 << 48) | if unit.cpu == 1 { 3 } else { 1 })
        })
        .unwrap();
        let metrics = IcxPcuMetrics::from_readings(readings);
        assert_eq!(metrics.clocks[0].scope.die_id, Some(1));
        assert_eq!(metrics.clocks[0].frequency_hz, 7.5);
        assert_eq!(metrics.clocks[1].scope.die_id, Some(0));
        assert_eq!(metrics.clocks[1].frequency_hz, 500.0);
    }

    #[test]
    fn converts_ticks_to_frequency() {
        let metrics = IcxPcuMetrics::from_readings(vec![IcxPcuReading {
            running: Duration::from_secs(2),
            scope: UncoreScope {
                die_group_id: None,
                die_id: None,
                package_id: 0,
            },
            ticks: 200,
        }]);

        assert_eq!(metrics.clocks[0].frequency_hz, 100.0);
    }
}
