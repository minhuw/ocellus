use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::Serialize;
use tokio::fs::{File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;

use crate::metrics::MetricsState;
use crate::metrics::sample::unix_seconds;
use crate::runtime::sampler::{SamplerReader, SamplerSnapshot};

const SCHEMA_VERSION: u32 = 15;

#[derive(Debug, Serialize)]
struct LocalMetadata {
    schema_version: u32,
    ocellus_version: &'static str,
    measure_interval_ms: u64,
    started_at_unix_seconds: f64,
    invariant_tsc_supported: bool,
}

/// Each entry describes the values in the same record. Configured counts
/// under `uncore` use the box type as their collector key.
#[derive(Debug, Serialize)]
struct CollectorSample {
    sequence: u64,
    window_start_unix_seconds: f64,
    window_end_unix_seconds: f64,
    partial: bool,
}

#[derive(Debug, Serialize)]
struct LocalSample {
    timestamp_unix_seconds: f64,
    collector_samples: BTreeMap<&'static str, CollectorSample>,
    #[serde(flatten)]
    state: MetricsState,
}

#[derive(Debug, Serialize)]
#[serde(tag = "record_type", rename_all = "snake_case")]
enum LocalRecord {
    Metadata(LocalMetadata),
    Sample(Box<LocalSample>),
}

impl LocalRecord {
    fn metadata(measure_interval: Duration, invariant_tsc_supported: bool) -> Self {
        Self::Metadata(LocalMetadata {
            schema_version: SCHEMA_VERSION,
            ocellus_version: env!("CARGO_PKG_VERSION"),
            measure_interval_ms: measure_interval.as_millis() as u64,
            started_at_unix_seconds: unix_seconds(SystemTime::now()),
            invariant_tsc_supported,
        })
    }

    fn sample(snapshot: SamplerSnapshot) -> Self {
        Self::Sample(Box::new(LocalSample {
            timestamp_unix_seconds: unix_seconds(SystemTime::now()),
            state: snapshot.state(),
            collector_samples: snapshot
                .samples
                .into_iter()
                .map(|(name, sample)| {
                    let metadata = sample.metadata;
                    (
                        name,
                        CollectorSample {
                            sequence: metadata.sequence,
                            window_start_unix_seconds: unix_seconds(metadata.window.start),
                            window_end_unix_seconds: unix_seconds(metadata.window.end),
                            partial: metadata.partial,
                        },
                    )
                })
                .collect(),
        }))
    }
}

pub async fn run(
    output_path: PathBuf,
    sampler: SamplerReader,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<(), String> {
    let metadata = sampler.metadata();
    let mut output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&output_path)
        .await
        .map_err(|error| format!("failed to open {}: {error}", output_path.display()))?;
    eprintln!(
        "ocellus {}: appending local JSONL metrics to {} every {:.3}s",
        env!("CARGO_PKG_VERSION"),
        output_path.display(),
        metadata.measure_interval.as_secs_f64()
    );

    write_jsonl_record(
        &mut output,
        &LocalRecord::metadata(
            metadata.measure_interval,
            metadata.info.processor.invariant_tsc_supported,
        ),
    )
    .await?;

    let mut interval = tokio::time::interval(metadata.measure_interval);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval.tick().await;

    loop {
        tokio::select! {
            _ = interval.tick() => {
                write_jsonl_record(
                    &mut output,
                    &LocalRecord::sample(sampler.latest_snapshot()),
                )
                .await?;
            }
            _ = &mut shutdown => {
                output
                    .flush()
                    .await
                    .map_err(|error| format!("failed to flush JSONL output during shutdown: {error}"))?;
                return Ok(());
            }
        }
    }
}

async fn write_jsonl_record(output: &mut File, record: &LocalRecord) -> Result<(), String> {
    let line = serde_json::to_string(record)
        .map_err(|error| format!("failed to encode JSONL record: {error}"))?;

    output
        .write_all(line.as_bytes())
        .await
        .map_err(|error| format!("failed to write JSONL record: {error}"))?;
    output
        .write_all(b"\n")
        .await
        .map_err(|error| format!("failed to write JSONL newline: {error}"))?;
    output
        .flush()
        .await
        .map_err(|error| format!("failed to flush JSONL output: {error}"))
}

#[cfg(test)]
pub(super) fn sample_json(snapshot: SamplerSnapshot) -> serde_json::Value {
    serde_json::to_value(LocalRecord::sample(snapshot)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_metadata_record() {
        let record = LocalRecord::metadata(Duration::from_millis(250), true);
        let json = serde_json::to_value(&record).unwrap();
        let object = json.as_object().unwrap();

        assert_eq!(object["record_type"], "metadata");
        assert_eq!(object["schema_version"], 15);
        assert_eq!(object["measure_interval_ms"], 250);
        assert_eq!(object["invariant_tsc_supported"], true);
    }

    #[tokio::test]
    async fn snapshots_pair_repeated_skipped_and_mixed_age_values_with_their_windows() {
        use crate::metrics::testing::{event, pmu_config, tsc_event, uncore_counts};
        use crate::metrics::{MetricEvent, MetricUpdate};
        use crate::pmu_config::types::BoxType;
        use serde_json::json;

        let (sampler, events) = SamplerReader::with_events();
        let record = || sample_json(sampler.latest_snapshot());
        assert_eq!(record()["collector_samples"], json!({}));
        sampler.publish(&events, tsc_event(1)).await;
        let first = record();
        let repeated = record();
        assert_eq!(first["tsc"], repeated["tsc"]);
        assert_eq!(first["collector_samples"], repeated["collector_samples"]);
        assert_eq!(first["collector_samples"]["tsc"]["sequence"], 1);

        let counts = |id| {
            MetricUpdate::Uncore(Box::new(uncore_counts(
                pmu_config(BoxType::Irp, id, 2000),
                42,
            )))
        };
        sampler.publish(&events, event(counts(7), 2250, 3002)).await;
        sampler.publish(&events, tsc_event(2)).await;
        sampler.publish(&events, tsc_event(3)).await;
        let mixed = record();
        assert_eq!(mixed["tsc"]["frequency_hz"], 3.0);
        assert_eq!(mixed["uncore"]["irp"]["config"]["config_id"], 7);
        assert_eq!(
            mixed["collector_samples"],
            json!({
                "tsc": {"sequence": 3, "window_start_unix_seconds": 3.0, "window_end_unix_seconds": 4.0, "partial": false},
                "irp": {"sequence": 1, "window_start_unix_seconds": 2.25, "window_end_unix_seconds": 3.002, "partial": true}
            })
        );
        sampler
            .publish(&events, MetricEvent::ConfigChanged(BoxType::Irp))
            .await;
        let reset = record();
        assert!(reset.get("uncore").is_none());
        assert!(reset["collector_samples"].get("irp").is_none());
        assert_eq!(
            reset["collector_samples"]["tsc"],
            mixed["collector_samples"]["tsc"]
        );

        sampler.publish(&events, event(counts(8), 3750, 5001)).await;
        let next = record();
        assert_eq!(next["uncore"]["irp"]["config"]["config_id"], 8);
        assert_eq!(
            next["collector_samples"]["irp"],
            json!({
                "sequence": 2, "window_start_unix_seconds": 3.75, "window_end_unix_seconds": 5.001, "partial": true
            })
        );
        let rdt = MetricUpdate::Rdt(Box::new(crate::metrics::rdt::RdtMetrics {
            scopes: Vec::new(),
            unavailable_scopes: Vec::new(),
        }));
        sampler.publish(&events, event(rdt, 4000, 5000)).await;
        let running = record();
        assert!(running.get("rdt").is_some());
        assert_eq!(running["collector_samples"]["rdt"]["sequence"], 1);
        sampler
            .publish(
                &events,
                MetricEvent::Stopped {
                    collector: "rdt",
                    error: "lost group".into(),
                },
            )
            .await;
        let stopped = record();
        assert!(stopped.get("rdt").is_none());
        assert!(stopped["collector_samples"].get("rdt").is_none());
        assert_eq!(stopped["collector_samples"], next["collector_samples"]);
    }

    #[test]
    fn encodes_sample_record() {
        let state = MetricsState {
            cha: None,
            ha: None,
            iio: None,
            imc: None,
            interconnect: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            uncore: Default::default(),
            irp: None,
            pcu: None,
            rapl: None,
            rdt: None,
            tsc: None,
        };
        let record = LocalRecord::sample(state.into());
        let json = serde_json::to_value(&record).unwrap();
        let object = json.as_object().unwrap();

        assert_eq!(object["record_type"], "sample");
        assert!(object.contains_key("timestamp_unix_seconds"));
        assert!(object.contains_key("version"));
        assert!(!object.contains_key("invariant_tsc_supported"));
    }

    #[test]
    fn encodes_sandy_and_ivy_bridge_cha_architectures() {
        for (cha, expected) in [
            (
                crate::metrics::cha::ChaMetrics::Snb(empty_snb_cha_metrics()),
                "snb",
            ),
            (
                crate::metrics::cha::ChaMetrics::Ivb(empty_snb_cha_metrics()),
                "ivb",
            ),
        ] {
            let state = MetricsState {
                cha: Some(cha),
                ha: None,
                iio: None,
                imc: None,
                interconnect: None,
                version: env!("CARGO_PKG_VERSION").to_string(),
                uncore: Default::default(),
                irp: None,
                pcu: None,
                rapl: None,
                rdt: None,
                tsc: None,
            };
            let record = LocalRecord::sample(state.into());
            let json = serde_json::to_value(&record).unwrap();

            assert_eq!(json["cha"]["architecture"], expected);
        }
    }

    #[test]
    fn encodes_sandy_and_ivy_bridge_imc_architectures() {
        for (imc, expected) in [
            (
                crate::metrics::imc::ImcMetrics::Snb(empty_snb_imc_metrics()),
                "snb",
            ),
            (
                crate::metrics::imc::ImcMetrics::Ivb(empty_snb_imc_metrics()),
                "ivb",
            ),
        ] {
            let state = MetricsState {
                cha: None,
                ha: None,
                iio: None,
                imc: Some(imc),
                interconnect: None,
                version: env!("CARGO_PKG_VERSION").to_string(),
                uncore: Default::default(),
                irp: None,
                pcu: None,
                rapl: None,
                rdt: None,
                tsc: None,
            };
            let record = LocalRecord::sample(state.into());
            let json = serde_json::to_value(&record).unwrap();

            assert_eq!(json["imc"]["architecture"], expected);
        }
    }

    #[test]
    fn encodes_sandy_and_ivy_bridge_irp_architectures() {
        for (irp, expected) in [
            (
                crate::metrics::irp::IrpMetrics::Snb(empty_snb_irp_metrics()),
                "snb",
            ),
            (
                crate::metrics::irp::IrpMetrics::Ivb(empty_snb_irp_metrics()),
                "ivb",
            ),
        ] {
            let state = MetricsState {
                cha: None,
                ha: None,
                iio: None,
                imc: None,
                interconnect: None,
                version: env!("CARGO_PKG_VERSION").to_string(),
                uncore: Default::default(),
                irp: Some(irp),
                pcu: None,
                rapl: None,
                rdt: None,
                tsc: None,
            };
            let record = LocalRecord::sample(state.into());
            let json = serde_json::to_value(&record).unwrap();

            assert_eq!(json["irp"]["architecture"], expected);
        }
    }

    #[test]
    fn encodes_pcu_architectures() {
        for (pcu, expected) in [
            (
                crate::metrics::pcu::PcuMetrics::Snb(empty_snb_pcu_metrics()),
                "snb",
            ),
            (
                crate::metrics::pcu::PcuMetrics::Ivb(empty_snb_pcu_metrics()),
                "ivb",
            ),
            (
                crate::metrics::pcu::PcuMetrics::Hsx(empty_hsx_pcu_metrics()),
                "hsx",
            ),
            (
                crate::metrics::pcu::PcuMetrics::Bdx(empty_hsx_pcu_metrics()),
                "bdx",
            ),
            (
                crate::metrics::pcu::PcuMetrics::BdxDe(empty_hsx_pcu_metrics()),
                "bdx_de",
            ),
            (
                crate::metrics::pcu::PcuMetrics::Icx(empty_icx_pcu_metrics()),
                "icx",
            ),
            (
                crate::metrics::pcu::PcuMetrics::Skx(empty_skx_pcu_metrics()),
                "skx",
            ),
            (
                crate::metrics::pcu::PcuMetrics::Spr(empty_spr_pcu_metrics()),
                "spr",
            ),
            (
                crate::metrics::pcu::PcuMetrics::Emr(empty_spr_pcu_metrics()),
                "emr",
            ),
        ] {
            let state = MetricsState {
                cha: None,
                ha: None,
                iio: None,
                imc: None,
                interconnect: None,
                version: env!("CARGO_PKG_VERSION").to_string(),
                uncore: Default::default(),
                irp: None,
                pcu: Some(pcu),
                rapl: None,
                rdt: None,
                tsc: None,
            };
            let record = LocalRecord::sample(state.into());
            let json = serde_json::to_value(&record).unwrap();

            assert_eq!(json["pcu"]["architecture"], expected);
        }
    }

    #[test]
    fn encodes_interconnect_architectures() {
        for (interconnect, expected) in [
            (
                crate::metrics::interconnect::InterconnectMetrics::Snb(
                    empty_snb_interconnect_metrics(),
                ),
                "snb",
            ),
            (
                crate::metrics::interconnect::InterconnectMetrics::Ivb(
                    empty_snb_interconnect_metrics(),
                ),
                "ivb",
            ),
            (
                crate::metrics::interconnect::InterconnectMetrics::Hsx(
                    empty_hsx_interconnect_metrics(),
                ),
                "hsx",
            ),
            (
                crate::metrics::interconnect::InterconnectMetrics::Bdx(
                    empty_hsx_interconnect_metrics(),
                ),
                "bdx",
            ),
            (
                crate::metrics::interconnect::InterconnectMetrics::Skx(
                    empty_skx_interconnect_metrics(),
                ),
                "skx",
            ),
            (
                crate::metrics::interconnect::InterconnectMetrics::Icx(
                    empty_icx_interconnect_metrics(),
                ),
                "icx",
            ),
            (
                crate::metrics::interconnect::InterconnectMetrics::Spr(
                    empty_spr_interconnect_metrics(),
                ),
                "spr",
            ),
            (
                crate::metrics::interconnect::InterconnectMetrics::Emr(
                    empty_spr_interconnect_metrics(),
                ),
                "emr",
            ),
        ] {
            let state = MetricsState {
                cha: None,
                ha: None,
                iio: None,
                imc: None,
                interconnect: Some(interconnect),
                version: env!("CARGO_PKG_VERSION").to_string(),
                uncore: Default::default(),
                irp: None,
                pcu: None,
                rapl: None,
                rdt: None,
                tsc: None,
            };
            let record = LocalRecord::sample(state.into());
            let json = serde_json::to_value(&record).unwrap();

            assert_eq!(json["interconnect"]["architecture"], expected);
        }
    }

    #[test]
    fn encodes_rapl_domain_sample() {
        let state = MetricsState {
            cha: None,
            ha: None,
            iio: None,
            imc: None,
            interconnect: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            uncore: Default::default(),
            irp: None,
            pcu: None,
            rapl: Some(crate::metrics::rapl::RaplMetrics {
                domains: vec![crate::metrics::rapl::RaplDomainMetrics {
                    domain: crate::metrics::rapl::RaplDomainKind::Dram,
                    energy_joules_total: 10.0,
                    power_watts: 5.0,
                    scope: crate::metrics::rapl::RaplScope {
                        die_group_id: None,
                        die_id: None,
                        package_id: 0,
                    },
                }],
            }),
            rdt: None,
            tsc: None,
        };
        let record = LocalRecord::sample(state.into());
        let json = serde_json::to_value(&record).unwrap();

        assert_eq!(json["rapl"]["domains"][0]["domain"], "dram");
        assert!(
            json["rapl"]["domains"][0]
                .as_object()
                .unwrap()
                .get("die_group_id")
                .is_none()
        );
        assert!(
            json["rapl"]["domains"][0]
                .as_object()
                .unwrap()
                .get("die_id")
                .is_none()
        );
        assert_eq!(json["rapl"]["domains"][0]["energy_joules_total"], 10.0);
        assert_eq!(json["rapl"]["domains"][0]["package_id"], 0);
        assert_eq!(json["rapl"]["domains"][0]["power_watts"], 5.0);
    }

    fn empty_snb_cha_metrics() -> crate::metrics::cha::snb::SnbChaMetrics {
        crate::metrics::cha::snb::SnbChaMetrics {
            llc_lookups: Vec::new(),
            llc_victims: Vec::new(),
            scopes: Vec::new(),
            transaction_results: Vec::new(),
            transactions: Vec::new(),
        }
    }

    fn empty_snb_imc_metrics() -> crate::metrics::imc::snb::SnbImcMetrics {
        crate::metrics::imc::snb::SnbImcMetrics { scopes: Vec::new() }
    }

    fn empty_snb_irp_metrics() -> crate::metrics::irp::snb::SnbIrpMetrics {
        crate::metrics::irp::snb::SnbIrpMetrics { scopes: Vec::new() }
    }

    fn empty_hsx_pcu_metrics() -> crate::metrics::pcu::hsx::HsxPcuMetrics {
        crate::metrics::pcu::hsx::HsxPcuMetrics {
            clocks: Vec::new(),
            core_c_states: Vec::new(),
            frequency_limits: Vec::new(),
            frequency_transition: Vec::new(),
            memory_phase_shedding: Vec::new(),
            package_c_states: Vec::new(),
            thermal_throttles: Vec::new(),
        }
    }

    fn empty_icx_pcu_metrics() -> crate::metrics::pcu::icx::IcxPcuMetrics {
        crate::metrics::pcu::icx::IcxPcuMetrics { clocks: Vec::new() }
    }

    fn empty_skx_pcu_metrics() -> crate::metrics::pcu::skx::SkxPcuMetrics {
        crate::metrics::pcu::skx::SkxPcuMetrics {
            clocks: Vec::new(),
            core_c_states: Vec::new(),
            frequency_limits: Vec::new(),
            frequency_transition: Vec::new(),
            memory_phase_shedding: Vec::new(),
            package_c_states: Vec::new(),
            thermal_throttles: Vec::new(),
        }
    }

    fn empty_snb_pcu_metrics() -> crate::metrics::pcu::snb::SnbPcuMetrics {
        crate::metrics::pcu::snb::SnbPcuMetrics {
            clocks: Vec::new(),
            core_c_states: Vec::new(),
            frequency_limits: Vec::new(),
            frequency_transition: Vec::new(),
            memory_phase_shedding: Vec::new(),
            package_c_states: Vec::new(),
            thermal_throttles: Vec::new(),
        }
    }

    fn empty_spr_pcu_metrics() -> crate::metrics::pcu::spr::SprPcuMetrics {
        crate::metrics::pcu::spr::SprPcuMetrics {
            clocks: Vec::new(),
            core_c_states: Vec::new(),
        }
    }

    fn empty_hsx_interconnect_metrics() -> crate::metrics::interconnect::hsx::HsxInterconnectMetrics
    {
        crate::metrics::interconnect::hsx::HsxInterconnectMetrics {
            links: Vec::new(),
            power_states: Vec::new(),
            queues: Vec::new(),
            traffic: Vec::new(),
        }
    }

    fn empty_icx_interconnect_metrics() -> crate::metrics::interconnect::icx::IcxInterconnectMetrics
    {
        crate::metrics::interconnect::icx::IcxInterconnectMetrics {
            links: Vec::new(),
            power_states: Vec::new(),
            traffic: Vec::new(),
        }
    }

    fn empty_skx_interconnect_metrics() -> crate::metrics::interconnect::skx::SkxInterconnectMetrics
    {
        crate::metrics::interconnect::skx::SkxInterconnectMetrics {
            links: Vec::new(),
            power_states: Vec::new(),
            traffic: Vec::new(),
        }
    }

    fn empty_snb_interconnect_metrics() -> crate::metrics::interconnect::snb::SnbInterconnectMetrics
    {
        crate::metrics::interconnect::snb::SnbInterconnectMetrics {
            links: Vec::new(),
            power_states: Vec::new(),
            queues: Vec::new(),
            traffic: Vec::new(),
        }
    }

    fn empty_spr_interconnect_metrics() -> crate::metrics::interconnect::spr::SprInterconnectMetrics
    {
        crate::metrics::interconnect::spr::SprInterconnectMetrics {
            links: Vec::new(),
            power_states: Vec::new(),
            traffic: Vec::new(),
        }
    }
}
