use super::*;
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

#[derive(Debug, Default)]
struct FakeMsrs {
    registers: RefCell<BTreeMap<(u32, u64), u64>>,
    counters: Cell<[u64; 3]>,
    writes: RefCell<Vec<(u32, u64, u64)>>,
    failures: RefCell<BTreeSet<(u32, u64, u64)>>,
    unreadable: Cell<Option<(u32, u64)>>,
    association_after_scan: Cell<Option<(u32, u64)>>,
    mounted: Cell<bool>,
}

impl FakeMsrs {
    fn set(&self, cpu: u32, register: u64, value: u64) {
        self.registers.borrow_mut().insert((cpu, register), value);
    }

    fn get(&self, cpu: u32, register: u64) -> u64 {
        *self.registers.borrow().get(&(cpu, register)).unwrap_or(&0)
    }
}

impl direct::RegisterIo for &FakeMsrs {
    fn ensure_unmounted(&self) -> Result<(), String> {
        if self.mounted.get() {
            Err("resctrl mounted".into())
        } else {
            Ok(())
        }
    }

    fn read(&self, cpu: u32, register: u64) -> Result<u64, String> {
        if self.unreadable.get() == Some((cpu, register)) {
            return Err("injected read failure".into());
        }
        if register == IA32_QM_CTR {
            let event = self.get(cpu, IA32_QM_EVTSEL) & 0xff;
            Ok(self.counters.get()[event as usize - 1])
        } else {
            let value = self.get(cpu, register);
            if register == IA32_PQR_ASSOC
                && let Some((target, next)) = self.association_after_scan.get()
                && cpu == target
            {
                self.association_after_scan.set(None);
                self.set(cpu, register, next);
            }
            Ok(value)
        }
    }

    fn write(&self, cpu: u32, register: u64, value: u64) -> Result<(), String> {
        self.writes.borrow_mut().push((cpu, register, value));
        if self.failures.borrow().contains(&(cpu, register, value)) {
            return Err(format!(
                "injected write failure on CPU {cpu} register {register:#x}"
            ));
        }
        self.set(cpu, register, value);
        Ok(())
    }
}

fn capabilities_with_limits(processor: u32, l3: u32) -> Option<RdtCapabilities> {
    rdt_capabilities(|leaf, subleaf| {
        let (eax, ebx, ecx, edx) = match (leaf, subleaf) {
            (0, 0) => (0x0f, 0, 0, 0),
            (7, 0) => (0, 1 << 12, 0, 0), // RDT monitoring
            (0x0f, 0) => (0, processor, 0, 1 << 1),
            (0x0f, 1) => (0, 64, l3, 0b111),
            _ => (0, 0, 0, 0),
        };
        raw_cpuid::CpuIdResult { eax, ebx, ecx, edx }
    })
}

fn capabilities() -> RdtCapabilities {
    capabilities_with_limits(1023, 1023).unwrap()
}

fn poll_at(
    collector: &mut MsrRdtCollector<&FakeMsrs>,
    start: Instant,
    millis: u64,
    output: bool,
) -> Option<RdtMetrics> {
    poll_after(collector, start, Duration::from_millis(millis), output)
}

fn poll_after(
    collector: &mut MsrRdtCollector<&FakeMsrs>,
    start: Instant,
    elapsed: Duration,
    output: bool,
) -> Option<RdtMetrics> {
    collector
        .poll_with_clock(
            output,
            || start + elapsed,
            || SystemTime::UNIX_EPOCH + elapsed,
        )
        .unwrap()
}

#[test]
fn direct_mbm_omits_a_whole_revolution_instead_of_reporting_zero() {
    // One GiB takes exactly 10 ms at 100 GiB/s and 15.625 ms at 64 GiB/s.
    for micros in [10_000, 15_625] {
        let io = FakeMsrs::default();
        let mut collector = MsrRdtCollector::initialize(
            capabilities(),
            vec![test_domain(vec![0], test_scope())],
            &io,
        )
        .unwrap();
        let start = Instant::now();
        io.counters.set([1, 100, 50]);
        assert!(poll_at(&mut collector, start, 0, true).is_none());
        let gap = Duration::from_micros(micros);
        let scope = poll_after(&mut collector, start, gap, true).unwrap().scopes[0];
        assert_eq!(scope.l3_occupancy_bytes, Some(64.0));
        assert_eq!(
            scope.total_memory_bandwidth_bytes_per_second, None,
            "{gap:?}"
        );
        assert_eq!(scope.local_memory_bandwidth_bytes_per_second, None);
        assert_eq!(scope.remote_memory_bandwidth_bytes_per_second, None);

        // Reuse the endpoint as the next baseline, even after an unsafe window.
        io.counters.set([1, 110, 52]);
        let scope = poll_after(&mut collector, start, gap + Duration::from_millis(5), true)
            .unwrap()
            .scopes[0];
        assert_eq!(
            scope.total_memory_bandwidth_bytes_per_second,
            Some(128000.0)
        );
        assert_eq!(scope.local_memory_bandwidth_bytes_per_second, Some(25600.0));
    }
}

#[test]
fn direct_mbm_keeps_every_safe_nanosecond_and_rejects_the_first_unsafe_one() {
    // Three SNC nodes give a 3,333,333 1/3 ns revolution. Rounding the
    // half-span to nearest would schedule late and rounding the guard to
    // nearest would drop the last safe reading.
    for (nodes, poll_ns, unsafe_ns) in [(1, 5_000_000, 10_000_000), (3, 1_666_666, 3_333_334)] {
        let io = FakeMsrs::default();
        let mut domain = test_domain(vec![0], test_scope());
        domain.snc_nodes_per_l3_cache = nodes;
        let mut collector = MsrRdtCollector::initialize(capabilities(), vec![domain], &io).unwrap();
        let start = Instant::now();
        let safe = Duration::from_nanos(unsafe_ns - 1);
        let gap = Duration::from_nanos(unsafe_ns);
        let mask = capabilities().mbm_counter_mask;
        io.counters.set([0, mask - 4, 0]);
        assert!(poll_at(&mut collector, start, 0, true).is_none());
        assert_eq!(
            collector.next_poll_before(start + gap),
            Some(start + Duration::from_nanos(poll_ns))
        );
        for n in 1..=4 {
            // Small increments cross zero once. Only the individual gaps matter.
            io.counters
                .set([0, (mask - 4 + u64::from(n) * 3) & mask, 0]);
            let sample = poll_after(&mut collector, start, safe * n, n == 4);
            if n == 4 {
                assert_eq!(
                    sample.unwrap().scopes[0].total_memory_bandwidth_bytes_per_second,
                    Some(12.0 * (64.0 / f64::from(nodes)) / (safe * n).as_secs_f64())
                );
            } else {
                assert!(sample.is_none());
            }
        }
        let late = poll_after(&mut collector, start, safe * 4 + gap, true).unwrap();
        assert_eq!(late.scopes[0].total_memory_bandwidth_bytes_per_second, None);
    }
}

#[test]
fn direct_mbm_delayed_sweep_respects_counter_capacity() {
    let start = Instant::now();
    for width in [24, 32] {
        let io = FakeMsrs::default();
        let mask = mbm_counter_mask(width);
        let mut collector = MsrRdtCollector::initialize(
            RdtCapabilities {
                mbm_counter_mask: mask,
                ..capabilities()
            },
            vec![test_domain(vec![0], test_scope())],
            &io,
        )
        .unwrap();
        // Identical traffic, crossing the counter boundary during the 480–510 ms gap.
        let counts = |ms: u64| {
            let elapsed = ms.wrapping_sub(500);
            [
                1,
                elapsed.wrapping_mul(100_000) & mask,
                elapsed.wrapping_mul(40_000) & mask,
            ]
        };
        for ms in (0..1000).step_by(5).filter(|ms| !(481..510).contains(ms)) {
            io.counters.set(counts(ms));
            assert!(poll_at(&mut collector, start, ms, ms == 0).is_none());
        }
        io.counters.set(counts(1000));
        let scope = poll_at(&mut collector, start, 1000, true).unwrap().scopes[0];
        assert_eq!(scope.l3_occupancy_bytes, Some(64.0));
        let valid = width == 32;
        assert_eq!(
            scope.total_memory_bandwidth_bytes_per_second,
            valid.then_some(6_400_000_000.0)
        );
        assert_eq!(
            scope.local_memory_bandwidth_bytes_per_second,
            valid.then_some(2_560_000_000.0)
        );
        assert_eq!(
            scope.remote_memory_bandwidth_bytes_per_second,
            valid.then_some(3_840_000_000.0)
        );
    }
}

