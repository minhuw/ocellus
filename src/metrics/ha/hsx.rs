use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal;
use crate::metal::arch::skx::pmon;
use crate::metal::pci::{PciBus, PciDeviceSpec};
use crate::metrics::common::{
    BYTES_PER_CACHE_LINE, events_per_second, measurement_schedule, ratio_f64,
};
use crate::metrics::ha::{REQUEST_UMASKS, REQUESTS_EVENT, RequestMeasurements};
use crate::metrics::uncore;
use crate::metrics::uncore::hsx::{
    self, HsxConfigBox, HsxUncoreScope, HsxUncoreSpec, HsxUncoreUnit,
};
use crate::metrics::uncore::timing::measure_units;
use crate::pmu_config::types::{BoxType, CountAccumulator, PmuConfig, UncoreCounts};
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

pub(super) const HA_CONFIG_BOX: HsxConfigBox = HsxConfigBox {
    box_type: BoxType::Ha,
    name: "HA",
    unit: "unit",
    fixed: false,
};

const HA_EVENT_GROUPS: [[u8; hsx::COUNTER_COUNT]; 1] = [REQUEST_UMASKS];

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct HsxHaMetricsByScope {
    pub local_read_bytes_per_second: f64,
    pub local_read_ratio: f64,
    pub local_write_bytes_per_second: f64,
    pub local_write_ratio: f64,
    pub remote_read_bytes_per_second: f64,
    pub remote_write_bytes_per_second: f64,
    #[serde(flatten)]
    pub scope: HsxUncoreScope,
}

impl HsxHaMetricsByScope {
    fn from_rates(scope: HsxUncoreScope, rates: [f64; 4]) -> Self {
        let [local_read, remote_read, local_write, remote_write] = rates;
        Self {
            local_read_bytes_per_second: local_read * BYTES_PER_CACHE_LINE,
            local_read_ratio: ratio_f64(local_read, local_read + remote_read),
            local_write_bytes_per_second: local_write * BYTES_PER_CACHE_LINE,
            local_write_ratio: ratio_f64(local_write, local_write + remote_write),
            remote_read_bytes_per_second: remote_read * BYTES_PER_CACHE_LINE,
            remote_write_bytes_per_second: remote_write * BYTES_PER_CACHE_LINE,
            scope,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct HsxHaMetrics {
    pub scopes: Vec<HsxHaMetricsByScope>,
}

impl HsxHaMetrics {
    pub(super) fn from_measurements(measurements: RequestMeasurements) -> Self {
        let mut rates = BTreeMap::<HsxUncoreScope, [f64; 4]>::new();
        for ((scope, _), counts) in measurements {
            let totals = rates.entry(scope).or_default();
            for (total, value) in totals.iter_mut().zip(counts.values) {
                *total += events_per_second(value, counts.running);
            }
        }
        let scopes = rates
            .into_iter()
            .map(|(scope, rates)| HsxHaMetricsByScope::from_rates(scope, rates))
            .collect();
        Self { scopes }
    }
}

#[derive(Debug)]
pub struct HsxHaCollector {
    units: Vec<HsxHaUnit>,
    config: Option<CountAccumulator>,
    next_group: usize,
}

impl HsxHaCollector {
    /// The home agents of each package that PMU configs can program.
    /// Unit id: 0 for D18:F1, 1 for D18:F5.
    pub fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        hsx::unit_map(self.units.iter().map(HsxHaUnit::config_unit))
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    pub fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        // The default sample resets and programs every home agent on every
        // slice.
        let Some(config) = config else {
            self.config = None;
            return Ok(());
        };
        HA_CONFIG_BOX.check_config(&config.program, &self.config_units())?;
        self.config = Some(CountAccumulator::new(config));

        Ok(())
    }

    /// Samples the set config for `interval`; `cycle` sets the group temporal
    /// groups start from. Its counts are cumulative since the config was set.
    pub async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        let accumulator = self
            .config
            .as_mut()
            .ok_or_else(|| "no PMU config is set for HSX HA".to_string())?;
        let units = self
            .units
            .iter()
            .map(|unit| (unit.config_unit(), &unit.unit))
            .collect::<Vec<_>>();

        HA_CONFIG_BOX
            .sample_config(&units, accumulator, interval, cycle)
            .await
    }
}

impl HsxHaCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        Ok(Self {
            units: discover_units(architecture.intel_server_model())?,
            config: None,
            next_group: 0,
        })
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<HsxHaMetrics, String> {
        if interval.is_zero() {
            return Err("HSX HA measure interval must be non-zero".to_string());
        }

        let mut measurements = RequestMeasurements::new();

        for (group, duration) in self.schedule(interval) {
            program_units(&self.units, group)?;
            let running = measure_units(
                &self.units,
                duration,
                |unit| unit.unit.unfreeze(),
                |unit| unit.unit.freeze(),
            )
            .await?;
            read_units(&self.units, &running, &mut measurements)?;
        }

        self.rotate_group();

        Ok(HsxHaMetrics::from_measurements(measurements))
    }

