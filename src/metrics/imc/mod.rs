//! Default IMC command rates sum channel rates using each event's measured
//! running time. SKX (default profile), ICX and SPR/EMR divide the summed
//! queue occupancy count rate by mean channel DCLK to get total entries in
//! the scope. Residency divides those entries by the total insert rate, which
//! can come from a different group. SNB/IVB and HSX/BDX report the package's
//! mean non-empty or full cycle rate divided by mean DCLK for that group.
//!
//! Config counts stay raw. Group running time accumulates the mean channel
//! time per slice, so dividing a summed count delta by that time delta is
//! approximate for unequal windows. For precise rates in box mode, divide
//! each channel's count delta by its own running time delta before summing.
//! Compare samples from the same config ID and start time.
//!
//! UBOX discovery matches the full CPUID package IDs to the eight node-map
//! entries before IMC config IDs narrow them to u16. SKX and ICX require a
//! single die scope per package. SPR/EMR discovery instead checks the u16
//! range and numbers channels across all dies of each package.

mod control;
pub mod hsx;
pub mod icx;
mod measurement;
mod scope;
pub mod skx;
pub mod snb;
pub mod spr;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use tokio::sync::mpsc;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metrics::{
    ConfigurableCollector, EventProfile, InfoMetadata, MetricEvent, MetricUpdate,
    run_configurable_collector,
};
use crate::pmu_config::types::{PmuConfig, UncoreCounts};
use crate::runtime::pmu_control::ConfigRequests;

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "architecture")]
pub enum ImcMetrics {
    Emr(spr::SprImcMetrics),
    Hsx(hsx::HsxImcMetrics),
    Icx(icx::IcxImcMetrics),
    Ivb(snb::SnbImcMetrics),
    Skx(skx::ImcMetrics),
    Snb(snb::SnbImcMetrics),
    Spr(spr::SprImcMetrics),
}

#[derive(Debug)]
pub enum ImcCollector {
    Emr(spr::SprImcCollector),
    Hsx(hsx::HsxImcCollector),
    Icx(icx::IcxImcCollector),
    Ivb(snb::SnbImcCollector),
    Skx(skx::SkxImcCollector),
    Snb(snb::SnbImcCollector),
    Spr(spr::SprImcCollector),
}

impl ImcCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        match architecture.intel_server_model() {
            IntelServerCpuModel::SandyBridgeEp => {
                snb::SnbImcCollector::new(architecture).map(Self::Snb)
            }
            IntelServerCpuModel::IvyTown => snb::SnbImcCollector::new(architecture).map(Self::Ivb),
            IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon => {
                hsx::HsxImcCollector::new(architecture).map(Self::Hsx)
            }
            IntelServerCpuModel::IceLakeXeon => {
                icx::IcxImcCollector::new(architecture).map(Self::Icx)
            }
            IntelServerCpuModel::SkylakeXeon => {
                skx::SkxImcCollector::new(architecture).map(Self::Skx)
            }
            IntelServerCpuModel::SapphireRapids => spr::SprImcCollector::new().map(Self::Spr),
            IntelServerCpuModel::EmeraldRapids => spr::SprImcCollector::new().map(Self::Emr),
            model => Err(format!("IMC collection is not supported for {model:?}")),
        }
    }

    pub fn is_supported(architecture: &Architecture) -> bool {
        matches!(
            IntelServerCpuModel::from_family_model(architecture.family, architecture.model),
            Some(
                IntelServerCpuModel::SandyBridgeEp
                    | IntelServerCpuModel::IvyTown
                    | IntelServerCpuModel::HaswellXeon
                    | IntelServerCpuModel::BroadwellXeon
                    | IntelServerCpuModel::SkylakeXeon
                    | IntelServerCpuModel::IceLakeXeon
                    | IntelServerCpuModel::SapphireRapids
                    | IntelServerCpuModel::EmeraldRapids
            )
        )
    }

    /// Only Skylake-SP has more than the default profile;
    /// `EventProfile::validate` rejects the rest at startup.
    pub fn set_event_profile(&mut self, profile: EventProfile) -> Result<(), String> {
        match self {
            Self::Skx(collector) => {
                collector.set_event_profile(profile);
                Ok(())
            }
            _ if profile == EventProfile::Default => Ok(()),
            _ => Err(format!(
                "IMC event profile {} is only supported on Skylake-SP",
                profile.label()
            )),
        }
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<ImcMetrics, String> {
        match self {
            Self::Emr(collector) => collector.sample(interval).await.map(ImcMetrics::Emr),
            Self::Hsx(collector) => collector.sample(interval).await.map(ImcMetrics::Hsx),
            Self::Icx(collector) => collector.sample(interval).await.map(ImcMetrics::Icx),
            Self::Ivb(collector) => collector.sample(interval).await.map(ImcMetrics::Ivb),
            Self::Skx(collector) => collector.sample(interval).await.map(ImcMetrics::Skx),
            Self::Snb(collector) => collector.sample(interval).await.map(ImcMetrics::Snb),
            Self::Spr(collector) => collector.sample(interval).await.map(ImcMetrics::Spr),
        }
    }
}