#[test]
fn direct_mbm_sweep_span_invalidates_only_the_smaller_snc_domain() {
    let io = FakeMsrs::default();
    let domains = vec![test_domain(vec![0], test_scope()), snc_domain(1, 1)];
    let mut collector = MsrRdtCollector::initialize(capabilities(), domains, &io).unwrap();
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut sweep = [at(0), at(4)].into_iter();
    collector
        .poll_with_clock(
            true,
            || sweep.next().unwrap(),
            || SystemTime::UNIX_EPOCH + Duration::from_millis(4),
        )
        .unwrap();
    assert_eq!(
        collector.next_poll_before(at(14)),
        Some(at(4) + Duration::from_micros(2500))
    );
    // Only 3 ms between endpoints, but up to 7 ms between register reads.
    assert!(poll_at(&mut collector, start, 7, false).is_none());
    assert!(poll_at(&mut collector, start, 10, false).is_none());
    io.counters.set([1, 10, 0]);
    let metrics = poll_at(&mut collector, start, 14, true).unwrap();
    assert_eq!(
        metrics.scopes[0].total_memory_bandwidth_bytes_per_second,
        Some(64000.0)
    );
    assert_eq!(
        metrics.scopes[1].total_memory_bandwidth_bytes_per_second,
        None
    );
    assert_eq!(metrics.scopes[1].l3_occupancy_bytes, Some(32.0));
    io.counters.set([1, 20, 0]);
    let recovered = poll_at(&mut collector, start, 18, true).unwrap();
    assert_eq!(
        recovered.scopes[1].total_memory_bandwidth_bytes_per_second,
        Some(80000.0)
    );
}

#[test]
fn direct_mbm_bounds_polling_without_relaxing_tiny_counter_guards() {
    let start = Instant::now();
    let end = start + Duration::from_secs(3);
    for (width, interval_ms) in [(1, 1), (24, 5), (25, 10), (32, 1000), (64, 1000)] {
        let io = FakeMsrs::default();
        let mut collector = MsrRdtCollector::initialize(
            RdtCapabilities {
                mbm_counter_mask: bit_width_mask(width),
                ..capabilities()
            },
            vec![test_domain(vec![0], test_scope())],
            &io,
        )
        .unwrap();
        assert!(poll_at(&mut collector, start, 0, true).is_none());
        assert_eq!(
            collector.next_poll_before(end),
            Some(start + Duration::from_millis(interval_ms))
        );
        let scope = poll_at(&mut collector, start, interval_ms, true)
            .unwrap()
            .scopes[0];
        assert_eq!(
            scope.total_memory_bandwidth_bytes_per_second,
            (width != 1).then_some(0.0)
        );
        let late = poll_at(&mut collector, start, 3 * interval_ms + 1, true).unwrap();
        assert_eq!(late.scopes[0].total_memory_bandwidth_bytes_per_second, None);
    }
}

#[test]
fn direct_occupancy_only_skips_internal_polls() {
    let io = FakeMsrs::default();
    let mut collector = MsrRdtCollector::initialize(
        RdtCapabilities {
            total_bandwidth: false,
            local_bandwidth: false,
            ..capabilities()
        },
        vec![test_domain(vec![0], test_scope())],
        &io,
    )
    .unwrap();
    let start = Instant::now();
    assert!(poll_at(&mut collector, start, 0, true).is_none());
    assert_eq!(
        collector.next_poll_before(start + Duration::from_secs(10)),
        None
    );
    io.counters.set([1, 0, 0]);
    let scope = poll_at(&mut collector, start, 10000, true).unwrap().scopes[0];
    assert_eq!(scope.l3_occupancy_bytes, Some(64.0));
}

#[test]
fn direct_mbm_accumulates_multiple_revolutions_over_actual_output_window() {
    let io = FakeMsrs::default();
    let mut domain = test_domain(vec![0], test_scope());
    domain.snc_nodes_per_l3_cache = 2;
    let mut collector = MsrRdtCollector::initialize(capabilities(), vec![domain], &io).unwrap();
    let start = Instant::now();
    let end = start + Duration::from_millis(1007);
    assert_eq!(collector.next_poll_before(end), None);
    assert!(poll_at(&mut collector, start, 0, true).is_none());
    let mask = capabilities().mbm_counter_mask;
    let mut polls = 0;
    while let Some(next) = collector.next_poll_before(end) {
        polls += 1;
        let elapsed = Duration::from_micros(2500 * polls);
        assert_eq!(next, start + elapsed);
        io.counters
            .set([0, (polls << 18) & mask, (polls << 17) & mask]);
        assert!(poll_after(&mut collector, start, elapsed, false).is_none());
        assert_eq!(collector.window_start(), Some(SystemTime::UNIX_EPOCH));
    }
    assert_eq!(polls, 402);
    io.counters
        .set([128, (101 << 20) & mask, (101 << 19) & mask]);
    let metrics = poll_at(&mut collector, start, 1007, true).unwrap();
    let scope = metrics.scopes[0];
    assert_eq!(scope.l3_occupancy_bytes, Some(4096.0));
    let total = (101 << 20) as f64 * 32.0 / 1.007;
    assert_eq!(scope.total_memory_bandwidth_bytes_per_second, Some(total));
    assert_eq!(
        scope.local_memory_bandwidth_bytes_per_second,
        Some(total / 2.0)
    );
    assert_eq!(
        scope.remote_memory_bandwidth_bytes_per_second,
        Some(total / 2.0)
    );
    assert_eq!(
        collector.window_start(),
        Some(SystemTime::UNIX_EPOCH + Duration::from_millis(1007))
    );
}

#[test]
fn direct_qm_unavailable_removes_only_affected_series_and_requires_a_new_baseline() {
    let io = FakeMsrs::default();
    let mut collector = MsrRdtCollector::initialize(
        capabilities(),
        vec![test_domain(vec![0], test_scope())],
        &io,
    )
    .unwrap();
    let mut registry = Registry::default();
    let gauges = RdtPrometheusMetrics::register_supported(&mut registry);
    let start = Instant::now();
    assert!(poll_at(&mut collector, start, 0, true).is_none());
    let mut publish = |second: u64, counters| {
        for step in 1..200 {
            assert!(
                poll_at(&mut collector, start, (second - 1) * 1000 + step * 5, false).is_none()
            );
        }
        io.counters.set(counters);
        gauges.update(poll_at(&mut collector, start, second * 1000, true).unwrap());
    };
    publish(1, [64, 5, 2]);
    assert_series(
        &registry,
        0,
        [Some(4096.0), Some(320.0), Some(128.0), Some(192.0)],
    );
    publish(
        2,
        [QM_CTR_UNAVAILABLE_BIT | 64, 15, QM_CTR_UNAVAILABLE_BIT | 2],
    );
    assert_series(&registry, 0, [None, Some(640.0), None, None]);
    publish(3, [128, 25, 10]);
    assert_series(&registry, 0, [Some(8192.0), Some(640.0), None, None]);
    publish(4, [128, 30, 12]);
    assert_series(
        &registry,
        0,
        [Some(8192.0), Some(320.0), Some(128.0), Some(192.0)],
    );
}

