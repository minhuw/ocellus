pub mod cha;
pub(crate) mod common;
pub mod ha;
pub mod iio;
pub mod imc;
mod info;
pub mod interconnect;
pub mod irp;
pub mod pcu;
pub mod rapl;
pub mod rdt;
pub mod sample;
#[cfg(test)]
pub(crate) mod testing;
pub mod tsc;
pub mod uncore;
mod uncore_counts;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use prometheus_client::registry::Registry;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::arch::{Architecture, IntelServerCpuModel};
use crate::pmu_config::types::{BoxType, PmuConfig, UncoreCounts};
use crate::runtime::pmu_control::{ConfigRequest, ConfigRequests};
pub use sample::{SampleMetadata, SampleWindow};

/// Which fixed set of CHA and IMC event groups the collectors measure.
///
/// `Default` uses the architecture's default groups. The `MemIo*` profiles
/// select the groups needed by a particular mem-io experiment on model 0x55
/// with temporal CHA multiplexing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EventProfile {
    #[default]
    Default,
    MemIo2Hit,
    MemIoBasic,
    MemIoItom,
}

impl EventProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::MemIo2Hit => "mem-io-2hit",
            Self::MemIoBasic => "mem-io-basic",
            Self::MemIoItom => "mem-io-itom",
        }
    }

    /// Rejects profiles the architecture or multiplexing mode cannot honor.
    ///
    /// The mem-io profiles reproduce measurements whose event groups were
    /// time-multiplexed across all CHAs, so they require temporal mode rather
    /// than silently measuring different CHA subsets.
    pub fn validate(
        self,
        architecture: &Architecture,
        cha_multiplex_mode: cha::ChaMultiplexMode,
    ) -> Result<(), String> {
        if self == Self::Default {
            return Ok(());
        }

        if IntelServerCpuModel::from_family_model(architecture.family, architecture.model)
            != Some(IntelServerCpuModel::SkylakeXeon)
        {
            return Err(format!(
                "--event-profile {} is only supported on Skylake-SP and Cascade Lake (CPU model 0x55), not model {:#x}",
                self.label(),
                architecture.model
            ));
        }

        if cha_multiplex_mode != cha::ChaMultiplexMode::Temporal {
            return Err(format!(
                "--event-profile {} requires --cha-multiplex-mode temporal",
                self.label()
            ));
        }

        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MetricsState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cha: Option<cha::ChaMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ha: Option<ha::HaMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iio: Option<iio::IioMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imc: Option<imc::ImcMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interconnect: Option<interconnect::InterconnectMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub irp: Option<irp::IrpMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pcu: Option<pcu::PcuMetrics>,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rapl: Option<rapl::RaplMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rdt: Option<rdt::RdtMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tsc: Option<tsc::TscMetrics>,
    /// The latest counts of each box type that runs a PMU config.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub uncore: BTreeMap<BoxType, UncoreCounts>,
}

impl MetricsState {
    pub fn apply(&mut self, update: MetricUpdate) {
        match update {
            MetricUpdate::Cha(cha) => self.cha = Some(*cha),
            MetricUpdate::Ha(ha) => self.ha = Some(*ha),
            MetricUpdate::Iio(iio) => self.iio = Some(*iio),
            MetricUpdate::Imc(imc) => self.imc = Some(*imc),
            MetricUpdate::Interconnect(interconnect) => self.interconnect = Some(*interconnect),
            MetricUpdate::Irp(irp) => self.irp = Some(*irp),
            MetricUpdate::Pcu(pcu) => self.pcu = Some(*pcu),
            MetricUpdate::Rapl(rapl) => self.rapl = Some(*rapl),
            MetricUpdate::Rdt(rdt) => self.rdt = Some(*rdt),
            MetricUpdate::Tsc(tsc) => self.tsc = Some(*tsc),
            MetricUpdate::Uncore(counts) => {
                self.uncore.insert(counts.config.program.box_type, *counts);
            }
        }
    }