impl ConfigurableCollector for ImcCollector {
    async fn sample_update(&mut self, interval: Duration) -> Result<MetricUpdate, String> {
        self.sample(interval)
            .await
            .map(|imc| MetricUpdate::Imc(Box::new(imc)))
    }

    fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        match self {
            Self::Emr(collector) | Self::Spr(collector) => collector.config_units(),
            Self::Hsx(collector) => collector.config_units(),
            Self::Ivb(collector) | Self::Snb(collector) => collector.config_units(),
            Self::Skx(collector) => collector.config_units(),
            Self::Icx(collector) => collector.config_units(),
        }
    }

    fn has_config(&self) -> bool {
        match self {
            Self::Emr(collector) | Self::Spr(collector) => collector.has_config(),
            Self::Hsx(collector) => collector.has_config(),
            Self::Ivb(collector) | Self::Snb(collector) => collector.has_config(),
            Self::Skx(collector) => collector.has_config(),
            Self::Icx(collector) => collector.has_config(),
        }
    }

    fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        match self {
            Self::Emr(collector) | Self::Spr(collector) => collector.set_config(config),
            Self::Hsx(collector) => collector.set_config(config),
            Self::Ivb(collector) | Self::Snb(collector) => collector.set_config(config),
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
            Self::Hsx(collector) => collector.sample_config(interval, cycle).await,
            Self::Ivb(collector) | Self::Snb(collector) => {
                collector.sample_config(interval, cycle).await
            }
            Self::Icx(collector) => collector.sample_config(interval, cycle).await,
            Self::Skx(collector) => collector.sample_config(interval, cycle).await,
        }
    }
}

#[derive(Debug)]
pub struct ImcTask {
    collector: ImcCollector,
    events: mpsc::Sender<MetricEvent>,
    interval: Duration,
    requests: ConfigRequests,
}