#[test]
fn interior_missing_poll_and_delayed_sweep_do_not_publish_partial_bandwidth() {
    let io = FakeMsrs::default();
    let mut collector = MsrRdtCollector::initialize(
        capabilities(),
        vec![test_domain(vec![0], test_scope())],
        &io,
    )
    .unwrap();
    let start = Instant::now();
    io.counters.set([1, capabilities().mbm_counter_mask - 9, 0]);
    assert!(poll_at(&mut collector, start, 0, true).is_none());
    assert!(poll_at(&mut collector, start, 5, false).is_none());
    io.counters.set([1, 10, QM_CTR_UNAVAILABLE_BIT]);
    assert!(poll_at(&mut collector, start, 10, false).is_none());
    io.counters.set([1, 20, 10]);
    assert!(poll_at(&mut collector, start, 15, false).is_none());
    let scope = poll_at(&mut collector, start, 20, true).unwrap().scopes[0];
    assert_eq!(scope.total_memory_bandwidth_bytes_per_second, Some(96000.0));
    assert_eq!(scope.local_memory_bandwidth_bytes_per_second, None);
    assert_eq!(scope.remote_memory_bandwidth_bytes_per_second, None);
    assert!(poll_at(&mut collector, start, 25, false).is_none());
    io.counters.set([1, 30, 15]);
    let scope = poll_at(&mut collector, start, 30, true).unwrap().scopes[0];
    assert_eq!(scope.local_memory_bandwidth_bytes_per_second, Some(32000.0));
    assert!(poll_at(&mut collector, start, 51, false).is_none());
    assert!(poll_at(&mut collector, start, 56, false).is_none());
    let scope = poll_at(&mut collector, start, 61, true).unwrap().scopes[0];
    assert_eq!(scope.l3_occupancy_bytes, Some(64.0));
    assert_eq!(scope.total_memory_bandwidth_bytes_per_second, None);
    assert_eq!(scope.local_memory_bandwidth_bytes_per_second, None);
    assert_eq!(scope.remote_memory_bandwidth_bytes_per_second, None);
    assert!(poll_at(&mut collector, start, 66, false).is_none());
    io.counters.set([1, 40, 16]);
    let scope = poll_at(&mut collector, start, 71, true).unwrap().scopes[0];
    assert_eq!(scope.total_memory_bandwidth_bytes_per_second, Some(64000.0));
    assert_eq!(scope.local_memory_bandwidth_bytes_per_second, Some(6400.0));
}

fn rdt_update(event: Option<MetricEvent>) -> (SampleWindow, RdtScopeMetrics) {
    let Some(MetricEvent::Update(update, window)) = event else {
        panic!("expected RDT update")
    };
    let MetricUpdate::Rdt(metrics) = *update else {
        panic!("expected RDT metrics")
    };
    (window, metrics.scopes[0])
}

#[test]
fn direct_events_share_read_endpoints_and_count_full_revolutions_with_safe_polls() {
    let io = FakeMsrs::default();
    let mut collector = MsrRdtCollector::initialize(
        capabilities(),
        vec![test_domain(vec![0], test_scope())],
        &io,
    )
    .unwrap();
    let start = Instant::now();
    assert!(poll_at(&mut collector, start, 0, true).is_none());
    let mut previous_end = SystemTime::UNIX_EPOCH;
    for ms in [10, 20] {
        // At 100 GiB/s the scheduled poll observes half a revolution. The
        // output counter alone would be indistinguishable from no traffic.
        let at = start + Duration::from_millis(ms);
        let next = collector.next_poll_before(at).unwrap();
        assert_eq!(next, at - Duration::from_millis(5));
        io.counters.set([1, 1 << 23, 0]);
        assert!(poll_after(&mut collector, start, next - start, false).is_none());
        io.counters.set([1, 0, 0]);
        // Wall time can drift from monotonic elapsed time. Advance it again
        // during processing, after the read but before constructing the event.
        let end = previous_end + Duration::from_micros(10_001);
        let mut wall = end;
        let event = RdtTask::sample_event_with(
            &mut collector,
            MsrRdtCollector::window_start,
            |collector| {
                let metrics = collector.poll_with_clock(true, || at, || wall)?;
                wall += Duration::from_millis(2);
                Ok(metrics)
            },
        )
        .unwrap();
        let (window, scope) = rdt_update(event);
        assert_eq!(window.start, previous_end);
        assert_eq!(window.end, end);
        assert_eq!(collector.window_start(), Some(window.end));
        assert!(window.end < wall);
        assert_eq!(
            scope.total_memory_bandwidth_bytes_per_second,
            Some((100_u64 << 30) as f64)
        );
        previous_end = window.end;
    }
}