    #[cfg(test)]
    pub fn into_updates(self) -> impl Iterator<Item = MetricUpdate> {
        [
            self.cha.map(Box::new).map(MetricUpdate::Cha),
            self.ha.map(Box::new).map(MetricUpdate::Ha),
            self.iio.map(Box::new).map(MetricUpdate::Iio),
            self.imc.map(Box::new).map(MetricUpdate::Imc),
            self.interconnect
                .map(Box::new)
                .map(MetricUpdate::Interconnect),
            self.irp.map(Box::new).map(MetricUpdate::Irp),
            self.pcu.map(Box::new).map(MetricUpdate::Pcu),
            self.rapl.map(Box::new).map(MetricUpdate::Rapl),
            self.rdt.map(Box::new).map(MetricUpdate::Rdt),
            self.tsc.map(Box::new).map(MetricUpdate::Tsc),
        ]
        .into_iter()
        .flatten()
        .chain(
            self.uncore
                .into_values()
                .map(Box::new)
                .map(MetricUpdate::Uncore),
        )
    }
}

impl Default for MetricsState {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            cha: None,
            ha: None,
            iio: None,
            imc: None,
            interconnect: None,
            irp: None,
            pcu: None,
            rapl: None,
            rdt: None,
            tsc: None,
            uncore: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CollectorMetadata {
    pub event_profile: EventProfile,
    pub cha_group_count: Option<usize>,
    pub cha_multiplex_mode: cha::ChaMultiplexMode,
    pub cha_request_locality: cha::ChaRequestLocality,
    pub cha_supported: bool,
    pub ha_supported: bool,
    pub iio_supported: bool,
    pub imc_supported: bool,
    pub interconnect_supported: bool,
    pub irp_supported: bool,
    pub pcu_supported: bool,
    pub rdt_supported: bool,
}

#[derive(Clone, Debug)]
pub struct InfoMetadata {
    pub collectors: CollectorMetadata,
    pub processor: ProcessorMetadata,
}

#[derive(Clone, Debug)]
pub struct ProcessorMetadata {
    pub brand: String,
    pub family: u8,
    pub invariant_tsc_supported: bool,
    pub model: u8,
    pub package_rapl_supported: bool,
    pub vendor: String,
}

#[derive(Clone, Debug)]
pub enum MetricEvent {
    Failure(String),
    /// A collector stopped on its own error; the other collectors continue.
    Stopped {
        collector: &'static str,
        error: String,
    },
    /// A box type's collector switched to another PMU config, or to its
    /// default groups.
    ConfigChanged(BoxType),
    Update(Box<MetricUpdate>, SampleWindow),
    /// First completed window after a rejected request interrupted sampling.
    /// The previous config and its sample stay current until this arrives.
    RestartedUpdate(Box<MetricUpdate>, SampleWindow),
}

impl MetricEvent {
    /// An update for the sample that started at `started_at` and ends now.
    pub fn update(update: MetricUpdate, started_at: std::time::SystemTime) -> Self {
        Self::Update(Box::new(update), SampleWindow::since(started_at))
    }
}

#[derive(Clone, Debug)]
pub enum MetricUpdate {
    Cha(Box<cha::ChaMetrics>),
    Ha(Box<ha::HaMetrics>),
    Iio(Box<iio::IioMetrics>),
    Imc(Box<imc::ImcMetrics>),
    Interconnect(Box<interconnect::InterconnectMetrics>),
    Irp(Box<irp::IrpMetrics>),
    Pcu(Box<pcu::PcuMetrics>),
    Rapl(Box<rapl::RaplMetrics>),
    Rdt(Box<rdt::RdtMetrics>),
    Tsc(Box<tsc::TscMetrics>),
    /// A sample of a PMU config, from the collector of its box type.
    Uncore(Box<UncoreCounts>),
}

impl MetricUpdate {
    pub fn collector(&self) -> &'static str {
        match self {
            Self::Cha(_) => "cha",
            Self::Ha(_) => "ha",
            Self::Iio(_) => "iio",
            Self::Imc(_) => "imc",
            Self::Interconnect(_) => "interconnect",
            Self::Irp(_) => "irp",
            Self::Pcu(_) => "pcu",
            Self::Rapl(_) => "rapl",
            Self::Rdt(_) => "rdt",
            Self::Tsc(_) => "tsc",
            Self::Uncore(counts) => counts.config.program.box_type.label(),
        }
    }
}