impl ImcTask {
    pub fn new(
        collector: ImcCollector,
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

type ImcGauge<L> = Family<L, Gauge<f64, AtomicU64>>;

const ACTIVATE: (&str, &str) = (
    "ocellus_imc_activate_commands_per_second",
    "Sum of IMC channel activate commands per second of measured running time",
);
const FREQUENCY_HZ: &str = "ocellus_imc_frequency_hz";
const PAGE_MISS_PRECHARGE: (&str, &str) = (
    "ocellus_imc_page_miss_precharge_commands_per_second",
    "Sum of IMC channel page-miss precharge commands per second of measured running time",
);
const READ_CAS: (&str, &str) = (
    "ocellus_imc_read_cas_commands_per_second",
    "Sum of IMC channel read CAS commands per second of measured running time",
);
const READ_BYTES: (&str, &str) = (
    "ocellus_imc_read_bytes_per_second",
    "Total IMC read bandwidth in bytes per second at 64 bytes per read CAS",
);
const WRITE_CAS: (&str, &str) = (
    "ocellus_imc_write_cas_commands_per_second",
    "Sum of IMC channel write CAS commands per second of measured running time",
);
const WRITE_BYTES: (&str, &str) = (
    "ocellus_imc_write_bytes_per_second",
    "Total IMC write bandwidth in bytes per second at 64 bytes per write CAS",
);

fn register_gauges<L>(registry: &mut Registry) -> impl FnMut((&str, &str)) -> ImcGauge<L>
where
    L: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + EncodeLabelSet + 'static,
{
    move |(name, help)| {
        let family = ImcGauge::<L>::default();
        registry.register(name, help, family.clone());
        family
    }
}

/// SKX, ICX and SPR/EMR report queue entries across a scope. Older IMCs
/// report channel cycle ratios and register their own families.
#[derive(Debug)]
struct ScopeGauges<L> {
    activate_commands_per_second: ImcGauge<L>,
    frequency_hz: ImcGauge<L>,
    page_miss_precharge_commands_per_second: ImcGauge<L>,
    read_cas_commands_per_second: ImcGauge<L>,
    read_bytes_per_second: ImcGauge<L>,
    rpq_residency_seconds: ImcGauge<L>,
    rpq_occupancy_entries: ImcGauge<L>,
    write_cas_commands_per_second: ImcGauge<L>,
    write_bytes_per_second: ImcGauge<L>,
    wpq_residency_seconds: ImcGauge<L>,
    wpq_occupancy_entries: ImcGauge<L>,
}

impl<L> ScopeGauges<L>
where
    L: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + EncodeLabelSet + 'static,
{
    fn register(registry: &mut Registry, queue_scope: &str) -> Self {
        let mut gauge = register_gauges(registry);
        Self {
            activate_commands_per_second: gauge(ACTIVATE),
            frequency_hz: gauge((
                FREQUENCY_HZ,
                "Mean DCLK frequency in hertz across IMC channels in this scope",
            )),
            page_miss_precharge_commands_per_second: gauge(PAGE_MISS_PRECHARGE),
            read_cas_commands_per_second: gauge(READ_CAS),
            read_bytes_per_second: gauge(READ_BYTES),
            rpq_residency_seconds: gauge((
                "ocellus_imc_rpq_residency_seconds",
                &format!(
                    "IMC read pending queue residency in seconds from total occupancy divided by total insert rate {queue_scope}"
                ),
            )),
            rpq_occupancy_entries: gauge((
                "ocellus_imc_rpq_occupancy_entries",
                &format!(
                    "Time-average total IMC read pending queue occupancy in entries {queue_scope}, from summed occupancy count rates divided by mean channel DCLK"
                ),
            )),
            write_cas_commands_per_second: gauge(WRITE_CAS),
            write_bytes_per_second: gauge(WRITE_BYTES),
            wpq_residency_seconds: gauge((
                "ocellus_imc_wpq_residency_seconds",
                &format!(
                    "IMC write pending queue residency in seconds from total occupancy divided by total insert rate {queue_scope}"
                ),
            )),
            wpq_occupancy_entries: gauge((
                "ocellus_imc_wpq_occupancy_entries",
                &format!(
                    "Time-average total IMC write pending queue occupancy in entries {queue_scope}, from summed occupancy count rates divided by mean channel DCLK"
                ),
            )),
        }
    }
}

#[derive(Debug)]
pub enum ImcPrometheusMetrics {
    Emr(spr::SprImcPrometheusMetrics),
    Hsx(hsx::HsxImcPrometheusMetrics),
    Icx(icx::IcxImcPrometheusMetrics),
    Ivb(snb::SnbImcPrometheusMetrics),
    Skx(skx::ImcPrometheusMetrics),
    Snb(snb::SnbImcPrometheusMetrics),
    Spr(spr::SprImcPrometheusMetrics),
}

impl ImcPrometheusMetrics {
    pub fn register(registry: &mut Registry, metadata: &InfoMetadata) -> Option<Self> {
        match IntelServerCpuModel::from_family_model(
            metadata.processor.family,
            metadata.processor.model,
        ) {
            Some(IntelServerCpuModel::SandyBridgeEp) => {
                Some(Self::Snb(snb::SnbImcPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::IvyTown) => {
                Some(Self::Ivb(snb::SnbImcPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon) => {
                Some(Self::Hsx(hsx::HsxImcPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::IceLakeXeon) => {
                Some(Self::Icx(icx::IcxImcPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SkylakeXeon) => {
                Some(Self::Skx(skx::ImcPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SapphireRapids) => {
                Some(Self::Spr(spr::SprImcPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::EmeraldRapids) => {
                Some(Self::Emr(spr::SprImcPrometheusMetrics::register(registry)))
            }
            _ => None,
        }
    }

    pub fn update(&self, metrics: ImcMetrics) {
        match (self, metrics) {
            (Self::Emr(prometheus), ImcMetrics::Emr(metrics)) => prometheus.update(metrics),
            (Self::Hsx(prometheus), ImcMetrics::Hsx(metrics)) => prometheus.update(metrics),
            (Self::Icx(prometheus), ImcMetrics::Icx(metrics)) => prometheus.update(metrics),
            (Self::Ivb(prometheus), ImcMetrics::Ivb(metrics)) => prometheus.update(metrics),
            (Self::Skx(prometheus), ImcMetrics::Skx(metrics)) => prometheus.update(metrics),
            (Self::Snb(prometheus), ImcMetrics::Snb(metrics)) => prometheus.update(metrics),
            (Self::Spr(prometheus), ImcMetrics::Spr(metrics)) => prometheus.update(metrics),
            (prometheus, metrics) => {
                debug_assert!(
                    false,
                    "mismatched IMC Prometheus updater {prometheus:?} for metrics {metrics:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file-backed PCI channel. A write-only file lets programming and
    /// freezing succeed but fails the first counter read.
    pub(super) fn pci_device(config_space: &[u8], readable: bool) -> crate::metal::pci::PciDevice {
        use std::os::unix::fs::FileExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ocellus-imc-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(readable)
            .write(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        file.write_all_at(config_space, 0).unwrap();
        crate::metal::pci::PciDevice::from_file(
            file,
            crate::metal::pci::PciLocation {
                bus: 0,
                device: 0,
                function: 0,
                group: 0,
            },
        )
    }

    #[test]
    fn imc_registries_share_rates_and_preserve_scope_and_queue_metrics() {
        let mut package = Registry::default();
        snb::SnbImcPrometheusMetrics::register(&mut package).update(snb::SnbImcMetrics {
            scopes: vec![snb::SnbImcScopeMetrics {
                scope: snb::SnbImcScope { package_id: 7 },
                activate_commands_per_second: 1.0,
                frequency_hz: 2.0,
                page_miss_precharge_commands_per_second: 3.0,
                read_cas_commands_per_second: 4.0,
                read_bytes_per_second: 256.0,
                rpq_non_empty_ratio: 0.5,
                write_cas_commands_per_second: 5.0,
                write_bytes_per_second: 320.0,
                wpq_full_ratio: 0.25,
                wpq_non_empty_ratio: 0.75,
            }],
        });
        let mut scope = Registry::default();
        skx::ImcPrometheusMetrics::register(&mut scope).update(skx::ImcMetrics {
            scopes: vec![skx::ImcScopeMetrics {
                scope: skx::ImcScope {
                    package_id: 7,
                    die_id: Some(1),
                    die_group_id: Some(2),
                },
                activate_commands_per_second: 1.0,
                frequency_hz: 2.0,
                page_miss_precharge_commands_per_second: 3.0,
                read_cas_commands_per_second: 4.0,
                read_bytes_per_second: 256.0,
                rpq_residency_seconds: Some(0.1),
                rpq_occupancy_entries: Some(6.0),
                write_cas_commands_per_second: 5.0,
                write_bytes_per_second: 320.0,
                wpq_residency_seconds: Some(0.2),
                wpq_occupancy_entries: Some(7.0),
            }],
        });

        fn descriptors(registry: &Registry, labels: &str) -> Vec<(String, String)> {
            let mut text = String::new();
            prometheus_client::encoding::text::encode(&mut text, registry).unwrap();
            text.lines()
                .filter_map(|line| line.strip_prefix("# HELP "))
                .map(|line| {
                    let (name, help) = line.split_once(' ').unwrap();
                    assert!(text.contains(&format!("# TYPE {name} gauge\n{name}{{{labels}}} ")));
                    (
                        name.strip_prefix("ocellus_imc_").unwrap().to_string(),
                        help.to_string(),
                    )
                })
                .collect()
        }
        let package = descriptors(&package, r#"package="7""#);
        let scope = descriptors(&scope, r#"die="1",die_group="2",package="7""#);
        let common = [
            "activate_commands_per_second",
            "frequency_hz",
            "page_miss_precharge_commands_per_second",
            "read_cas_commands_per_second",
            "read_bytes_per_second",
            "write_cas_commands_per_second",
            "write_bytes_per_second",
        ];
        for (metrics, read_queue, write_queue, frequency_scope) in [
            (
                &package,
                &["rpq_non_empty_ratio"][..],
                ["wpq_full_ratio", "wpq_non_empty_ratio"],
                "the package",
            ),
            (
                &scope,
                &["rpq_residency_seconds", "rpq_occupancy_entries"][..],
                ["wpq_residency_seconds", "wpq_occupancy_entries"],
                "this scope",
            ),
        ] {
            let expected = [&common[..5], read_queue, &common[5..], &write_queue].concat();
            assert_eq!(
                metrics.iter().map(|(name, _)| name).collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                metrics[1].1,
                format!("Mean DCLK frequency in hertz across IMC channels in {frequency_scope}.")
            );
        }
        for name in common.into_iter().filter(|&name| name != "frequency_hz") {
            let descriptor = package.iter().find(|(key, _)| key == name).unwrap();
            assert!(scope.contains(descriptor), "{descriptor:?}");
        }
    }

    #[test]
    fn supports_all_imc_architectures() {
        assert!(ImcCollector::is_supported(&test_architecture(0x2d)));
        assert!(ImcCollector::is_supported(&test_architecture(0x3e)));
        assert!(ImcCollector::is_supported(&test_architecture(0x3f)));
        assert!(ImcCollector::is_supported(&test_architecture(0x4f)));
        assert!(ImcCollector::is_supported(&test_architecture(0x55)));
        assert!(ImcCollector::is_supported(&test_architecture(0x6a)));
        assert!(!ImcCollector::is_supported(&test_architecture(0x6c)));
        assert!(ImcCollector::is_supported(&test_architecture(0x8f)));
        assert!(ImcCollector::is_supported(&test_architecture(0xcf)));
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
