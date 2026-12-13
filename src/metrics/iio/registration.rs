use std::sync::atomic::AtomicU64;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use crate::metrics::common::topology_label;
use crate::metrics::uncore::skx::UncoreScope;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub(super) struct ScopeLabels {
    die: String,
    die_group: String,
    package: String,
    stack: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PortLabels {
    die: String,
    die_group: String,
    package: String,
    port: String,
    stack: &'static str,
}

impl ScopeLabels {
    pub(super) fn new(scope: UncoreScope, stack: &'static str) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
            stack,
        }
    }

    fn port(self, port: u32) -> PortLabels {
        PortLabels {
            die: self.die,
            die_group: self.die_group,
            package: self.package,
            port: port.to_string(),
            stack: self.stack,
        }
    }
}

pub(super) type ScopeGauge = Family<ScopeLabels, Gauge<f64, AtomicU64>>;
type PortGauge = Family<PortLabels, Gauge<f64, AtomicU64>>;

pub(super) fn scope_gauge(registry: &mut Registry, name: &str, help: &str) -> ScopeGauge {
    let gauge = ScopeGauge::default();
    registry.register(name, help, gauge.clone());
    gauge
}

pub(super) fn frequency(registry: &mut Registry) -> ScopeGauge {
    scope_gauge(
        registry,
        "ocellus_iio_frequency_hz",
        "Interval-derived IIO clock frequency in hertz",
    )
}

#[derive(Debug)]
pub(super) struct CompletionGauges {
    inserts_per_second: ScopeGauge,
    latency_seconds: ScopeGauge,
    occupancy_entries: ScopeGauge,
}

impl CompletionGauges {
    pub(super) fn register(registry: &mut Registry) -> Self {
        Self {
            inserts_per_second: scope_gauge(
                registry,
                "ocellus_iio_completion_inserts_per_second",
                "Interval-derived IIO completion inserts per second",
            ),
            latency_seconds: scope_gauge(
                registry,
                "ocellus_iio_completion_latency_seconds",
                "Interval-derived IIO completion residency latency in seconds",
            ),
            occupancy_entries: scope_gauge(
                registry,
                "ocellus_iio_completion_occupancy_entries",
                "Average IIO completion occupancy in entries",
            ),
        }
    }

    pub(super) fn update(&self, labels: &ScopeLabels, inserts: f64, latency: f64, occupancy: f64) {
        self.inserts_per_second.get_or_create(labels).set(inserts);
        self.latency_seconds.get_or_create(labels).set(latency);
        self.occupancy_entries.get_or_create(labels).set(occupancy);
    }
}

#[derive(Debug)]
pub(super) struct InboundGauges {
    read_bytes_per_second: ScopeGauge,
    reads_per_second: ScopeGauge,
    write_bytes_per_second: ScopeGauge,
    writes_per_second: ScopeGauge,
}

impl InboundGauges {
    pub(super) fn register(registry: &mut Registry) -> Self {
        Self {
            read_bytes_per_second: scope_gauge(
                registry,
                "ocellus_iio_inbound_read_bytes_per_second",
                "Interval-derived IIO PCIe inbound read payload bandwidth in bytes per second",
            ),
            reads_per_second: scope_gauge(
                registry,
                "ocellus_iio_inbound_reads_per_second",
                "Interval-derived IIO PCIe inbound read transactions per second",
            ),
            write_bytes_per_second: scope_gauge(
                registry,
                "ocellus_iio_inbound_write_bytes_per_second",
                "Interval-derived IIO PCIe inbound write payload bandwidth in bytes per second",
            ),
            writes_per_second: scope_gauge(
                registry,
                "ocellus_iio_inbound_writes_per_second",
                "Interval-derived IIO PCIe inbound write transactions per second",
            ),
        }
    }

    pub(super) fn update(
        &self,
        labels: &ScopeLabels,
        read_bytes: f64,
        reads: f64,
        write_bytes: f64,
        writes: f64,
    ) {
        self.read_bytes_per_second
            .get_or_create(labels)
            .set(read_bytes);
        self.reads_per_second.get_or_create(labels).set(reads);
        self.write_bytes_per_second
            .get_or_create(labels)
            .set(write_bytes);
        self.writes_per_second.get_or_create(labels).set(writes);
    }
}

#[derive(Debug)]
pub(super) struct PcieGauges<const DIRECTIONS: usize>([PortGauge; DIRECTIONS]);

impl<const DIRECTIONS: usize> PcieGauges<DIRECTIONS> {
    pub(super) fn update<P>(
        &self,
        ports: Vec<P>,
        values: impl Fn(P) -> (UncoreScope, &'static str, u32, [f64; DIRECTIONS]),
    ) {
        // A baseline has no deltas. Remove only the cached port series.
        if ports.is_empty() {
            for gauge in &self.0 {
                gauge.clear();
            }
        }
        for port in ports {
            let (scope, stack, id, rates) = values(port);
            let labels = ScopeLabels::new(scope, stack).port(id);
            for (gauge, rate) in self.0.iter().zip(rates) {
                gauge.get_or_create(&labels).set(rate);
            }
        }
    }
}

pub(super) enum PcieHelp {
    ReadWrite,
    InboundOutbound,
}

impl PcieHelp {
    pub(super) fn register_read_only(self, registry: &mut Registry) -> PcieGauges<1> {
        PcieGauges([self.register_read(registry)])
    }

    pub(super) fn register_both(self, registry: &mut Registry) -> PcieGauges<2> {
        PcieGauges([self.register_read(registry), self.register_write(registry)])
    }

    fn register_read(&self, registry: &mut Registry) -> PortGauge {
        let help = match self {
            Self::ReadWrite => "IIO free-running PCIe read bandwidth in bytes per second",
            Self::InboundOutbound => "IIO free-running PCIe inbound bandwidth in bytes per second",
        };
        let gauge = PortGauge::default();
        registry.register(
            "ocellus_iio_pcie_read_bytes_per_second",
            help,
            gauge.clone(),
        );
        gauge
    }

    fn register_write(&self, registry: &mut Registry) -> PortGauge {
        let help = match self {
            Self::ReadWrite => "IIO free-running PCIe write bandwidth in bytes per second",
            Self::InboundOutbound => "IIO free-running PCIe outbound bandwidth in bytes per second",
        };
        let gauge = PortGauge::default();
        registry.register(
            "ocellus_iio_pcie_write_bytes_per_second",
            help,
            gauge.clone(),
        );
        gauge
    }
}
