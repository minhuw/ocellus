pub mod hsx;
pub mod icx;
pub mod skx;
pub mod snb;
pub mod spr;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use tokio::sync::mpsc;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::metal::arch::skx::pmon;
use crate::metal::pci::{PciBus, PciDevice, PciLocation};
use crate::metal::ubox::{self, UboxNodeMap, UboxSpec};
use crate::metrics::common::{events_per_second_f64, rotated_positions, topology_label};
use crate::metrics::sample::until_next_boundary;
use crate::metrics::uncore::read_pci_counters;
use crate::metrics::uncore::skx::{UncoreLeader, UncoreScope};
use crate::metrics::uncore::timing::measure_units;
use crate::metrics::{InfoMetadata, MetricEvent, MetricUpdate};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InterconnectDirection {
    Rx,
    Tx,
}

impl InterconnectDirection {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Rx => "rx",
            Self::Tx => "tx",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InterconnectTrafficClass {
    Data,
    NonData,
}

impl InterconnectTrafficClass {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::NonData => "non_data",
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InterconnectPowerState {
    L0p,
    L1,
}

impl InterconnectPowerState {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::L0p => "l0p",
            Self::L1 => "l1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct InterconnectScope {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_group_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_id: Option<u32>,
    pub link_id: u32,
    pub package_id: u32,
}

impl InterconnectScope {
    pub(crate) fn new(scope: UncoreScope, link_id: u32) -> Self {
        Self {
            die_group_id: scope.die_group_id,
            die_id: scope.die_id,
            link_id,
            package_id: scope.package_id,
        }
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct InterconnectLinkMetrics {
    pub frequency_hz: f64,
    #[serde(flatten)]
    pub scope: InterconnectScope,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct InterconnectPowerStateMetrics {
    pub direction: Option<InterconnectDirection>,
    pub ratio: f64,
    #[serde(flatten)]
    pub scope: InterconnectScope,
    pub state: InterconnectPowerState,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct InterconnectTrafficMetrics {
    pub bytes_per_second: Option<f64>,
    pub direction: InterconnectDirection,
    pub flits_per_second: f64,
    #[serde(flatten)]
    pub scope: InterconnectScope,
    pub traffic: InterconnectTrafficClass,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct InterconnectQueueMetrics {
    pub direction: InterconnectDirection,
    pub inserts_per_second: f64,
    pub latency_seconds: f64,
    pub occupancy_flits: f64,
    #[serde(flatten)]
    pub scope: InterconnectScope,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "architecture")]
pub enum InterconnectMetrics {
    Bdx(hsx::HsxInterconnectMetrics),
    Emr(spr::SprInterconnectMetrics),
    Hsx(hsx::HsxInterconnectMetrics),
    Icx(icx::IcxInterconnectMetrics),
    Ivb(snb::SnbInterconnectMetrics),
    Skx(skx::SkxInterconnectMetrics),
    Snb(snb::SnbInterconnectMetrics),
    Spr(spr::SprInterconnectMetrics),
}

#[derive(Debug)]
pub enum InterconnectCollector {
    Bdx(hsx::HsxInterconnectCollector),
    Emr(spr::SprInterconnectCollector),
    Hsx(hsx::HsxInterconnectCollector),
    Icx(icx::IcxInterconnectCollector),
    Ivb(snb::SnbInterconnectCollector),
    Skx(skx::SkxInterconnectCollector),
    Snb(snb::SnbInterconnectCollector),
    Spr(spr::SprInterconnectCollector),
}

impl InterconnectCollector {
    pub fn new(architecture: &Architecture) -> Result<Self, String> {
        match architecture.intel_server_model() {
            IntelServerCpuModel::SandyBridgeEp => {
                snb::SnbInterconnectCollector::new(architecture).map(Self::Snb)
            }
            IntelServerCpuModel::IvyTown => {
                snb::SnbInterconnectCollector::new(architecture).map(Self::Ivb)
            }
            IntelServerCpuModel::HaswellXeon => {
                hsx::HsxInterconnectCollector::new(architecture).map(Self::Hsx)
            }
            IntelServerCpuModel::BroadwellXeon => {
                hsx::HsxInterconnectCollector::new(architecture).map(Self::Bdx)
            }
            IntelServerCpuModel::SkylakeXeon => {
                skx::SkxInterconnectCollector::new(architecture).map(Self::Skx)
            }
            IntelServerCpuModel::IceLakeXeon => {
                icx::IcxInterconnectCollector::new(architecture).map(Self::Icx)
            }
            IntelServerCpuModel::SapphireRapids => {
                spr::SprInterconnectCollector::new(architecture).map(Self::Spr)
            }
            IntelServerCpuModel::EmeraldRapids => {
                spr::SprInterconnectCollector::new(architecture).map(Self::Emr)
            }
            model => Err(format!(
                "interconnect collection is not supported for {model:?}"
            )),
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

    pub async fn sample(&mut self, interval: Duration) -> Result<InterconnectMetrics, String> {
        match self {
            Self::Bdx(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Bdx),
            Self::Emr(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Emr),
            Self::Hsx(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Hsx),
            Self::Icx(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Icx),
            Self::Ivb(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Ivb),
            Self::Skx(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Skx),
            Self::Snb(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Snb),
            Self::Spr(collector) => collector
                .sample(interval)
                .await
                .map(InterconnectMetrics::Spr),
        }
    }
}

#[derive(Debug)]
pub struct InterconnectTask {
    collector: InterconnectCollector,
    events: mpsc::Sender<MetricEvent>,
    interval: Duration,
}

impl InterconnectTask {
    pub fn new(
        collector: InterconnectCollector,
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
                Ok(interconnect) => {
                    if self
                        .events
                        .send(MetricEvent::update(
                            MetricUpdate::Interconnect(Box::new(interconnect)),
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
pub enum InterconnectPrometheusMetrics {
    Bdx(InterconnectPrometheusFamilies),
    Emr(InterconnectPrometheusFamilies),
    Hsx(InterconnectPrometheusFamilies),
    Icx(InterconnectPrometheusFamilies),
    Ivb(InterconnectPrometheusFamilies),
    Skx(InterconnectPrometheusFamilies),
    Snb(InterconnectPrometheusFamilies),
    Spr(InterconnectPrometheusFamilies),
}

impl InterconnectPrometheusMetrics {
    pub fn register(registry: &mut Registry, metadata: &InfoMetadata) -> Option<Self> {
        let mut families = || InterconnectPrometheusFamilies::register(registry);

        match IntelServerCpuModel::from_family_model(
            metadata.processor.family,
            metadata.processor.model,
        ) {
            Some(IntelServerCpuModel::SandyBridgeEp) => Some(Self::Snb(families())),
            Some(IntelServerCpuModel::IvyTown) => Some(Self::Ivb(families())),
            Some(IntelServerCpuModel::HaswellXeon) => Some(Self::Hsx(families())),
            Some(IntelServerCpuModel::BroadwellXeon) => Some(Self::Bdx(families())),
            Some(IntelServerCpuModel::SkylakeXeon) => Some(Self::Skx(families())),
            Some(IntelServerCpuModel::IceLakeXeon) => Some(Self::Icx(families())),
            Some(IntelServerCpuModel::SapphireRapids) => Some(Self::Spr(families())),
            Some(IntelServerCpuModel::EmeraldRapids) => Some(Self::Emr(families())),
            _ => None,
        }
    }

    pub fn update(&self, metrics: InterconnectMetrics) {
        match (self, metrics) {
            (Self::Bdx(prometheus), InterconnectMetrics::Bdx(metrics)) => {
                prometheus.update(metrics)
            }
            (Self::Emr(prometheus), InterconnectMetrics::Emr(metrics)) => {
                prometheus.update(metrics)
            }
            (Self::Hsx(prometheus), InterconnectMetrics::Hsx(metrics)) => {
                prometheus.update(metrics)
            }
            (Self::Icx(prometheus), InterconnectMetrics::Icx(metrics)) => {
                prometheus.update(metrics)
            }
            (Self::Ivb(prometheus), InterconnectMetrics::Ivb(metrics)) => {
                prometheus.update(metrics)
            }
            (Self::Skx(prometheus), InterconnectMetrics::Skx(metrics)) => {
                prometheus.update(metrics)
            }
            (Self::Snb(prometheus), InterconnectMetrics::Snb(metrics)) => {
                prometheus.update(metrics)
            }
            (Self::Spr(prometheus), InterconnectMetrics::Spr(metrics)) => {
                prometheus.update(metrics)
            }
            (prometheus, metrics) => {
                debug_assert!(
                    false,
                    "mismatched interconnect Prometheus updater {prometheus:?} for metrics {metrics:?}"
                );
            }
        }
    }
}

#[derive(Debug)]
pub struct InterconnectPrometheusFamilies {
    data_bytes_per_second:
        Family<InterconnectDirectionLabels, Gauge<f64, std::sync::atomic::AtomicU64>>,
    flits_per_second: Family<InterconnectTrafficLabels, Gauge<f64, std::sync::atomic::AtomicU64>>,
    frequency_hz: Family<InterconnectScopeLabels, Gauge<f64, std::sync::atomic::AtomicU64>>,
    power_state_ratio:
        Family<InterconnectPowerStateLabels, Gauge<f64, std::sync::atomic::AtomicU64>>,
    queue_inserts_per_second:
        Family<InterconnectDirectionLabels, Gauge<f64, std::sync::atomic::AtomicU64>>,
    queue_latency_seconds:
        Family<InterconnectDirectionLabels, Gauge<f64, std::sync::atomic::AtomicU64>>,
    queue_occupancy_flits:
        Family<InterconnectDirectionLabels, Gauge<f64, std::sync::atomic::AtomicU64>>,
}

impl InterconnectPrometheusFamilies {
    pub fn register(registry: &mut Registry) -> Self {
        let metrics = Self {
            data_bytes_per_second: Family::default(),
            flits_per_second: Family::default(),
            frequency_hz: Family::default(),
            power_state_ratio: Family::default(),
            queue_inserts_per_second: Family::default(),
            queue_latency_seconds: Family::default(),
            queue_occupancy_flits: Family::default(),
        };

        registry.register(
            "ocellus_interconnect_data_bytes_per_second",
            "Interval-derived QPI/UPI payload data bandwidth in bytes per second",
            metrics.data_bytes_per_second.clone(),
        );
        registry.register(
            "ocellus_interconnect_flits_per_second",
            "Interval-derived QPI/UPI flits per second by direction and traffic class",
            metrics.flits_per_second.clone(),
        );
        registry.register(
            "ocellus_interconnect_frequency_hz",
            "Interval-derived QPI/UPI link-layer clock frequency in hertz",
            metrics.frequency_hz.clone(),
        );
        registry.register(
            "ocellus_interconnect_power_state_ratio",
            "Ratio of QPI/UPI link-layer cycles spent in the power state",
            metrics.power_state_ratio.clone(),
        );
        registry.register(
            "ocellus_interconnect_queue_inserts_per_second",
            "Interval-derived QPI link-layer queue inserts per second",
            metrics.queue_inserts_per_second.clone(),
        );
        registry.register(
            "ocellus_interconnect_queue_latency_seconds",
            "Interval-derived QPI link-layer queue residency latency in seconds",
            metrics.queue_latency_seconds.clone(),
        );
        registry.register(
            "ocellus_interconnect_queue_occupancy_flits",
            "Average QPI link-layer queue occupancy in flits",
            metrics.queue_occupancy_flits.clone(),
        );

        metrics
    }

    pub fn update<M>(&self, metrics: M)
    where
        M: Into<InterconnectMetricsView>,
    {
        let metrics = metrics.into();

        for link in metrics.links {
            let scope_labels = InterconnectScopeLabels::new(link.scope);
            self.frequency_hz
                .get_or_create(&scope_labels)
                .set(link.frequency_hz);
        }

        for traffic in metrics.traffic {
            if let Some(bytes_per_second) = traffic.bytes_per_second {
                self.data_bytes_per_second
                    .get_or_create(&InterconnectDirectionLabels::new(
                        traffic.scope,
                        traffic.direction,
                    ))
                    .set(bytes_per_second);
            }
            self.flits_per_second
                .get_or_create(&InterconnectTrafficLabels::new(
                    traffic.scope,
                    traffic.direction,
                    traffic.traffic,
                ))
                .set(traffic.flits_per_second);
        }

        for power_state in metrics.power_states {
            self.power_state_ratio
                .get_or_create(&InterconnectPowerStateLabels::new(
                    power_state.scope,
                    power_state.direction,
                    power_state.state,
                ))
                .set(power_state.ratio);
        }

        for queue in metrics.queues {
            let labels = InterconnectDirectionLabels::new(queue.scope, queue.direction);
            self.queue_inserts_per_second
                .get_or_create(&labels)
                .set(queue.inserts_per_second);
            self.queue_latency_seconds
                .get_or_create(&labels)
                .set(queue.latency_seconds);
            self.queue_occupancy_flits
                .get_or_create(&labels)
                .set(queue.occupancy_flits);
        }
    }
}

#[derive(Debug)]
pub struct InterconnectMetricsView {
    links: Vec<InterconnectLinkMetrics>,
    power_states: Vec<InterconnectPowerStateMetrics>,
    queues: Vec<InterconnectQueueMetrics>,
    traffic: Vec<InterconnectTrafficMetrics>,
}

impl From<hsx::HsxInterconnectMetrics> for InterconnectMetricsView {
    fn from(metrics: hsx::HsxInterconnectMetrics) -> Self {
        Self {
            links: metrics.links,
            power_states: metrics.power_states,
            queues: metrics.queues,
            traffic: metrics.traffic,
        }
    }
}

impl From<snb::SnbInterconnectMetrics> for InterconnectMetricsView {
    fn from(metrics: snb::SnbInterconnectMetrics) -> Self {
        Self {
            links: metrics.links,
            power_states: metrics.power_states,
            queues: metrics.queues,
            traffic: metrics.traffic,
        }
    }
}

impl From<icx::IcxInterconnectMetrics> for InterconnectMetricsView {
    fn from(metrics: icx::IcxInterconnectMetrics) -> Self {
        Self {
            links: metrics.links,
            power_states: metrics.power_states,
            queues: Vec::new(),
            traffic: metrics.traffic,
        }
    }
}

impl From<skx::SkxInterconnectMetrics> for InterconnectMetricsView {
    fn from(metrics: skx::SkxInterconnectMetrics) -> Self {
        Self {
            links: metrics.links,
            power_states: metrics.power_states,
            queues: Vec::new(),
            traffic: metrics.traffic,
        }
    }
}

impl From<spr::SprInterconnectMetrics> for InterconnectMetricsView {
    fn from(metrics: spr::SprInterconnectMetrics) -> Self {
        Self {
            links: metrics.links,
            power_states: metrics.power_states,
            queues: Vec::new(),
            traffic: metrics.traffic,
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct InterconnectDirectionLabels {
    direction: String,
    die: String,
    die_group: String,
    link: String,
    package: String,
}

impl InterconnectDirectionLabels {
    fn new(scope: InterconnectScope, direction: InterconnectDirection) -> Self {
        Self {
            direction: direction.label().to_string(),
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            link: scope.link_id.to_string(),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct InterconnectPowerStateLabels {
    direction: String,
    die: String,
    die_group: String,
    link: String,
    package: String,
    state: String,
}

impl InterconnectPowerStateLabels {
    fn new(
        scope: InterconnectScope,
        direction: Option<InterconnectDirection>,
        state: InterconnectPowerState,
    ) -> Self {
        Self {
            direction: direction
                .map_or("link", InterconnectDirection::label)
                .to_string(),
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            link: scope.link_id.to_string(),
            package: scope.package_id.to_string(),
            state: state.label().to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct InterconnectScopeLabels {
    die: String,
    die_group: String,
    link: String,
    package: String,
}

impl InterconnectScopeLabels {
    fn new(scope: InterconnectScope) -> Self {
        Self {
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            link: scope.link_id.to_string(),
            package: scope.package_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, prometheus_client::encoding::EncodeLabelSet)]
struct InterconnectTrafficLabels {
    direction: String,
    die: String,
    die_group: String,
    link: String,
    package: String,
    traffic: String,
}

impl InterconnectTrafficLabels {
    fn new(
        scope: InterconnectScope,
        direction: InterconnectDirection,
        traffic: InterconnectTrafficClass,
    ) -> Self {
        Self {
            direction: direction.label().to_string(),
            die: topology_label(scope.die_id),
            die_group: topology_label(scope.die_group_id),
            link: scope.link_id.to_string(),
            package: scope.package_id.to_string(),
            traffic: traffic.label().to_string(),
        }
    }
}

fn link_packages(
    spec: UboxSpec,
    leaders: &[UncoreLeader],
    discover: impl FnOnce(UboxSpec, &[u32]) -> Result<UboxNodeMap, String>,
) -> Result<(Vec<UncoreScope>, UboxNodeMap), String> {
    let scopes = leaders
        .iter()
        .map(|leader| leader.scope)
        .collect::<Vec<_>>();
    let packages = scopes
        .iter()
        .map(|scope| scope.package_id)
        .collect::<Vec<_>>();
    let map = discover(spec, &packages)?;
    Ok((scopes, map))
}

fn pci_bus(location: PciLocation) -> PciBus {
    PciBus {
        group: location.group,
        bus: location.bus,
    }
}

// QPI and SPR/EMR UPI share the UBOX bus. Only SKX/ICX UPI use the
// platform's bus-fill rule to resolve separately enumerated link buses.
fn link_buses(
    scopes: &[UncoreScope],
    map: &UboxNodeMap,
    separate_links: Option<&[PciLocation]>,
) -> Result<Vec<(PciBus, UncoreScope)>, String> {
    let mut buses = BTreeMap::new();
    for ubox in map.uboxes() {
        let bus = pci_bus(ubox.location);
        if let Some(other) = buses.insert((bus.group, bus.bus), ubox.package_id) {
            return Err(format!(
                "ambiguous UBOX bus {bus} for packages {other} and {}",
                ubox.package_id
            ));
        }
    }
    let packages = match separate_links {
        Some(locations) => map.bus_packages(locations.iter().copied().map(pci_bus))?,
        None => map
            .uboxes()
            .iter()
            .map(|ubox| (ubox.package_id, pci_bus(ubox.location)))
            .collect(),
    };
    packages
        .into_iter()
        .map(|(package, bus)| {
            let scope = ubox::package_scope(scopes, package, |scope| scope.package_id)?;
            Ok((bus, scope))
        })
        .collect()
}

// Individual functions can be absent, but a partial package map must not
// publish plausible-looking metrics for only part of the machine.
fn check_links(
    name: &str,
    scopes: &[UncoreScope],
    links: impl Iterator<Item = InterconnectScope>,
) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for link in links {
        if !seen.insert(link) {
            return Err(format!(
                "duplicate {name} link {} on package {}",
                link.link_id, link.package_id
            ));
        }
    }
    if seen.is_empty() {
        return Err(format!("failed to discover any {name} links"));
    }
    for scope in scopes {
        if !seen.iter().any(|link| link.package_id == scope.package_id) {
            return Err(format!(
                "no usable {name} links for package {}",
                scope.package_id
            ));
        }
    }
    Ok(())
}

const COUNTER_COUNT: usize = 4;
const COUNTER_WIDTH: u32 = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EventGroup<E> {
    events: [E; COUNTER_COUNT],
}

#[derive(Debug)]
struct Link {
    scope: InterconnectScope,
    device: PciDevice,
}

fn open_links(locations: Vec<(InterconnectScope, PciLocation)>) -> Result<Vec<Link>, String> {
    locations
        .into_iter()
        .map(|(scope, location)| {
            Ok(Link {
                scope,
                device: PciDevice::open(location)?,
            })
        })
        .collect()
}

struct LinkRegisters {
    unit: pmon::UnitControl,
    box_control: u64,
    controls: [u64; COUNTER_COUNT],
    counters: [u64; COUNTER_COUNT],
}

impl LinkRegisters {
    fn freeze(&self, link: &Link) -> Result<(), String> {
        link.device.write_u32(self.box_control, self.unit.freeze)
    }

    fn read(&self, link: &Link) -> Result<[u64; COUNTER_COUNT], String> {
        read_pci_counters(&link.device, self.counters, COUNTER_WIDTH)
    }

    async fn measure<E: Copy + Ord>(
        &self,
        links: &[Link],
        groups: &[EventGroup<E>],
        next_group: usize,
        interval: Duration,
        unused: E,
        counter_control: impl Fn(E) -> u32,
    ) -> Result<LinkMeasurements<E>, String> {
        let mut measurements = LinkMeasurements::new();
        for (index, duration) in rotated_positions(groups.len(), next_group, interval, 1) {
            let events = groups[index].events;
            let controls = events.map(&counter_control);
            for link in links {
                link.device
                    .write_u32(self.box_control, self.unit.freeze_and_reset)?;
            }
            for link in links {
                for (offset, word) in self.controls.into_iter().zip(controls) {
                    link.device.write_u32(offset, word)?;
                }
            }
            let running = measure_units(
                links,
                duration,
                |link| link.device.write_u32(self.box_control, self.unit.unfreeze),
                |link| self.freeze(link),
            )
            .await?;
            for (link, time) in links.iter().zip(running) {
                measurements.add(link.scope, events, self.read(link)?, time, unused);
            }
        }
        Ok(measurements)
    }
}

#[derive(Debug, Default)]
struct EventMeasurement {
    value: u64,
    running: Duration,
}

// Keep distinct event selectors separate until each has its own rate. In
// particular, HSX/BDX count several disjoint RX classes in the same slice.
struct LinkMeasurements<E>(BTreeMap<InterconnectScope, BTreeMap<E, EventMeasurement>>);

type LinkRates<K> = BTreeMap<InterconnectScope, BTreeMap<K, f64>>;

impl<E: Ord> LinkMeasurements<E> {
    fn new() -> Self {
        Self(BTreeMap::new())
    }

    fn add(
        &mut self,
        scope: InterconnectScope,
        events: [E; COUNTER_COUNT],
        counters: [u64; COUNTER_COUNT],
        running: Duration,
        unused: E,
    ) {
        let measurements = self.0.entry(scope).or_default();
        for (event, value) in events.into_iter().zip(counters) {
            if event != unused {
                let measurement = measurements.entry(event).or_default();
                measurement.value += value;
                measurement.running += running;
            }
        }
    }

    fn into_rates<K: Ord>(self, kind: impl Fn(E) -> K) -> LinkRates<K> {
        let mut rates = LinkRates::new();
        for (scope, measurements) in self.0 {
            let link = rates.entry(scope).or_default();
            for (event, measurement) in measurements {
                *link.entry(kind(event)).or_default() +=
                    events_per_second_f64(measurement.value as f64, measurement.running);
            }
        }
        rates
    }
}

fn traffic_metric(
    scope: InterconnectScope,
    direction: InterconnectDirection,
    traffic: InterconnectTrafficClass,
    flits_per_second: f64,
    bytes_per_flit: Option<f64>,
) -> InterconnectTrafficMetrics {
    InterconnectTrafficMetrics {
        bytes_per_second: bytes_per_flit.map(|bytes| flits_per_second * bytes),
        direction,
        flits_per_second,
        scope,
        traffic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_mainline_interconnect_architectures() {
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0x2d
        )));
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0x3e
        )));
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0x3f
        )));
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0x4f
        )));
        assert!(!InterconnectCollector::is_supported(&test_architecture(
            0x56
        )));
        assert!(!InterconnectCollector::is_supported(&test_architecture(
            0x57
        )));
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0x55
        )));
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0x6a
        )));
        assert!(!InterconnectCollector::is_supported(&test_architecture(
            0x6c
        )));
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0x8f
        )));
        assert!(InterconnectCollector::is_supported(&test_architecture(
            0xcf
        )));
    }