/// One collector update with the window it covers and its sequence number,
/// counted per collector from 1.
#[derive(Clone, Debug)]
pub struct SampledUpdate {
    pub update: Arc<MetricUpdate>,
    pub metadata: SampleMetadata,
}

#[derive(Debug)]
pub struct MetricsRegistry {
    cha: Option<cha::ChaPrometheusMetrics>,
    ha: Option<ha::HaPrometheusMetrics>,
    iio: Option<iio::IioPrometheusMetrics>,
    imc: Option<imc::ImcPrometheusMetrics>,
    interconnect: Option<interconnect::InterconnectPrometheusMetrics>,
    irp: Option<irp::IrpPrometheusMetrics>,
    pcu: Option<pcu::PcuPrometheusMetrics>,
    rapl: Option<rapl::RaplPrometheusMetrics>,
    rdt: Option<rdt::RdtPrometheusMetrics>,
    samples: sample::SamplePrometheusMetrics,
    tsc: tsc::TscPrometheusMetrics,
    uncore: uncore_counts::UncoreCountPrometheusMetrics,
    /// Box types whose last sample counted a PMU config: their default
    /// metrics stopped updating, so /metrics leaves them out.
    configured: Mutex<BTreeSet<BoxType>>,
}

impl MetricsRegistry {
    pub fn register(registry: &mut Registry, metadata: InfoMetadata) -> Self {
        info::register(registry, metadata.clone());

        Self {
            cha: cha::ChaPrometheusMetrics::register(registry, &metadata),
            iio: iio::IioPrometheusMetrics::register(registry, &metadata),
            imc: imc::ImcPrometheusMetrics::register(registry, &metadata),
            // After IMC, so the HSX IMC and HA families keep their order.
            ha: ha::HaPrometheusMetrics::register(registry, &metadata),
            interconnect: interconnect::InterconnectPrometheusMetrics::register(
                registry, &metadata,
            ),
            irp: irp::IrpPrometheusMetrics::register(registry, &metadata),
            pcu: pcu::PcuPrometheusMetrics::register(registry, &metadata),
            rapl: rapl::RaplPrometheusMetrics::register(registry, &metadata),
            rdt: rdt::RdtPrometheusMetrics::register(registry, &metadata),
            samples: sample::SamplePrometheusMetrics::register(registry),
            tsc: tsc::TscPrometheusMetrics::register(registry),
            uncore: uncore_counts::UncoreCountPrometheusMetrics::register(registry),
            configured: Mutex::default(),
        }
    }

    /// Sets the collector's metrics together with its sample sequence and
    /// window. Callers hold the registry lock that scrapes take, so a scrape
    /// sees all of one sample or none of it.
    pub fn update(&self, sampled: SampledUpdate) {
        if self
            .samples
            .update(sampled.update.collector(), sampled.metadata)
        {
            self.update_collector(Arc::unwrap_or_clone(sampled.update));
        }
    }

    /// A stop or config change can overtake samples before export. Keep the
    /// count of completed samples even when there is no current window.
    pub fn record_sequence(&self, collector: &str, sequence: u64) {
        self.samples.advance(collector, sequence);
    }

    /// Removes a stopped collector's series so its last values do not look
    /// current, and marks it stopped. Only collectors spawned isolated stop
    /// without failing the sampler; RDT is the one that does.
    pub fn stop(&self, collector: &str) {
        if collector == "rdt"
            && let Some(rdt) = &self.rdt
        {
            rdt.clear();
        }
        self.samples.stop(collector);
    }

