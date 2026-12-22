use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, ValueEnum};

mod arch;
mod metal;
mod metrics;
mod pmu_config;
mod runtime;

const DEFAULT_LISTEN: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 8080));
const DEFAULT_LOCAL_OUTPUT: &str = "ocellus-metrics.jsonl";
const DEFAULT_MEASURE_INTERVAL: Duration = Duration::from_secs(1);
// The boundary delay can approach 1.5 intervals and must fit in u64 nanoseconds.
const MAX_MEASURE_INTERVAL_MS: u64 = u64::MAX / 1_500_000;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ChaMultiplexModeConfig {
    Temporal,
    Spatial,
}

impl ChaMultiplexModeConfig {
    fn to_metric_mode(self, partitions: usize) -> metrics::cha::ChaMultiplexMode {
        match self {
            Self::Temporal => metrics::cha::ChaMultiplexMode::Temporal,
            Self::Spatial => metrics::cha::ChaMultiplexMode::spatial(partitions),
        }
    }
}

#[derive(Clone, Debug, Parser)]
#[command(version, about, long_about = None)]
struct Config {
    #[arg(
        long,
        help = "Run as Prometheus pull endpoint instead of local JSON writer"
    )]
    daemon: bool,

    #[arg(long, default_value_t = DEFAULT_LISTEN, help = "Daemon listen address")]
    listen: SocketAddr,

    #[arg(
        long,
        default_value = DEFAULT_LOCAL_OUTPUT,
        help = "Local JSON output path"
    )]
    output: PathBuf,

    #[arg(
        long,
        default_value_t = DEFAULT_MEASURE_INTERVAL.as_millis() as u64,
        value_parser = clap::value_parser!(u64).range(1..=MAX_MEASURE_INTERVAL_MS),
        help = "Measurement interval in milliseconds"
    )]
    measure_interval_ms: u64,

    #[arg(
        long,
        value_enum,
        default_value_t = ChaMultiplexModeConfig::Spatial,
        help = "CHA multiplexing mode"
    )]
    cha_multiplex_mode: ChaMultiplexModeConfig,

    #[arg(
        long,
        default_value_t = 4,
        value_parser = clap::value_parser!(u8).range(1..=4),
        help = "CHA spatial multiplex partitions"
    )]
    cha_spatial_partitions: u8,
}

impl Config {
    fn measure_interval(&self) -> Duration {
        Duration::from_millis(self.measure_interval_ms)
    }

    fn runtime_mode(&self) -> runtime::RuntimeMode {
        if self.daemon {
            runtime::RuntimeMode::Daemon {
                listen: self.listen,
            }
        } else {
            runtime::RuntimeMode::Local {
                output: self.output.clone(),
            }
        }
    }

    fn cha_multiplex_mode(&self) -> metrics::cha::ChaMultiplexMode {
        self.cha_multiplex_mode
            .to_metric_mode(usize::from(self.cha_spatial_partitions))
    }

    fn sampler_config(&self) -> runtime::sampler::SamplerConfig {
        runtime::sampler::SamplerConfig {
            measure_interval: self.measure_interval(),
            cha_multiplex_mode: self.cha_multiplex_mode(),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), String> {
    run(Config::parse()).await
}

async fn run(config: Config) -> Result<(), String> {
    let architecture = arch::Architecture::detect()?;
    metrics::tsc::preflight_permissions(&architecture)?;

    // A collector that fails to start is only skipped, so check here that
    // every online CPU can be pinned rather than run without some packages.
    metal::topology::cpu_topologies()?;

    let sampler = runtime::sampler::spawn(config.sampler_config(), architecture);

    runtime::run(config.runtime_mode(), sampler).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_intervals_to_representable_boundary_delays() {
        let parse =
            |ms: u64| Config::try_parse_from(["ocellus", "--measure-interval-ms", &ms.to_string()]);
        for ms in [0, MAX_MEASURE_INTERVAL_MS + 1, u64::MAX] {
            assert!(parse(ms).is_err());
        }
        let interval = parse(MAX_MEASURE_INTERVAL_MS).unwrap().measure_interval();
        let now = std::time::UNIX_EPOCH + interval / 2 + Duration::from_nanos(1);
        assert_eq!(
            metrics::sample::until_next_boundary(now, interval),
            interval + interval / 2 - Duration::from_nanos(1)
        );
    }

    #[test]
    fn defaults_to_spatial_cha_multiplexing() {
        let config = Config::parse_from(["ocellus"]);

        assert_eq!(
            config.cha_multiplex_mode(),
            metrics::cha::ChaMultiplexMode::spatial(4)
        );
    }
}
