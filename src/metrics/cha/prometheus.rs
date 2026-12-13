//! Shared CBo and CHA metric families. The backends retain typed updates.

use std::sync::atomic::AtomicU64;

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use super::{
    ChaCacheState, ChaHaRequestLocality, ChaLlcLookupMetrics, ChaRequestOperation,
    ChaRequestQueueMetrics, ChaSample, ChaTransactionMetrics, ChaTransactionResultMetrics,
    CommonSample,
};
use crate::metrics::common::topology_label;
use crate::metrics::uncore::skx::UncoreScope;

const ALL_VICTIMS_HELP: &str = "CHA LLC victims per second by state. Use all (hardware mask 0x0f) alone for the total. The M, E and S components overlap all and omit the fourth mask bit";
pub(super) const SF_COMPONENTS_HELP: &str =
    "CHA snoop filter eviction bandwidth in bytes per second by state (M, E or S)";

#[derive(Debug, Default)]
pub(super) struct CommonMetrics {
    frequency_hz: Family<ChaScopeLabels, Gauge<f64, AtomicU64>>,
    llc_lookup_bytes_per_second: Family<ChaLlcLookupLabels, Gauge<f64, AtomicU64>>,
    llc_victims_per_second: Family<ChaStateLabels, Gauge<f64, AtomicU64>>,
    transaction_bandwidth_bytes_per_second: Family<ChaTransactionLabels, Gauge<f64, AtomicU64>>,
    transaction_hit_rate: Family<ChaTransactionLabels, Gauge<f64, AtomicU64>>,
    transaction_latency_seconds: Family<ChaTransactionLabels, Gauge<f64, AtomicU64>>,
    transaction_result_bandwidth_bytes_per_second:
        Family<ChaTransactionResultLabels, Gauge<f64, AtomicU64>>,
    transaction_result_inserts_per_second:
        Family<ChaTransactionResultLabels, Gauge<f64, AtomicU64>>,
    transaction_result_latency_seconds: Family<ChaTransactionResultLabels, Gauge<f64, AtomicU64>>,
    transaction_result_occupancy_entries: Family<ChaTransactionResultLabels, Gauge<f64, AtomicU64>>,
}

impl CommonMetrics {
    pub fn register_cbo(registry: &mut Registry, victim_help: &'static str) -> Self {
        Self::register(
            registry,
            victim_help,
            "Time-average of aggregate transaction result occupancy in entries across represented CBos",
        )
    }

    fn register(
        registry: &mut Registry,
        victim_help: &'static str,
        occupancy_help: &'static str,
    ) -> Self {
        let metrics = Self::default();

        registry.register(
            "ocellus_cha_frequency_hz",
            "Interval-derived CHA clock frequency in hertz",
            metrics.frequency_hz.clone(),
        );
        registry.register(
            "ocellus_cha_llc_lookup_bytes_per_second",
            "Interval-derived CHA LLC lookup bandwidth in bytes per second",
            metrics.llc_lookup_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_cha_llc_victims_per_second",
            victim_help,
            metrics.llc_victims_per_second.clone(),
        );
        registry.register(
            "ocellus_cha_transaction_bandwidth_bytes_per_second",
            "Interval-derived CHA transaction bandwidth in bytes per second",
            metrics.transaction_bandwidth_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_cha_transaction_hit_rate",
            "Interval-derived CHA transaction hit rate",
            metrics.transaction_hit_rate.clone(),
        );
        registry.register(
            "ocellus_cha_transaction_latency_seconds",
            "Interval-derived CHA transaction latency in seconds",
            metrics.transaction_latency_seconds.clone(),
        );
        registry.register(
            "ocellus_cha_transaction_result_bandwidth_bytes_per_second",
            "Interval-derived CHA transaction result bandwidth in bytes per second",
            metrics
                .transaction_result_bandwidth_bytes_per_second
                .clone(),
        );
        registry.register(
            "ocellus_cha_transaction_result_inserts_per_second",
            "Interval-derived CHA transaction result inserts per second",
            metrics.transaction_result_inserts_per_second.clone(),
        );
        registry.register(
            "ocellus_cha_transaction_result_latency_seconds",
            "Interval-derived CHA transaction result residency latency in seconds",
            metrics.transaction_result_latency_seconds.clone(),
        );
        registry.register(
            "ocellus_cha_transaction_result_occupancy_entries",
            occupancy_help,
            metrics.transaction_result_occupancy_entries.clone(),
        );

        metrics
    }