    /// Removes the series of a box type's previous PMU config, and leaves out
    /// its default metrics until it samples its default groups again.
    pub fn config_changed(&self, box_type: BoxType) {
        self.uncore.remove(box_type);
        self.samples.clear_window(box_type.label());
        self.configured.lock().unwrap().insert(box_type);
    }

    /// Drops the default metrics of configured box types from rendered
    /// metrics. A box type's default families are those named
    /// `ocellus_<box type>_`, or `ocellus_haswell_<box type>_` for the
    /// Haswell-EP/Broadwell-EP IMC and HA.
    pub fn without_configured_defaults(&self, metrics: String) -> String {
        let prefixes = self
            .configured
            .lock()
            .unwrap()
            .iter()
            .flat_map(|box_type| {
                let label = box_type.label();
                [
                    format!("ocellus_{label}_"),
                    format!("ocellus_haswell_{label}_"),
                ]
            })
            .collect::<Vec<_>>();
        if prefixes.is_empty() {
            return metrics;
        }

        metrics
            .split_inclusive('\n')
            .filter(|line| {
                let name = ["# HELP ", "# TYPE ", "# UNIT "]
                    .iter()
                    .find_map(|comment| line.strip_prefix(comment))
                    .unwrap_or(line);
                !prefixes.iter().any(|prefix| name.starts_with(prefix))
            })
            .collect()
    }

    #[cfg(test)]
    pub fn sample_sequence(&self, collector: &str) -> u64 {
        self.samples.sequence(collector)
    }

    fn update_collector(&self, update: MetricUpdate) {
        match update {
            MetricUpdate::Cha(cha) => {
                self.default_sampled(BoxType::Cha);
                expect_registered(&self.cha, "CHA").update(*cha)
            }
            MetricUpdate::Ha(ha) => {
                self.default_sampled(BoxType::Ha);
                expect_registered(&self.ha, "HA").update(*ha)
            }
            MetricUpdate::Iio(iio) => {
                self.default_sampled(BoxType::Iio);
                expect_registered(&self.iio, "IIO").update(*iio)
            }
            MetricUpdate::Imc(imc) => {
                self.default_sampled(BoxType::Imc);
                expect_registered(&self.imc, "IMC").update(*imc)
            }
            MetricUpdate::Interconnect(interconnect) => {
                expect_registered(&self.interconnect, "interconnect").update(*interconnect)
            }
            MetricUpdate::Irp(irp) => {
                self.default_sampled(BoxType::Irp);
                expect_registered(&self.irp, "IRP").update(*irp)
            }
            MetricUpdate::Pcu(pcu) => expect_registered(&self.pcu, "PCU").update(*pcu),
            MetricUpdate::Rapl(rapl) => expect_registered(&self.rapl, "RAPL").update(*rapl),
            MetricUpdate::Rdt(rdt) => {
                // A skipped sample may have removed a scope which has since
                // rejoined without a fresh bandwidth delta.
                let metrics = expect_registered(&self.rdt, "RDT");
                metrics.clear();
                metrics.update(*rdt);
            }
            MetricUpdate::Tsc(tsc) => self.tsc.update(*tsc),
            MetricUpdate::Uncore(counts) => {
                self.configured
                    .lock()
                    .unwrap()
                    .insert(counts.config.program.box_type);
                self.uncore.update(*counts);
            }
        }
    }

    /// A box type sampled its default groups, so it runs no PMU config.
    fn default_sampled(&self, box_type: BoxType) {
        self.uncore.remove(box_type);
        self.configured.lock().unwrap().remove(&box_type);
    }

    #[cfg(test)]
    pub fn update_state(&self, state: MetricsState) {
        for update in state.into_updates() {
            self.update_collector(update);
        }
    }
}

fn expect_registered<'a, T>(prometheus: &'a Option<T>, name: &str) -> &'a T {
    prometheus
        .as_ref()
        .unwrap_or_else(|| panic!("received {name} update without registered {name} metrics"))
}

