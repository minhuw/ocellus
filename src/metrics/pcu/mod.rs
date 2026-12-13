pub mod hsx;
pub mod icx;
mod multiplexed;
pub mod skx;
pub mod snb;
pub mod spr;

use std::time::{Duration, SystemTime};

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::{Metric, Registry};
use tokio::sync::mpsc;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metrics::common::topology_label;
use crate::metrics::sample::until_next_boundary;
use crate::metrics::{InfoMetadata, MetricEvent, MetricUpdate};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PcuCoreCState {
    C0,
    C3,
    C6,
}

impl PcuCoreCState {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::C0 => "c0",
            Self::C3 => "c3",
            Self::C6 => "c6",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PcuFrequencyLimitReason {
    Current,
    IoP,
    Os,
    PerfP,
    Power,
    Thermal,
}

impl PcuFrequencyLimitReason {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::IoP => "io_p",
            Self::Os => "os",
            Self::PerfP => "perf_p",
            Self::Power => "power",
            Self::Thermal => "thermal",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PcuThermalThrottleSource {
    ExternalProchot,
    InternalProchot,
    VrHot,
}

impl PcuThermalThrottleSource {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::ExternalProchot => "external_prochot",
            Self::InternalProchot => "internal_prochot",
            Self::VrHot => "vr_hot",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct PcuScope {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_group_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_id: Option<u32>,
    pub package_id: u32,
}

impl PcuScope {
    pub(crate) fn from_uncore_scope(scope: crate::metrics::uncore::skx::UncoreScope) -> Self {
        Self {
            die_group_id: scope.die_group_id,
            die_id: scope.die_id,
            package_id: scope.package_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct PcuPackageScope {
    pub package_id: u32,
}

impl PcuPackageScope {
    pub(crate) fn from_hsx_scope(scope: crate::metrics::uncore::hsx::HsxUncoreScope) -> Self {
        Self {
            package_id: scope.package_id,
        }
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct PcuClockMetrics<S> {
    pub frequency_hz: f64,
    #[serde(flatten)]
    pub scope: S,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct PcuCoreCStateMetrics<S> {
    pub average_cores: f64,
    pub c_state: PcuCoreCState,
    #[serde(flatten)]
    pub scope: S,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct PcuCycleRatioMetrics<S, K> {
    pub ratio: f64,
    #[serde(flatten)]
    pub scope: S,
    pub source: K,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct PcuFrequencyLimitMetrics<S> {
    pub ratio: f64,
    pub reason: PcuFrequencyLimitReason,
    #[serde(flatten)]
    pub scope: S,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct PcuPackageCStateMetrics<S> {
    pub c_state: PcuCoreCState,
    pub ratio: f64,
    #[serde(flatten)]
    pub scope: S,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "architecture")]
pub enum PcuMetrics {
    Bdx(hsx::HsxPcuMetrics),
    BdxDe(hsx::HsxPcuMetrics),
    Emr(spr::SprPcuMetrics),
    Hsx(hsx::HsxPcuMetrics),
    Icx(icx::IcxPcuMetrics),
    Ivb(snb::SnbPcuMetrics),
    Skx(skx::SkxPcuMetrics),
    Snb(snb::SnbPcuMetrics),
    Spr(spr::SprPcuMetrics),
}

#[derive(Debug)]
pub enum PcuCollector {
    Bdx(hsx::HsxPcuCollector),
    BdxDe(hsx::HsxPcuCollector),
    Emr(spr::SprPcuCollector),
    Hsx(hsx::HsxPcuCollector),
    Icx(icx::IcxPcuCollector),
    Ivb(snb::SnbPcuCollector),
    Skx(skx::SkxPcuCollector),
    Snb(snb::SnbPcuCollector),
    Spr(spr::SprPcuCollector),
}

impl PcuCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        match architecture.intel_server_model() {
            IntelServerCpuModel::SandyBridgeEp => {
                snb::SnbPcuCollector::new(architecture).map(Self::Snb)
            }
            IntelServerCpuModel::IvyTown => snb::SnbPcuCollector::new(architecture).map(Self::Ivb),
            IntelServerCpuModel::HaswellXeon => {
                hsx::HsxPcuCollector::new(architecture).map(Self::Hsx)
            }
            IntelServerCpuModel::BroadwellXeon => {
                hsx::HsxPcuCollector::new(architecture).map(Self::Bdx)
            }
            IntelServerCpuModel::BroadwellDe => {
                hsx::HsxPcuCollector::new(architecture).map(Self::BdxDe)
            }
            IntelServerCpuModel::IceLakeXeon => {
                icx::IcxPcuCollector::new(architecture).map(Self::Icx)
            }
            IntelServerCpuModel::SkylakeXeon => {
                skx::SkxPcuCollector::new(architecture).map(Self::Skx)
            }
            IntelServerCpuModel::SapphireRapids => spr::SprPcuCollector::new().map(Self::Spr),
            IntelServerCpuModel::EmeraldRapids => spr::SprPcuCollector::new().map(Self::Emr),
            model => Err(format!("PCU collection is not supported for {model:?}")),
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
                    | IntelServerCpuModel::BroadwellDe
                    | IntelServerCpuModel::SkylakeXeon
                    | IntelServerCpuModel::IceLakeXeon
                    | IntelServerCpuModel::SapphireRapids
                    | IntelServerCpuModel::EmeraldRapids
            )
        )
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<PcuMetrics, String> {
        match self {
            Self::Bdx(collector) => collector.sample(interval).await.map(PcuMetrics::Bdx),
            Self::BdxDe(collector) => collector.sample(interval).await.map(PcuMetrics::BdxDe),
            Self::Emr(collector) => collector.sample(interval).await.map(PcuMetrics::Emr),
            Self::Hsx(collector) => collector.sample(interval).await.map(PcuMetrics::Hsx),
            Self::Icx(collector) => collector.sample(interval).await.map(PcuMetrics::Icx),
            Self::Ivb(collector) => collector.sample(interval).await.map(PcuMetrics::Ivb),
            Self::Skx(collector) => collector.sample(interval).await.map(PcuMetrics::Skx),
            Self::Snb(collector) => collector.sample(interval).await.map(PcuMetrics::Snb),
            Self::Spr(collector) => collector.sample(interval).await.map(PcuMetrics::Spr),
        }
    }
}

#[derive(Debug)]
pub struct PcuTask {
    collector: PcuCollector,
    events: mpsc::Sender<MetricEvent>,
    interval: Duration,
}

impl PcuTask {
    pub fn new(
        collector: PcuCollector,
        interval: Duration,
        events: mpsc::Sender<MetricEvent>,
    ) -> Self {
        Self {
            collector,
            events,
            interval,
        }
    }

    pub async fn run(mut self) {
        loop {
            let started_at = SystemTime::now();
            let duration = until_next_boundary(started_at, self.interval);
            match self.collector.sample(duration).await {
                Ok(pcu) => {
                    if self
                        .events
                        .send(MetricEvent::update(
                            MetricUpdate::Pcu(Box::new(pcu)),
                            started_at,
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Err(error) => {
                    let _ = self.events.send(MetricEvent::Failure(error)).await;
                    return;
                }
            }
        }
    }
}

#[derive(Debug)]
pub enum PcuPrometheusMetrics {
    Bdx(hsx::HsxPcuPrometheusMetrics),
    BdxDe(hsx::HsxPcuPrometheusMetrics),
    Emr(spr::SprPcuPrometheusMetrics),
    Hsx(hsx::HsxPcuPrometheusMetrics),
    Icx(icx::IcxPcuPrometheusMetrics),
    Ivb(snb::SnbPcuPrometheusMetrics),
    Skx(skx::SkxPcuPrometheusMetrics),
    Snb(snb::SnbPcuPrometheusMetrics),
    Spr(spr::SprPcuPrometheusMetrics),
}

impl PcuPrometheusMetrics {
    pub fn register(registry: &mut Registry, metadata: &InfoMetadata) -> Option<Self> {
        match IntelServerCpuModel::from_family_model(
            metadata.processor.family,
            metadata.processor.model,
        ) {
            Some(IntelServerCpuModel::SandyBridgeEp) => {
                Some(Self::Snb(snb::SnbPcuPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::IvyTown) => {
                Some(Self::Ivb(snb::SnbPcuPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::HaswellXeon) => {
                Some(Self::Hsx(hsx::HsxPcuPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::BroadwellXeon) => {
                Some(Self::Bdx(hsx::HsxPcuPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::BroadwellDe) => Some(Self::BdxDe(
                hsx::HsxPcuPrometheusMetrics::register(registry),
            )),
            Some(IntelServerCpuModel::IceLakeXeon) => {
                Some(Self::Icx(icx::IcxPcuPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SkylakeXeon) => {
                Some(Self::Skx(skx::SkxPcuPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::SapphireRapids) => {
                Some(Self::Spr(spr::SprPcuPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::EmeraldRapids) => {
                Some(Self::Emr(spr::SprPcuPrometheusMetrics::register(registry)))
            }
            _ => None,
        }
    }

    pub fn update(&self, metrics: PcuMetrics) {
        match (self, metrics) {
            (Self::Bdx(prometheus), PcuMetrics::Bdx(metrics)) => prometheus.update(metrics),
            (Self::BdxDe(prometheus), PcuMetrics::BdxDe(metrics)) => prometheus.update(metrics),
            (Self::Emr(prometheus), PcuMetrics::Emr(metrics)) => prometheus.update(metrics),
            (Self::Hsx(prometheus), PcuMetrics::Hsx(metrics)) => prometheus.update(metrics),
            (Self::Icx(prometheus), PcuMetrics::Icx(metrics)) => prometheus.update(metrics),
            (Self::Ivb(prometheus), PcuMetrics::Ivb(metrics)) => prometheus.update(metrics),
            (Self::Skx(prometheus), PcuMetrics::Skx(metrics)) => prometheus.update(metrics),
            (Self::Snb(prometheus), PcuMetrics::Snb(metrics)) => prometheus.update(metrics),
            (Self::Spr(prometheus), PcuMetrics::Spr(metrics)) => prometheus.update(metrics),
            (prometheus, metrics) => {
                debug_assert!(
                    false,
                    "mismatched PCU Prometheus updater {prometheus:?} for metrics {metrics:?}"
                );
            }
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuPackageLabels {
    package: String,
}

impl PcuPackageLabels {
    pub(crate) fn new(scope: PcuPackageScope) -> Self {
        Self {
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuScopeLabels {
    die: String,
    die_group: String,
    package: String,
}

impl PcuScopeLabels {
    pub(crate) fn new(scope: PcuScope) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuPackageCStateLabels {
    c_state: String,
    package: String,
}

impl PcuPackageCStateLabels {
    pub(crate) fn new(scope: PcuPackageScope, c_state: PcuCoreCState) -> Self {
        Self {
            c_state: c_state.label().to_string(),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuScopeCStateLabels {
    c_state: String,
    die: String,
    die_group: String,
    package: String,
}

impl PcuScopeCStateLabels {
    pub(crate) fn new(scope: PcuScope, c_state: PcuCoreCState) -> Self {
        Self {
            c_state: c_state.label().to_string(),
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuPackageFrequencyLimitLabels {
    package: String,
    reason: String,
}

impl PcuPackageFrequencyLimitLabels {
    pub(crate) fn new(scope: PcuPackageScope, reason: PcuFrequencyLimitReason) -> Self {
        Self {
            package: scope.package_id.to_string(),
            reason: reason.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuScopeFrequencyLimitLabels {
    die: String,
    die_group: String,
    package: String,
    reason: String,
}

impl PcuScopeFrequencyLimitLabels {
    pub(crate) fn new(scope: PcuScope, reason: PcuFrequencyLimitReason) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
            reason: reason.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuPackageThermalThrottleLabels {
    package: String,
    source: String,
}

impl PcuPackageThermalThrottleLabels {
    pub(crate) fn new(scope: PcuPackageScope, source: PcuThermalThrottleSource) -> Self {
        Self {
            package: scope.package_id.to_string(),
            source: source.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(crate) struct PcuScopeThermalThrottleLabels {
    die: String,
    die_group: String,
    package: String,
    source: String,
}

impl PcuScopeThermalThrottleLabels {
    pub(crate) fn new(scope: PcuScope, source: PcuThermalThrottleSource) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
            source: source.label().to_string(),
        }
    }
}

const FREQUENCY_HELP: &str =
    "PCU PCLK frequency in hertz over the enabled clock measurement window";

type PcuFamily<L> = Family<L, Gauge<f64, std::sync::atomic::AtomicU64>>;

fn register_frequency<L>(registry: &mut Registry, description: &'static str) -> PcuFamily<L>
where
    PcuFamily<L>: Metric + Clone + Default + 'static,
{
    let metric = PcuFamily::<L>::default();
    registry.register("ocellus_pcu_frequency_hz", description, metric.clone());
    metric
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_mainline_pcu_architectures() {
        assert!(PcuCollector::is_supported(&test_architecture(0x2d)));
        assert!(PcuCollector::is_supported(&test_architecture(0x3e)));
        assert!(PcuCollector::is_supported(&test_architecture(0x3f)));
        assert!(PcuCollector::is_supported(&test_architecture(0x4f)));
        assert!(PcuCollector::is_supported(&test_architecture(0x56)));
        assert!(PcuCollector::is_supported(&test_architecture(0x55)));
        assert!(!PcuCollector::is_supported(&test_architecture(0x57)));
        assert!(PcuCollector::is_supported(&test_architecture(0x6a)));
        assert!(!PcuCollector::is_supported(&test_architecture(0x6c)));
        assert!(PcuCollector::is_supported(&test_architecture(0x8f)));
        assert!(PcuCollector::is_supported(&test_architecture(0xcf)));
    }

    #[test]
    fn multiplexed_registry_preserves_descriptors_and_scope_labels() {
        use multiplexed::{EventKind, Measurement, Metrics};
        use std::collections::BTreeMap;

        let measurement = |value| Measurement {
            running: Duration::from_secs(1),
            value,
        };
        let mut events = BTreeMap::from([
            (EventKind::Clockticks, measurement(100)),
            (EventKind::CoreCState(PcuCoreCState::C0), measurement(250)),
            (
                EventKind::FrequencyLimit(PcuFrequencyLimitReason::Power),
                measurement(10),
            ),
            (EventKind::FrequencyTransition, measurement(20)),
            (EventKind::MemoryPhaseShedding, measurement(30)),
            (
                EventKind::ThermalThrottle(PcuThermalThrottleSource::VrHot),
                measurement(40),
            ),
        ]);
        let package = PcuPackageScope { package_id: 1 };
        let scope = PcuScope {
            die_id: Some(2),
            die_group_id: Some(3),
            package_id: 1,
        };
        let snb = Metrics::from_measurements(BTreeMap::from([(package, events.clone())])).unwrap();
        events.insert(EventKind::PackageCState(PcuCoreCState::C6), measurement(50));
        let hsx = Metrics::from_measurements(BTreeMap::from([(package, events.clone())])).unwrap();
        let skx = Metrics::from_measurements(BTreeMap::from([(scope, events)])).unwrap();

        for (model, metrics, labels) in [
            (0x2d, PcuMetrics::Snb(snb), r#"package="1""#),
            (0x3f, PcuMetrics::Hsx(hsx), r#"package="1""#),
            (
                0x55,
                PcuMetrics::Skx(skx),
                r#"die="2",die_group="3",package="1""#,
            ),
        ] {
            let mut metadata = crate::metrics::testing::info_metadata();
            metadata.processor.model = model;
            let mut registry = Registry::default();
            PcuPrometheusMetrics::register(&mut registry, &metadata)
                .unwrap()
                .update(metrics);
            let mut text = String::new();
            prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
            let package_c_state = if model == 0x2d {
                String::new()
            } else {
                format!(
                    r#"# HELP ocellus_pcu_package_c_state_ratio Ratio of estimated PCU cycles spent in the package C-state during the event window.
# TYPE ocellus_pcu_package_c_state_ratio gauge
ocellus_pcu_package_c_state_ratio{{c_state="c6",{labels}}} 0.5
"#
                )
            };
            let expected = format!(
                r#"# HELP ocellus_pcu_frequency_hz PCU PCLK frequency in hertz over the enabled clock measurement window.
# TYPE ocellus_pcu_frequency_hz gauge
ocellus_pcu_frequency_hz{{{labels}}} 100.0
# HELP ocellus_pcu_core_c_state_average_cores Average number of cores in the PCU-observed core C-state during the PCLK measurement window.
# TYPE ocellus_pcu_core_c_state_average_cores gauge
ocellus_pcu_core_c_state_average_cores{{c_state="c0",{labels}}} 2.5
# HELP ocellus_pcu_frequency_limit_ratio Fraction of estimated PCLK cycles in the reason's enabled window with a processor frequency constraint. Where supported, io_p and perf_p can indicate minimum-frequency limits.
# TYPE ocellus_pcu_frequency_limit_ratio gauge
ocellus_pcu_frequency_limit_ratio{{{labels},reason="power"}} 0.1
# HELP ocellus_pcu_frequency_transition_ratio Ratio of estimated PCU cycles spent changing processor frequency during the event window.
# TYPE ocellus_pcu_frequency_transition_ratio gauge
ocellus_pcu_frequency_transition_ratio{{{labels}}} 0.2
# HELP ocellus_pcu_memory_phase_shedding_ratio Ratio of estimated PCU cycles with memory phase shedding active during the event window.
# TYPE ocellus_pcu_memory_phase_shedding_ratio gauge
ocellus_pcu_memory_phase_shedding_ratio{{{labels}}} 0.3
{package_c_state}# HELP ocellus_pcu_thermal_throttle_ratio Ratio of estimated PCU cycles spent under the thermal throttle source during the event window.
# TYPE ocellus_pcu_thermal_throttle_ratio gauge
ocellus_pcu_thermal_throttle_ratio{{{labels},source="vr_hot"}} 0.4
# EOF
"#
            );
            assert_eq!(text, expected, "model {model:#x}");
        }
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