    pub fn update(&self, sample: CommonSample) {
        for scope in sample.scopes {
            self.frequency_hz
                .get_or_create(&ChaScopeLabels::from_scope(scope.scope))
                .set(scope.frequency_hz);
        }
        for metric in sample.llc_lookups {
            self.llc_lookup_bytes_per_second
                .get_or_create(&ChaLlcLookupLabels::from_metric(metric))
                .set(metric.bytes_per_second);
        }
        for metric in sample.llc_victims {
            self.llc_victims_per_second
                .get_or_create(&ChaStateLabels::new(metric.scope, metric.state))
                .set(metric.per_second);
        }

        for metric in sample.transaction_results {
            let labels = ChaTransactionResultLabels::from_metric(metric);

            self.transaction_result_bandwidth_bytes_per_second
                .get_or_create(&labels)
                .set(metric.bandwidth_bytes_per_second);
            self.transaction_result_inserts_per_second
                .get_or_create(&labels)
                .set(metric.inserts_per_second);
            self.transaction_result_latency_seconds
                .get_or_create(&labels)
                .set(metric.latency_seconds);
            self.transaction_result_occupancy_entries
                .get_or_create(&labels)
                .set(metric.occupancy_entries);
        }

        for metric in sample.transactions {
            let labels = ChaTransactionLabels::from_metric(metric);

            self.transaction_bandwidth_bytes_per_second
                .get_or_create(&labels)
                .set(metric.bandwidth_bytes_per_second);
            self.transaction_hit_rate
                .get_or_create(&labels)
                .set(metric.hit_rate);
            self.transaction_latency_seconds
                .get_or_create(&labels)
                .set(metric.latency_seconds);
        }
    }
}

#[derive(Debug)]
pub(super) struct Metrics {
    common: CommonMetrics,
    ha_request_bandwidth_bytes_per_second:
        Family<ChaHaRequestBandwidthLabels, Gauge<f64, AtomicU64>>,
    ha_request_local_ratio: Family<ChaHaRequestRatioLabels, Gauge<f64, AtomicU64>>,
    request_queue_occupancy_entries: Family<ChaRequestQueueLabels, Gauge<f64, AtomicU64>>,
    sf_eviction_bytes_per_second: Family<ChaStateLabels, Gauge<f64, AtomicU64>>,
}

impl Metrics {
    pub fn register_icx_spr(registry: &mut Registry, sf_help: &'static str) -> Self {
        Self::register(registry, ALL_VICTIMS_HELP, sf_help)
    }

    pub fn register(
        registry: &mut Registry,
        victim_help: &'static str,
        sf_help: &'static str,
    ) -> Self {
        let metrics = Self {
            common: CommonMetrics::register(
                registry,
                victim_help,
                "Time-average of aggregate transaction result occupancy in entries across represented CHAs",
            ),
            ha_request_bandwidth_bytes_per_second: Family::default(),
            ha_request_local_ratio: Family::default(),
            request_queue_occupancy_entries: Family::default(),
            sf_eviction_bytes_per_second: Family::default(),
        };
        registry.register(
            "ocellus_cha_ha_request_bandwidth_bytes_per_second",
            "Interval-derived CHA HA request bandwidth in bytes per second",
            metrics.ha_request_bandwidth_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_cha_ha_request_local_ratio",
            "Interval-derived CHA HA request local ratio",
            metrics.ha_request_local_ratio.clone(),
        );
        registry.register(
            "ocellus_cha_request_queue_occupancy_entries",
            "Time-average of aggregate request queue occupancy in entries across represented CHAs",
            metrics.request_queue_occupancy_entries.clone(),
        );
        registry.register(
            "ocellus_cha_sf_eviction_bytes_per_second",
            sf_help,
            metrics.sf_eviction_bytes_per_second.clone(),
        );
        metrics
    }