/// A periodic collector of an uncore box type, whose PMU a config can
/// program.
pub(crate) trait ConfigurableCollector: Send {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn sample_update(
        &mut self,
        interval: Duration,
    ) -> impl Future<Output = Result<MetricUpdate, String>> + Send;

    /// The unit ids of each package that configs can program; empty if the
    /// collector takes no configs.
    fn config_units(&self) -> BTreeMap<u16, BTreeSet<u16>>;

    fn has_config(&self) -> bool;

    /// Counts `config`'s groups from the next sample on, or the default
    /// groups for `None`. Counts restart from 0.
    fn set_config(&mut self, config: Option<PmuConfig>) -> Result<(), String>;

    /// Samples the set config for `interval`, up to the boundary of index
    /// `cycle`, which sets the group temporal groups start from. Its counts
    /// are cumulative since the config was set.
    fn sample_config(
        &mut self,
        interval: Duration,
        cycle: u64,
    ) -> impl Future<Output = Result<UncoreCounts, String>> + Send;
}

/// Samples back to back, targeting whole multiples of `interval`. Startup
/// and config switches start immediately, even between boundaries.
///
/// A request drops the in-flight sample before `set_config`, even when the
/// request is rejected. A cancelled sample emits no update. Collectors must
/// freeze active units on drop and commit counts only after the full sample
/// succeeds. Programmed controls can persist until the next sample.
pub(crate) async fn run_configurable_collector<C: ConfigurableCollector>(
    mut collector: C,
    interval: Duration,
    mut requests: ConfigRequests,
    events: mpsc::Sender<MetricEvent>,
) {
    let box_type = requests.box_type();
    let mut restarted = false;

    loop {
        let started_at = collector.now();
        let duration = sample::until_next_boundary(started_at, interval);
        let cycle = sample::cycle_index(started_at + duration, interval);
        let sample = tokio::select! {
            biased;
            request = requests.next() => {
                let ConfigRequest { config, ack } = request;
                let result = collector.set_config(config);
                // A successful switch already marks the next window via ConfigChanged.
                restarted = result.is_err();
                if result.is_ok()
                    && events
                        .send(MetricEvent::ConfigChanged(box_type))
                        .await
                        .is_err()
                {
                    return;
                }
                let _ = ack.send(result);
                continue;
            }
            sample = sample_configurable(&mut collector, duration, cycle) => sample,
        };

        match sample {
            Ok(update) => {
                let window = SampleWindow {
                    start: started_at,
                    end: collector.now(),
                };
                let event = if restarted {
                    MetricEvent::RestartedUpdate(Box::new(update), window)
                } else {
                    MetricEvent::Update(Box::new(update), window)
                };
                restarted = false;
                if events.send(event).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                let _ = events.send(MetricEvent::Failure(error)).await;
                return;
            }
        }
    }
}

