mod events;
pub mod icx;
mod pcie;
mod registration;
pub mod skx;
pub mod spr;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;
use tokio::sync::mpsc;

use self::events::IioEventKind;
use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metrics::common::{
    events_per_second, measurement_schedule as schedule, queue_residency_seconds_f64,
    scale_to_enabled_f64,
};
use crate::metrics::uncore::config::ConfigBox;
use crate::metrics::uncore::skx::{UncoreScope, mask_counter};
use crate::metrics::uncore::timing::measure_units;
use crate::metrics::{
    ConfigurableCollector, InfoMetadata, MetricEvent, MetricUpdate, run_configurable_collector,
};
use crate::pmu_config::types::{CounterSlot, PmuConfig, UncoreCounts};
use crate::runtime::pmu_control::ConfigRequests;

const IIO_COUNTER_COUNT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StackScope<S> {
    scope: UncoreScope,
    stack: S,
}

type EventMeasurements = BTreeMap<IioEventKind, IioEventMeasurement>;
type StackMeasurements<S> = BTreeMap<StackScope<S>, EventMeasurements>;

fn collect_scopes<S, T>(
    measurements: StackMeasurements<S>,
    reduce: impl Fn(StackScope<S>, &EventMeasurements) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    measurements
        .into_iter()
        .map(|(scope, events)| reduce(scope, &events))
        .collect()
}

/// Use one ordered list for setup, timing and readout across all packages.
async fn sample_groups<U: ConfigBox + Copy, G: Copy, S: Ord>(
    units: &[(UncoreScope, U)],
    schedule: impl Iterator<Item = (G, Duration)>,
    freeze_and_reset: impl Fn(U) -> Result<(), String>,
    program: impl Fn(U, G) -> Result<(), String>,
    stack: impl Fn(U) -> S,
    mut record: impl FnMut(
        &mut EventMeasurements,
        G,
        [u64; IIO_COUNTER_COUNT],
        Duration,
    ) -> Result<(), String>,
) -> Result<StackMeasurements<S>, String> {
    let mut measurements = StackMeasurements::new();
    for (group, duration) in schedule {
        for &(_, unit) in units {
            freeze_and_reset(unit)?;
        }
        for &(_, unit) in units {
            program(unit, group)?;
        }
        let running = measure_units(
            units,
            duration,
            |(_, unit)| unit.unfreeze_box(),
            |(_, unit)| unit.freeze_box(),
        )
        .await?;
        read_units(units, &running, |scope, unit, counters, time| {
            let key = StackScope {
                scope,
                stack: stack(unit),
            };
            record(measurements.entry(key).or_default(), group, counters, time)
        })?;
    }
    Ok(measurements)
}

fn read_units<U: ConfigBox + Copy>(
    units: &[(UncoreScope, U)],
    running: &[Duration],
    mut record: impl FnMut(UncoreScope, U, [u64; IIO_COUNTER_COUNT], Duration) -> Result<(), String>,
) -> Result<(), String> {
    assert_eq!(units.len(), running.len());
    for (&(scope, unit), &time) in units.iter().zip(running) {
        let mut counters = [0; IIO_COUNTER_COUNT];
        for (index, value) in counters.iter_mut().enumerate() {
            let raw = unit.read_slot(CounterSlot::General(index as u8))?;
            *value = mask_counter(raw, U::WIDTH);
        }
        record(scope, unit, counters, time)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
struct IioEventMeasurement {
    running: Duration,
    value: u64,
}

impl IioEventMeasurement {
    fn add(&mut self, value: u64, running: Duration) {
        self.running += running;
        self.value += value;
    }

    fn rate(&self) -> f64 {
        events_per_second(self.value, self.running)
    }
}

fn latency_seconds(
    occupancy: &IioEventMeasurement,
    inserts: &IioEventMeasurement,
    clockticks: &IioEventMeasurement,
) -> f64 {
    // Express both events over the measured clock window, including when
    // inserts and occupancy were counted in different multiplex groups.
    let scaled = |event: &IioEventMeasurement| {
        scale_to_enabled_f64(event.value, clockticks.running, event.running)
    };
    queue_residency_seconds_f64(
        scaled(occupancy),
        scaled(inserts),
        clockticks.value as f64,
        clockticks.running,
    )
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "architecture")]
pub enum IioMetrics {
    Emr(spr::SprIioMetrics),
    Icx(icx::IcxIioMetrics),
    Skx(skx::SkxIioMetrics),
    Spr(spr::SprIioMetrics),
}

#[derive(Debug)]
pub enum IioCollector {
    Emr(spr::SprIioCollector),
    Icx(icx::IcxIioCollector),
    Skx(skx::SkxIioCollector),
    Spr(spr::SprIioCollector),
}

impl IioCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        match architecture.intel_server_model() {
            IntelServerCpuModel::IceLakeXeon => {
                icx::IcxIioCollector::new(architecture).map(Self::Icx)
            }
            IntelServerCpuModel::SkylakeXeon => {
                skx::SkxIioCollector::new(architecture).map(Self::Skx)
            }
            IntelServerCpuModel::SapphireRapids => spr::SprIioCollector::new().map(Self::Spr),
            IntelServerCpuModel::EmeraldRapids => spr::SprIioCollector::new().map(Self::Emr),
            model => Err(format!("IIO collection is not supported for {model:?}")),
        }
    }

    pub fn is_supported(architecture: &Architecture) -> bool {
        matches!(
            IntelServerCpuModel::from_family_model(architecture.family, architecture.model),
            Some(
                IntelServerCpuModel::SkylakeXeon
                    | IntelServerCpuModel::IceLakeXeon
                    | IntelServerCpuModel::SapphireRapids
                    | IntelServerCpuModel::EmeraldRapids
            )
        )
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<IioMetrics, String> {
        match self {
            Self::Emr(collector) => collector.sample(interval).await.map(IioMetrics::Emr),
            Self::Icx(collector) => collector.sample(interval).await.map(IioMetrics::Icx),
            Self::Skx(collector) => collector.sample(interval).await.map(IioMetrics::Skx),
            Self::Spr(collector) => collector.sample(interval).await.map(IioMetrics::Spr),
        }
    }
}