#[test]
fn resctrl_uses_previous_wall_time_and_full_width_cumulative_bytes() {
    let root = unique_test_dir("resctrl-window");
    let mut collector = test_resctrl_collector(&root);
    let mut baseline = collector.read(&mut unexpected_cpus_list_write).unwrap();
    let wall_start = SystemTime::UNIX_EPOCH + Duration::from_secs(12345);
    baseline.wall_time = wall_start;
    baseline.at -= Duration::from_secs(240);
    let bytes = (1_u64 << 40) + 320;
    let start = baseline.at;
    collector.previous = Some(baseline);
    let mut task = RdtTask::new(
        RdtCollector {
            backend: RdtBackend::Resctrl(collector),
        },
        Duration::from_secs(120),
        mpsc::channel(1).0,
    );
    write_test_resctrl_counters(&root, 0, 4096, bytes + 1000, 628);
    let at = start + Duration::from_secs(120);
    let end = wall_start + Duration::from_millis(120_003);
    let mut wall = end;
    let event = RdtTask::sample_event_with(
        &mut task.collector,
        RdtCollector::window_start,
        |collector| {
            let RdtBackend::Resctrl(collector) = &mut collector.backend else {
                unreachable!()
            };
            let mut current = collector.read(&mut unexpected_cpus_list_write)?;
            current.at = at;
            current.wall_time = wall;
            wall += Duration::from_millis(50);
            collector.observe(current)
        },
    )
    .unwrap();
    let (first, scope) = rdt_update(event);
    assert_eq!(first.start, wall_start);
    assert_eq!(first.end, end);
    assert!(first.end < wall);
    assert_eq!(task.collector.window_start(), Some(first.end));
    assert_eq!(
        scope.total_memory_bandwidth_bytes_per_second,
        Some(bytes as f64 / 120.0)
    );

    write_test_resctrl_counters(&root, 0, 4096, bytes * 2 + 1000, 756);
    let (window, scope) = rdt_update(task.sample_event().unwrap());
    assert_eq!(window.start, first.end);
    let RdtBackend::Resctrl(collector) = &task.collector.backend else {
        unreachable!()
    };
    let endpoint = collector.previous.as_ref().unwrap();
    assert_eq!(window.end, endpoint.wall_time);
    let elapsed = endpoint.at.duration_since(at).as_secs_f64();
    assert_eq!(
        scope.total_memory_bandwidth_bytes_per_second,
        Some(bytes as f64 / elapsed)
    );
    drop(task);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn closed_event_channel_releases_groups_without_waiting_for_the_next_boundary() {
    let root = unique_test_dir("resctrl-channel-close");
    let collector = RdtCollector {
        backend: RdtBackend::Resctrl(test_resctrl_collector(&root)),
    };
    let (events, receiver) = mpsc::channel(1);
    let task = RdtTask::new(collector, Duration::from_secs(3600), events);
    let mut running = Box::pin(task.run());
    // Poll once to enter the long wait, then close the receiver. Neither
    // assertion needs a timer or a wall-clock timeout.
    tokio::select! {
        biased;
        result = &mut running => panic!("unexpected early stop: {result:?}"),
        _ = std::future::ready(()) => {}
    }
    drop(receiver);
    tokio::select! {
        biased;
        result = &mut running => result.unwrap(),
        _ = std::future::ready(()) => panic!("RDT still waiting after receiver closed"),
    }
    assert_eq!(
        std::fs::read_dir(root.join("mon_groups")).unwrap().count(),
        0
    );
    std::fs::remove_dir_all(root).unwrap();
}

fn snc_domain(cpu: u32, package: u32) -> RdtDomain {
    let mut domain = test_domain(
        vec![cpu],
        RdtScope {
            cpu,
            package_id: package,
            ..test_scope()
        },
    );
    domain.rmid = cpu + 1;
    domain.physical_rmid = cpu + 1;
    domain.snc_nodes_per_l3_cache = 2;
    domain
}

#[test]
fn direct_rmid_limits_are_inclusive_and_snc_uses_the_smaller_range() {
    for (processor, l3, mask) in [(1023, 255, 1023), (255, 255, 255), (255, 1023, 255)] {
        let caps = capabilities_with_limits(processor, l3).unwrap();
        assert_eq!(caps.max_l3_rmid, 255);
        assert_eq!(caps.association_mask, mask);
        assert_eq!(physical_rmid(255, 0, 1, caps.max_l3_rmid), Some(255));
        assert_eq!(physical_rmid(256, 0, 1, caps.max_l3_rmid), None);
        assert_eq!(physical_rmid(127, 1, 2, caps.max_l3_rmid), Some(255));
        assert_eq!(physical_rmid(128, 1, 2, caps.max_l3_rmid), None);
    }
    let caps = capabilities_with_limits(u32::MAX, u32::MAX).unwrap();
    assert_eq!(caps.association_mask, u64::from(u32::MAX));
    assert_eq!(
        physical_rmid(u32::MAX, 0, 1, caps.max_l3_rmid),
        Some(u32::MAX)
    );
    assert!(capabilities_with_limits(0, 255).is_none());
    assert!(capabilities_with_limits(1023, 0).is_none());
}

#[test]
fn direct_rmid_assignment_preserves_bits_outside_the_processor_field() {
    for l3 in [255, 1023] {
        let caps = capabilities_with_limits(255, l3).unwrap();
        let io = FakeMsrs::default();
        let original = 0x8000_0005_0000_0100;
        io.set(0, IA32_PQR_ASSOC, original);
        let domain = test_domain(vec![0, 1], test_scope());
        let mut collector = MsrRdtCollector::initialize(caps, vec![domain], &io).unwrap();
        assert_eq!(io.get(0, IA32_PQR_ASSOC), original | 1);
        assert!(collector.poll(true).unwrap().is_none());
        let changed_cos = (7 << 32) | 1;
        io.set(1, IA32_PQR_ASSOC, changed_cos);
        io.writes.borrow_mut().clear();
        drop(collector);
        assert_eq!(*io.writes.borrow(), vec![(0, IA32_PQR_ASSOC, original)]);
        assert_eq!(io.get(1, IA32_PQR_ASSOC), changed_cos);
    }
}

#[test]
fn direct_rmid_scan_rejects_high_and_invalid_associations_before_any_write() {
    // 768 is outside the reported maximum of 512 but still in its 10-bit field.
    for (cpu, processor, live) in [(0, 1023, 256), (1, 1023, 256), (1, 512, 768)] {
        let caps = capabilities_with_limits(processor, 255).unwrap();
        let io = FakeMsrs::default();
        let original = (5 << 32) | live;
        io.set(cpu, IA32_PQR_ASSOC, original);
        io.set(0, MSR_RMID_SNC_CONFIG, 5);
        let domains = vec![snc_domain(0, 0), snc_domain(1, 0)];
        let error = MsrRdtCollector::initialize(caps, domains, &io).unwrap_err();
        assert!(
            error.contains(&format!("package 0 CPU {cpu} has RMID {live}")),
            "{error}"
        );
        assert!(error.contains("owner"), "{error}");
        assert!(io.writes.borrow().is_empty());
        assert_eq!(io.get(cpu, IA32_PQR_ASSOC), original);
    }
}

#[test]
fn direct_rmid_recheck_rolls_back_only_our_writes_on_a_late_conflict() {
    let caps = capabilities_with_limits(1023, 255).unwrap();
    let io = FakeMsrs::default();
    let original = 0x8000_0005_0000_0400;
    let foreign = (7 << 32) | 256;
    io.set(0, IA32_PQR_ASSOC, original);
    io.set(0, MSR_RMID_SNC_CONFIG, 5);
    io.association_after_scan.set(Some((1, foreign)));
    let domains = vec![snc_domain(0, 0), snc_domain(1, 0)];
    let error = MsrRdtCollector::initialize(caps, domains, &io).unwrap_err();
    assert!(
        error.contains("cannot assign CPU 1 RMID 2: found RMID 256"),
        "{error}"
    );
    assert_eq!(io.get(1, IA32_PQR_ASSOC), foreign);
    assert_eq!(
        *io.writes.borrow(),
        vec![
            (0, MSR_RMID_SNC_CONFIG, 4),
            (0, IA32_PQR_ASSOC, original | 1),
            (0, IA32_PQR_ASSOC, original),
            (0, MSR_RMID_SNC_CONFIG, 5),
        ]
    );
}

#[test]
fn direct_rmid_poll_and_cleanup_preserve_a_change_above_the_l3_limit() {
    let caps = capabilities_with_limits(1023, 255).unwrap();
    let io = FakeMsrs::default();
    let clos = 0x8000_0005_0000_0000;
    io.set(0, IA32_PQR_ASSOC, clos);
    let domain = test_domain(vec![0, 1], test_scope());
    let mut collector = MsrRdtCollector::initialize(caps, vec![domain], &io).unwrap();
    assert_eq!(io.get(0, IA32_PQR_ASSOC), clos | 1);
    assert!(collector.poll(true).unwrap().is_none());
    io.writes.borrow_mut().clear();
    io.set(0, IA32_PQR_ASSOC, clos | 257);
    let error = collector.poll(false).unwrap_err();
    assert!(error.contains("CPU 0 has RMID 257 (expected 1)"), "{error}");
    drop(collector);
    assert_eq!(io.get(0, IA32_PQR_ASSOC), clos | 257);
    assert_eq!(*io.writes.borrow(), vec![(1, IA32_PQR_ASSOC, 0)]);
}

#[test]
fn reports_all_existing_rmids_before_any_snc_or_association_write() {
    let io = FakeMsrs::default();
    io.set(0, MSR_RMID_SNC_CONFIG, 5);
    io.unreadable.set(Some((0, IA32_PQR_ASSOC)));
    io.set(1, IA32_PQR_ASSOC, 2);
    io.set(2, IA32_PQR_ASSOC, 17);
    let domains = vec![snc_domain(0, 0), snc_domain(1, 0), snc_domain(2, 1)];
    let error = MsrRdtCollector::initialize(capabilities(), domains, &io).unwrap_err();
    assert!(
        error.contains("CPU 0 RMID read failed: injected read failure"),
        "{error}"
    );
    assert!(error.contains("CPU 1 has RMID 2"), "{error}");
    assert!(error.contains("CPU 2 has RMID 17"), "{error}");
    assert!(error.contains("owner"), "{error}");
    assert!(io.writes.borrow().is_empty());
}

#[test]
fn rollback_restores_only_successful_writes_and_preserves_all_errors() {
    let io = FakeMsrs::default();
    let clos = 5 << 32;
    io.set(0, IA32_PQR_ASSOC, clos);
    io.set(0, MSR_RMID_SNC_CONFIG, 5);
    io.failures.borrow_mut().insert((2, IA32_PQR_ASSOC, 3));
    io.failures.borrow_mut().insert((1, IA32_PQR_ASSOC, 0));
    let domains = vec![snc_domain(0, 0), snc_domain(1, 0), snc_domain(2, 1)];
    let error = MsrRdtCollector::initialize(capabilities(), domains, &io).unwrap_err();
    assert!(error.contains("failed to assign CPU 2 RMID 3"), "{error}");
    assert!(error.contains("cleanup failed for CPU 1 RMID 2"), "{error}");
    assert_eq!(
        error.matches("injected write failure").count(),
        2,
        "{error}"
    );
    assert_eq!(io.get(0, IA32_PQR_ASSOC), clos);
    assert_eq!(io.get(0, MSR_RMID_SNC_CONFIG), 5);
    assert!(!io.writes.borrow().contains(&(2, IA32_PQR_ASSOC, 0)));
    assert!(
        !io.writes
            .borrow()
            .iter()
            .any(|&(cpu, reg, _)| cpu == 2 && reg == MSR_RMID_SNC_CONFIG)
    );
}

#[test]
fn rollback_restores_earlier_package_on_snc_failure() {
    let io = FakeMsrs::default();
    io.set(0, MSR_RMID_SNC_CONFIG, 5);
    io.set(1, MSR_RMID_SNC_CONFIG, 7);
    io.failures.borrow_mut().insert((1, MSR_RMID_SNC_CONFIG, 6));
    let domains = vec![snc_domain(0, 0), snc_domain(1, 1)];
    let error = MsrRdtCollector::initialize(capabilities(), domains, &io).unwrap_err();
    assert!(error.contains("package 1 CPU 1"), "{error}");
    assert_eq!(
        *io.writes.borrow(),
        vec![
            (0, MSR_RMID_SNC_CONFIG, 4),
            (1, MSR_RMID_SNC_CONFIG, 6),
            (0, MSR_RMID_SNC_CONFIG, 5)
        ]
    );
}

#[test]
fn polling_and_drop_preserve_reassigned_rmids_changed_snc_and_kernel_ownership() {
    let io = FakeMsrs::default();
    io.set(0, MSR_RMID_SNC_CONFIG, 5);
    let mut collector = MsrRdtCollector::initialize(
        capabilities(),
        vec![snc_domain(0, 0), snc_domain(1, 0)],
        &io,
    )
    .unwrap();
    io.set(0, MSR_RMID_SNC_CONFIG, 8);
    io.set(1, IA32_PQR_ASSOC, 23);
    io.writes.borrow_mut().clear();
    let error = collector.poll(true).unwrap_err();
    assert!(error.contains("CPU 1 has RMID 23"), "{error}");
    drop(collector);
    assert_eq!(*io.writes.borrow(), vec![(0, IA32_PQR_ASSOC, 0)]);
    assert_eq!(io.get(1, IA32_PQR_ASSOC), 23);
    assert_eq!(io.get(0, MSR_RMID_SNC_CONFIG), 8);

    let mut collector =
        MsrRdtCollector::initialize(capabilities(), vec![snc_domain(0, 0)], &io).unwrap();
    io.mounted.set(true);
    io.writes.borrow_mut().clear();
    let error = collector.poll(true).unwrap_err();
    assert!(error.contains("resctrl mounted"), "{error}");
    assert!(error.contains("CPU 0 RMID 1"), "{error}");
    io.mounted.set(false);
    drop(collector);
    assert!(io.writes.borrow().is_empty());
}

#[test]
fn restores_selector_on_counter_error_and_association_and_snc_on_drop() {
    let io = FakeMsrs::default();
    io.set(0, MSR_RMID_SNC_CONFIG, 5);
    io.set(0, IA32_QM_EVTSEL, 7);
    io.set(0, IA32_PQR_ASSOC, 3 << 32);
    let mut collector =
        MsrRdtCollector::initialize(capabilities(), vec![snc_domain(0, 0)], &io).unwrap();
    io.counters.set([0, QM_CTR_ERROR_BIT, 0]);
    assert!(
        collector
            .poll(true)
            .unwrap_err()
            .contains("unsupported event")
    );
    assert_eq!(io.get(0, IA32_QM_EVTSEL), 7);
    drop(collector);
    assert_eq!(io.get(0, IA32_PQR_ASSOC), 3 << 32);
    assert_eq!(io.get(0, MSR_RMID_SNC_CONFIG), 5);
}

fn resctrl_setup(name: &str) -> (PathBuf, Vec<RdtDomain>, ResctrlMonitorFeatures) {
    let root = unique_test_dir(name);
    std::fs::create_dir_all(root.join("mon_groups")).unwrap();
    std::fs::create_dir_all(root.join("mon_data/mon_L3_00")).unwrap();
    std::fs::write(root.join("cpus_list"), "0-2\n").unwrap();
    let domains = (0..3)
        .map(|cpu| {
            test_domain(
                vec![cpu],
                RdtScope {
                    cpu,
                    core_id: cpu,
                    ..test_scope()
                },
            )
        })
        .collect();
    (
        root,
        domains,
        ResctrlMonitorFeatures::parse("llc_occupancy\n"),
    )
}

// Include directories and inodes so an empty new group or a replaced file also fails the check.
fn resctrl_snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, Option<Vec<u8>>)> {
    let mut tree = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let metadata = entry.metadata().unwrap();
        let contents = if metadata.is_dir() {
            tree.extend(resctrl_snapshot(&path));
            None
        } else {
            Some(std::fs::read(&path).unwrap())
        };
        tree.insert(path, (metadata.ino(), contents));
    }
    tree
}

