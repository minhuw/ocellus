use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::arch::Architecture;
use crate::metrics::cha::{ChaCollector, ChaMultiplexMode, ChaRequestLocality, ChaTask};
use crate::metrics::ha::{HaCollector, HaTask};
use crate::metrics::iio::{IioCollector, IioTask};
use crate::metrics::imc::{ImcCollector, ImcTask};
use crate::metrics::interconnect::{InterconnectCollector, InterconnectTask};
use crate::metrics::irp::{IrpCollector, IrpTask};
use crate::metrics::pcu::{PcuCollector, PcuTask};
use crate::metrics::rapl::{RaplCollector, RaplTask};
use crate::metrics::rdt::{RdtCollector, RdtTask};
use crate::metrics::tsc::{TscCollector, TscTask};
use crate::metrics::{
    CollectorMetadata, ConfigurableCollector, EventProfile, InfoMetadata, MetricEvent,
    MetricUpdate, MetricsState, SampleMetadata, SampleWindow, SampledUpdate,
};
use crate::pmu_config::types::BoxType;
use crate::runtime::pmu_control::PmuControl;

const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Bounded by the number of collectors. Sequences survive a reset, and a
/// config change stays observable even after its first sample has arrived.
#[derive(Clone, Debug, Default)]
pub(super) struct SamplerSnapshot {
    pub samples: BTreeMap<&'static str, SampledUpdate>,
    pub stopped: BTreeSet<&'static str>,
    pub config_changes: BTreeMap<BoxType, u64>,
    pub sequences: BTreeMap<&'static str, u64>,
}

impl SamplerSnapshot {
    fn record(
        &mut self,
        update: MetricUpdate,
        window: SampleWindow,
        interval: Duration,
        restarted: bool,
    ) {
        let collector = update.collector();
        let sequence = self.sequences.entry(collector).or_default();
        *sequence += 1;
        let first = restarted || !self.samples.contains_key(collector);
        self.samples.insert(
            collector,
            SampledUpdate {
                metadata: SampleMetadata::new(*sequence, window, first, interval),
                update: update.into(),
            },
        );
    }

    /// Materialize the legacy JSON fields after releasing the watch lock.
    pub fn state(&self) -> MetricsState {
        let mut state = MetricsState::default();
        for sample in self.samples.values() {
            state.apply((*sample.update).clone());
        }
        state
    }
}

#[cfg(test)]
impl From<MetricsState> for SamplerSnapshot {
    fn from(state: MetricsState) -> Self {
        let mut snapshot = Self::default();
        let interval = Duration::from_secs(1);
        let window = SampleWindow {
            start: std::time::UNIX_EPOCH,
            end: std::time::UNIX_EPOCH + interval,
        };
        for update in state.into_updates() {
            snapshot.record(update, window, interval, false);
        }
        snapshot
    }
}

#[derive(Clone, Debug)]
pub struct SamplerMetadata {
    pub measure_interval: Duration,
    pub info: InfoMetadata,
}

#[derive(Clone, Debug)]
pub struct SamplerReader {
    control: PmuControl,
    metadata: SamplerMetadata,
    latest: watch::Receiver<SamplerSnapshot>,
}

impl SamplerReader {
    /// Sets the PMU configs of the CHA, IIO, IRP, IMC and HA collectors.
    pub fn pmu_control(&self) -> PmuControl {
        self.control.clone()
    }

    pub(super) fn latest_snapshot(&self) -> SamplerSnapshot {
        self.latest.borrow().clone()
    }

    pub fn metadata(&self) -> SamplerMetadata {
        self.metadata.clone()
    }

    pub(super) fn subscribe_updates(&self) -> watch::Receiver<SamplerSnapshot> {
        self.latest.clone()
    }

    #[cfg(test)]
    pub fn new_for_test(metadata: SamplerMetadata, latest_state: MetricsState) -> Self {
        let (_, latest) = watch::channel(latest_state.into());
        Self {
            control: PmuControl::new(crate::arch::IntelServerCpuModel::SkylakeXeon),
            metadata,
            latest,
        }
    }

    /// A sampler of one fake collector of `box_type`.
    #[cfg(test)]
    pub fn spawn_for_test(
        metadata: SamplerMetadata,
        box_type: BoxType,
        collector: crate::metrics::testing::FakeCollector,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let mut control = PmuControl::new(crate::arch::IntelServerCpuModel::SkylakeXeon);
        let requests = control.register(box_type, collector.config_units());
        tokio::spawn(crate::metrics::run_configurable_collector(
            collector,
            metadata.measure_interval,
            requests,
            event_tx,
        ));
        Sampler::start(control, metadata, event_rx).reader()
    }