    pub fn update(&self, sample: ChaSample) {
        self.common.update(CommonSample {
            scopes: sample.scopes,
            llc_lookups: sample.llc_lookups,
            llc_victims: sample.llc_victims,
            transaction_results: sample.transaction_results,
            transactions: sample.transactions,
        });
        for metric in sample.ha_requests {
            self.ha_request_bandwidth_bytes_per_second
                .get_or_create(&ChaHaRequestBandwidthLabels::new(
                    metric.scope,
                    ChaHaRequestLocality::Local,
                    ChaRequestOperation::Read,
                ))
                .set(metric.local_read_bytes_per_second);
            self.ha_request_bandwidth_bytes_per_second
                .get_or_create(&ChaHaRequestBandwidthLabels::new(
                    metric.scope,
                    ChaHaRequestLocality::Local,
                    ChaRequestOperation::Write,
                ))
                .set(metric.local_write_bytes_per_second);
            self.ha_request_bandwidth_bytes_per_second
                .get_or_create(&ChaHaRequestBandwidthLabels::new(
                    metric.scope,
                    ChaHaRequestLocality::Remote,
                    ChaRequestOperation::Read,
                ))
                .set(metric.remote_read_bytes_per_second);
            self.ha_request_bandwidth_bytes_per_second
                .get_or_create(&ChaHaRequestBandwidthLabels::new(
                    metric.scope,
                    ChaHaRequestLocality::Remote,
                    ChaRequestOperation::Write,
                ))
                .set(metric.remote_write_bytes_per_second);
            self.ha_request_local_ratio
                .get_or_create(&ChaHaRequestRatioLabels::new(
                    metric.scope,
                    ChaRequestOperation::Read,
                ))
                .set(metric.local_read_ratio);
            self.ha_request_local_ratio
                .get_or_create(&ChaHaRequestRatioLabels::new(
                    metric.scope,
                    ChaRequestOperation::Write,
                ))
                .set(metric.local_write_ratio);
        }

        for metric in sample.request_queues {
            self.request_queue_occupancy_entries
                .get_or_create(&ChaRequestQueueLabels::from_metric(metric))
                .set(metric.occupancy_entries);
        }

        for metric in sample.sf_evictions {
            self.sf_eviction_bytes_per_second
                .get_or_create(&ChaStateLabels::new(metric.scope, metric.state))
                .set(metric.bytes_per_second);
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaHaRequestBandwidthLabels {
    die: String,
    die_group: String,
    locality: String,
    operation: String,
    package: String,
}

impl ChaHaRequestBandwidthLabels {
    fn new(
        scope: UncoreScope,
        locality: ChaHaRequestLocality,
        operation: ChaRequestOperation,
    ) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            locality: locality.label().to_string(),
            operation: operation.label().to_string(),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaHaRequestRatioLabels {
    die: String,
    die_group: String,
    operation: String,
    package: String,
}

impl ChaHaRequestRatioLabels {
    fn new(scope: UncoreScope, operation: ChaRequestOperation) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            operation: operation.label().to_string(),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaLlcLookupLabels {
    die: String,
    die_group: String,
    operation: String,
    package: String,
    state: String,
}

impl ChaLlcLookupLabels {
    fn from_metric(metric: ChaLlcLookupMetrics) -> Self {
        Self {
            die: topology_label(metric.scope.die_id),
            die_group: topology_label(metric.scope.die_group_id),
            operation: metric.operation.label().to_string(),
            package: metric.scope.package_id.to_string(),
            state: metric.state.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
pub(super) struct ChaScopeLabels {
    die: String,
    die_group: String,
    package: String,
}

impl ChaScopeLabels {
    pub fn from_scope(scope: UncoreScope) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaStateLabels {
    die: String,
    die_group: String,
    package: String,
    state: String,
}

impl ChaStateLabels {
    fn new(scope: UncoreScope, state: ChaCacheState) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
            state: state.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaRequestQueueLabels {
    die: String,
    die_group: String,
    package: String,
    source: String,
}

impl ChaRequestQueueLabels {
    fn from_metric(metric: ChaRequestQueueMetrics) -> Self {
        Self {
            die: topology_label(metric.scope.die_id),
            die_group: topology_label(metric.scope.die_group_id),
            package: metric.scope.package_id.to_string(),
            source: metric.source.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaTransactionLabels {
    die: String,
    die_group: String,
    package: String,
    transaction: String,
}

impl ChaTransactionLabels {
    fn from_metric(metric: ChaTransactionMetrics) -> Self {
        Self {
            die: topology_label(metric.scope.die_id),
            die_group: topology_label(metric.scope.die_group_id),
            package: metric.scope.package_id.to_string(),
            transaction: metric.transaction.as_str().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct ChaTransactionResultLabels {
    die: String,
    die_group: String,
    package: String,
    result: String,
    transaction: String,
}

impl ChaTransactionResultLabels {
    fn from_metric(metric: ChaTransactionResultMetrics) -> Self {
        Self {
            die: topology_label(metric.scope.die_id),
            die_group: topology_label(metric.scope.die_group_id),
            package: metric.scope.package_id.to_string(),
            result: metric.result.label().to_string(),
            transaction: metric.transaction.as_str().to_string(),
        }
    }
}