    #[test]
    fn computes_data_bandwidth_from_data_flits() {
        let scope = InterconnectScope {
            die_group_id: None,
            die_id: None,
            link_id: 0,
            package_id: 0,
        };
        for (flits, seconds, bytes, expected) in
            [(900, 1, 64.0 / 9.0, 6_400.0), (800, 2, 8.0, 3_200.0)]
        {
            let mut measurements = LinkMeasurements::new();
            measurements.add(
                scope,
                [1, 0, 0, 0],
                [flits, 0, 0, 0],
                Duration::from_secs(seconds),
                0,
            );
            let rate = measurements.into_rates(std::convert::identity)[&scope][&1];
            let metric = traffic_metric(
                scope,
                InterconnectDirection::Rx,
                InterconnectTrafficClass::Data,
                rate,
                Some(bytes),
            );
            assert_eq!(metric.bytes_per_second, Some(expected));
        }
    }

    pub(super) fn scope(package_id: u32) -> UncoreScope {
        UncoreScope {
            die_group_id: None,
            die_id: None,
            package_id,
        }
    }

    #[test]
    fn ubox_discovery_errors_stop_link_mapping_even_with_two_buses_for_two_packages() {
        let leaders = [0, 2].map(|id| UncoreLeader {
            cpu: id,
            scope: scope(id),
        });
        let spec = ubox::IVY_BRIDGE_UBOX;
        for (buses, nodes, reason) in [
            (&[][..], &[][..], "UBOX node ids map to packages {}"),
            (&[0x7f, 0xff], &[0, 0], "both map to package 0"),
            (&[0x7f, 0xff], &[0, 1], "CPUs are on packages {0, 2}"),
            (&[0x7f, 0xff], &[0, 3], "not in its node id map"),
        ] {
            let error = link_packages(spec, &leaders, |spec, packages| {
                ubox::tests::fake_node_map(spec, buses, nodes, 0b010_001_000, packages)
            })
            .unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        let error =
            link_packages(spec, &leaders, |_, _| Err("PCI read failure".into())).unwrap_err();
        assert_eq!(error, "PCI read failure");
    }

    #[test]
    fn a_package_with_multiple_cpu_scopes_cannot_be_mapped_by_its_ubox() {
        let map =
            ubox::tests::fake_node_map(ubox::SANDY_BRIDGE_UBOX, &[0x7f], &[0], 0, &[0]).unwrap();
        let scopes = [0, 1].map(|die| UncoreScope {
            die_id: Some(die),
            ..scope(0)
        });
        let error = link_buses(&scopes, &map, None).unwrap_err();
        assert!(
            error.contains("package 0 has more than one CPU scope"),
            "{error}"
        );
        let error = link_buses(&[scope(1)], &map, None).unwrap_err();
        assert!(error.contains("no CPU scope is on package 0"), "{error}");
    }

    #[test]
    fn requires_unique_links_and_coverage_of_each_package_after_filtering() {
        let scopes = [scope(0), scope(1)];
        let a = InterconnectScope::new(scopes[0], 2);
        let b = InterconnectScope::new(scopes[1], 2);
        let check =
            |links: &[InterconnectScope]| check_links("test UPI", &scopes, links.iter().copied());
        assert_eq!(check(&[a, b]), Ok(()));
        assert!(
            check(&[a, a, b])
                .unwrap_err()
                .contains("duplicate test UPI link 2 on package 0")
        );
        assert!(
            check(&[a])
                .unwrap_err()
                .contains("no usable test UPI links for package 1")
        );
        assert_eq!(
            check(&[]).unwrap_err(),
            "failed to discover any test UPI links"
        );
    }

    pub(super) fn config_file(size: u64, readable: bool) -> std::fs::File {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ocellus-interconnect-{}-{}",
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
        file.set_len(size).unwrap();
        file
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

mod qpi_common {
    use std::time::Duration;

    use crate::arch::{Architecture, IntelServerCpuModel};
    use crate::metal;
    use crate::metal::arch::skx::pmon;
    use crate::metal::pci::{PciBus, PciLocation, PciVendorDevice};
    use crate::metal::ubox::{self, UboxNodeMap, UboxSpec};
    use crate::metrics::common::ratio_f64;
    use crate::metrics::interconnect::{
        COUNTER_COUNT, EventGroup, InterconnectDirection, InterconnectLinkMetrics,
        InterconnectPowerState, InterconnectPowerStateMetrics, InterconnectQueueMetrics,
        InterconnectScope, InterconnectTrafficClass, InterconnectTrafficMetrics, Link, LinkRates,
        LinkRegisters, check_links, link_buses, link_packages, open_links, pci_bus, traffic_metric,
    };
    use crate::metrics::uncore::skx::{UncoreScope, uncore_leaders};

    const COUNTER_EVENT_EXT_BIT: u32 = 1 << 21;
    const QPI_COUNTER_OFFSETS: [u64; COUNTER_COUNT] = [0xa0, 0xa8, 0xb0, 0xb8];
    const QPI_CONTROL_OFFSETS: [u64; COUNTER_COUNT] = [0xd8, 0xdc, 0xe0, 0xe4];
    // Full-width payload. L0p cycle counts alone do not identify the flits sent at reduced width.
    const QPI_DATA_BYTES_PER_FLIT: f64 = 8.0;
    const QPI_UNIT_CONTROL_OFFSET: u64 = 0xf4;

    type QpiEventGroup = EventGroup<QpiEventSpec>;

    const COMMON_QPI_EVENT_GROUPS: [QpiEventGroup; 3] = [
        QpiEventGroup {
            events: [
                QpiEventSpec::new(QpiEventKind::Clockticks, 0x14, 0x00, false),
                QpiEventSpec::new(QpiEventKind::TxDataFlits, 0x00, 0x02, false),
                QpiEventSpec::new(QpiEventKind::TxNonDataFlits, 0x00, 0x04, false),
                QpiEventSpec::new(QpiEventKind::L1PowerCycles, 0x12, 0x00, false),
            ],
        },
        QpiEventGroup {
            events: [
                QpiEventSpec::new(QpiEventKind::TxQueueInserts, 0x04, 0x00, false),
                QpiEventSpec::new(QpiEventKind::TxQueueOccupancy, 0x07, 0x00, false),
                QpiEventSpec::new(QpiEventKind::RxQueueInserts, 0x08, 0x00, false),
                QpiEventSpec::new(QpiEventKind::RxQueueOccupancy, 0x0b, 0x00, false),
            ],
        },
        QpiEventGroup {
            events: [
                QpiEventSpec::new(QpiEventKind::RxL0pPowerCycles, 0x10, 0x00, false),
                QpiEventSpec::new(QpiEventKind::TxL0pPowerCycles, 0x0d, 0x00, false),
                QpiEventSpec::unused(),
                QpiEventSpec::unused(),
            ],
        },
    ];

    const HSX_BDX_QPI_EVENT_GROUPS: [QpiEventGroup; 6] = [
        COMMON_QPI_EVENT_GROUPS[0],
        COMMON_QPI_EVENT_GROUPS[1],
        COMMON_QPI_EVENT_GROUPS[2],
        QpiEventGroup {
            events: [
                QpiEventSpec::new(QpiEventKind::RxDataFlits, 0x02, 0x08, true),
                QpiEventSpec::new(QpiEventKind::RxDataFlits, 0x03, 0x04, true),
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x02, 0x10, true),
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x03, 0x08, true),
            ],
        },
        QpiEventGroup {
            events: [
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x02, 0x01, true),
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x02, 0x06, true),
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x03, 0x01, true),
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x03, 0x02, true),
            ],
        },
        QpiEventGroup {
            events: [
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x03, 0x10, true),
                QpiEventSpec::unused(),
                QpiEventSpec::unused(),
                QpiEventSpec::unused(),
            ],
        },
    ];

    // Intel 327043 and 329468: G0.DATA includes DRS and NCB, and G0.NON_DATA
    // includes their protocol headers. Adding G1/G2 again double counts RX.
    const SNB_IVB_QPI_EVENT_GROUPS: [QpiEventGroup; 4] = [
        COMMON_QPI_EVENT_GROUPS[0],
        COMMON_QPI_EVENT_GROUPS[1],
        COMMON_QPI_EVENT_GROUPS[2],
        QpiEventGroup {
            events: [
                QpiEventSpec::new(QpiEventKind::RxDataFlits, 0x01, 0x02, false),
                QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x01, 0x04, false),
                QpiEventSpec::unused(),
                QpiEventSpec::unused(),
            ],
        },
    ];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum QpiArchitecture {
        Bdx,
        Hsx,
        Ivb,
        Snb,
    }

    impl QpiArchitecture {
        fn from_model(model: IntelServerCpuModel) -> Option<Self> {
            match model {
                IntelServerCpuModel::BroadwellXeon => Some(Self::Bdx),
                IntelServerCpuModel::HaswellXeon => Some(Self::Hsx),
                IntelServerCpuModel::IvyTown => Some(Self::Ivb),
                IntelServerCpuModel::SandyBridgeEp => Some(Self::Snb),
                _ => None,
            }
        }

        const fn event_groups(self) -> &'static [QpiEventGroup] {
            match self {
                Self::Bdx | Self::Hsx => &HSX_BDX_QPI_EVENT_GROUPS,
                Self::Ivb | Self::Snb => &SNB_IVB_QPI_EVENT_GROUPS,
            }
        }

        const fn link_device_ids(self) -> &'static [(u16, u32)] {
            match self {
                Self::Bdx => &[(0x6f32, 0), (0x6f33, 1), (0x6f3a, 2)],
                Self::Hsx => &[(0x2f32, 0), (0x2f33, 1), (0x2f3a, 2)],
                Self::Ivb => &[(0x0e32, 0), (0x0e33, 1), (0x0e3a, 2)],
                Self::Snb => &[(0x3c41, 0), (0x3c42, 1)],
            }
        }

        const fn name(self) -> &'static str {
            match self {
                Self::Bdx => "Broadwell Xeon",
                Self::Hsx => "Haswell Xeon",
                Self::Ivb => "Ivy Bridge-EP",
                Self::Snb => "Sandy Bridge-EP",
            }
        }

        const fn ubox(self) -> UboxSpec {
            match self {
                Self::Bdx => ubox::BROADWELL_UBOX,
                Self::Hsx => ubox::HASWELL_UBOX,
                Self::Ivb => ubox::IVY_BRIDGE_UBOX,
                Self::Snb => ubox::SANDY_BRIDGE_UBOX,
            }
        }

        const fn registers(self) -> LinkRegisters {
            LinkRegisters {
                unit: match self {
                    Self::Ivb => pmon::PLAIN_UNIT,
                    Self::Bdx | Self::Hsx | Self::Snb => pmon::FREEZE_ENABLE_UNIT,
                },
                box_control: QPI_UNIT_CONTROL_OFFSET,
                controls: QPI_CONTROL_OFFSETS,
                counters: QPI_COUNTER_OFFSETS,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum QpiEventKind {
        Clockticks,
        L1PowerCycles,
        RxDataFlits,
        RxL0pPowerCycles,
        RxNonDataFlits,
        RxQueueInserts,
        RxQueueOccupancy,
        TxDataFlits,
        TxL0pPowerCycles,
        TxNonDataFlits,
        TxQueueInserts,
        TxQueueOccupancy,
        Unused,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct QpiEventSpec {
        event: u8,
        ext: bool,
        kind: QpiEventKind,
        umask: u8,
    }

    impl QpiEventSpec {
        const fn new(kind: QpiEventKind, event: u8, umask: u8, ext: bool) -> Self {
            Self {
                event,
                ext,
                kind,
                umask,
            }
        }

        const fn unused() -> Self {
            Self::new(QpiEventKind::Unused, 0, 0, false)
        }
    }

    #[derive(Clone, Debug, serde::Serialize)]
    pub struct QpiMetrics {
        pub links: Vec<InterconnectLinkMetrics>,
        pub power_states: Vec<InterconnectPowerStateMetrics>,
        pub queues: Vec<InterconnectQueueMetrics>,
        pub traffic: Vec<InterconnectTrafficMetrics>,
    }

    impl QpiMetrics {
        fn from_rates(rates: LinkRates<QpiEventKind>) -> Result<Self, String> {
            let mut links = Vec::with_capacity(rates.len());
            let mut power_states = Vec::new();
            let mut queues = Vec::new();
            let mut traffic = Vec::new();

            for (scope, rates) in rates {
                let rate = |kind| {
                    rates
                        .get(&kind)
                        .copied()
                        .ok_or_else(|| format!("QPI measurement {kind:?} is missing for {scope:?}"))
                };
                let clockticks = rate(QpiEventKind::Clockticks)?;
                links.push(InterconnectLinkMetrics {
                    frequency_hz: clockticks,
                    scope,
                });

                for (kind, direction, traffic_class, bytes_per_flit) in [
                    (
                        QpiEventKind::TxDataFlits,
                        InterconnectDirection::Tx,
                        InterconnectTrafficClass::Data,
                        Some(QPI_DATA_BYTES_PER_FLIT),
                    ),
                    (
                        QpiEventKind::TxNonDataFlits,
                        InterconnectDirection::Tx,
                        InterconnectTrafficClass::NonData,
                        None,
                    ),
                    (
                        QpiEventKind::RxDataFlits,
                        InterconnectDirection::Rx,
                        InterconnectTrafficClass::Data,
                        Some(QPI_DATA_BYTES_PER_FLIT),
                    ),
                    (
                        QpiEventKind::RxNonDataFlits,
                        InterconnectDirection::Rx,
                        InterconnectTrafficClass::NonData,
                        None,
                    ),
                ] {
                    traffic.push(traffic_metric(
                        scope,
                        direction,
                        traffic_class,
                        rate(kind)?,
                        bytes_per_flit,
                    ));
                }

                for (state, direction, kind) in [
                    (
                        InterconnectPowerState::L1,
                        None,
                        QpiEventKind::L1PowerCycles,
                    ),
                    (
                        InterconnectPowerState::L0p,
                        Some(InterconnectDirection::Rx),
                        QpiEventKind::RxL0pPowerCycles,
                    ),
                    (
                        InterconnectPowerState::L0p,
                        Some(InterconnectDirection::Tx),
                        QpiEventKind::TxL0pPowerCycles,
                    ),
                ] {
                    power_states.push(InterconnectPowerStateMetrics {
                        direction,
                        ratio: ratio_f64(rate(kind)?, clockticks),
                        scope,
                        state,
                    });
                }

                for (direction, inserts_kind, occupancy_kind) in [
                    (
                        InterconnectDirection::Rx,
                        QpiEventKind::RxQueueInserts,
                        QpiEventKind::RxQueueOccupancy,
                    ),
                    (
                        InterconnectDirection::Tx,
                        QpiEventKind::TxQueueInserts,
                        QpiEventKind::TxQueueOccupancy,
                    ),
                ] {
                    let inserts_per_second = rate(inserts_kind)?;
                    let occupancy_flits = ratio_f64(rate(occupancy_kind)?, clockticks);
                    queues.push(InterconnectQueueMetrics {
                        direction,
                        inserts_per_second,
                        latency_seconds: ratio_f64(occupancy_flits, inserts_per_second),
                        occupancy_flits,
                        scope,
                    });
                }
            }

            Ok(Self {
                links,
                power_states,
                queues,
                traffic,
            })
        }
    }

    #[derive(Debug)]
    pub struct QpiCollector {
        architecture: QpiArchitecture,
        links: Vec<Link>,
        next_group: usize,
    }

    impl QpiCollector {
        pub fn new(architecture: &Architecture) -> Result<Self, String> {
            let model = architecture.intel_server_model();
            let architecture = QpiArchitecture::from_model(model)
                .ok_or_else(|| format!("QPI collection is not supported for {model:?}"))?;
            let links = discover_links(architecture)?;
            let registers = architecture.registers();
            links.iter().try_for_each(|link| registers.freeze(link))?;

            Ok(Self {
                architecture,
                links,
                next_group: 0,
            })
        }

        pub async fn sample(&mut self, interval: Duration) -> Result<QpiMetrics, String> {
            if interval.is_zero() {
                return Err(format!(
                    "{} QPI measure interval must be non-zero",
                    self.architecture.name()
                ));
            }

            let event_groups = self.architecture.event_groups();
            let measurements = self
                .architecture
                .registers()
                .measure(
                    &self.links,
                    event_groups,
                    self.next_group,
                    interval,
                    QpiEventSpec::unused(),
                    counter_control,
                )
                .await?;

            let metrics = QpiMetrics::from_rates(measurements.into_rates(|event| event.kind))?;
            self.next_group = (self.next_group + 1) % event_groups.len();
            Ok(metrics)
        }
    }

    fn counter_control(event: QpiEventSpec) -> u32 {
        if event.kind == QpiEventKind::Unused {
            return 0;
        }

        let event_ext = if event.ext { COUNTER_EVENT_EXT_BIT } else { 0 };
        pmon::counter_control(event.event, event.umask, false) | event_ext
    }

    fn discover_links(architecture: QpiArchitecture) -> Result<Vec<Link>, String> {
        let name = format!("{} QPI", architecture.name());
        let (scopes, map) = link_packages(
            architecture.ubox(),
            &uncore_leaders()?,
            UboxNodeMap::discover,
        )
        .map_err(|error| format!("{name} UBOX mapping: {error}"))?;
        let buses = link_buses(&scopes, &map, None)
            .map_err(|error| format!("{name} bus mapping: {error}"))?;
        let locations = qpi_locations(architecture, &buses, &metal::pci::find_intel_devices()?)?;
        check_links(&name, &scopes, locations.iter().map(|&(scope, _)| scope))?;
        open_links(locations)
    }

    fn qpi_locations(
        architecture: QpiArchitecture,
        buses: &[(PciBus, UncoreScope)],
        devices: &[PciVendorDevice],
    ) -> Result<Vec<(InterconnectScope, PciLocation)>, String> {
        let mut links = Vec::new();
        for device in devices {
            let Some(&(_, link_id)) = architecture
                .link_device_ids()
                .iter()
                .find(|&&(id, _)| id == device.device_id)
            else {
                continue;
            };
            let location = device.location;
            let &(_, scope) = buses
                .iter()
                .find(|(bus, _)| *bus == pci_bus(location))
                .ok_or_else(|| {
                    format!(
                        "no {} QPI UBOX maps link {link_id} at PCI {location} to a package",
                        architecture.name()
                    )
                })?;
            links.push((InterconnectScope::new(scope, link_id), location));
        }
        links.sort_by_key(|(scope, _)| (scope.package_id, scope.link_id));
        Ok(links)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        use crate::metal::pci::PciDevice;
        use crate::metrics::interconnect::LinkMeasurements;
        use crate::metrics::interconnect::tests::{config_file, scope};

        #[test]
        fn qpi_maps_reversed_ubox_packages_and_sparse_link_ids() {
            for architecture in [
                QpiArchitecture::Snb,
                QpiArchitecture::Ivb,
                QpiArchitecture::Hsx,
                QpiArchitecture::Bdx,
            ] {
                let map = ubox::tests::fake_node_map(
                    architecture.ubox(),
                    &[0x7f, 0xff],
                    &[1, 0],
                    0b001_000,
                    &[0, 1],
                )
                .unwrap();
                let scopes = [scope(0), scope(1)];
                let buses = link_buses(&scopes, &map, None).unwrap();
                let &(device_id, id) = architecture.link_device_ids().last().unwrap();
                let device = |bus| PciVendorDevice {
                    device_id,
                    location: PciLocation {
                        group: 0,
                        bus,
                        device: 9,
                        function: 2,
                    },
                };
                let devices = [device(0x7f), device(0xff)];
                let links = qpi_locations(architecture, &buses, &devices).unwrap();
                assert_eq!(
                    links,
                    [
                        (InterconnectScope::new(scopes[0], id), devices[1].location),
                        (InterconnectScope::new(scopes[1], id), devices[0].location),
                    ]
                );
                let error = qpi_locations(architecture, &buses, &[device(0x80)]).unwrap_err();
                assert!(error.contains("0000:80:09.2"), "{error}");
            }
        }

        #[tokio::test]
        async fn cancelled_qpi_dwell_freezes_both_links_without_rotating() {
            use std::task::{Context, Waker};

            let architecture = QpiArchitecture::Snb;
            let mut collector = QpiCollector {
                architecture,
                links: (0..2)
                    .map(|id| Link {
                        scope: InterconnectScope::new(scope(0), id),
                        device: PciDevice::from_file(
                            config_file(256, true),
                            PciLocation {
                                group: 0,
                                bus: 0x7f,
                                device: 8 + id as u8,
                                function: 2,
                            },
                        ),
                    })
                    .collect(),
                next_group: 3,
            };
            for link in &collector.links {
                link.device.write_u32(0xe0, u32::MAX).unwrap();
                link.device.write_u32(0xe4, u32::MAX).unwrap();
            }
            let mut sample = Box::pin(collector.sample(Duration::from_secs(3600)));
            assert!(
                sample
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            drop(sample);
            assert_eq!(collector.next_group, 3);
            for link in &collector.links {
                let device = &link.device;
                assert_eq!(device.read_u32(0xf4).unwrap(), 0x10100);
                assert_eq!(
                    [0xd8, 0xdc, 0xe0, 0xe4].map(|offset| device.read_u32(offset).unwrap()),
                    [0x42_0201, 0x42_0401, 0, 0]
                );
                device.write_u32(0xbc, 0xffff_0001).unwrap();
                assert_eq!(
                    architecture.registers().read(link).unwrap(),
                    [0, 0, 0, 1 << 32]
                );
            }
        }

        #[test]
        fn selects_architecture_device_ids() {
            assert_eq!(
                QpiArchitecture::Snb.link_device_ids(),
                &[(0x3c41, 0), (0x3c42, 1)]
            );
            assert_eq!(
                QpiArchitecture::Ivb.link_device_ids(),
                &[(0x0e32, 0), (0x0e33, 1), (0x0e3a, 2)]
            );
            assert_eq!(
                QpiArchitecture::Hsx.link_device_ids(),
                &[(0x2f32, 0), (0x2f33, 1), (0x2f3a, 2)]
            );
            assert_eq!(
                QpiArchitecture::Bdx.link_device_ids(),
                &[(0x6f32, 0), (0x6f33, 1), (0x6f3a, 2)]
            );
        }

        const SCOPE: InterconnectScope = InterconnectScope {
            die_group_id: None,
            die_id: None,
            link_id: 1,
            package_id: 0,
        };

        #[test]
        fn sandy_and_ivy_count_rx_data_and_headers_only_in_g0() {
            for architecture in [QpiArchitecture::Snb, QpiArchitecture::Ivb] {
                assert_eq!(architecture.event_groups().len(), 4);
                let rx = architecture
                    .event_groups()
                    .iter()
                    .flat_map(|group| group.events)
                    .filter(|event| {
                        matches!(
                            event.kind,
                            QpiEventKind::RxDataFlits | QpiEventKind::RxNonDataFlits
                        )
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    rx,
                    [
                        QpiEventSpec::new(QpiEventKind::RxDataFlits, 0x01, 0x02, false),
                        QpiEventSpec::new(QpiEventKind::RxNonDataFlits, 0x01, 0x04, false),
                    ]
                );
            }
            assert_eq!(QpiArchitecture::Hsx.event_groups().len(), 6);
            assert_eq!(QpiArchitecture::Bdx.event_groups().len(), 6);
        }

        #[test]
        fn steady_drs_and_ncb_payloads_and_protocol_headers_are_counted_once() {
            for architecture in [
                QpiArchitecture::Snb,
                QpiArchitecture::Ivb,
                QpiArchitecture::Hsx,
                QpiArchitecture::Bdx,
            ] {
                let mut measurements = LinkMeasurements::new();
                for group in architecture.event_groups() {
                    // One second of the same traffic, as seen by each selector.
                    let counts =
                        group
                            .events
                            .map(|event| match (event.ext, event.event, event.umask) {
                                (false, 0x01, 0x02) => 100 + 50,
                                (true, 0x02, 0x08) => 100,
                                (true, 0x03, 0x04) => 50,
                                (false, 0x01, 0x04) => 20 + 10 + 5,
                                (true, 0x02, 0x10) => 20,
                                (true, 0x03, 0x08) => 10,
                                (true, 0x02, 0x01) => 5,
                                (false, 0x00, 0x02) => 17,
                                (false, 0x00, 0x04) => 9,
                                _ => 0,
                            });
                    measurements.add(
                        SCOPE,
                        group.events,
                        counts,
                        Duration::from_secs(1),
                        QpiEventSpec::unused(),
                    );
                }
                let metrics =
                    QpiMetrics::from_rates(measurements.into_rates(|event| event.kind)).unwrap();
                let [tx, tx_headers, rx, rx_headers] = metrics.traffic.as_slice() else {
                    panic!("missing traffic for {architecture:?}")
                };
                assert_eq!(rx.direction, InterconnectDirection::Rx);
                assert_eq!(rx.traffic, InterconnectTrafficClass::Data);
                assert_eq!(rx.flits_per_second, 150.0, "{architecture:?}");
                assert_eq!(rx.bytes_per_second, Some(1_200.0));
                assert_eq!(rx_headers.traffic, InterconnectTrafficClass::NonData);
                assert_eq!(rx_headers.flits_per_second, 35.0);
                assert_eq!(rx_headers.bytes_per_second, None);
                assert_eq!(tx.bytes_per_second, Some(136.0));
                assert_eq!(tx_headers.flits_per_second, 9.0);
                assert_eq!(metrics.queues[0].latency_seconds, 0.0);
                assert_eq!(metrics.power_states[0].ratio, 0.0);
            }
        }

        #[test]
        fn haswell_and_broadwell_rx_split_events_use_extended_select() {
            for event in HSX_BDX_QPI_EVENT_GROUPS[3..]
                .iter()
                .flat_map(|group| group.events)
                .filter(|event| event.kind != QpiEventKind::Unused)
            {
                assert!(event.ext);
            }
        }

        #[test]
        fn merged_split_events_sum_rates() {
            let mut measurements = LinkMeasurements::new();
            let split = HSX_BDX_QPI_EVENT_GROUPS[3].events;
            for (counts, ms) in [([1, 2, 0, 0], 400), ([9, 18, 0, 0], 600)] {
                measurements.add(
                    SCOPE,
                    split,
                    counts,
                    Duration::from_millis(ms),
                    QpiEventSpec::unused(),
                );
            }
            assert_eq!(
                measurements.into_rates(|event| event.kind)[&SCOPE][&QpiEventKind::RxDataFlits],
                30.0
            );
        }

        #[test]
        fn split_classes_and_queues_use_their_own_fractional_rates() {
            let mut measurements = LinkMeasurements::new();
            let readings = [
                ([2, 1, 0, 1], 400),
                ([1, 1, 1, 1], 800),
                ([1, 1, 0, 0], 800),
                ([1, 2, 1, 1], 400),
                ([1, 1, 1, 1], 800),
                ([1, 0, 0, 0], 800),
            ];
            for (group, (counts, ms)) in HSX_BDX_QPI_EVENT_GROUPS.iter().zip(readings) {
                measurements.add(
                    SCOPE,
                    group.events,
                    counts,
                    Duration::from_millis(ms),
                    QpiEventSpec::unused(),
                );
            }
            let metrics =
                QpiMetrics::from_rates(measurements.into_rates(|event| event.kind)).unwrap();
            assert_eq!(metrics.links[0].frequency_hz, 5.0);
            assert_eq!(metrics.traffic[2].flits_per_second, 7.5);
            assert_eq!(metrics.traffic[2].bytes_per_second, Some(60.0));
            assert_eq!(metrics.traffic[3].flits_per_second, 11.25);
            assert_eq!(metrics.power_states[0].ratio, 0.5);
            assert_eq!(metrics.power_states[1].ratio, 0.25);
            assert_eq!(metrics.queues[0].inserts_per_second, 1.25);
            assert_eq!(metrics.queues[0].occupancy_flits, 0.25);
            assert_eq!(metrics.queues[0].latency_seconds, 0.2);
        }

        #[test]
        fn ivy_box_control_drops_freeze_enable_bit() {
            let unit = QpiArchitecture::Ivb.registers().unit;
            assert_eq!(unit.freeze, 0x100);
            assert_eq!(unit.freeze_and_reset, 0x103);
            assert_eq!(unit.unfreeze, 0);
        }

        #[test]
        fn sandy_haswell_broadwell_box_control_keeps_freeze_enable_bit() {
            for architecture in [
                QpiArchitecture::Snb,
                QpiArchitecture::Hsx,
                QpiArchitecture::Bdx,
            ] {
                let unit = architecture.registers().unit;
                assert_eq!(unit.freeze, 0x10100);
                assert_eq!(unit.freeze_and_reset, 0x10103);
                assert_eq!(unit.unfreeze, 0x10000);
            }
        }

        #[test]
        fn encodes_counter_control_ext_bit_without_overflow_interrupts() {
            let clockticks = QpiEventSpec::new(QpiEventKind::Clockticks, 0x14, 0x02, false);
            let drs_data = QpiEventSpec::new(QpiEventKind::RxDataFlits, 0x02, 0x08, true);

            assert_eq!(counter_control(clockticks), 0x42_0214);
            assert_eq!(counter_control(drs_data), 0x62_0802);
            assert_eq!(
                counter_control(QpiEventSpec {
                    kind: QpiEventKind::Unused,
                    ..drs_data
                }),
                0
            );
        }

        #[test]
        fn qpi_rx_control_words_preserve_g0_and_extended_split_groups() {
            for architecture in [QpiArchitecture::Snb, QpiArchitecture::Ivb] {
                assert_eq!(
                    architecture.event_groups()[3].events.map(counter_control),
                    [0x42_0201, 0x42_0401, 0, 0]
                );
            }
            for architecture in [QpiArchitecture::Hsx, QpiArchitecture::Bdx] {
                let groups = architecture.event_groups();
                assert_eq!(
                    [3, 4, 5].map(|index| groups[index].events.map(counter_control)),
                    [
                        [0x62_0802, 0x62_0403, 0x62_1002, 0x62_0803],
                        [0x62_0102, 0x62_0602, 0x62_0103, 0x62_0203],
                        [0x62_1003, 0, 0, 0],
                    ]
                );
            }
        }

        #[test]
        fn derives_link_power_and_queue_metrics() {
            let mut measurements = LinkMeasurements::new();
            let counts = [
                [1_000, 200, 100, 50],
                [25, 250, 50, 100],
                [200, 100, 0, 0],
                [300, 150, 0, 0],
            ];
            for (group, counts) in SNB_IVB_QPI_EVENT_GROUPS.iter().zip(counts) {
                measurements.add(
                    SCOPE,
                    group.events,
                    counts,
                    Duration::from_secs(1),
                    QpiEventSpec::unused(),
                );
            }
            let metrics =
                QpiMetrics::from_rates(measurements.into_rates(|event| event.kind)).unwrap();

            assert_eq!(metrics.links[0].frequency_hz, 1_000.0);
            assert_eq!(metrics.traffic[0].bytes_per_second, Some(1_600.0));
            assert_eq!(metrics.traffic[2].bytes_per_second, Some(2_400.0));
            assert_eq!(metrics.power_states.len(), 3);
            assert_eq!(metrics.queues.len(), 2);
            assert_eq!(metrics.queues[0].occupancy_flits, 0.1);
            assert_eq!(metrics.queues[0].latency_seconds, 0.002);
        }
    }
}

mod upi_common {
    use std::time::Duration;

    use crate::arch::{Architecture, IntelServerCpuModel};
    use crate::metal;
    use crate::metal::arch::skx::pmon;
    use crate::metal::pci::{PciBus, PciDeviceSpec, PciLocation};
    use crate::metal::ubox::{self, UboxNodeMap, UboxSpec};
    use crate::metrics::common::ratio_f64;
    use crate::metrics::interconnect::{
        COUNTER_COUNT, EventGroup, InterconnectDirection, InterconnectLinkMetrics,
        InterconnectPowerState, InterconnectPowerStateMetrics, InterconnectScope,
        InterconnectTrafficClass, InterconnectTrafficMetrics, Link, LinkRates, LinkRegisters,
        check_links, link_buses, link_packages, open_links, traffic_metric,
    };
    use crate::metrics::uncore::skx::{UncoreScope, uncore_leaders};
    use crate::metrics::uncore::spr_pmon;

    const UPI_DATA_BYTES_PER_FLIT: f64 = 64.0 / 9.0;

    type UpiEventGroup = EventGroup<UpiEventSpec>;

    const COMMON_UPI_EVENT_GROUPS: [UpiEventGroup; 2] = [
        UpiEventGroup {
            events: [
                UpiEventSpec::new(UpiEventKind::Clockticks, 0x01, 0x00),
                UpiEventSpec::new(UpiEventKind::TxDataFlits, 0x02, 0x0f),
                UpiEventSpec::new(UpiEventKind::RxDataFlits, 0x03, 0x0f),
                UpiEventSpec::new(UpiEventKind::L1PowerCycles, 0x21, 0x00),
            ],
        },
        UpiEventGroup {
            events: [
                UpiEventSpec::new(UpiEventKind::TxNonDataFlits, 0x02, 0x97),
                UpiEventSpec::new(UpiEventKind::RxNonDataFlits, 0x03, 0x97),
                UpiEventSpec::unused(),
                UpiEventSpec::unused(),
            ],
        },
    ];

    const UPI_PUBLIC_EVENT_GROUPS: [UpiEventGroup; 3] = [
        COMMON_UPI_EVENT_GROUPS[0],
        COMMON_UPI_EVENT_GROUPS[1],
        UpiEventGroup {
            events: [
                UpiEventSpec::new(UpiEventKind::TxL0pPowerCycles, 0x27, 0x00),
                UpiEventSpec::new(UpiEventKind::RxL0pPowerCycles, 0x25, 0x00),
                UpiEventSpec::unused(),
                UpiEventSpec::unused(),
            ],
        },
    ];

    const UPI_ICX_EVENT_GROUPS: [UpiEventGroup; 3] = [
        COMMON_UPI_EVENT_GROUPS[0],
        COMMON_UPI_EVENT_GROUPS[1],
        UpiEventGroup {
            events: [
                UpiEventSpec::new(UpiEventKind::TxL0pPowerCycles, 0x27, 0x00),
                UpiEventSpec::unused(),
                UpiEventSpec::unused(),
                UpiEventSpec::unused(),
            ],
        },
    ];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum UpiArchitecture {
        Emr,
        Icx,
        Skx,
        Spr,
    }

    impl UpiArchitecture {
        fn from_model(model: IntelServerCpuModel) -> Option<Self> {
            match model {
                IntelServerCpuModel::EmeraldRapids => Some(Self::Emr),
                IntelServerCpuModel::IceLakeXeon => Some(Self::Icx),
                IntelServerCpuModel::SapphireRapids => Some(Self::Spr),
                IntelServerCpuModel::SkylakeXeon => Some(Self::Skx),
                _ => None,
            }
        }

        fn registers(self) -> LinkRegisters {
            let (box_control, counter_base) = match self {
                Self::Skx => (0x378, 0x318),
                Self::Icx | Self::Spr | Self::Emr => (0x318, 0x320),
            };
            LinkRegisters {
                unit: match self {
                    // SKX/ICX UPI omits the reserved PMON bits at 16 and 17.
                    Self::Icx | Self::Skx => pmon::PLAIN_UNIT,
                    Self::Emr | Self::Spr => pmon::UnitControl {
                        freeze: spr_pmon::UNIT_FREEZE,
                        freeze_and_reset: spr_pmon::UNIT_FREEZE_AND_RESET,
                        unfreeze: spr_pmon::UNIT_UNFREEZE,
                    },
                },
                box_control,
                controls: [0x350, 0x358, 0x360, 0x368],
                counters: [0, 8, 16, 24].map(|offset| counter_base + offset),
            }
        }

        const fn device_id(self) -> u16 {
            match self {
                Self::Emr | Self::Spr => 0x3241,
                Self::Icx => 0x3441,
                Self::Skx => 0x2058,
            }
        }

        const fn event_groups(self) -> &'static [UpiEventGroup] {
            match self {
                Self::Emr | Self::Spr => &COMMON_UPI_EVENT_GROUPS,
                Self::Icx => &UPI_ICX_EVENT_GROUPS,
                Self::Skx => &UPI_PUBLIC_EVENT_GROUPS,
            }
        }

        const fn link_addresses(self) -> &'static [(u8, u8, u32)] {
            match self {
                Self::Emr | Self::Spr => &[(1, 1, 0), (2, 1, 1), (3, 1, 2), (4, 1, 3)],
                Self::Icx => &[(2, 1, 0), (3, 1, 1), (4, 1, 2)],
                Self::Skx => &[(14, 0, 0), (15, 0, 1), (16, 0, 2)],
            }
        }

        const fn name(self) -> &'static str {
            match self {
                Self::Emr => "Emerald Rapids",
                Self::Icx => "Ice Lake Xeon",
                Self::Skx => "Skylake/Cascade Lake",
                Self::Spr => "Sapphire Rapids",
            }
        }

        const fn ubox(self) -> UboxSpec {
            match self {
                Self::Icx => ubox::ICE_LAKE_UBOX,
                Self::Skx => ubox::SKYLAKE_UBOX,
                Self::Emr | Self::Spr => UboxSpec {
                    // Only the UBOX's own bus is used on SPR/EMR.
                    bus_fill: ubox::BusFill::FromAbove,
                    device_id: 0x3250,
                    name: self.name(),
                    node_id_offset: 0xc0,
                    node_map_offset: 0xd4,
                },
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum UpiEventKind {
        Clockticks,
        L1PowerCycles,
        RxDataFlits,
        RxL0pPowerCycles,
        RxNonDataFlits,
        TxDataFlits,
        TxL0pPowerCycles,
        TxNonDataFlits,
        Unused,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct UpiEventSpec {
        event: u8,
        kind: UpiEventKind,
        umask: u8,
    }

    impl UpiEventSpec {
        const fn new(kind: UpiEventKind, event: u8, umask: u8) -> Self {
            Self { event, kind, umask }
        }

        const fn unused() -> Self {
            Self::new(UpiEventKind::Unused, 0, 0)
        }
    }

    #[derive(Clone, Debug, serde::Serialize)]
    pub struct UpiMetrics {
        pub links: Vec<InterconnectLinkMetrics>,
        pub power_states: Vec<InterconnectPowerStateMetrics>,
        pub traffic: Vec<InterconnectTrafficMetrics>,
    }

    impl UpiMetrics {
        fn from_rates(rates: LinkRates<UpiEventKind>) -> Result<Self, String> {
            let mut links = Vec::with_capacity(rates.len());
            let mut power_states = Vec::new();
            let mut traffic = Vec::new();

            for (scope, rates) in rates {
                let rate = |kind| {
                    rates
                        .get(&kind)
                        .copied()
                        .ok_or_else(|| format!("UPI measurement {kind:?} is missing for {scope:?}"))
                };
                let clockticks = rate(UpiEventKind::Clockticks)?;
                let tx_data = rate(UpiEventKind::TxDataFlits)?;
                let tx_non_data = rate(UpiEventKind::TxNonDataFlits)?;
                let rx_data = rate(UpiEventKind::RxDataFlits)?;
                let rx_non_data = rate(UpiEventKind::RxNonDataFlits)?;

                links.push(InterconnectLinkMetrics {
                    frequency_hz: clockticks,
                    scope,
                });
                traffic.push(traffic_metric(
                    scope,
                    InterconnectDirection::Tx,
                    InterconnectTrafficClass::Data,
                    tx_data,
                    Some(UPI_DATA_BYTES_PER_FLIT),
                ));
                traffic.push(traffic_metric(
                    scope,
                    InterconnectDirection::Tx,
                    InterconnectTrafficClass::NonData,
                    tx_non_data,
                    None,
                ));
                traffic.push(traffic_metric(
                    scope,
                    InterconnectDirection::Rx,
                    InterconnectTrafficClass::Data,
                    rx_data,
                    Some(UPI_DATA_BYTES_PER_FLIT),
                ));
                traffic.push(traffic_metric(
                    scope,
                    InterconnectDirection::Rx,
                    InterconnectTrafficClass::NonData,
                    rx_non_data,
                    None,
                ));

                power_states.push(InterconnectPowerStateMetrics {
                    direction: None,
                    ratio: ratio_f64(rate(UpiEventKind::L1PowerCycles)?, clockticks),
                    scope,
                    state: InterconnectPowerState::L1,
                });

                for (direction, kind) in [
                    (InterconnectDirection::Rx, UpiEventKind::RxL0pPowerCycles),
                    (InterconnectDirection::Tx, UpiEventKind::TxL0pPowerCycles),
                ] {
                    if let Some(&cycles) = rates.get(&kind) {
                        power_states.push(InterconnectPowerStateMetrics {
                            direction: Some(direction),
                            ratio: ratio_f64(cycles, clockticks),
                            scope,
                            state: InterconnectPowerState::L0p,
                        });
                    }
                }
            }

            Ok(Self {
                links,
                power_states,
                traffic,
            })
        }
    }

    #[derive(Debug)]
    pub struct UpiCollector {
        architecture: UpiArchitecture,
        links: Vec<Link>,
        next_group: usize,
    }

    impl UpiCollector {
        pub fn new(architecture: &Architecture) -> Result<Self, String> {
            let model = architecture.intel_server_model();
            let architecture = UpiArchitecture::from_model(model)
                .ok_or_else(|| format!("UPI collection is not supported for {model:?}"))?;
            let links = discover_links(architecture)?;
            let registers = architecture.registers();
            links.iter().try_for_each(|link| registers.freeze(link))?;

            Ok(Self {
                architecture,
                links,
                next_group: 0,
            })
        }

        pub async fn sample(&mut self, interval: Duration) -> Result<UpiMetrics, String> {
            if interval.is_zero() {
                return Err(format!(
                    "{} UPI measure interval must be non-zero",
                    self.architecture.name()
                ));
            }

            let event_groups = self.architecture.event_groups();
            let measurements = self
                .architecture
                .registers()
                .measure(
                    &self.links,
                    event_groups,
                    self.next_group,
                    interval,
                    UpiEventSpec::unused(),
                    |event| counter_control(self.architecture, event),
                )
                .await?;

            let metrics = UpiMetrics::from_rates(measurements.into_rates(|event| event.kind))?;
            self.next_group = (self.next_group + 1) % event_groups.len();
            Ok(metrics)
        }
    }

    fn counter_control(architecture: UpiArchitecture, event: UpiEventSpec) -> u32 {
        if event.kind == UpiEventKind::Unused {
            return 0;
        }

        match architecture {
            UpiArchitecture::Emr | UpiArchitecture::Spr => {
                spr_pmon::counter_control(event.event, event.umask)
            }
            UpiArchitecture::Icx | UpiArchitecture::Skx => {
                pmon::counter_control(event.event, event.umask, false)
            }
        }
    }

    fn discover_links(architecture: UpiArchitecture) -> Result<Vec<Link>, String> {
        let name = format!("{} UPI", architecture.name());
        let (scopes, map) = link_packages(
            architecture.ubox(),
            &uncore_leaders()?,
            UboxNodeMap::discover,
        )
        .map_err(|error| format!("{name} UBOX mapping: {error}"))?;
        let enumerated =
            metal::pci::find_intel_devices_matching_device_id(architecture.device_id())?;
        let locations = upi_locations(
            architecture,
            &scopes,
            &map,
            &enumerated,
            metal::pci::probe_intel_device_matching_spec_on_bus,
        )?;
        let links = complete_links(architecture, open_links(locations)?, |line| {
            eprintln!("{line}")
        })?;
        check_links(&name, &scopes, links.iter().map(|link| link.scope))?;
        Ok(links)
    }

    /// The links whose config space holds every PMU register, logging the
    /// others: a part with fewer links than UPI functions, like the two-link
    /// Xeon Gold 6230R, has the absent link's function with 256 bytes.
    fn complete_links(
        architecture: UpiArchitecture,
        links: Vec<Link>,
        mut log: impl FnMut(String),
    ) -> Result<Vec<Link>, String> {
        let mut complete = Vec::with_capacity(links.len());
        let registers = architecture.registers();
        let end = (registers.box_control + 4)
            .max(registers.controls[COUNTER_COUNT - 1] + 4)
            .max(registers.counters[COUNTER_COUNT - 1] + 8);

        for link in links {
            let size = link.device.config_size()?;
            if size < end {
                log(format!(
                    "ocellus: skipping {} UPI link {} of package {} at {}: its config space is {size} bytes, but the PMU registers end at 0x{end:x}",
                    architecture.name(),
                    link.scope.link_id,
                    link.scope.package_id,
                    link.device
                ));
                continue;
            }
            complete.push(link);
        }

        Ok(complete)
    }

    fn upi_locations(
        architecture: UpiArchitecture,
        scopes: &[UncoreScope],
        map: &UboxNodeMap,
        enumerated: &[PciLocation],
        mut probe: impl FnMut(PciDeviceSpec, PciBus) -> Result<Option<PciLocation>, String>,
    ) -> Result<Vec<(InterconnectScope, PciLocation)>, String> {
        let name = architecture.name();
        let separate_links = match architecture {
            UpiArchitecture::Icx | UpiArchitecture::Skx => Some(enumerated),
            UpiArchitecture::Spr | UpiArchitecture::Emr => None,
        };
        let buses = link_buses(scopes, map, separate_links)
            .map_err(|error| format!("{name} UPI bus mapping: {error}"))?;
        let mut links = Vec::new();
        for (bus, scope) in buses {
            for &(device, function, link_id) in architecture.link_addresses() {
                let spec = PciDeviceSpec {
                    device,
                    function,
                    device_id: architecture.device_id(),
                };
                let location = spec.location(bus);
                let present = probe(spec, bus).map_err(|error| {
                    format!(
                        "{name} UPI link {link_id} on package {} at PCI {location}: {error}",
                        scope.package_id
                    )
                })?;
                if let Some(location) = present {
                    links.push((InterconnectScope::new(scope, link_id), location));
                } else if enumerated.contains(&location) {
                    return Err(format!(
                        "{name} UPI link {link_id} at PCI {location} disappeared during discovery"
                    ));
                }
            }
        }
        for location in enumerated {
            if !links.iter().any(|(_, found)| found == location) {
                return Err(format!(
                    "unsupported {name} UPI link at PCI {location} (device ID 0x{:04x})",
                    architecture.device_id()
                ));
            }
        }
        Ok(links)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        use crate::metal::pci::PciDevice;
        use crate::metal::ubox::tests::fake_node_map;
        use crate::metrics::interconnect::LinkMeasurements;
        use crate::metrics::interconnect::tests::{config_file, scope};

        fn location(bus: u8, device: u8, function: u8) -> PciLocation {
            PciLocation {
                group: 0,
                bus,
                device,
                function,
            }
        }

        #[test]
        fn maps_sparse_upi_links_by_ubox_and_keeps_the_platform_address_table() {
            for (architecture, uboxes, buses, device, function, id) in [
                (UpiArchitecture::Skx, [0x00, 0x80], [0x5d, 0xae], 16, 0, 2),
                (UpiArchitecture::Icx, [0x7f, 0xff], [0x5d, 0xae], 4, 1, 2),
                (UpiArchitecture::Spr, [0x7f, 0xff], [0x7f, 0xff], 4, 1, 3),
                (UpiArchitecture::Emr, [0x7f, 0xff], [0x7f, 0xff], 4, 1, 3),
            ] {
                let map = fake_node_map(architecture.ubox(), &uboxes, &[1, 0], 0b001_000, &[0, 1])
                    .unwrap();
                // Die IDs are local to each package and can repeat.
                let scopes = [0, 1].map(|id| UncoreScope {
                    die_id: Some(0),
                    ..scope(id)
                });
                let present = buses.map(|bus| location(bus, device, function));
                let links = upi_locations(architecture, &scopes, &map, &present, |spec, bus| {
                    assert_eq!(spec.device_id, architecture.device_id());
                    let candidate = spec.location(bus);
                    Ok(present.contains(&candidate).then_some(candidate))
                })
                .unwrap();
                assert_eq!(
                    links,
                    [
                        (InterconnectScope::new(scopes[0], id), present[1]),
                        (InterconnectScope::new(scopes[1], id), present[0]),
                    ]
                );
            }
        }

        #[test]
        fn rejects_ambiguous_or_unmapped_upi_buses_and_unsupported_functions() {
            let architecture = UpiArchitecture::Skx;
            let map = fake_node_map(architecture.ubox(), &[0x40], &[0], 0, &[0]).unwrap();
            let mapped = location(0x5d, 14, 0);
            for (other, reason) in [
                (location(0x5e, 15, 0), "both map to package 0"),
                (
                    location(0x10, 14, 0),
                    "no Skylake-SP UBOX maps PCI bus 0000:10",
                ),
                (
                    location(0x5d, 17, 0),
                    "unsupported Skylake/Cascade Lake UPI link at PCI 0000:5d:11.0",
                ),
            ] {
                let error = upi_locations(
                    architecture,
                    &[scope(0)],
                    &map,
                    &[mapped, other],
                    |spec, bus| Ok((spec.location(bus) == mapped).then_some(mapped)),
                )
                .unwrap_err();
                assert!(error.contains(reason), "{error}");
            }
            let architecture = UpiArchitecture::Spr;
            let map = fake_node_map(architecture.ubox(), &[0x7f], &[0], 0, &[0]).unwrap();
            let error = upi_locations(
                architecture,
                &[scope(0)],
                &map,
                &[location(0x5d, 1, 1)],
                |_, _| Ok(None),
            )
            .unwrap_err();
            assert!(
                error.contains("unsupported") && error.contains("0000:5d:01.1"),
                "{error}"
            );
        }

        #[test]
        fn later_upi_probe_failures_include_location_and_are_never_absence() {
            let architecture = UpiArchitecture::Skx;
            let map = fake_node_map(architecture.ubox(), &[0], &[0], 0, &[0]).unwrap();
            let first = location(0x5d, 14, 0);
            for reason in ["permission denied", "I/O error", "wrong device"] {
                let error = upi_locations(
                    architecture,
                    &[scope(0)],
                    &map,
                    &[first],
                    |spec, bus| match spec.device {
                        14 => Ok(Some(spec.location(bus))),
                        15 => Ok(None),
                        _ if reason == "wrong device" => {
                            spec.verify_on_bus(bus, 0x3441_8086)?;
                            Ok(Some(spec.location(bus)))
                        }
                        _ => Err(reason.to_string()),
                    },
                )
                .unwrap_err();
                assert!(
                    error.contains("UPI link 2 on package 0 at PCI 0000:5d:10.0"),
                    "{error}"
                );
                let expected = if reason == "wrong device" {
                    "expected Intel 8086:2058"
                } else {
                    reason
                };
                assert!(error.contains(expected), "{error}");
            }
            let error = upi_locations(architecture, &[scope(0)], &map, &[first], |_, _| Ok(None))
                .unwrap_err();
            assert!(error.contains("0000:5d:0e.0 disappeared"), "{error}");
        }

        #[tokio::test]
        async fn upi_cancel_and_read_failure_leave_no_rotated_or_stale_sample() {
            use std::task::{Context, Waker};

            let architecture = UpiArchitecture::Skx;
            let mut collector = UpiCollector {
                architecture,
                links: vec![test_link(0, 4096), test_link(1, 4096)],
                next_group: 0,
            };
            let mut sample = Box::pin(collector.sample(Duration::from_secs(3600)));
            assert!(
                sample
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            drop(sample);
            assert_eq!(collector.next_group, 0);
            for link in &collector.links {
                assert_eq!(link.device.read_u32(0x378).unwrap(), 0x100);
                assert_eq!(
                    [0x350, 0x358, 0x360, 0x368]
                        .map(|offset| link.device.read_u32(offset).unwrap()),
                    [0x42_0001, 0x42_0f02, 0x42_0f03, 0x42_0021]
                );
            }

            // A write-only file allows setup and freeze but fails the second link's read.
            let first = &collector.links[0];
            first.device.write_u32(0x318, 99).unwrap();
            first.device.write_u32(0x31c, 0xffff_0000).unwrap();
            assert_eq!(architecture.registers().read(first).unwrap(), [99, 0, 0, 0]);
            collector.links[1].device =
                PciDevice::from_file(config_file(4096, false), location(0x5d, 15, 0));
            let error = collector
                .sample(Duration::from_millis(1))
                .await
                .unwrap_err();
            assert!(
                error.contains("read PCI 0000:5d:0f.0 offset 0x318"),
                "{error}"
            );
            assert_eq!(collector.next_group, 0);
            let first = &collector.links[0];
            assert_eq!(first.device.read_u32(0x378).unwrap(), 0x100);
            first.device.write_u32(0x318, 2).unwrap();
            first.device.write_u32(0x330, 1).unwrap();
            collector.links[1] = test_link(1, 4096);
            let metrics = collector.sample(Duration::from_millis(1)).await.unwrap();
            assert_eq!(collector.next_group, 1);
            assert_eq!(metrics.power_states[0].ratio, 0.5);
            assert_eq!(metrics.links[1].frequency_hz, 0.0);
        }

        #[test]
        fn selects_architecture_register_maps() {
            assert_eq!(UpiArchitecture::Skx.device_id(), 0x2058);
            assert_eq!(UpiArchitecture::Icx.device_id(), 0x3441);
            assert_eq!(UpiArchitecture::Spr.device_id(), 0x3241);
            assert_eq!(UpiArchitecture::Emr.device_id(), 0x3241);
        }

        #[test]
        fn all_upi_architectures_use_offs8_control_stride() {
            for (architecture, box_control, counter_base) in [
                (UpiArchitecture::Skx, 0x378, 0x318),
                (UpiArchitecture::Icx, 0x318, 0x320),
                (UpiArchitecture::Spr, 0x318, 0x320),
                (UpiArchitecture::Emr, 0x318, 0x320),
            ] {
                let registers = architecture.registers();
                assert_eq!(registers.box_control, box_control);
                for index in 0..COUNTER_COUNT {
                    assert_eq!(registers.controls[index], 0x350 + index as u64 * 8);
                    assert_eq!(registers.counters[index], counter_base + index as u64 * 8);
                }
            }
        }

        #[test]
        fn skx_public_events_include_rx_and_tx_l0p() {
            assert!(
                UpiArchitecture::Skx
                    .event_groups()
                    .iter()
                    .flat_map(|group| group.events)
                    .any(|event| event.kind == UpiEventKind::RxL0pPowerCycles)
            );
            assert!(
                UpiArchitecture::Skx
                    .event_groups()
                    .iter()
                    .flat_map(|group| group.events)
                    .any(|event| event.kind == UpiEventKind::TxL0pPowerCycles)
            );
        }

        #[test]
        fn icx_public_events_include_only_tx_l0p() {
            assert!(
                !UpiArchitecture::Icx
                    .event_groups()
                    .iter()
                    .flat_map(|group| group.events)
                    .any(|event| event.kind == UpiEventKind::RxL0pPowerCycles)
            );
            assert!(
                UpiArchitecture::Icx
                    .event_groups()
                    .iter()
                    .flat_map(|group| group.events)
                    .any(|event| event.kind == UpiEventKind::TxL0pPowerCycles)
            );
        }

        #[test]
        fn spr_and_emr_use_only_public_non_experimental_power_events() {
            for architecture in [UpiArchitecture::Spr, UpiArchitecture::Emr] {
                assert!(
                    !architecture
                        .event_groups()
                        .iter()
                        .flat_map(|group| group.events)
                        .any(|event| matches!(
                            event.kind,
                            UpiEventKind::RxL0pPowerCycles | UpiEventKind::TxL0pPowerCycles
                        ))
                );
            }
        }

        #[test]
        fn encodes_legacy_and_generic_counter_controls() {
            let event = UpiEventSpec::new(UpiEventKind::TxDataFlits, 0x02, 0x0f);
            let unused = UpiEventSpec::new(UpiEventKind::Unused, 0x02, 0x0f);
            for (architecture, expected) in [
                (UpiArchitecture::Skx, 0x42_0f02),
                (UpiArchitecture::Icx, 0x42_0f02),
                (UpiArchitecture::Spr, 0x0f02),
                (UpiArchitecture::Emr, 0x0f02),
            ] {
                assert_eq!(counter_control(architecture, event), expected);
                assert_eq!(counter_control(architecture, unused), 0);
            }
        }

        #[test]
        fn upi_combines_resets_without_reserved_unit_bits() {
            for (architecture, freeze, reset) in [
                (UpiArchitecture::Skx, 0x100, 0x103),
                (UpiArchitecture::Icx, 0x100, 0x103),
                (UpiArchitecture::Spr, 0x001, 0x301),
                (UpiArchitecture::Emr, 0x001, 0x301),
            ] {
                let unit = architecture.registers().unit;
                assert_eq!(unit.freeze, freeze);
                assert_eq!(unit.freeze_and_reset, reset);
                assert_eq!(unit.unfreeze, 0);
            }
        }

        #[test]
        fn derives_upi_metrics() {
            let scope = InterconnectScope {
                die_group_id: None,
                die_id: None,
                link_id: 0,
                package_id: 0,
            };
            let mut measurements = LinkMeasurements::new();
            let counts = [[1_000, 900, 450, 25], [100, 50, 0, 0], [100, 200, 0, 0]];
            for (group, counts) in UPI_PUBLIC_EVENT_GROUPS.iter().zip(counts) {
                measurements.add(
                    scope,
                    group.events,
                    counts,
                    Duration::from_secs(1),
                    UpiEventSpec::unused(),
                );
            }
            let metrics =
                UpiMetrics::from_rates(measurements.into_rates(|event| event.kind)).unwrap();

            assert_eq!(metrics.links[0].frequency_hz, 1_000.0);
            assert_eq!(metrics.traffic[0].bytes_per_second, Some(6_400.0));
            assert_eq!(metrics.traffic[2].bytes_per_second, Some(3_200.0));
            assert_eq!(metrics.power_states.len(), 3);
        }

        #[test]
        fn upi_config_space_must_include_the_last_register_byte() {
            for (architecture, end) in [
                (UpiArchitecture::Skx, 0x37c),
                (UpiArchitecture::Icx, 0x36c),
                (UpiArchitecture::Spr, 0x36c),
                (UpiArchitecture::Emr, 0x36c),
            ] {
                let links = vec![test_link(0, end - 1), test_link(1, end)];
                let mut skipped = Vec::new();
                let complete =
                    complete_links(architecture, links, |line| skipped.push(line)).unwrap();
                assert_eq!(skipped.len(), 1);
                assert_eq!(complete.len(), 1);
                assert_eq!(complete[0].scope.link_id, 1);
            }
        }

        #[test]
        fn leaves_out_links_whose_config_space_ends_before_the_pmu_registers() {
            let links = [(0, 4096), (1, 4096), (2, 256)]
                .map(|(link_id, size)| test_link(link_id, size))
                .into();
            let mut lines = Vec::new();

            let links =
                complete_links(UpiArchitecture::Skx, links, |line| lines.push(line)).unwrap();

            assert_eq!(
                links
                    .iter()
                    .map(|link| link.scope.link_id)
                    .collect::<Vec<_>>(),
                [0, 1]
            );
            assert_eq!(
                lines,
                [
                    "ocellus: skipping Skylake/Cascade Lake UPI link 2 of package 0 at 0000:5d:10.0: its config space is 256 bytes, but the PMU registers end at 0x37c"
                ]
            );
        }

        fn test_link(link_id: u32, size: u64) -> Link {
            Link {
                scope: InterconnectScope {
                    die_group_id: None,
                    die_id: None,
                    link_id,
                    package_id: 0,
                },
                device: PciDevice::from_file(
                    config_file(size, true),
                    location(0x5d, 14 + link_id as u8, 0),
                ),
            }
        }

        #[test]
        fn upi_rates_and_power_ratios_follow_each_link_and_group_window() {
            let mut measurements = LinkMeasurements::new();
            for (link_id, ms) in [(0, 2), (2, 400)] {
                let scope = InterconnectScope {
                    die_group_id: None,
                    die_id: None,
                    link_id,
                    package_id: 1,
                };
                let readings = [
                    ([2, 1, 3, 1], ms),
                    ([1, 3, 99, 99], ms * 2),
                    ([1, 1, 99, 99], ms * 2),
                ];
                for (group, (counts, ms)) in UPI_PUBLIC_EVENT_GROUPS.iter().zip(readings) {
                    measurements.add(
                        scope,
                        group.events,
                        counts,
                        Duration::from_millis(ms),
                        UpiEventSpec::unused(),
                    );
                }
            }
            let metrics =
                UpiMetrics::from_rates(measurements.into_rates(|event| event.kind)).unwrap();
            assert_eq!(metrics.links[0].frequency_hz, 1_000.0);
            assert_eq!(metrics.links[1].frequency_hz, 5.0);
            assert_eq!(metrics.traffic[0].flits_per_second, 500.0);
            assert_eq!(metrics.traffic[1].flits_per_second, 250.0);
            assert_eq!(metrics.traffic[6].scope.link_id, 2);
            assert_eq!(metrics.traffic[6].flits_per_second, 7.5);
            assert_eq!(
                metrics.traffic[6].bytes_per_second,
                Some(7.5 * UPI_DATA_BYTES_PER_FLIT)
            );
            assert_eq!(metrics.traffic[7].flits_per_second, 3.75);
            assert_eq!(
                metrics
                    .power_states
                    .iter()
                    .map(|state| state.ratio)
                    .collect::<Vec<_>>(),
                [0.5, 0.25, 0.25, 0.5, 0.25, 0.25]
            );
        }
    }
}