impl ConfigurableCollector for IioCollector {
    async fn sample_update(&mut self, interval: Duration) -> Result<MetricUpdate, String> {
        self.sample(interval)
            .await
            .map(|iio| MetricUpdate::Iio(Box::new(iio)))
    }

    fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        match self {
            Self::Emr(collector) | Self::Spr(collector) => collector.config_units(),
            Self::Icx(collector) => collector.config_units(),
            Self::Skx(collector) => collector.config_units(),
        }
    }

    fn has_config(&self) -> bool {
        match self {
            Self::Emr(collector) | Self::Spr(collector) => collector.has_config(),
            Self::Icx(collector) => collector.has_config(),
            Self::Skx(collector) => collector.has_config(),
        }
    }

    fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        match self {
            Self::Emr(collector) | Self::Spr(collector) => collector.set_config(config),
            Self::Icx(collector) => collector.set_config(config),
            Self::Skx(collector) => collector.set_config(config),
        }
    }

    async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        match self {
            Self::Emr(collector) | Self::Spr(collector) => {
                collector.sample_config(interval, cycle).await
            }
            Self::Icx(collector) => collector.sample_config(interval, cycle).await,
            Self::Skx(collector) => collector.sample_config(interval, cycle).await,
        }
    }
}

#[derive(Debug)]
pub struct IioTask {
    collector: IioCollector,
    events: mpsc::Sender<MetricEvent>,
    interval: Duration,
    requests: ConfigRequests,
}

impl IioTask {
    pub fn new(
        collector: IioCollector,
        interval: Duration,
        events: mpsc::Sender<MetricEvent>,
        requests: ConfigRequests,
    ) -> Self {
        Self {
            collector,
            events,
            interval,
            requests,
        }
    }

    pub async fn run(self) {
        run_configurable_collector(self.collector, self.interval, self.requests, self.events).await;
    }
}

#[derive(Debug)]
pub enum IioPrometheusMetrics {
    Emr(spr::SprIioPrometheusMetrics),
    Icx(icx::IcxIioPrometheusMetrics),
    Skx(skx::SkxIioPrometheusMetrics),
    Spr(spr::SprIioPrometheusMetrics),
}