async fn sample_configurable<C: ConfigurableCollector>(
    collector: &mut C,
    interval: Duration,
    cycle: u64,
) -> Result<MetricUpdate, String> {
    if collector.has_config() {
        let mut counts = collector.sample_config(interval, cycle).await?;
        counts.first_group = counts.config.program.first_group(cycle);
        Ok(MetricUpdate::Uncore(Box::new(counts)))
    } else {
        collector.sample_update(interval).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::runtime::pmu_control::PmuControl;

    const MEM_IO_PROFILES: [EventProfile; 3] = [
        EventProfile::MemIo2Hit,
        EventProfile::MemIoBasic,
        EventProfile::MemIoItom,
    ];

    fn architecture(model: u8) -> Architecture {
        Architecture {
            brand: "test".to_string(),
            family: 6,
            features: crate::arch::ArchitectureFeatures::default(),
            model,
            vendor: "GenuineIntel".to_string(),
        }
    }

    #[test]
    fn accepts_default_profile_everywhere() {
        for model in [0x2d, 0x4f, 0x55, 0x6a, 0x8f] {
            assert!(
                EventProfile::Default
                    .validate(&architecture(model), cha::ChaMultiplexMode::spatial(4))
                    .is_ok()
            );
        }
    }

    #[test]
    fn accepts_mem_io_profiles_on_skylake_sp_with_temporal_multiplexing() {
        for profile in MEM_IO_PROFILES {
            assert!(
                profile
                    .validate(&architecture(0x55), cha::ChaMultiplexMode::Temporal)
                    .is_ok()
            );
        }
    }

    #[test]
    fn rejects_mem_io_profiles_off_skylake_sp() {
        for profile in MEM_IO_PROFILES {
            for model in [0x4f, 0x6a, 0x8f] {
                assert!(
                    profile
                        .validate(&architecture(model), cha::ChaMultiplexMode::Temporal)
                        .is_err()
                );
            }
        }
    }

    fn spawn_fake_collector(
        collector: testing::FakeCollector,
        interval: Duration,
    ) -> (PmuControl, mpsc::Receiver<MetricEvent>) {
        let mut control = PmuControl::new(IntelServerCpuModel::SkylakeXeon);
        let requests = control.register(BoxType::Cha, collector.config_units());
        let (events_tx, events_rx) = mpsc::channel(8);
        tokio::spawn(run_configurable_collector(
            collector, interval, requests, events_tx,
        ));

        (control, events_rx)
    }

    fn tsc_update() -> MetricUpdate {
        MetricUpdate::Tsc(Box::new(tsc::TscMetrics { frequency_hz: 1.0 }))
    }

    #[test]
    fn sends_a_sample_after_each_interval() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            let (collector, _log) = testing::FakeCollector::new(tsc_update());
            let (_control, mut events) = spawn_fake_collector(collector, Duration::from_millis(1));

            for _ in 0..2 {
                let Some(MetricEvent::Update(update, window)) = events.recv().await else {
                    panic!("expected a sample");
                };
                assert_eq!(update.collector(), "tsc");
                assert!(window.start <= window.end);
            }
        });
    }

    #[test]
    fn a_config_request_cancels_the_sample_in_flight_and_switches_config() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            let (collector, mut log) = testing::FakeCollector::new(tsc_update());
            // Far longer than the test: only a cancelled sample lets it end.
            let (control, mut events) = spawn_fake_collector(collector, Duration::from_secs(3600));
            assert_eq!(log.recv().await.unwrap(), "sample started");

            let setting = Instant::now();
            let set = tokio::spawn({
                let control = control.clone();
                async move {
                    control
                        .set(vec![testing::pmu_config(BoxType::Cha, 7, 0)])
                        .await
                }
            });
            assert!(matches!(
                events.recv().await,
                Some(MetricEvent::ConfigChanged(BoxType::Cha))
            ));
            assert_eq!(set.await.unwrap(), Ok(()));
            assert!(setting.elapsed() < Duration::from_secs(1));
            assert_eq!(log.recv().await.unwrap(), "sample cancelled");
            assert_eq!(log.recv().await.unwrap(), "set_config 7");
            assert_eq!(log.recv().await.unwrap(), "config sample started");

            control.set(Vec::new()).await.unwrap();
            assert!(matches!(
                events.recv().await,
                Some(MetricEvent::ConfigChanged(BoxType::Cha))
            ));
            assert_eq!(log.recv().await.unwrap(), "config sample cancelled");
            assert_eq!(log.recv().await.unwrap(), "set_config none");
            assert_eq!(log.recv().await.unwrap(), "sample started");
        });
    }

    #[test]
    fn samples_the_config_once_set() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            let (collector, _log) = testing::FakeCollector::new(tsc_update());
            let (control, mut events) = spawn_fake_collector(collector, Duration::from_millis(1));
            let config = testing::pmu_config(BoxType::Cha, 7, 0);

            control.set(vec![config.clone()]).await.unwrap();
            loop {
                match events.recv().await.unwrap() {
                    MetricEvent::Update(update, _) if update.collector() == "tsc" => {}
                    MetricEvent::ConfigChanged(BoxType::Cha) => break,
                    event => panic!("unexpected event {event:?}"),
                }
            }
            for value in [10, 20] {
                let Some(MetricEvent::Update(update, _)) = events.recv().await else {
                    panic!("expected a sample");
                };
                let MetricUpdate::Uncore(counts) = *update else {
                    panic!("expected a config sample, got {update:?}");
                };
                assert_eq!(*counts, testing::uncore_counts(config.clone(), value));
            }
        });
    }

    #[test]
    fn sets_the_first_group_of_each_temporal_sample_from_its_cycle() {
        use crate::pmu_config::types::{Grouping, ProgrammedGroup};

        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            let interval = Duration::from_millis(1);
            let (collector, _log) = testing::FakeCollector::new(tsc_update());
            let (control, mut events) = spawn_fake_collector(collector, interval);
            let mut config = testing::pmu_config(BoxType::Cha, 7, 0);
            config.program.grouping = Grouping::Temporal;
            config.program.groups = (0..3)
                .map(|index| ProgrammedGroup {
                    index,
                    ..config.program.groups[0].clone()
                })
                .collect();

            control.set(vec![config.clone()]).await.unwrap();
            loop {
                match events.recv().await.unwrap() {
                    MetricEvent::Update(update, _) if update.collector() == "tsc" => {}
                    MetricEvent::ConfigChanged(BoxType::Cha) => break,
                    event => panic!("unexpected event {event:?}"),
                }
            }
            for _ in 0..5 {
                let Some(MetricEvent::Update(update, window)) = events.recv().await else {
                    panic!("expected a sample");
                };
                let MetricUpdate::Uncore(counts) = *update else {
                    panic!("expected a config sample, got {update:?}");
                };
                // As the collector loop computes it from when the sample started.
                let cycle = sample::cycle_index(
                    window.start + sample::until_next_boundary(window.start, interval),
                    interval,
                );
                let slices = uncore::config::config_schedule(&config.program, interval, cycle);
                assert_eq!(
                    counts.first_group,
                    Some(config.program.groups[slices[0].groups[0]].index),
                    "cycle {cycle}"
                );
            }
        });
    }

    #[tokio::test]
    async fn keeps_sampling_its_default_groups_when_a_config_fails() {
        let (collector, mut log) = testing::FakeCollector::new(tsc_update());
        let at = |ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms);
        let (clock, time) = tokio::sync::watch::channel(at(10_300));
        let collector = collector.failing("no such box").with_clock(time);
        let (control, mut events) = spawn_fake_collector(collector, Duration::from_secs(1));
        assert_eq!(log.recv().await.unwrap(), "sample started");

        let error = control
            .set(vec![testing::pmu_config(BoxType::Cha, 7, 0)])
            .await
            .unwrap_err();
        assert_eq!(error, "cha: no such box (box types already switched: none)");
        assert!(control.configs().await.is_empty());
        assert_eq!(log.recv().await.unwrap(), "sample cancelled");
        assert_eq!(log.recv().await.unwrap(), "set_config 7");
        for (end, restarted) in [(11_003, true), (12_000, false), (13_000, false)] {
            assert_eq!(log.recv().await.unwrap(), "sample started");
            clock.send(at(end)).unwrap();
            let update = match events.recv().await.unwrap() {
                MetricEvent::RestartedUpdate(update, _) if restarted => update,
                MetricEvent::Update(update, _) if !restarted => update,
                event => panic!("unexpected event {event:?}"),
            };
            assert_eq!(update.collector(), "tsc");
        }
        while let Ok(line) = log.try_recv() {
            assert!(!line.starts_with("config sample"), "{line}");
        }
    }

    #[test]
    fn rejects_mem_io_profiles_with_spatial_multiplexing() {
        for profile in MEM_IO_PROFILES {
            let error = profile
                .validate(&architecture(0x55), cha::ChaMultiplexMode::spatial(4))
                .unwrap_err();

            assert!(error.contains("--cha-multiplex-mode temporal"), "{error}");
        }
    }
}