fn rejected_restart(
    root: &Path,
    domains: &[RdtDomain],
    features: &ResctrlMonitorFeatures,
) -> String {
    let before = resctrl_snapshot(root);
    let error = create_resctrl_monitor_groups_with_l3_domain_mapper(
        root,
        domains,
        features,
        test_first_l3_domain_for_cpus,
    )
    .unwrap_err();
    assert_eq!(resctrl_snapshot(root), before);
    assert!(error.contains(RESCTRL_RECOVERY), "{error}");
    error
}

#[test]
fn resctrl_restart_checks_non_utf8_control_and_monitor_tasks_separately() {
    let (root, domains, features) = resctrl_setup("resctrl-byte-tasks");
    let control = root.join(OsString::from_vec(b"latency-\xff".to_vec()));
    let monitor = control
        .join("mon_groups")
        .join(OsString::from_vec(b"worker-\xfe".to_vec()));
    std::fs::create_dir_all(&monitor).unwrap();
    for group in [&control, &monitor] {
        std::fs::write(group.join("cpus_list"), "\n").unwrap();
        std::fs::write(group.join("tasks"), "\n").unwrap();
    }
    for (group, kind, escaped) in [
        (&control, "control", r"latency-\xff"),
        (&monitor, "monitor", r"latency-\xff/mon_groups/worker-\xfe"),
    ] {
        std::fs::write(group.join("tasks"), "123\n").unwrap();
        let error = rejected_restart(&root, &domains, &features);
        assert!(error.contains(&format!("{kind} group")), "{error}");
        assert!(error.contains(escaped), "{error}");
        assert!(error.contains("task RMIDs"), "{error}");
        assert!(error.contains("CPUs 0-2"), "{error}");
        std::fs::write(group.join("tasks"), "\n").unwrap();
    }
    std::fs::write(monitor.join("cpus_list"), "invalid\n").unwrap();
    let error = rejected_restart(&root, &domains, &features);
    assert!(
        error.contains(r"latency-\xff/mon_groups/worker-\xfe/cpus_list"),
        "{error}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_restart_distinguishes_non_utf8_cpu_owners_and_rolls_back_under_the_control() {
    let (root, domains, features) = resctrl_setup("resctrl-byte-cpus");
    let control = root.join(OsString::from_vec(b"latency-\xff".to_vec()));
    let monitors = control.join("mon_groups");
    std::fs::create_dir_all(&monitors).unwrap();
    std::fs::write(root.join("cpus_list"), "\n").unwrap();
    std::fs::write(control.join("cpus_list"), "0-2\n").unwrap();
    for (byte, cpu) in [(0xfe, "1\n"), (0xff, "2\n")] {
        let peer = monitors.join(OsString::from_vec(vec![b'p', byte]));
        std::fs::create_dir(&peer).unwrap();
        std::fs::write(peer.join("cpus_list"), cpu).unwrap();
    }
    let error = rejected_restart(&root, &domains[1..], &features);
    for context in [
        r"latency-\xff/mon_groups/p\xfe (holds CPUs [1])",
        r"latency-\xff/mon_groups/p\xff (holds CPUs [2])",
    ] {
        assert!(error.contains(context), "{error}");
    }

    // A peer claims CPU 0 after discovery, before the new group can assign it.
    let peer = monitors.join(OsString::from_vec(vec![b'p', 0xfd]));
    let mut before_assignment = None;
    let error = create_resctrl_monitor_groups_with_l3_domain_mapper(
        &root,
        &domains,
        &features,
        |cpus, available| {
            assert_eq!(cpus, [0]);
            std::fs::create_dir(&peer).unwrap();
            std::fs::write(peer.join("cpus_list"), "0\n").unwrap();
            before_assignment = Some(resctrl_snapshot(&root));
            test_first_l3_domain_for_cpus(cpus, available)
        },
    )
    .unwrap_err();
    assert!(
        error.contains(r"latency-\xff/mon_groups/p\xfd holds CPUs [0]"),
        "{error}"
    );
    assert!(error.contains(RESCTRL_RECOVERY), "{error}");
    assert_eq!(resctrl_snapshot(&root), before_assignment.unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_restart_counts_empty_non_utf8_controls_without_claiming_them() {
    let (root, domains, mut features) = resctrl_setup("resctrl-byte-empty");
    let control = root.join(OsString::from_vec(b"idle-\xff".to_vec()));
    std::fs::create_dir_all(control.join("mon_groups")).unwrap();
    std::fs::write(control.join("cpus_list"), "\n").unwrap();
    features.num_rmids = 2;
    let error = rejected_restart(&root, &domains, &features);
    assert!(error.contains("no free monitor RMIDs"), "{error}");
    assert!(error.contains(r"idle-\xff"), "{error}");

    features.num_rmids = 3;
    let before = resctrl_snapshot(&root);
    let groups = create_resctrl_monitor_groups_with_l3_domain_mapper(
        &root,
        &domains,
        &features,
        test_first_l3_domain_for_cpus,
    )
    .unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].path, root.join("mon_groups/ocellus-p0-c0-cpu0"));
    cleanup_resctrl_monitor_groups(&groups).unwrap();
    assert_eq!(resctrl_snapshot(&root), before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_restart_reserves_info_only_at_the_root() {
    let (root, domains, mut features) = resctrl_setup("resctrl-reserved");
    let control = root.join("tenant/info");
    let monitor = control.join("mon_groups/info");
    std::fs::create_dir_all(&monitor).unwrap();
    std::fs::write(root.join("tasks"), "1\n").unwrap();
    std::fs::write(root.join("tenant/cpus_list"), "\n").unwrap();
    std::fs::write(control.join("cpus_list"), "0\n").unwrap();
    std::fs::write(monitor.join("cpus_list"), "\n").unwrap();
    for reserved in [
        "info",
        "mon_data",
        "tenant/mon_data",
        "tenant/info/mon_groups",
    ] {
        let path = root.join(reserved);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("cpus_list"), "0\n").unwrap();
        std::fs::write(path.join("tasks"), "321\n").unwrap();
    }
    for group in [&control, &monitor] {
        std::fs::write(group.join("tasks"), "123\n").unwrap();
        let error = rejected_restart(&root, &domains, &features);
        assert!(
            error.contains(&format!("{} has task assignments", group.display())),
            "{error}"
        );
        assert_eq!(error.matches("has task assignments").count(), 1, "{error}");
        std::fs::write(group.join("tasks"), "\n").unwrap();
    }
    // Root, tenant, tenant/info and its monitor consume exactly four RMIDs.
    features.num_rmids = 4;
    let error = rejected_restart(&root, &domains, &features);
    assert!(error.contains("no free monitor RMIDs"), "{error}");
    assert!(error.contains("tenant/info/mon_groups/info"), "{error}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_reports_task_and_cpu_conflicts_together_and_preserves_them_on_partial_success() {
    let (root, domains, features) = resctrl_setup("resctrl-conflicts");
    let residual = root.join("mon_groups/ocellus-p0-c0-cpu0");
    let other = root.join("mon_groups/other");
    let control = root.join("latency");
    for (path, cpu) in [(&residual, "0\n"), (&other, "1\n"), (&control, "\n")] {
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join("cpus_list"), cpu).unwrap();
    }
    std::fs::write(residual.join("tasks"), "456\n").unwrap();
    std::fs::write(control.join("tasks"), "123\n").unwrap();
    let create = || {
        create_resctrl_monitor_groups_with_l3_domain_mapper(
            &root,
            &domains,
            &features,
            test_first_l3_domain_for_cpus,
        )
    };
    let error = create().unwrap_err();
    for context in [
        "latency",
        "ocellus-p0-c0-cpu0",
        "mon_groups/other",
        "CPUs 0-2",
        "task assignments",
        "owner",
    ] {
        assert!(error.contains(context), "{error}");
    }
    assert_eq!(
        std::fs::read_to_string(residual.join("tasks")).unwrap(),
        "456\n"
    );
    assert_eq!(
        std::fs::read_to_string(control.join("tasks")).unwrap(),
        "123\n"
    );
    std::fs::write(residual.join("tasks"), "\n").unwrap();
    std::fs::write(control.join("tasks"), "\n").unwrap();
    let groups = create().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].cpus, vec![2]);
    let owned = groups[0].path.clone();
    drop(ResctrlRdtCollector {
        features,
        groups,
        previous: None,
    });
    assert!(!owned.exists());
    assert_eq!(
        std::fs::read_to_string(residual.join("cpus_list")).unwrap(),
        "0\n"
    );
    assert_eq!(
        std::fs::read_to_string(other.join("cpus_list")).unwrap(),
        "1\n"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_rollback_reports_original_error_and_preserves_a_new_task_owner() {
    let (root, domains, features) = resctrl_setup("resctrl-rollback");
    let first = root.join("mon_groups/ocellus-p0-c0-cpu0");
    let second = root.join("mon_groups/ocellus-p0-c1-cpu1");
    let error = create_resctrl_monitor_groups_with_l3_domain_mapper(
        &root,
        &domains,
        &features,
        |cpus, available| {
            if cpus == [2] {
                std::fs::write(first.join("tasks"), "123\n").unwrap();
                return Err("injected mapping failure".into());
            }
            test_first_l3_domain_for_cpus(cpus, available)
        },
    )
    .unwrap_err();
    for context in [
        "injected mapping failure",
        "CPUs 2",
        "cleanup failed",
        "task assignments=true",
        "ocellus-p0-c0-cpu0",
        "owner",
    ] {
        assert!(error.contains(context), "{error}");
    }
    assert_eq!(
        std::fs::read_to_string(first.join("tasks")).unwrap(),
        "123\n"
    );
    assert!(!second.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_checks_for_assignments_that_appear_during_setup_and_before_rejoin() {
    let (root, domains, features) = resctrl_setup("resctrl-setup-race");
    let peer = root.join("mon_groups/peer");
    let error = create_resctrl_monitor_groups_with_l3_domain_mapper(
        &root,
        &domains,
        &features,
        |cpus, available| {
            if cpus == [1] {
                std::fs::create_dir(&peer).unwrap();
                std::fs::write(peer.join("cpus_list"), "1\n").unwrap();
            }
            test_first_l3_domain_for_cpus(cpus, available)
        },
    )
    .unwrap_err();
    assert!(error.contains("peer holds CPUs [1]"), "{error}");
    assert!(!root.join("mon_groups/ocellus-p0-c0-cpu0").exists());
    assert!(!root.join("mon_groups/ocellus-p0-c1-cpu1").exists());
    let mut collector = test_resctrl_collector(&root);
    std::fs::write(collector.groups[1].path.join("cpus_list"), "\n").unwrap();
    let reading = collector.read(&mut unexpected_cpus_list_write).unwrap();
    assert_eq!(reading.unavailable_scopes, vec![collector.groups[1].scope]);
    drop(collector);
    assert_eq!(
        std::fs::read_to_string(peer.join("cpus_list")).unwrap(),
        "1\n"
    );
    std::fs::remove_dir_all(root).unwrap();
}

fn assert_mount_locked(root: &Path) {
    assert!(matches!(
        File::open(root).unwrap().try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
}

#[test]
fn resctrl_mount_contention_prevents_discovery_rejoin_and_cleanup() {
    let (root, domains, features) = resctrl_setup("resctrl-flock");
    let competing_writer = File::open(&root).unwrap();
    competing_writer.try_lock().unwrap();
    // The fixture has no feature files. Even feature discovery must wait.
    let error = ResctrlRdtCollector::new(root.clone()).unwrap_err();
    assert!(error.contains("flock"), "{error}");
    let error = rejected_restart(&root, &domains, &features);
    for context in ["flock", "competing writers", root.to_str().unwrap()] {
        assert!(error.contains(context), "{error}");
    }
    let mut collector = test_resctrl_collector(&root);
    let cpus = collector.groups[0].path.join("cpus_list");
    std::fs::write(&cpus, "\n").unwrap();
    let before = resctrl_snapshot(&root);
    let error = collector.read(&mut unexpected_cpus_list_write).unwrap_err();
    assert!(error.contains("rejoin CPUs 0"), "{error}");
    assert!(error.contains("flock"), "{error}");
    let error = cleanup_resctrl_monitor_groups(&collector.groups).unwrap_err();
    for context in ["cleanup failed", "flock", "cpu0", "cpu1", RESCTRL_RECOVERY] {
        assert!(error.contains(context), "{error}");
    }
    assert_eq!(resctrl_snapshot(&root), before);
    drop(competing_writer);
    collector
        .sample_with_cpus_list_writer(|file, value| {
            assert_mount_locked(&root);
            write_cpu_list(file, value)
        })
        .unwrap();
    assert_eq!(std::fs::read_to_string(cpus).unwrap(), "0\n");
    drop(collector);
    assert_eq!(
        std::fs::read_dir(root.join("mon_groups")).unwrap().count(),
        0
    );
    File::open(&root).unwrap().try_lock().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

fn empty_monitor(path: &Path) {
    std::fs::create_dir(path).unwrap();
    std::fs::write(path.join("cpus_list"), "\n").unwrap();
    std::fs::write(path.join("tasks"), "\n").unwrap();
}

#[test]
fn resctrl_rejects_empty_replacement_between_mkdir_and_first_open_and_rolls_back() {
    let (root, domains, features) = resctrl_setup("resctrl-before-pin");
    let control = root.join(OsString::from_vec(b"tenant-\xff".to_vec()));
    let parent = control.join("mon_groups");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::write(root.join("cpus_list"), "\n").unwrap();
    std::fs::write(control.join("cpus_list"), "0-2\n").unwrap();
    let first = parent.join(resctrl_monitor_group_name(&domains[0]));
    let second = parent.join(resctrl_monitor_group_name(&domains[1]));
    let replacement = Cell::new(0);
    let swap = |path: &Path| {
        assert_mount_locked(&root);
        if path == second {
            let old = File::open(path).unwrap();
            std::fs::remove_dir(path).unwrap();
            std::fs::create_dir(path).unwrap();
            let new = File::open(path).unwrap();
            let original = old.metadata().unwrap();
            new.set_modified(original.modified().unwrap()).unwrap();
            let current = new.metadata().unwrap();
            assert_eq!(original.modified().unwrap(), current.modified().unwrap());
            assert_eq!(original.mode(), current.mode());
            assert_ne!(original.ino(), current.ino());
            replacement.set(current.ino());
        }
    };
    let rollback = |path: &Path| {
        assert_mount_locked(&root);
        assert_eq!(path, first);
        assert_eq!(
            std::fs::read_to_string(path.join("cpus_list")).unwrap(),
            "0\n"
        );
    };
    let mut lock = ResctrlLock::acquire(&root).unwrap();
    lock.after_mkdir = &swap;
    lock.before_remove = &rollback;
    let error = create_resctrl_monitor_groups(&lock, &domains, &features, |cpus, available| {
        assert_mount_locked(&root);
        test_first_l3_domain_for_cpus(cpus, available)
    })
    .unwrap_err();
    for context in [
        r"tenant-\xff/mon_groups/ocellus-p0-c1-cpu1",
        "CPUs 1",
        "ambiguous",
        "inotify",
        RESCTRL_RECOVERY,
    ] {
        assert!(error.contains(context), "{error}");
    }
    assert!(!first.exists());
    assert_eq!(second.metadata().unwrap().ino(), replacement.get());
    assert_eq!(std::fs::read_dir(&second).unwrap().count(), 0);
    drop(lock);
    File::open(&root).unwrap().try_lock().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_missing_creation_event_or_failed_first_open_never_grants_ownership() {
    let (root, domains, features) = resctrl_setup("resctrl-no-evidence");
    let path = root.join("mon_groups/ocellus-p0-c0-cpu0");
    empty_monitor(&path);
    let mut lock = ResctrlLock::acquire(&root).unwrap();
    let late_watch = lock.watch_parent(&path).unwrap();
    let error = late_watch.pin_created(&path).unwrap_err();
    assert!(error.contains("missing inotify event"), "{error}");
    let before = resctrl_snapshot(&path);
    lock.after_mkdir = &|path| std::fs::remove_dir(path).unwrap();
    let error = create_resctrl_monitor_groups(
        &lock,
        &domains[1..],
        &features,
        test_first_l3_domain_for_cpus,
    )
    .unwrap_err();
    assert!(error.contains("cannot verify newly created"), "{error}");
    assert!(error.contains("ocellus-p0-c1-cpu1"), "{error}");
    assert!(error.contains(RESCTRL_RECOVERY), "{error}");
    assert_eq!(resctrl_snapshot(&path), before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_assignment_preserves_new_owners_and_releases_verified_groups_on_failure() {
    for change in ["replace", "cpus", "tasks", "parent"] {
        let (root, domains, features) = resctrl_setup("resctrl-before-assign");
        let first = root.join("mon_groups/ocellus-p0-c0-cpu0");
        let second = root.join("mon_groups/ocellus-p0-c1-cpu1");
        let before = RefCell::new(BTreeMap::new());
        let inject = |path: &Path| {
            assert_mount_locked(&root);
            if path == second {
                match change {
                    "replace" => {
                        std::fs::remove_dir_all(path).unwrap();
                        empty_monitor(path);
                    }
                    "cpus" => std::fs::write(path.join("cpus_list"), "1\n").unwrap(),
                    "tasks" => std::fs::write(path.join("tasks"), "123\n").unwrap(),
                    "parent" => std::fs::write(root.join("cpus_list"), "0,2\n").unwrap(),
                    _ => unreachable!(),
                }
                before.replace(resctrl_snapshot(path));
            }
        };
        let mut lock = ResctrlLock::acquire(&root).unwrap();
        lock.before_assign = &inject;
        let error = create_resctrl_monitor_groups(
            &lock,
            &domains,
            &features,
            test_first_l3_domain_for_cpus,
        )
        .unwrap_err();
        assert!(error.contains("ocellus-p0-c1-cpu1"), "{error}");
        assert!(error.contains(RESCTRL_RECOVERY), "{error}");
        assert!(!first.exists());
        if change == "parent" {
            assert!(error.contains("holds CPUs [0, 2]"), "{error}");
            assert!(!second.exists());
        } else {
            assert!(error.contains("cleanup failed"), "{error}");
            assert_eq!(resctrl_snapshot(&second), before.into_inner());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn resctrl_rejoin_and_counter_io_stay_on_pinned_group_when_name_changes() {
    let root = unique_test_dir("resctrl-pinned-io");
    let mut collector = test_resctrl_collector(&root);
    let path = collector.groups[0].path.clone();
    let moved = root.join("moved");
    std::fs::write(path.join("cpus_list"), "\n").unwrap();
    let error = collector
        .sample_with_cpus_list_writer(|file, cpus| {
            assert_mount_locked(&root);
            std::fs::rename(&path, &moved).unwrap();
            empty_monitor(&path);
            std::fs::create_dir_all(path.join("mon_data/mon_L3_00")).unwrap();
            write_test_resctrl_counters(&root, 0, 999, 21, 12);
            write_cpu_list(file, cpus)
        })
        .unwrap_err();
    assert!(error.contains("replaced"), "{error}");
    assert_eq!(
        std::fs::read_to_string(moved.join("cpus_list")).unwrap(),
        "0\n"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("cpus_list")).unwrap(),
        "\n"
    );
    let group = &collector.groups[0];
    assert_eq!(group.read_file(Path::new("cpus_list")).unwrap(), "0\n");
    assert_eq!(
        sum_resctrl_counters(group, RESCTRL_L3_OCCUPANCY),
        Ok(Some(4096))
    );
    let before = resctrl_snapshot(&path);
    drop(collector);
    assert_eq!(resctrl_snapshot(&path), before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_cleanup_rechecks_empty_identity_and_detects_reuse_after_rmdir() {
    let (root, domains, features) = resctrl_setup("resctrl-late-replacement");
    let groups = create_resctrl_monitor_groups_with_l3_domain_mapper(
        &root,
        &domains,
        &features,
        test_first_l3_domain_for_cpus,
    )
    .unwrap();
    let first = &groups[0].path;
    let second = &groups[1].path;
    std::fs::write(first.join("cpus_list"), "\n").unwrap();
    let replacements = RefCell::new(BTreeMap::new());
    let replace = |path: &Path| {
        assert_mount_locked(&root);
        empty_monitor(path);
        replacements
            .borrow_mut()
            .insert(path.to_owned(), resctrl_snapshot(path));
    };
    let before = |path: &Path| {
        if path == first {
            // Same empty tasks and CPU list as the inspected group.
            std::fs::remove_dir_all(path).unwrap();
            replace(path);
        }
    };
    let after = |path: &Path| {
        if path == second {
            replace(path);
        }
    };
    let mut lock = ResctrlLock::acquire(&root).unwrap();
    lock.before_remove = &before;
    lock.after_remove = &after;
    let error = lock.cleanup(&groups).unwrap_err();
    for context in ["replaced", "name may have been reused", "cpu0", "cpu1"] {
        assert!(error.contains(context), "{error}");
    }
    for group in &groups[..2] {
        assert_ne!(
            group.directory.metadata().unwrap().ino(),
            group.path.metadata().unwrap().ino()
        );
        assert_eq!(
            resctrl_snapshot(&group.path),
            replacements.borrow()[&group.path]
        );
    }
    assert!(!groups[2].path.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_rollback_checks_the_final_unlink_operand_and_never_recurses_on_failure() {
    let (root, domains, features) = resctrl_setup("resctrl-last-inspection");
    let first = root.join("mon_groups/ocellus-p0-c0-cpu0");
    let second = root.join("mon_groups/ocellus-p0-c1-cpu1");
    let replacement = Cell::new(0);
    let change = |path: &Path| {
        assert_mount_locked(&root);
        // The last CPU and task checks have passed and the simulated
        // kernel files have gone. Both directories are now empty.
        if path == first {
            std::fs::remove_dir(path).unwrap();
            std::fs::create_dir(path).unwrap();
            replacement.set(path.metadata().unwrap().ino());
        } else {
            std::fs::write(path.join("unexpected"), "preserve").unwrap();
        }
    };
    let mut lock = ResctrlLock::acquire(&root).unwrap();
    lock.before_unlink = &change;
    let error = create_resctrl_monitor_groups(&lock, &domains, &features, |cpus, available| {
        if cpus == [2] {
            return Err("injected map failure".into());
        }
        test_first_l3_domain_for_cpus(cpus, available)
    })
    .unwrap_err();
    for context in [
        "injected map failure",
        "cleanup failed",
        "replaced before removal",
        "ENOTEMPTY",
        "cpu0",
        "cpu1",
        RESCTRL_RECOVERY,
    ] {
        assert!(error.contains(context), "{error}");
    }
    assert_eq!(first.metadata().unwrap().ino(), replacement.get());
    assert_eq!(std::fs::read_dir(&first).unwrap().count(), 0);
    assert_eq!(
        std::fs::read_to_string(second.join("unexpected")).unwrap(),
        "preserve"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_cleanup_rechecks_assignments_and_reports_missing_evidence() {
    let (root, domains, features) = resctrl_setup("resctrl-late-assignment");
    let groups = create_resctrl_monitor_groups_with_l3_domain_mapper(
        &root,
        &domains,
        &features,
        test_first_l3_domain_for_cpus,
    )
    .unwrap();
    let change = |path: &Path| {
        if path == groups[0].path {
            std::fs::write(path.join("tasks"), "123\n").unwrap();
        } else if path == groups[1].path {
            std::fs::write(path.join("cpus_list"), "\n").unwrap();
        } else {
            std::fs::remove_file(path.join("tasks")).unwrap();
        }
    };
    let mut lock = ResctrlLock::acquire(&root).unwrap();
    lock.before_remove = &change;
    let error = lock.cleanup(&groups).unwrap_err();
    for context in [
        "task assignments=true",
        "CPU assignment changed",
        "cpu2/tasks",
    ] {
        assert!(error.contains(context), "{error}");
    }
    assert_eq!(
        std::fs::read_to_string(groups[0].path.join("tasks")).unwrap(),
        "123\n"
    );
    assert_eq!(
        std::fs::read_to_string(groups[1].path.join("cpus_list")).unwrap(),
        "\n"
    );
    assert!(groups[2].path.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resctrl_never_rewrites_or_removes_replaced_groups_or_unexpected_cpus() {
    let root = unique_test_dir("resctrl-replacement");
    let mut collector = test_resctrl_collector(&root);
    let first = collector.groups[0].path.clone();
    let second = collector.groups[1].path.clone();
    std::fs::remove_dir_all(&first).unwrap();
    std::fs::create_dir(&first).unwrap();
    std::fs::write(first.join("cpus_list"), "0\n").unwrap();
    std::fs::write(second.join("cpus_list"), "1-2\n").unwrap();
    let error = collector.read(&mut unexpected_cpus_list_write).unwrap_err();
    assert!(error.contains("replaced"), "{error}");
    let error = cleanup_resctrl_monitor_groups(&collector.groups).unwrap_err();
    assert!(error.contains("replaced"), "{error}");
    assert!(error.contains("CPUs [1, 2]"), "{error}");
    drop(collector);
    assert_eq!(
        std::fs::read_to_string(first.join("cpus_list")).unwrap(),
        "0\n"
    );
    assert_eq!(
        std::fs::read_to_string(second.join("cpus_list")).unwrap(),
        "1-2\n"
    );
    std::fs::remove_dir_all(root).unwrap();
}

fn assert_series(registry: &Registry, cpu: u32, expected: [Option<f64>; 4]) {
    let mut text = String::new();
    prometheus_client::encoding::text::encode(&mut text, registry).unwrap();
    let mut values = [None; 4];
    for line in text
        .lines()
        .filter(|line| line.starts_with("ocellus_rdt_") && line.contains(&format!("cpu=\"{cpu}\"")))
    {
        let index = if line.starts_with("ocellus_rdt_l3_occupancy_bytes{") {
            0
        } else {
            assert!(line.starts_with("ocellus_rdt_memory_bandwidth_bytes_per_second{"));
            1 + RDT_TRAFFIC
                .iter()
                .position(|traffic| line.contains(&format!("traffic=\"{traffic}\"")))
                .unwrap()
        };
        assert!(values[index].is_none(), "{text}");
        values[index] = Some(line.rsplit_once(' ').unwrap().1.parse::<f64>().unwrap());
    }
    assert_eq!(values, expected, "{text}");
}

#[test]
fn resctrl_unavailable_removes_only_affected_series_until_valid_again() {
    let root = unique_test_dir("resctrl-unavailable");
    let mut collector = test_resctrl_collector(&root);
    let mut registry = Registry::default();
    let gauges = RdtPrometheusMetrics::register_supported(&mut registry);
    let mut previous = collector.read(&mut unexpected_cpus_list_write).unwrap();
    let mut publish = || {
        let mut current = collector.read(&mut unexpected_cpus_list_write).unwrap();
        current.at = previous.at + Duration::from_secs(1);
        gauges.update(
            RdtMetrics::from_readings(previous.clone(), current.clone(), u64::MAX).unwrap(),
        );
        previous = current;
        assert_series(
            &registry,
            1,
            [Some(4096.0), Some(0.0), Some(0.0), Some(0.0)],
        );
    };

    write_test_resctrl_counters(&root, 0, 4096, 1320, 628);
    publish();
    assert_series(
        &registry,
        0,
        [Some(4096.0), Some(320.0), Some(128.0), Some(192.0)],
    );

    write_test_resctrl_counters(&root, 0, 4096, 1960, 628);
    let counters = root.join("mon_groups/ocellus-p0-c0-cpu0/mon_data/mon_L3_00");
    for field in [RESCTRL_L3_OCCUPANCY, RESCTRL_MBM_LOCAL] {
        std::fs::write(counters.join(field), "Unavailable\n").unwrap();
    }
    publish();
    assert_series(&registry, 0, [None, Some(640.0), None, None]);

    write_test_resctrl_counters(&root, 0, 8192, 2600, 1000);
    publish();
    assert_series(&registry, 0, [Some(8192.0), Some(640.0), None, None]);
    write_test_resctrl_counters(&root, 0, 8192, 2920, 1128);
    publish();
    assert_series(
        &registry,
        0,
        [Some(8192.0), Some(320.0), Some(128.0), Some(192.0)],
    );
    drop(collector);
    std::fs::remove_dir_all(root).unwrap();
}