    fn rotate_group(&mut self) {
        self.next_group = (self.next_group + 1) % HA_EVENT_GROUPS.len();
    }

    fn schedule(
        &self,
        interval: Duration,
    ) -> impl ExactSizeIterator<Item = ([u8; hsx::COUNTER_COUNT], Duration)> {
        measurement_schedule(&HA_EVENT_GROUPS, self.next_group, interval)
    }
}

#[derive(Debug)]
pub struct HsxHaPrometheusMetrics {
    local_read_bytes_per_second: Family<HsxHaScopeLabels, Gauge<f64, AtomicU64>>,
    local_read_ratio: Family<HsxHaScopeLabels, Gauge<f64, AtomicU64>>,
    local_write_bytes_per_second: Family<HsxHaScopeLabels, Gauge<f64, AtomicU64>>,
    local_write_ratio: Family<HsxHaScopeLabels, Gauge<f64, AtomicU64>>,
    remote_read_bytes_per_second: Family<HsxHaScopeLabels, Gauge<f64, AtomicU64>>,
    remote_write_bytes_per_second: Family<HsxHaScopeLabels, Gauge<f64, AtomicU64>>,
}

impl HsxHaPrometheusMetrics {
    pub fn register(registry: &mut Registry) -> Self {
        let metrics = Self {
            local_read_bytes_per_second: Family::<HsxHaScopeLabels, Gauge<f64, AtomicU64>>::default(
            ),
            local_read_ratio: Family::<HsxHaScopeLabels, Gauge<f64, AtomicU64>>::default(),
            local_write_bytes_per_second:
                Family::<HsxHaScopeLabels, Gauge<f64, AtomicU64>>::default(),
            local_write_ratio: Family::<HsxHaScopeLabels, Gauge<f64, AtomicU64>>::default(),
            remote_read_bytes_per_second:
                Family::<HsxHaScopeLabels, Gauge<f64, AtomicU64>>::default(),
            remote_write_bytes_per_second:
                Family::<HsxHaScopeLabels, Gauge<f64, AtomicU64>>::default(),
        };

        registry.register(
            "ocellus_haswell_ha_local_read_bytes_per_second",
            "Interval-derived Haswell HA local read request bandwidth in bytes per second",
            metrics.local_read_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_ha_local_read_ratio",
            "Haswell HA local read request ratio",
            metrics.local_read_ratio.clone(),
        );
        registry.register(
            "ocellus_haswell_ha_local_write_bytes_per_second",
            "Interval-derived Haswell HA local write request bandwidth in bytes per second",
            metrics.local_write_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_ha_local_write_ratio",
            "Haswell HA local write request ratio",
            metrics.local_write_ratio.clone(),
        );
        registry.register(
            "ocellus_haswell_ha_remote_read_bytes_per_second",
            "Interval-derived Haswell HA remote read request bandwidth in bytes per second",
            metrics.remote_read_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_haswell_ha_remote_write_bytes_per_second",
            "Interval-derived Haswell HA remote write request bandwidth in bytes per second",
            metrics.remote_write_bytes_per_second.clone(),
        );

        metrics
    }

