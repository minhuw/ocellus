//! IRP metric names and help shared by collectors with different scope labels.

use std::sync::atomic::AtomicU64;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

use crate::metrics::common::topology_label;
use crate::metrics::uncore::skx::UncoreScope;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub(super) struct StackLabels {
    die: String,
    die_group: String,
    package: String,
    stack: String,
}

impl StackLabels {
    pub fn from_scope(scope: UncoreScope, stack: &str) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            package: scope.package_id.to_string(),
            stack: stack.to_string(),
        }
    }
}

pub(super) struct IrpGauge(&'static str, &'static str);

impl IrpGauge {
    pub(super) fn register<L>(&self, registry: &mut Registry) -> Family<L, Gauge<f64, AtomicU64>>
    where
        L: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + EncodeLabelSet + 'static,
    {
        let family = Family::default();
        registry.register(self.0, self.1, family.clone());
        family
    }
}

pub(super) const ALL_HIT_M: IrpGauge = IrpGauge(
    "ocellus_irp_all_hit_m_snoop_responses_per_second",
    "Interval-derived IRP snoop responses that hit modified lines per second",
);
pub(super) const CLFLUSH: IrpGauge = IrpGauge(
    "ocellus_irp_clflush_bytes_per_second",
    "Interval-derived IRP CLFlush bandwidth in bytes per second",
);
pub(super) const CORE_READ: IrpGauge = IrpGauge(
    "ocellus_irp_core_read_bytes_per_second",
    "Interval-derived IRP core read bandwidth in bytes per second",
);
pub(super) const DEMAND_READ: IrpGauge = IrpGauge(
    "ocellus_irp_demand_read_bytes_per_second",
    "Interval-derived IRP demand read bandwidth in bytes per second",
);
pub(super) const FAF_FULL: IrpGauge = IrpGauge(
    "ocellus_irp_faf_full_ratio",
    "Interval-derived fraction of IRP fire-and-forget queue full cycles",
);
pub(super) const FAF_OCCUPANCY: IrpGauge = IrpGauge(
    "ocellus_irp_faf_occupancy_entries",
    "Average IRP fire-and-forget queue occupancy in entries",
);
pub(super) const FREQUENCY: IrpGauge = IrpGauge(
    "ocellus_irp_frequency_hz",
    "Interval-derived IRP clock frequency in hertz",
);
pub(super) const LOST_FORWARDS: IrpGauge = IrpGauge(
    "ocellus_irp_io_write_conflict_ratio",
    "Interval-derived IRP I/O write conflict ratio from lost forwards over PCIe inbound writes",
);
pub(super) const LOST_OWNERSHIP: IrpGauge = IrpGauge(
    "ocellus_irp_io_write_conflict_ratio",
    "Interval-derived IRP I/O write conflict ratio from lost ownership over PCIe inbound writes",
);
pub(super) const PCI_DCA_HINT: IrpGauge = IrpGauge(
    "ocellus_irp_pci_dca_hint_bytes_per_second",
    "Interval-derived IRP PCI DCA hint bandwidth in bytes per second",
);
pub(super) const PCI_ITOM: IrpGauge = IrpGauge(
    "ocellus_irp_pci_itom_bytes_per_second",
    "Interval-derived IRP PCI ItoM bandwidth in bytes per second",
);
pub(super) const INBOUND_READS: IrpGauge = IrpGauge(
    "ocellus_irp_pcie_inbound_reads_per_second",
    "Interval-derived IRP PCIe inbound reads per second",
);
pub(super) const INBOUND_WRITES: IrpGauge = IrpGauge(
    "ocellus_irp_pcie_inbound_writes_per_second",
    "Interval-derived IRP PCIe inbound writes per second",
);
pub(super) const WRITE_LATENCY: IrpGauge = IrpGauge(
    "ocellus_irp_pcie_inbound_write_latency_seconds",
    "Interval-derived IRP inbound write residency latency in seconds",
);
pub(super) const PCIE_READ_CURRENT: IrpGauge = IrpGauge(
    "ocellus_irp_pcie_read_current_bytes_per_second",
    "Interval-derived IRP PCIe read current bandwidth in bytes per second",
);
pub(super) const READ_FOR_OWNERSHIP: IrpGauge = IrpGauge(
    "ocellus_irp_read_for_ownership_bytes_per_second",
    "Interval-derived IRP RFO bandwidth in bytes per second",
);
pub(super) const TOTAL_OCCUPANCY: IrpGauge = IrpGauge(
    "ocellus_irp_total_occupancy_entries",
    "Average total IRP read and write occupancy in entries",
);
pub(super) const WBMTOI: IrpGauge = IrpGauge(
    "ocellus_irp_wbmtoi_bytes_per_second",
    "Interval-derived IRP WbMtoI bandwidth in bytes per second",
);
