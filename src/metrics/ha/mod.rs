pub mod hsx;
pub mod snb;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use prometheus_client::registry::Registry;
use tokio::sync::mpsc;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metrics::uncore::hsx::HsxUncoreScope;
use crate::metrics::{
    ConfigurableCollector, InfoMetadata, MetricEvent, MetricUpdate, run_configurable_collector,
};
use crate::pmu_config::types::{PmuConfig, UncoreCounts};
use crate::runtime::pmu_control::ConfigRequests;

/// UNC_H_REQUESTS in counter order on IVB ([IVB] Table 2-57) and HSX.
/// Local reads, remote reads, local writes, remote writes.
const REQUESTS_EVENT: u8 = 0x01;
const REQUEST_UMASKS: [u8; 4] = [0x01, 0x02, 0x04, 0x08];

/// Keep each home agent's totals across rounds until its rate is known.
type RequestMeasurements = BTreeMap<(HsxUncoreScope, u16), RequestCounts>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RequestCounts {
    values: [u64; 4],
    running: Duration,
}

impl RequestCounts {
    fn add(&mut self, values: [u64; 4], running: Duration) {
        for (total, value) in self.values.iter_mut().zip(values) {
            *total += value;
        }
        self.running += running;
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "architecture")]
pub enum HaMetrics {
    Hsx(hsx::HsxHaMetrics),
    /// Haswell-EP's metrics, of the same REQUESTS events.
    Ivb(hsx::HsxHaMetrics),
    /// Always without scopes: Sandy Bridge-EP has no default HA group.
    Snb(hsx::HsxHaMetrics),
}

/// The home agents, PMU boxes of their own from Sandy Bridge-EP to
/// Broadwell-EP; from Skylake-SP on, the CHA is the home agent.
#[derive(Debug)]
pub enum HaCollector {
    Hsx(hsx::HsxHaCollector),
    Ivb(snb::SnbHaCollector),
    Snb(snb::SnbHaCollector),
}

impl HaCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        match architecture.intel_server_model() {
            IntelServerCpuModel::SandyBridgeEp => {
                snb::SnbHaCollector::new(architecture).map(Self::Snb)
            }
            IntelServerCpuModel::IvyTown => snb::SnbHaCollector::new(architecture).map(Self::Ivb),
            IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon => {
                hsx::HsxHaCollector::new(architecture).map(Self::Hsx)
            }
            model => Err(format!("HA collection is not supported for {model:?}")),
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
            )
        )
    }

    pub async fn sample(&mut self, interval: Duration) -> Result<HaMetrics, String> {
        match self {
            Self::Hsx(collector) => collector.sample(interval).await.map(HaMetrics::Hsx),
            Self::Ivb(collector) => collector.sample(interval).await.map(HaMetrics::Ivb),
            Self::Snb(collector) => collector.sample(interval).await.map(HaMetrics::Snb),
        }
    }
}

impl ConfigurableCollector for HaCollector {
    async fn sample_update(&mut self, interval: Duration) -> Result<MetricUpdate, String> {
        self.sample(interval)
            .await
            .map(|ha| MetricUpdate::Ha(Box::new(ha)))
    }

    fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        match self {
            Self::Hsx(collector) => collector.config_units(),
            Self::Ivb(collector) | Self::Snb(collector) => collector.config_units(),
        }
    }

    fn has_config(&self) -> bool {
        match self {
            Self::Hsx(collector) => collector.has_config(),
            Self::Ivb(collector) | Self::Snb(collector) => collector.has_config(),
        }
    }

    fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String> {
        match self {
            Self::Hsx(collector) => collector.set_config(config),
            Self::Ivb(collector) | Self::Snb(collector) => collector.set_config(config),
        }
    }

    async fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> Result<UncoreCounts, String> {
        match self {
            Self::Hsx(collector) => collector.sample_config(interval, cycle).await,
            Self::Ivb(collector) | Self::Snb(collector) => {
                collector.sample_config(interval, cycle).await
            }
        }
    }
}

#[derive(Debug)]
pub struct HaTask {
    collector: HaCollector,
    events: mpsc::Sender<MetricEvent>,
    interval: Duration,
    requests: ConfigRequests,
}

impl HaTask {
    pub fn new(
        collector: HaCollector,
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
pub enum HaPrometheusMetrics {
    Hsx(hsx::HsxHaPrometheusMetrics),
    /// The Haswell-EP families.
    Ivb(hsx::HsxHaPrometheusMetrics),
    /// No family: Sandy Bridge-EP has no default HA metrics.
    Snb,
}

impl HaPrometheusMetrics {
    pub fn register(registry: &mut Registry, metadata: &InfoMetadata) -> Option<Self> {
        match IntelServerCpuModel::from_family_model(
            metadata.processor.family,
            metadata.processor.model,
        ) {
            Some(IntelServerCpuModel::SandyBridgeEp) => Some(Self::Snb),
            Some(IntelServerCpuModel::IvyTown) => {
                Some(Self::Ivb(hsx::HsxHaPrometheusMetrics::register(registry)))
            }
            Some(IntelServerCpuModel::HaswellXeon | IntelServerCpuModel::BroadwellXeon) => {
                Some(Self::Hsx(hsx::HsxHaPrometheusMetrics::register(registry)))
            }
            _ => None,
        }
    }

    pub fn update(&self, metrics: HaMetrics) {
        match (self, metrics) {
            (Self::Hsx(prometheus), HaMetrics::Hsx(metrics)) => prometheus.update(metrics),
            (Self::Ivb(prometheus), HaMetrics::Ivb(metrics)) => prometheus.update(metrics),
            (Self::Snb, HaMetrics::Snb(metrics)) => {
                debug_assert!(
                    metrics.scopes.is_empty(),
                    "Sandy Bridge-EP HA metrics with scopes: {metrics:?}"
                );
            }
            (prometheus, metrics) => {
                debug_assert!(
                    false,
                    "mismatched HA Prometheus updater {prometheus:?} for metrics {metrics:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_sandy_bridge_ep_to_broadwell_ep_only() {
        for model in [0x2d, 0x3e, 0x3f, 0x4f] {
            assert!(HaCollector::is_supported(&test_architecture(model)));
        }
        for model in [0x55, 0x6a, 0x8f, 0xcf] {
            assert!(!HaCollector::is_supported(&test_architecture(model)));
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