    pub fn update(&self, metrics: HsxHaMetrics) {
        for scope in metrics.scopes {
            let labels = HsxHaScopeLabels::from_scope(scope.scope);

            self.local_read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.local_read_bytes_per_second);
            self.local_read_ratio
                .get_or_create(&labels)
                .set(scope.local_read_ratio);
            self.local_write_bytes_per_second
                .get_or_create(&labels)
                .set(scope.local_write_bytes_per_second);
            self.local_write_ratio
                .get_or_create(&labels)
                .set(scope.local_write_ratio);
            self.remote_read_bytes_per_second
                .get_or_create(&labels)
                .set(scope.remote_read_bytes_per_second);
            self.remote_write_bytes_per_second
                .get_or_create(&labels)
                .set(scope.remote_write_bytes_per_second);
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct HsxHaScopeLabels {
    package: String,
}

impl HsxHaScopeLabels {
    fn from_scope(scope: HsxUncoreScope) -> Self {
        Self {
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Debug)]
struct HsxHaUnit {
    /// Index in the model's HA table, kept when the other home agent is absent.
    id: u16,
    scope: HsxUncoreScope,
    unit: HsxUncoreUnit,
}

impl HsxHaUnit {
    /// The home agent's package and unit id in PMU configs.
    fn config_unit(&self) -> (u16, u16) {
        (self.scope.package_id as u16, self.id)
    }
}

pub(super) fn request_writes(
    umasks: [u8; hsx::COUNTER_COUNT],
) -> impl Iterator<Item = (u64, u32)> + Clone {
    uncore::default_counter_writes(
        hsx::CTL_OFFSETS,
        umasks.map(|umask| Some((REQUESTS_EVENT, umask))),
        None,
        None,
    )
}

fn discover_units(model: IntelServerCpuModel) -> Result<Vec<HsxHaUnit>, String> {
    let spec = HsxUncoreSpec::from_model(model)
        .ok_or_else(|| format!("HSX HA collection is not supported for {model:?}"))?;
    discover_units_on_buses(model, &hsx::bus_scopes(spec)?, |ha, bus| {
        metal::pci::probe_intel_device_matching_spec_on_bus(ha, bus)?
            .map(HsxUncoreUnit::new)
            .transpose()
    })
}

fn discover_units_on_buses(
    model: IntelServerCpuModel,
    buses: &[hsx::HsxSocketBusScope],
    mut open: impl FnMut(PciDeviceSpec, PciBus) -> Result<Option<HsxUncoreUnit>, String>,
) -> Result<Vec<HsxHaUnit>, String> {
    let agents = metal::arch::hsx::pci::ha_units(model)
        .ok_or_else(|| format!("HSX HA collection is not supported for {model:?}"))?;
    let mut units = Vec::with_capacity(buses.len() * agents.len());
    for &hsx::HsxSocketBusScope { bus, scope } in buses {
        let start = units.len();
        for (id, ha) in agents.into_iter().enumerate() {
            let context =
                |error| format!("{model:?} HA{id} on package {}: {error}", scope.package_id);
            let Some(unit) = open(ha, bus).map_err(context)? else {
                continue;
            };
            // Recheck on the writable handle before it can reach either sampler.
            let ids = unit.read_dword(0).map_err(context)?;
            ha.verify_on_bus(bus, ids).map_err(context)?;
            units.push(HsxHaUnit {
                id: id as u16,
                scope,
                unit,
            });
        }
        if units.len() == start {
            return Err(format!(
                "no {model:?} HA units on package {} (PCI bus {bus})",
                scope.package_id
            ));
        }
    }
    if units.is_empty() {
        return Err(format!("failed to discover any {model:?} HA units"));
    }

    Ok(units)
}

fn program_units(units: &[HsxHaUnit], group: [u8; hsx::COUNTER_COUNT]) -> Result<(), String> {
    uncore::program_pci_units(
        units
            .iter()
            .map(|unit| (&unit.unit.device, pmon::UNIT_FREEZE_AND_RESET)),
        request_writes(group),
    )
}

fn read_units(
    units: &[HsxHaUnit],
    running: &[Duration],
    measurements: &mut RequestMeasurements,
) -> Result<(), String> {
    for (unit, &time) in units.iter().zip(running) {
        let mut values = [0; hsx::COUNTER_COUNT];
        for (index, value) in values.iter_mut().enumerate() {
            *value = unit.unit.read_counter(index)?;
        }
        measurements
            .entry((unit.scope, unit.id))
            .or_default()
            .add(values, time);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::ha::RequestCounts;
    use crate::metrics::uncore::config::{ConfigTarget, config_schedule, config_targets};
    use crate::metrics::uncore::hsx::config_fixtures::*;
    use crate::pmu_config::types::{ChaFilters, CountUnit, CounterSlot, Grouping};

    #[test]
    fn computes_hsx_ha_metrics() {
        let metrics = HsxHaMetrics::from_measurements(BTreeMap::from([(
            (test_scope(), 0),
            RequestCounts {
                values: [100, 300, 200, 200],
                running: Duration::from_millis(100),
            },
        )]));

        let ha = metrics.scopes[0];

        assert_eq!(ha.local_read_bytes_per_second, 64_000.0);
        assert_eq!(ha.remote_read_bytes_per_second, 192_000.0);
        assert_eq!(ha.local_write_bytes_per_second, 128_000.0);
        assert_eq!(ha.remote_write_bytes_per_second, 128_000.0);
        assert_eq!(ha.local_read_ratio, 0.25);
        assert_eq!(ha.local_write_ratio, 0.5);
    }

    #[test]
    fn sums_events_over_the_units_of_a_package() {
        let mut measurements = RequestMeasurements::new();
        let ms = Duration::from_millis;
        for value in [10, 30] {
            measurements
                .entry((test_scope(), 0))
                .or_default()
                .add([value, 0, 0, 0], ms(50));
        }
        let local_read = measurements[&(test_scope(), 0)];
        assert_eq!(local_read.values[0], 40);
        assert_eq!(local_read.running, ms(100));
        measurements
            .entry((test_scope(), 1))
            .or_default()
            .add([1, 2, 0, 0], ms(2));
        let ha = HsxHaMetrics::from_measurements(measurements).scopes[0];
        assert_eq!(ha.local_read_bytes_per_second, (400.0 + 500.0) * 64.0);
        assert_eq!(ha.local_read_ratio, 900.0 / 1_900.0);
        assert_eq!(ha.local_write_ratio, 0.0);
    }

    #[test]
    fn pairs_unequal_agent_windows_with_masked_registers_across_rounds() {
        let mut first = [0_u8; 0x100];
        first[0xa0..0xa8].copy_from_slice(&((1_u64 << 48) | 3).to_le_bytes());
        let mut second = [0_u8; 0x100];
        second[0xa8] = 1;
        let units = [test_unit(0, 1, &first), test_unit(0, 0, &second)];
        let mut measurements = RequestMeasurements::new();
        for times in [[300, 1], [500, 3]] {
            read_units(&units, &times.map(Duration::from_millis), &mut measurements).unwrap();
        }
        let ha = HsxHaMetrics::from_measurements(measurements).scopes[0];
        assert_eq!(ha.local_read_bytes_per_second, 480.0);
        assert_eq!(ha.remote_read_bytes_per_second, 32_000.0);
        assert_eq!(ha.local_read_ratio, 7.5 / 507.5);
    }

    #[test]
    fn schedules_the_request_group_in_bounded_slices() {
        let collector = test_collector();

        let request = (HA_EVENT_GROUPS[0], Duration::from_millis(100));
        assert!(collector.schedule(Duration::from_millis(100)).eq([request]));
        assert!(collector.schedule(Duration::from_secs(1)).eq([request; 10]));
    }

    #[test]
    fn default_requests_program_only_the_four_general_slots_in_order() {
        assert_eq!(
            request_writes(HA_EVENT_GROUPS[0]).collect::<Vec<_>>(),
            [
                (0xd8, 0x52_0101),
                (0xdc, 0x52_0201),
                (0xe0, 0x52_0401),
                (0xe4, 0x52_0801),
            ]
        );
        let units = [test_unit(0, 0, &[0xff; 0x100])];
        program_units(&units, HA_EVENT_GROUPS[0]).unwrap();
        assert_eq!(
            [0xf4, 0xd8, 0xdc, 0xe0, 0xe4, 0xf0]
                .map(|offset| units[0].unit.read_dword(offset).unwrap()),
            [
                0x3_0103,
                0x52_0101,
                0x52_0201,
                0x52_0401,
                0x52_0801,
                u32::MAX
            ]
        );
    }

    #[test]
    fn programs_three_counters_on_unit_1() {
        let program = snoop_program();
        let slices = config_schedule(&program, Duration::from_secs(1), 0);
        assert_eq!(
            config_targets(&program, &slices[0]),
            [ConfigTarget {
                package: 0,
                unit: 1,
                group: &program.groups[0],
            }]
        );
        assert_eq!(
            HA_CONFIG_BOX.unit_writes(&program.groups[0]).unwrap(),
            vec![
                (0xf4, 0x3_0103),
                (0xd8, 0x42_0121),
                (0xdc, 0x42_0221),
                (0xe0, 0),
                (0xe4, 0x42_1001),
            ]
        );
    }

    fn ha_bus(bus: u8, package_id: u32) -> hsx::HsxSocketBusScope {
        hsx::HsxSocketBusScope {
            bus: PciBus { bus, group: 1 },
            scope: HsxUncoreScope { package_id },
        }
    }

    fn ha_with_id(ids: u32) -> HsxUncoreUnit {
        HsxUncoreUnit::from_config_space(&ids.to_le_bytes())
    }

    #[test]
    fn verifies_both_models_home_agents_on_each_package() {
        for (model, ids) in [
            (IntelServerCpuModel::HaswellXeon, [0x2f30_8086, 0x2f38_8086]),
            (
                IntelServerCpuModel::BroadwellXeon,
                [0x6f30_8086, 0x6f38_8086],
            ),
        ] {
            let buses = [ha_bus(0xff, 0), ha_bus(0x7f, 1)];
            let units = discover_units_on_buses(model, &buses, |spec, bus| {
                assert_eq!(spec.device, 18);
                assert_eq!(bus.group, 1);
                let index = match spec.function {
                    1 => 0,
                    5 => 1,
                    _ => panic!("unexpected HA function"),
                };
                Ok(Some(ha_with_id(ids[index])))
            })
            .unwrap();
            assert_eq!(
                units.iter().map(HsxHaUnit::config_unit).collect::<Vec<_>>(),
                [(0, 0), (0, 1), (1, 0), (1, 1)]
            );
        }
    }

    #[test]
    fn rejects_wrong_model_function_vendor_and_failed_ha_probes() {
        let buses = [ha_bus(0x7f, 1)];
        for (model, ids, expected) in [
            (IntelServerCpuModel::HaswellXeon, 0x6f30_8086, "8086:2f30"),
            (IntelServerCpuModel::BroadwellXeon, 0x2f30_8086, "8086:6f30"),
            (IntelServerCpuModel::HaswellXeon, 0x2f38_8086, "8086:2f30"),
            (IntelServerCpuModel::HaswellXeon, 0x2f30_1234, "8086:2f30"),
        ] {
            let error = discover_units_on_buses(model, &buses, |_, _| Ok(Some(ha_with_id(ids))))
                .unwrap_err();
            assert!(
                error.contains("0001:7f:12.1") && error.contains(expected) && error.contains("HA0"),
                "{error}"
            );
        }
        let model = IntelServerCpuModel::HaswellXeon;
        let error = discover_units_on_buses(model, &buses, |spec, _| match spec.function {
            1 => Ok(Some(ha_with_id(0x2f30_8086))),
            _ => Err("permission denied".to_string()),
        })
        .unwrap_err();
        assert!(
            error.contains("HA1") && error.contains("permission denied"),
            "{error}"
        );
        let error = discover_units_on_buses(model, &[ha_bus(0xff, 0), buses[0]], |spec, bus| {
            Ok((bus.bus == 0xff && spec.function == 1).then(|| ha_with_id(0x2f30_8086)))
        })
        .unwrap_err();
        assert!(error.contains("package 1"), "{error}");
    }

    #[test]
    fn numbers_home_agents_by_function() {
        // D18:F1 is absent.
        let present = discover_units_on_buses(
            IntelServerCpuModel::HaswellXeon,
            &[ha_bus(0x7f, 0)],
            |spec, _| Ok((spec.function != 1).then(|| ha_with_id(0x2f38_8086))),
        )
        .unwrap();
        assert_eq!(
            present
                .iter()
                .map(HsxHaUnit::config_unit)
                .collect::<Vec<_>>(),
            [(0, 1)]
        );

        let mut collector = test_collector();
        collector.units = vec![
            test_unit(0, 0, &[0; 0x100]),
            test_unit(0, 1, &[0; 0x100]),
            test_unit(1, 1, &[0; 0x100]),
        ];
        assert_eq!(
            collector.config_units(),
            BTreeMap::from([(0, BTreeSet::from([0, 1])), (1, BTreeSet::from([1]))])
        );
    }

    #[test]
    fn rejects_configs_home_agents_cannot_count() {
        let host = BTreeMap::from([(0, BTreeSet::from([0, 1])), (1, BTreeSet::from([1]))]);
        HA_CONFIG_BOX.check_config(&snoop_program(), &host).unwrap();

        let mut imc = snoop_program();
        imc.box_type = BoxType::Imc;
        let mut package = snoop_program();
        package.groups[0].units.insert(2, BTreeSet::from([0]));
        let mut unit = snoop_program();
        unit.groups[0].units.insert(1, BTreeSet::from([0]));
        let mut fixed = snoop_program();
        fixed.groups[0]
            .counters
            .push(config_counter(CounterSlot::Fixed, 0x40_0000));
        let mut slot = snoop_program();
        slot.groups[0]
            .counters
            .push(config_counter(CounterSlot::General(4), 0x40_0121));
        let mut filters = snoop_program();
        filters.groups[0].filters = Some(ChaFilters {
            filter0: 0,
            filter1: 0,
        });

        for (program, error) in [
            (imc, "Haswell-EP/Broadwell-EP HA cannot count a imc config"),
            (
                package,
                "HA config group 0 runs on package 2, which has no HA units on this host",
            ),
            (
                unit,
                "HA config group 0 runs on unit 0 of package 1, which this host does not have",
            ),
            (
                fixed,
                "HA config group 0: Haswell-EP/Broadwell-EP HA units have no counter slot fixed",
            ),
            (
                slot,
                "HA config group 0: Haswell-EP/Broadwell-EP HA units have no counter slot 4",
            ),
            (
                filters,
                "HA config group 0 has filters, which HA units do not have",
            ),
        ] {
            assert_eq!(
                HA_CONFIG_BOX.check_config(&program, &host),
                Err(error.to_string())
            );
        }
    }

    #[test]
    fn counts_a_config_on_its_home_agents_and_restarts_when_it_changes() {
        let mut config_space = [0_u8; 0x100];
        for (offset, value) in [(0xa0, 7_u64), (0xa8, 9), (0xb8, (0xff << 48) | 11)] {
            config_space[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        for offset in [0xe0, 0xf0] {
            config_space[offset..offset + 4].copy_from_slice(&0x40_0001_u32.to_le_bytes());
        }
        let mut collector = test_collector();
        collector.units = vec![
            test_unit(0, 0, &config_space),
            test_unit(0, 1, &config_space),
        ];
        let runtime = tokio::runtime::Runtime::new().unwrap();

        collector.set_config(Some(config(snoop_program()))).unwrap();
        for factor in [1, 2] {
            let counts = runtime
                .block_on(collector.sample_config(Duration::from_millis(1), 0))
                .unwrap();
            assert_eq!(
                count_values(&counts),
                vec![
                    (0, CountUnit::Box(1), CounterSlot::General(0), 7 * factor),
                    (0, CountUnit::Box(1), CounterSlot::General(1), 9 * factor),
                    (0, CountUnit::Box(1), CounterSlot::General(3), 11 * factor),
                ]
            );
        }

        let registers = |unit: &HsxHaUnit| {
            [0xf4, 0xd8, 0xdc, 0xe0, 0xe4, 0xf0].map(|offset| unit.unit.read_dword(offset).unwrap())
        };
        // Unit 1 ends frozen with the group's controls and its F0 untouched;
        // unit 0 is in no group.
        assert_eq!(
            registers(&collector.units[1]),
            [0x3_0100, 0x42_0121, 0x42_0221, 0, 0x42_1001, 0x40_0001]
        );
        assert_eq!(
            registers(&collector.units[0]),
            [0, 0, 0, 0x40_0001, 0, 0x40_0001]
        );

        collector.set_config(Some(config(snoop_program()))).unwrap();
        let restarted = collector.config.as_ref().unwrap().counts();
        assert!(count_values(&restarted).iter().all(|count| count.3 == 0));
        let counts = runtime
            .block_on(collector.sample_config(Duration::from_millis(1), 0))
            .unwrap();
        assert_eq!(count_values(&counts)[0].3, 7);

        collector.set_config(None).unwrap();
        assert!(!collector.has_config());
    }

    /// Snoop responses RspI and RspS, and local InvItoE requests, on home
    /// agent 1 of package 0.
    fn snoop_program() -> crate::pmu_config::types::ProgrammedBoxType {
        config_program(
            BoxType::Ha,
            Grouping::Fixed,
            vec![config_group(
                0,
                vec![
                    config_counter(CounterSlot::General(0), 0x40_0121),
                    config_counter(CounterSlot::General(1), 0x40_0221),
                    config_counter(CounterSlot::General(3), 0x40_1001),
                ],
                BTreeMap::from([(0, BTreeSet::from([1]))]),
            )],
        )
    }

    fn test_unit(package_id: u32, id: u16, config_space: &[u8]) -> HsxHaUnit {
        HsxHaUnit {
            id,
            scope: HsxUncoreScope { package_id },
            unit: HsxUncoreUnit::from_config_space(config_space),
        }
    }

    fn test_collector() -> HsxHaCollector {
        HsxHaCollector {
            units: Vec::new(),
            config: None,
            next_group: 0,
        }
    }

    fn test_scope() -> HsxUncoreScope {
        HsxUncoreScope { package_id: 0 }
    }
}