    #[cfg(test)]
    pub(super) fn with_events() -> (Self, mpsc::Sender<MetricEvent>) {
        let control = PmuControl::new(crate::arch::IntelServerCpuModel::SkylakeXeon);
        let metadata = SamplerMetadata {
            info: crate::metrics::testing::info_metadata(),
            measure_interval: Duration::from_secs(1),
        };
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        (Sampler::start(control, metadata, rx).reader(), tx)
    }

    /// Send one event to a sampler with no other producers and wait for it
    /// to be aggregated, independent of any exporter.
    #[cfg(test)]
    pub(super) async fn publish(&self, events: &mpsc::Sender<MetricEvent>, event: MetricEvent) {
        let mut latest = self.subscribe_updates();
        latest.mark_unchanged();
        events.send(event).await.unwrap();
        latest.changed().await.unwrap();
    }
}

#[derive(Debug)]
pub struct Sampler {
    reader: SamplerReader,
    task: JoinHandle<Result<(), String>>,
}

impl Sampler {
    fn start(
        control: PmuControl,
        metadata: SamplerMetadata,
        events: mpsc::Receiver<MetricEvent>,
    ) -> Self {
        let (updates, latest) = watch::channel(SamplerSnapshot::default());
        let task = tokio::spawn(aggregate_events(events, updates, metadata.measure_interval));
        Self {
            reader: SamplerReader {
                control,
                metadata,
                latest,
            },
            task,
        }
    }

    pub fn reader(&self) -> SamplerReader {
        self.reader.clone()
    }