impl IioPrometheusMetrics {
    pub fn register(registry: &mut Registry, metadata: &InfoMetadata) -> Option<Self> {
        match IntelServerCpuModel::from_family_model(
            metadata.processor.family,
            metadata.processor.model,
        ) {
            Some(IntelServerCpuModel::IceLakeXeon) => {
                Some(Self::Icx(icx::IcxIioPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SkylakeXeon) => {
                Some(Self::Skx(skx::SkxIioPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SapphireRapids) => {
                Some(Self::Spr(spr::SprIioPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::EmeraldRapids) => {
                Some(Self::Emr(spr::SprIioPrometheusMetrics::register(registry)))
            }
            _ => None,
        }
    }

    pub fn update(&self, metrics: IioMetrics) {
        match (self, metrics) {
            (Self::Emr(prometheus), IioMetrics::Emr(metrics)) => prometheus.update(metrics),
            (Self::Icx(prometheus), IioMetrics::Icx(metrics)) => prometheus.update(metrics),
            (Self::Skx(prometheus), IioMetrics::Skx(metrics)) => prometheus.update(metrics),
            (Self::Spr(prometheus), IioMetrics::Spr(metrics)) => prometheus.update(metrics),
            (prometheus, metrics) => {
                debug_assert!(
                    false,
                    "mismatched IIO Prometheus updater {prometheus:?} for metrics {metrics:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::{MetricsRegistry, MetricsState, testing};
    use crate::pmu_config::types::BoxType;
    use prometheus_client::encoding::text::encode;

    #[derive(Clone, Copy)]
    struct FakeStack<'a> {
        id: u8,
        active: &'a std::cell::Cell<u8>,
    }

    impl ConfigBox for FakeStack<'_> {
        fn program_group(
            &self,
            _: &crate::pmu_config::types::ProgrammedGroup,
        ) -> Result<(), String> {
            unreachable!()
        }

        fn unfreeze_box(&self) -> Result<(), String> {
            let bit = 1 << self.id;
            assert_eq!(self.active.get() & bit, 0);
            self.active.set(self.active.get() | bit);
            Ok(())
        }

        fn freeze_box(&self) -> Result<(), String> {
            let bit = 1 << self.id;
            assert_ne!(self.active.get() & bit, 0);
            self.active.set(self.active.get() & !bit);
            Ok(())
        }

        fn read_slot(&self, slot: CounterSlot) -> Result<u64, String> {
            assert_eq!(self.active.get(), 0);
            let CounterSlot::General(index) = slot else {
                unreachable!()
            };
            Ok((1 << 48) | (10 * u64::from(self.id) + u64::from(index)))
        }
    }

    fn stacks(active: &std::cell::Cell<u8>) -> [(UncoreScope, FakeStack<'_>); 2] {
        [(1, 3), (0, 1)].map(|(package_id, id)| {
            let scope = UncoreScope {
                package_id,
                die_id: None,
                die_group_id: None,
            };
            (scope, FakeStack { id, active })
        })
    }

    #[test]
    fn readout_pairs_masked_slots_with_their_own_stack_time() {
        let active = std::cell::Cell::new(0);
        let times = [2, 4].map(Duration::from_millis);
        let mut readings = Vec::new();
        read_units(&stacks(&active), &times, |scope, unit, slots, running| {
            readings.push((scope.package_id, unit.id, slots, running));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            readings,
            [
                (1, 3, [30, 31, 32, 33], times[0]),
                (0, 1, [10, 11, 12, 13], times[1]),
            ]
        );
    }

    #[tokio::test]
    async fn dropping_a_default_slice_stops_all_stacks_without_readout() {
        use std::task::{Context, Waker};

        let active = std::cell::Cell::new(0);
        let units = stacks(&active);
        let mut sample = Box::pin(sample_groups(
            &units,
            schedule(&[0], 0, Duration::from_secs(1)),
            |_| Ok(()),
            |unit, _| {
                assert_eq!(unit.active.get(), 0);
                Ok(())
            },
            |unit| unit.id,
            |_, _, _, _| panic!("readout of a cancelled slice"),
        ));
        let mut context = Context::from_waker(Waker::noop());
        assert!(sample.as_mut().poll(&mut context).is_pending());
        assert_eq!(active.get(), (1 << 3) | (1 << 1));
        drop(sample);
        assert_eq!(active.get(), 0);
    }

    pub(super) const PORT_SCOPE: UncoreScope = UncoreScope {
        package_id: 1,
        die_id: Some(2),
        die_group_id: Some(3),
    };

    pub(super) fn assert_registry_output(model: u8, sample: IioMetrics, stack: &str) {
        let mut metadata = testing::info_metadata();
        metadata.processor.model = model;
        let mut registry = Registry::default();
        let metrics = IioPrometheusMetrics::register(&mut registry, &metadata).unwrap();
        let mut text = String::new();
        encode(&mut text, &registry).unwrap();
        assert!(!text.lines().any(|line| line.starts_with("ocellus_iio_")));

        metrics.update(sample);
        text.clear();
        encode(&mut text, &registry).unwrap();
        let scope = format!(r#"die="unknown",die_group="unknown",package="0",stack="{stack}""#);
        let port = format!(r#"die="2",die_group="3",package="1",port="2",stack="{stack}""#);
        let check = |name: &str, labels: &str, value: &str| {
            let line = format!("ocellus_iio_{name}{{{labels}}} {value}");
            assert!(text.lines().any(|actual| actual == line), "missing {line}");
            assert_eq!(
                text.matches(&format!("# TYPE ocellus_iio_{name} gauge\n"))
                    .count(),
                1
            );
        };
        check("frequency_hz", &scope, "10000.0");
        if model == 0x55 || model == 0x6a {
            check("completion_inserts_per_second", &scope, "2000.0");
            check("completion_latency_seconds", &scope, "0.0002");
            check("completion_occupancy_entries", &scope, "0.4");
        } else {
            assert!(!text.contains("ocellus_iio_completion_"));
        }
        if model == 0x55 {
            check("l1_misses_per_second", &scope, "200.0");
            check("l2_misses_per_second", &scope, "300.0");
            check("l3_misses_per_second", &scope, "400.0");
            check("tlb_hits_per_second", &scope, "700.0");
            check("tlb_misses_per_second", &scope, "800.0");
            check("vtd_accesses_per_second", &scope, "1000.0");
            check("vtd_latency_seconds", &scope, "0.00025");
            check("vtd_occupancy_entries", &scope, "0.25");
            assert!(!text.contains("ocellus_iio_inbound_"));
        } else {
            check("inbound_read_bytes_per_second", &scope, "12000.0");
            check("inbound_reads_per_second", &scope, "300.0");
            check("inbound_write_bytes_per_second", &scope, "20000.0");
            check("inbound_writes_per_second", &scope, "500.0");
            assert!(!text.contains("ocellus_iio_vtd_"));
        }
        let (read, write) = if model == 0x55 {
            ("read", "write")
        } else {
            ("inbound", "outbound")
        };
        let check_port = |direction: &str, help: &str, value: &str| {
            let name = format!("pcie_{direction}_bytes_per_second");
            check(&name, &port, value);
            assert!(text.contains(&format!(
                "# HELP ocellus_iio_{name} IIO free-running PCIe {help} bandwidth in bytes per second.\n"
            )));
        };
        check_port("read", read, "101.0");
        if model == 0x6a {
            assert!(!text.contains("ocellus_iio_pcie_write_"));
        } else {
            check_port("write", write, "202.0");
        }
    }

    pub(super) fn assert_pcie_restore(model: u8, samples: [IioMetrics; 3]) {
        let mut metadata = testing::info_metadata();
        metadata.processor.model = model;
        let mut registry = Registry::default();
        let metrics = MetricsRegistry::register(&mut registry, metadata);
        let render = || {
            let mut text = String::new();
            encode(&mut text, &registry).unwrap();
            metrics.without_configured_defaults(text)
        };
        let default_sample = |sample| {
            metrics.update_state(MetricsState {
                iio: Some(sample),
                ..MetricsState::default()
            });
            render()
        };
        let check_ports = |text: &str, read, write| {
            let has_value = |direction, value| {
                text.lines().any(|line| {
                    line.starts_with(&format!("ocellus_iio_pcie_{direction}_bytes_per_second{{"))
                        && line.contains(r#"port="0""#)
                        && line.ends_with(&format!(" {value}.0"))
                })
            };
            assert!(has_value("read", read));
            if model == 0x6a {
                assert!(!text.contains("ocellus_iio_pcie_write_bytes_per_second{"));
            } else {
                assert!(has_value("write", write));
            }
        };

        let [initial, baseline, fresh] = samples;
        check_ports(&default_sample(initial), 1024, 2048);
        metrics.config_changed(BoxType::Iio);
        let config = testing::pmu_config(BoxType::Iio, 7, 1000);
        metrics.update_state(MetricsState {
            uncore: BTreeMap::from([(BoxType::Iio, testing::uncore_counts(config, 42))]),
            ..MetricsState::default()
        });
        let configured = render();
        assert!(configured.contains(r#"ocellus_uncore_config_id{box_type="iio"} 7"#));
        assert!(!configured.contains("ocellus_iio_"));

        metrics.config_changed(BoxType::Iio);
        let restored = default_sample(baseline);
        assert!(
            restored
                .lines()
                .any(|line| line.starts_with("ocellus_iio_frequency_hz{")
                    && line.ends_with(" 2000.0"))
        );
        assert!(
            !restored
                .lines()
                .any(|line| line.starts_with("ocellus_iio_pcie_"))
        );
        check_ports(&default_sample(fresh), 3072, 6144);
    }

    #[test]
    fn supports_known_iio_architectures() {
        assert!(!IioCollector::is_supported(&test_architecture(0x4f)));
        assert!(IioCollector::is_supported(&test_architecture(0x55)));
        assert!(IioCollector::is_supported(&test_architecture(0x6a)));
        assert!(!IioCollector::is_supported(&test_architecture(0x6c)));
        assert!(IioCollector::is_supported(&test_architecture(0x8f)));
        assert!(IioCollector::is_supported(&test_architecture(0xcf)));
    }

    fn test_architecture(model: u8) -> Architecture {
        Architecture {
            brand: "test".to_string(),
            family: 6,
            features: crate::arch::ArchitectureFeatures::default(),
            model,
            vendor: "GenuineIntel".to_string(),
        }
    }
}