    pub async fn wait(self) -> Result<(), String> {
        match self.task.await {
            Ok(result) => result,
            Err(error) => Err(format!("sampler task failed: {error}")),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SamplerConfig {
    pub measure_interval: Duration,
    pub event_profile: EventProfile,
    pub cha_multiplex_mode: ChaMultiplexMode,
    pub cha_request_locality: ChaRequestLocality,
}

pub fn spawn(config: SamplerConfig, architecture: Architecture) -> Sampler {
    let measure_interval = config.measure_interval;
    let metadata = sampler_metadata(config, &architecture);
    let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let mut control = PmuControl::new(architecture.intel_server_model());

    spawn_cha_collector(&architecture, config, &event_tx, &mut control);
    spawn_rapl_collector(&architecture, measure_interval, &event_tx);
    spawn_imc_collector(&architecture, config, &event_tx, &mut control);
    spawn_ha_collector(&architecture, measure_interval, &event_tx, &mut control);
    spawn_iio_collector(&architecture, measure_interval, &event_tx, &mut control);
    spawn_irp_collector(&architecture, measure_interval, &event_tx, &mut control);
    spawn_pcu_collector(&architecture, measure_interval, &event_tx);
    spawn_interconnect_collector(&architecture, measure_interval, &event_tx);
    spawn_rdt_collector(&architecture, measure_interval, &event_tx);
    spawn_collector(
        "tsc",
        TscTask::new(TscCollector::new(), measure_interval, event_tx.clone()).run(),
        event_tx,
    );

    Sampler::start(control, metadata, event_rx)
}

fn sampler_metadata(config: SamplerConfig, architecture: &Architecture) -> SamplerMetadata {
    SamplerMetadata {
        measure_interval: config.measure_interval,
        info: InfoMetadata {
            collectors: CollectorMetadata {
                event_profile: config.event_profile,
                cha_group_count: ChaCollector::event_group_count(
                    architecture,
                    config.event_profile,
                ),
                cha_multiplex_mode: config.cha_multiplex_mode,
                cha_request_locality: ChaCollector::effective_request_locality(
                    architecture,
                    config.cha_request_locality,
                ),
                cha_supported: ChaCollector::is_supported(architecture),
                ha_supported: HaCollector::is_supported(architecture),
                iio_supported: IioCollector::is_supported(architecture),
                imc_supported: ImcCollector::is_supported(architecture),
                interconnect_supported: InterconnectCollector::is_supported(architecture),
                irp_supported: IrpCollector::is_supported(architecture),
                pcu_supported: PcuCollector::is_supported(architecture),
                rdt_supported: RdtCollector::is_supported(architecture),
            },
            processor: crate::metrics::ProcessorMetadata {
                brand: architecture.brand.clone(),
                family: architecture.family,
                invariant_tsc_supported: architecture.features.invariant_tsc,
                model: architecture.model,
                package_rapl_supported: architecture.features.package_rapl,
                vendor: architecture.vendor.clone(),
            },
        },
    }
}

fn spawn_cha_collector(
    architecture: &Architecture,
    config: SamplerConfig,
    events: &mpsc::Sender<MetricEvent>,
    control: &mut PmuControl,
) {
    let measure_interval = config.measure_interval;

    match ChaCollector::new(architecture).and_then(|mut cha| {
        cha.set_event_profile(config.event_profile)?;
        cha.set_multiplex_mode(config.cha_multiplex_mode);
        cha.set_request_locality(config.cha_request_locality);
        Ok(cha)
    }) {
        Ok(cha) => {
            eprintln!("ocellus: starting CHA collector");
            let requests = control.register(BoxType::Cha, cha.config_units());
            spawn_collector(
                "cha",
                ChaTask::new(cha, measure_interval, events.clone(), requests).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping CHA collector: {error}");
        }
    }
}

fn spawn_iio_collector(
    architecture: &Architecture,
    measure_interval: Duration,
    events: &mpsc::Sender<MetricEvent>,
    control: &mut PmuControl,
) {
    match IioCollector::new(architecture) {
        Ok(iio) => {
            eprintln!("ocellus: starting IIO collector");
            let requests = control.register(BoxType::Iio, iio.config_units());
            spawn_collector(
                "iio",
                IioTask::new(iio, measure_interval, events.clone(), requests).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping IIO collector: {error}");
        }
    }
}

fn spawn_imc_collector(
    architecture: &Architecture,
    config: SamplerConfig,
    events: &mpsc::Sender<MetricEvent>,
    control: &mut PmuControl,
) {
    let measure_interval = config.measure_interval;

    match ImcCollector::new(architecture).and_then(|mut imc| {
        imc.set_event_profile(config.event_profile)?;
        Ok(imc)
    }) {
        Ok(imc) => {
            eprintln!("ocellus: starting IMC collector");
            let requests = control.register(BoxType::Imc, imc.config_units());
            spawn_collector(
                "imc",
                ImcTask::new(imc, measure_interval, events.clone(), requests).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping IMC collector: {error}");
        }
    }
}

fn spawn_ha_collector(
    architecture: &Architecture,
    measure_interval: Duration,
    events: &mpsc::Sender<MetricEvent>,
    control: &mut PmuControl,
) {
    match HaCollector::new(architecture) {
        Ok(ha) => {
            eprintln!("ocellus: starting HA collector");
            let requests = control.register(BoxType::Ha, ha.config_units());
            spawn_collector(
                "ha",
                HaTask::new(ha, measure_interval, events.clone(), requests).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping HA collector: {error}");
        }
    }
}

fn spawn_irp_collector(
    architecture: &Architecture,
    measure_interval: Duration,
    events: &mpsc::Sender<MetricEvent>,
    control: &mut PmuControl,
) {
    match IrpCollector::new(architecture) {
        Ok(irp) => {
            eprintln!("ocellus: starting IRP collector");
            let requests = control.register(BoxType::Irp, irp.config_units());
            spawn_collector(
                "irp",
                IrpTask::new(irp, measure_interval, events.clone(), requests).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping IRP collector: {error}");
        }
    }
}

fn spawn_rapl_collector(
    architecture: &Architecture,
    measure_interval: Duration,
    events: &mpsc::Sender<MetricEvent>,
) {
    match RaplCollector::new(architecture) {
        Ok(rapl) => {
            eprintln!("ocellus: starting RAPL collector");
            spawn_collector(
                "rapl",
                RaplTask::new(rapl, measure_interval, events.clone()).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping RAPL collector: {error}");
        }
    }
}

fn spawn_pcu_collector(
    architecture: &Architecture,
    measure_interval: Duration,
    events: &mpsc::Sender<MetricEvent>,
) {
    match PcuCollector::new(architecture) {
        Ok(pcu) => {
            eprintln!("ocellus: starting PCU collector");
            spawn_collector(
                "pcu",
                PcuTask::new(pcu, measure_interval, events.clone()).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping PCU collector: {error}");
        }
    }
}

fn spawn_interconnect_collector(
    architecture: &Architecture,
    measure_interval: Duration,
    events: &mpsc::Sender<MetricEvent>,
) {
    match InterconnectCollector::new(architecture) {
        Ok(interconnect) => {
            eprintln!("ocellus: starting interconnect collector");
            spawn_collector(
                "interconnect",
                InterconnectTask::new(interconnect, measure_interval, events.clone()).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping interconnect collector: {error}");
        }
    }
}

fn spawn_rdt_collector(
    architecture: &Architecture,
    measure_interval: Duration,
    events: &mpsc::Sender<MetricEvent>,
) {
    match RdtCollector::new(architecture) {
        Ok(rdt) => {
            eprintln!("ocellus: starting RDT collector");
            spawn_isolated_collector(
                "rdt",
                RdtTask::new(rdt, measure_interval, events.clone()).run(),
                events.clone(),
            );
        }
        Err(error) => {
            eprintln!("ocellus: skipping RDT collector: {error}");
        }
    }
}

fn spawn_collector(
    name: &'static str,
    collector: impl Future<Output = ()> + Send + 'static,
    events: mpsc::Sender<MetricEvent>,
) {
    tokio::spawn(async move {
        let result = tokio::spawn(collector).await;
        let error = match result {
            Ok(()) => format!("{name} collector stopped unexpectedly"),
            Err(error) => format!("{name} collector task failed: {error}"),
        };
        let _ = events.send(MetricEvent::Failure(error)).await;
    });
}

/// Spawns a collector whose errors stop only itself: they reach the sampler
/// as `MetricEvent::Stopped` rather than `MetricEvent::Failure`.
fn spawn_isolated_collector(
    name: &'static str,
    collector: impl Future<Output = Result<(), String>> + Send + 'static,
    events: mpsc::Sender<MetricEvent>,
) {
    tokio::spawn(async move {
        let error = match tokio::spawn(collector).await {
            // The event channel closed, so the sampler is already gone.
            Ok(Ok(())) => return,
            Ok(Err(error)) => error,
            Err(error) => format!("{name} collector task failed: {error}"),
        };
        let _ = events
            .send(MetricEvent::Stopped {
                collector: name,
                error,
            })
            .await;
    });
}

async fn aggregate_events(
    mut events: mpsc::Receiver<MetricEvent>,
    updates: watch::Sender<SamplerSnapshot>,
    interval: Duration,
) -> Result<(), String> {
    while let Some(event) = events.recv().await {
        match event {
            MetricEvent::Failure(error) => return Err(error),
            MetricEvent::Stopped { collector, error } => {
                eprintln!(
                    "ocellus: {collector} collector stopped: {error}; the other collectors continue"
                );
                updates.send_modify(|latest| {
                    latest.samples.remove(collector);
                    latest.stopped.insert(collector);
                });
            }
            MetricEvent::ConfigChanged(box_type) => updates.send_modify(|latest| {
                latest.samples.remove(box_type.label());
                *latest.config_changes.entry(box_type).or_default() += 1;
            }),
            MetricEvent::Update(update, window) => {
                updates.send_modify(|latest| latest.record(*update, window, interval, false));
            }
            MetricEvent::RestartedUpdate(update, window) => {
                updates.send_modify(|latest| latest.record(*update, window, interval, true));
            }
        }
    }

    Err("sampler event channel closed".to_string())
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    fn tsc_event() -> MetricEvent {
        MetricEvent::update(
            MetricUpdate::Tsc(Box::new(crate::metrics::tsc::TscMetrics {
                frequency_hz: 1.0,
            })),
            SystemTime::now(),
        )
    }

    fn rdt_event() -> MetricEvent {
        MetricEvent::update(
            MetricUpdate::Rdt(Box::new(crate::metrics::rdt::RdtMetrics {
                scopes: Vec::new(),
                unavailable_scopes: Vec::new(),
            })),
            SystemTime::now(),
        )
    }

    #[test]
    fn numbers_samples_per_collector() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        let received = runtime.block_on(async {
            let (sampler, events) = SamplerReader::with_events();
            let mut received = Vec::new();
            for event in [tsc_event(), rdt_event(), tsc_event()] {
                let MetricEvent::Update(update, window) = &event else {
                    panic!("expected a sample");
                };
                let (collector, window) = (update.collector(), *window);
                sampler.publish(&events, event).await;
                let sample = sampler.latest_snapshot().samples[collector].metadata;
                assert!(sample.window.start <= sample.window.end);
                assert_eq!(window, sample.window);
                received.push((collector, sample.sequence));
            }
            assert!(sampler.latest_snapshot().state().tsc.is_some());
            received
        });

        assert_eq!(received, [("tsc", 1), ("rdt", 1), ("tsc", 2)]);
    }

    #[test]
    fn keeps_sampling_after_an_isolated_collector_stops() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            let (sampler, events) = SamplerReader::with_events();
            sampler.publish(&events, rdt_event()).await;
            assert_eq!(
                sampler.latest_snapshot().samples["rdt"].metadata.sequence,
                1
            );
            sampler
                .publish(
                    &events,
                    MetricEvent::Stopped {
                        collector: "rdt",
                        error: "monitor group disappeared".to_string(),
                    },
                )
                .await;
            assert!(sampler.latest_snapshot().stopped.contains("rdt"));
            sampler.publish(&events, tsc_event()).await;
            let latest = sampler.latest_snapshot();
            assert!(!events.is_closed());
            assert!(latest.state().rdt.is_none());
            assert!(!latest.samples.contains_key("rdt"));
            assert!(latest.stopped.contains("rdt"));
            assert!(latest.state().tsc.is_some());
            assert_eq!(latest.samples["tsc"].metadata.sequence, 1);
        });
    }

    #[test]
    fn keeps_config_counts_until_the_config_changes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            let (sampler, events) = SamplerReader::with_events();
            let counts = crate::metrics::testing::uncore_counts(
                crate::metrics::testing::pmu_config(BoxType::Irp, 7, 1_000),
                42,
            );

            sampler.publish(&events, tsc_event()).await;
            let change = MetricEvent::ConfigChanged(BoxType::Irp);
            sampler.publish(&events, change.clone()).await;
            let event = MetricEvent::update(
                MetricUpdate::Uncore(Box::new(counts.clone())),
                SystemTime::now(),
            );
            sampler.publish(&events, event).await;
            let latest = sampler.latest_snapshot();
            assert_eq!(latest.samples["irp"].metadata.sequence, 1);
            assert_eq!(latest.state().uncore[&BoxType::Irp], counts);

            sampler.publish(&events, change).await;
            let latest = sampler.latest_snapshot();
            assert_eq!(latest.config_changes[&BoxType::Irp], 2);
            assert!(latest.state().uncore.is_empty());
            assert!(!latest.samples.contains_key("irp"));
            assert!(latest.state().tsc.is_some());
        });
    }

    #[tokio::test]
    async fn local_sampling_does_not_wait_for_a_subscriber() {
        let (events, receiver) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (updates, latest) = watch::channel(SamplerSnapshot::default());
        let aggregate = tokio::spawn(aggregate_events(receiver, updates, Duration::from_secs(1)));
        for sequence in 1..=200 {
            events
                .send(crate::metrics::testing::tsc_event(sequence))
                .await
                .unwrap();
        }
        drop(events);
        assert_eq!(
            aggregate.await.unwrap(),
            Err("sampler event channel closed".into())
        );
        let final_state = latest.borrow();
        assert_eq!(final_state.samples.len(), 1);
        assert_eq!(final_state.samples["tsc"].metadata.sequence, 200);
        assert_eq!(final_state.state().tsc.unwrap().frequency_hz, 200.0);
    }

    #[tokio::test]
    async fn ordinary_collector_failures_still_terminate_the_sampler() {
        let (events, receiver) = mpsc::channel(1);
        let (updates, _) = watch::channel(SamplerSnapshot::default());
        events
            .send(MetricEvent::Failure("collector failed".into()))
            .await
            .unwrap();
        drop(events);
        assert_eq!(
            aggregate_events(receiver, updates, Duration::from_secs(1)).await,
            Err("collector failed".into())
        );
    }

    #[test]
    fn reports_isolated_collector_errors_as_stopped() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            let (event_tx, mut event_rx) = mpsc::channel(8);
            spawn_isolated_collector("rdt", async { Err("boom".to_string()) }, event_tx.clone());

            let event = event_rx.recv().await.unwrap();
            assert!(matches!(
                event,
                MetricEvent::Stopped { collector: "rdt", ref error } if error == "boom"
            ));

            spawn_isolated_collector("rdt", async { Ok(()) }, event_tx);
            // A clean exit means the sampler is gone: no event, then the
            // channel closes.
            let next =
                tokio::time::timeout(std::time::Duration::from_millis(200), event_rx.recv()).await;
            assert!(!matches!(next, Ok(Some(_))));
        });
    }
}
