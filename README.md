# ocellus

`ocellus` is a Rust hardware telemetry exporter for Intel server processors.

## Usage

`ocellus` reads and programs hardware counters. Load the `msr` kernel module
and allow access to the MSRs, PCI configuration space, MMIO and resctrl files
used on your host. `CAP_SYS_RAWIO` alone may leave some files inaccessible.
Run only one tool that programs a given uncore PMU at a time.

`ocellus` must run where its cgroup cpuset allows every online CPU, for example in a systemd unit without an `AllowedCPUs=` restriction; otherwise it exits at startup.

Local JSONL mode is the default:

```sh
sudo modprobe msr
sudo cargo run -- --output ocellus-metrics.jsonl --measure-interval-ms 1000
```

Prometheus daemon mode:

```sh
sudo modprobe msr
sudo cargo run -- --daemon --listen 0.0.0.0:8080 --measure-interval-ms 1000
```

Run directly from the GitHub flake:

```sh
sudo modprobe msr
sudo nix run github:minhuw/ocellus -- --daemon --listen 0.0.0.0:8080 --measure-interval-ms 1000
```

Alternatively, build with Nix first and run the built binary with elevated
privileges:

```sh
nix build github:minhuw/ocellus
sudo ./result/bin/ocellus --daemon --listen 0.0.0.0:8080 --measure-interval-ms 1000
```

### Reading samples

`--measure-interval-ms` defaults to 1000 and accepts integers from 1 through
12,297,829,382,473. This is a scheduling limit. Choose an interval short
enough to observe the workload and avoid losing whole counter wraps. Both
outputs show the latest completed sample of each collector. Fast scrapes can
repeat a sequence, slow scrapes can skip sequence numbers, and one scrape or
JSONL line can combine windows of different ages. Neither output triggers a
measurement.

Local mode appends a `metadata` record at each start. Schema 15 keeps the
existing `sample` fields and adds `collector_samples`, keyed by each present
collector. Configured counts under `uncore` use the box type as key, e.g.
`uncore.irp` matches `collector_samples.irp`. Each entry and its values come
from the same update. An example with only TSC ready follows.

```jsonl
{"record_type":"metadata","schema_version":15,"ocellus_version":"0.1.0","measure_interval_ms":1000,"started_at_unix_seconds":1700000000.25,"invariant_tsc_supported":true}
{"record_type":"sample","timestamp_unix_seconds":1700000001.25,"collector_samples":{},"version":"0.1.0"}
{"record_type":"sample","timestamp_unix_seconds":1700000002.25,"collector_samples":{"tsc":{"sequence":1,"window_start_unix_seconds":1700000001.002,"window_end_unix_seconds":1700000002.003,"partial":true}},"version":"0.1.0","tsc":{"frequency_hz":2400000000.0}}
```

`timestamp_unix_seconds` is snapshot time. Match fields to `/metrics` by
`collector`, e.g. `ocellus_samples_total{collector="tsc"}`.

| `collector_samples` field | Prometheus series | Meaning |
| --- | --- | --- |
| `sequence` (u64) | `ocellus_samples_total` | Completed samples since startup, starting at 1. Survives config changes. |
| `window_start_unix_seconds` (f64) | `ocellus_sample_window_start_timestamp_seconds` | Actual start in Unix seconds. |
| `window_end_unix_seconds` (f64) | `ocellus_sample_window_end_timestamp_seconds` | Actual end in Unix seconds. |
| `partial` (boolean) | `ocellus_sample_window_partial` | True (1) for an off-grid first window at startup or after any sampling restart, including a rejected switch that interrupted sampling. Otherwise false (0). |

Count each sequence once per run and collector. A gap loses intervening gauge
values even when cumulative counters retain their increments. Compare actual
bounds before joining collectors. RAPL, RDT and TSC take a baseline first and
span reads, including any delay. Configurable collectors start immediately
and target the next Unix interval boundary at least half an interval away.
At 1 s, a start at 10.300 targets 11, while 10.501 targets 12. Exclude
partial windows from aligned comparisons even if longer than one interval.
Later jitter and missed targets still show in the timestamps even with
`partial=false`.

### Coverage and failures

Architecture, TSC access, profile and CPU pinning preflight errors stop startup.
Individual collector initialization errors log `skipping ... collector` and
allow the rest to run. Check the reason even on supported CPUs. For example,
RAPL can omit an unreadable domain and interconnect can skip a link without
PMU registers. `/healthz` reports server availability and `ocellus_collector_info`
reports capabilities. Verify advancing sequences, fresh windows and expected
packages and units separately.

On Sapphire/Emerald Rapids, check the reported PCI address and BAR against
`local_cpulist` and the online CPUs' package, die group and die. All listed CPUs
must resolve to one scope. Shared PMON discovery checks coverage for IIO, IMC
and PCU, rejects duplicate tables, box IDs or control addresses in their
respective scopes and ignores unsupported entries. IIO needs a supported stack
in each scope and unique stack IDs within a package. Check missing scopes and
conflicting devices before using totals. PCI enumeration order cannot establish
affinity. See the [host checks](docs/step0-checks.md).

Once running, an ordinary collector failure stops the sampler and exporter.
RDT runs in isolation. A fatal RDT error logs the cause, sets
`ocellus_collector_stopped{collector="rdt"}` to 1 and clears its measurements
and window, including its JSONL entry. The completed sample count remains.
A startup skip does not set this flag. A stopped collector needs a restart
once the cause is resolved. Individual RDT scopes can recover while it runs.

### Default measurements and profiles

`--event-profile default` uses each platform's built-in groups. CHA/CBo
sampling defaults to `--cha-multiplex-mode spatial` with
`--cha-spatial-partitions 4` (1–4). Spatial sampling rotates subsets of boxes
and extrapolates their rates to the represented scope. Temporal sampling takes
turns on all boxes. Skew across boxes or bursts within a sample can affect
these estimates.

On Skylake-SP and Cascade Lake (model 0x55), `--cha-request-locality all`
includes local and remote homes in the default profile, including LLC victims.
`local` selects addresses homed on the CHA's socket regardless of requester.
Other models use `all`. The `mem-io-basic`,
`mem-io-2hit` and `mem-io-itom` profiles require model 0x55 and
`--cha-multiplex-mode temporal`. All three keep the IMC command group and
omit IMC queue measurements. Of these, only `mem-io-basic` includes LLC
victims, always local lines, even with `all`. `mem-io-2hit` selects TOR and
lookup groups and `mem-io-itom` selects just the ItoM TOR group.

- CHA/CBo `*_occupancy_entries` gauges give time-averaged **total entries**
  across represented boxes. For a per-box mean divide by the represented box
  count. For individual occupancy, use box mode and divide each unit's raw
  occupancy delta (entry-cycles) by its positive clocktick delta from the
  same group.
- IMC command and bandwidth rates sum channels per `package` on SNB through BDX
  and per `package`, `die_group`, `die` on SKX and later. DCLK is a channel
  mean. SKX and later divide summed RPQ/WPQ occupancy count rates by mean DCLK
  for total entries, including both counters per channel on ICX and both
  pseudo-channels on SPR/EMR. Residency divides total entries by total inserts/s.
  Earlier IMC queue ratios describe fractions of cycles. A zero denominator
  gives zero in derived queue metrics, so check activity before interpreting
  a zero latency.
- On SPR/EMR, use `ocellus_cha_sf_eviction_bytes_per_second{state="all"}`
  **or** `sum without (state) (ocellus_cha_sf_eviction_bytes_per_second{state=~"m|e|s"})`.
  The total already sums these components. SKX/CLX and ICX export components
  only where measured.
- For `ocellus_cha_llc_victims_per_second` on ICX/SPR/EMR, select `state="all"`
  alone for the total. Its hardware mask `0x0f` includes a fourth bit absent
  from `m|e|s`. Use those states only for a breakdown. SNB/IVB expose `m|e|s`
  and HSX/BDX/SKX/CLX expose `m|e|s|f` where measured, without an `all` series.
- `ocellus_pcu_frequency_limit_ratio` measures the fraction of estimated PCLK
  cycles under each constraint during its enabled time. Reasons `io_p` and
  `perf_p` can indicate frequency floors where supported.

## PMU configs

On Skylake-SP, Cascade Lake, Sandy Bridge-EP, Ivy Bridge-EP, Haswell-EP,
Broadwell-EP, Ice Lake-SP, Sapphire Rapids and Emerald Rapids, daemon mode lets
a client set uncore event groups at runtime. While a box type (`cha`, `iio`,
`irp`, `imc`, `ha`) has a config, its collector counts the config's groups
instead of its default ones, and `/metrics` exports raw counts cumulative since
the config was set in place of the box type's default `ocellus_<box type>_*`
metrics. The exceptions are `ocellus_haswell_imc_*` on Haswell-EP/Broadwell-EP
and `ocellus_haswell_ha_*` on Ivy Bridge-EP through Broadwell-EP. Sandy
Bridge-EP has no default HA series.

```sh
curl -X PUT localhost:8080/pmu-config -H 'Content-Type: application/json' -d '{
  "pmus": {"cha": {"groups": [{
    "filter1": {"opcodes": ["ItoM"]},
    "events": [{"alias": "tor_inserts", "source": "io", "result": "miss"}]
  }]}}
}'
```

On Skylake-SP and Cascade Lake a CHA event takes `thresh` (0–20, zero disables
thresholding). Positive values count cycles whose increment reaches the
threshold. `edge_det` counts transitions into that condition and requires a
positive threshold. `clockticks` (event `0x00`) increments at most once per
cycle on any counter, so `"thresh": 2` gets a `400` even on counter 0.
Counters 1–3 also reject thresholds above 1 except for `counter0_occupancy`
(`0x1f`). To test several thresholds, put plain `tor_occupancy` (`0x36`, no
threshold or edge detection) on counter 0 and use that mirror on counters 1–3.
For a single threshold, `tor_occupancy` itself accepts up to 20 on counter 0
(guide 336274 §2.2.5). Summing qualifying cycles across CHAs counts each CHA
separately. Validation covers aliases and raw event codes, without hardware
verification.

A Skylake-SP or Cascade Lake CHA group may also set `filter0.tid` (9 bits:
[8:3] Core-ID, [2:0] thread, uncore guide 336274 Table 2-54); only its events
that set `"tid_en": true` (control bit 19) count by it, the others count every
requester. A named `tid` needs at least one such event; the tid bits of a
`filter0.raw` allow `tid_en` and need none. The guide notes that one filter
criterion applies at a time; whether a tid combines with a `filter1` opcode
match is not checked on hardware.

Haswell-EP and Broadwell-EP take configs for `cha` (the CBo boxes), `imc`,
`ha` (the home agents) and `irp`. Their TOR events filter by `kind` and `home`
rather than by source: requests from IO are told apart by thread id, which a
group sets in `filter0.tid` and which applies only to the events that set
`"tid_en": true`. Several of these encodings come from Intel sources that
disagree, so run the [Broadwell checks](docs/bdx-step0-checks.md) on a new
Broadwell-EP host before interpreting its counts.

Their IRP box has two sets of two counters, IRP0 and IRP1, which configs
address as units 0 and 1 of each package: a group takes at most 2 events and
runs on both sets unless it lists `units`. Intel's guides and event lists
allow every IRP event on counters 0-1 only, which Ocellus reads as the two
counters of a set. Aliases: `clockticks`, `coherent_ops` (`op`: `pcirdcur`,
`crd`, `drd`, `rfo`, `pcitom`, `pcidcahint`, `wbmtoi`, `clflush`),
`transactions` (`op`: `reads`, `writes`), `cache_total_occupancy` (`.ANY`)
and `lost_fwd`; other events take a raw `event` and `umask`. Two things are
unchecked on hardware ([item 10](docs/bdx-step0-checks.md)) — whether the
counters sit at a0/a8 (IRP0) and b0/b8 (IRP1), as Linux reads them, rather
than Intel's a0/b0 and b8/c0, and whether the two sets split the box's
traffic or both see all of it. Until item 10 has run, count with
`"aggregate": "box"` or one set's `units`; with `"aggregate": "sum"` a
group on both sets counts the box's traffic twice if both sets see all of it.

Sandy Bridge-EP and Ivy Bridge-EP take configs for `cha` (the CBo boxes),
`ha` and `imc` in the Haswell-EP shape. An IMC unit is the channel's index in its
package, 0-3 on Sandy Bridge-EP and 0-7 on Ivy Bridge-EP, and `"fixed": true`
adds DCLK. The Sandy Bridge-EP guide gives PCIe requests thread id 0x1e.
Verify this assumption on Ivy Bridge-EP. Sandy Bridge-EP's TOR events have no `local` or `remote`
home and its filters no `nc` or `isoc`. It has one CBo filter register: a
group's `filter0` fields (`tid`, `states`) and `filter1` fields (`opcodes`,
`nid`) both fill it, each filter's `raw` gives its own fields' bits in
place, and `event_info` carries only `filter0`. On Ivy Bridge-EP the guide
and Linux put the LLC_LOOKUP state in FILTER0 bits 22:17 and the perfmon JSON
in 23:17: `states` follow the guide, and bit 23 is accepted only in
`filter0.raw`, where LLC_LOOKUP takes it as a state, until a hardware check
settles the layout.

Their `ha` configs address each package's home agents as units: 0 on Sandy
Bridge-EP, 0 (HA0) and, on the dies that have it, 1 (HA1) on Ivy Bridge-EP.
Each event counts on any of the four counters. Aliases: `clockticks` and
`requests` on both, with `op` `reads`, `writes` or `all` (every request
type in one counter: umask 0x0f on Sandy Bridge-EP, whose sources list no
InvItoE umask, 0x3f with InvItoE on Ivy Bridge-EP); on Sandy Bridge-EP
`txr_ad` (`op` `ndr` or `snp`, UNC_H_TxR_AD.*); on Ivy Bridge-EP the
Haswell-EP ones, `requests` with the local, remote and InvItoE ops
(`reads_local`, ...), `snoop_resp` and `snp_resp_recv_local` (`op` `rspi`,
`rsps`, `rspifwd`, `rspsfwd`, `rsp_wb`, `rsp_fwd_wb`, `rspcnflct`, and
`other` for the latter) and `osb` (`op` `reads_local`, `invitoe_local` or
`remote`). Sandy Bridge-EP has no SNOOP_RESP event, and Ivy Bridge-EP no
TxR_AD.SNP (its perfmon JSON lists only TxR_AD.HOM, umask 0x04, which a raw
event takes). The default HA group runs only on Ivy Bridge-EP, the
Haswell-EP one of local and remote requests, and exports the Haswell-EP
`ocellus_haswell_ha_*` metrics; Sandy Bridge-EP's REQUESTS cannot tell
local from remote, so its HA collector has no default group and takes only
configs.

These encodings follow Intel's uncore guides (327043, 329468), the perfmon
JSON and Linux, and have not been checked on hardware.

Ice Lake-SP, Sapphire Rapids and Emerald Rapids take configs for `cha`, `imc`,
`iio` and `irp`. Their CHAs select requests in the umask_ext field of each
counter's control rather than in filter registers, so groups take no
`filter0` or `filter1`:

```sh
curl -X PUT localhost:8080/pmu-config -H 'Content-Type: application/json' -d '{
  "pmus": {"cha": {"groups": [{
    "events": [{"alias": "tor_inserts", "source": "io", "result": "miss", "opcode": "ITOM"}]
  }]}}
}'
```

- CHA aliases: `clockticks`, `tor_inserts` and `tor_occupancy` (`source`
  `ia`, `io` or `all`; `result` `hit`, `miss` or `all`; optional `opcode`),
  `requests` (`op` as in UNC_CHA_REQUESTS.*, e.g. `reads_local`), and on Ice
  Lake-SP only `llc_lookup` (`op` `data_read`), `llc_victims` and
  `sf_eviction` (`state` `m`, `e` or `s`). An `opcode` is a name from Intel's
  TOR event names (`DRD`, `RFO`, `ITOM`, `PCIRDCUR`, ...; the error lists the
  model's names per source) or a raw 11-bit value, and needs source `ia` or
  `io`; IA opcodes match before morphing, as every Intel IA opcode event does.
- IMC aliases: `clockticks`, `cas_count` (`op` `rd`, `wr` or `all`),
  `rpq_inserts_pch0`/`_pch1`, `wpq_inserts_pch0`/`_pch1`,
  `rpq_occupancy_pch0`/`_pch1`, `wpq_occupancy_pch0`/`_pch1`, and on
  Sapphire/Emerald Rapids `hclockticks`. `"fixed": true` enables the fixed
  counter, labelled `hclockticks` on Ice Lake-SP (Intel's UNC_M_HCLOCKTICKS)
  and `fixed_clockticks` on Sapphire/Emerald Rapids, for which Intel lists
  no fixed iMC event. The unit id is the channel's position among its
  package's channels in discovery order.
- IIO aliases: `clockticks`, `data_req_of_cpu` (`op` `mem_write`,
  `mem_read` or `cmpd`) and `data_req_by_cpu` (`op` `mem_write` or
  `mem_read`), both on PCIe partitions 0-7 (`ch_mask` 0xff, `fc_mask` 0x07),
  and on Ice Lake-SP `comp_buf_inserts` and `comp_buf_occupancy`. `ch_mask`
  (12 bits, control bits 36-47) and `fc_mask` (3 bits, 48-50) override an
  alias's masks. The unit id is the stack id: 0-5 on Ice Lake-SP, the
  discovered stacks of 0-11 on Sapphire/Emerald Rapids.
- IRP aliases (2 counters): `clockticks`, `faf_inserts`, `faf_occupancy`,
  and on Ice Lake-SP `coherent_ops` (`op` `pcitom` or `wbmtoi`). The unit id
  is the stack id: 0-5 on Ice Lake-SP, 0-11 on Sapphire/Emerald Rapids.
- Raw events take `event`, `umask` and, for CHA, `umask_ext` (Ice Lake-SP
  26 bits, Sapphire/Emerald Rapids 32 bits).
- Aliases cover only events of Intel's public perfmon files
  (`*_uncore.json`). Events only the experimental files list, such as every
  LLC_LOOKUP, LLC_VICTIMS and SF_EVICTION event on Sapphire and Emerald
  Rapids, are raw events only.
- Encodings and the counters each event code may use come from Intel perfmon
  (ICX V1.30, SPR V1.39, EMR V1.23) and the Linux uncore driver; they are
  checked against those files, not on hardware. Events Intel lists only as
  experimental, such as the Sapphire/Emerald Rapids IIO COMP_BUF events,
  stay available as raw events.

- `PUT /pmu-config` sets the configs of the box types it names and returns
  every other box type to its default groups. Once every affected collector
  has switched it replies `200` with
  `{"cha": {"config_id": N, "start_timestamp_seconds": T}}` for the named box
  types. An invalid request gets `400`, a named box type without a running
  collector `409`, and a collector that fails to switch `500`; errors are
  `{"error": "..."}`, and a `500` names the box types that already switched.
- `DELETE /pmu-config` returns every box type to its default groups: `200 {}`.
- `GET /pmu-config` returns active configs in the shape of the `PUT` reply.
  Check it after a `500` or timeout. Changes run one box type at a time and
  can continue after a client disconnects. Earlier switches are retained.

A config exports, from its first sample on:

- `ocellus_uncore_count_total{box_type,package,unit,group,slot}`: the raw
  count; `unit` is the box id, or `sum` for `"aggregate": "sum"`.
- `ocellus_uncore_running_seconds_total{box_type,package,group}` accumulates
  each slice's mean enabled seconds across participating physical units in
  this package and group. Each unit contributes once regardless of slot count.
- `ocellus_uncore_unit_running_seconds_total{box_type,package,group,unit}`
  accumulates each unit's own enabled seconds in `"aggregate": "box"` only,
  from just after unfreeze to just before freeze.
- `ocellus_uncore_config_id{box_type}` and
  `ocellus_uncore_config_start_timestamp_seconds{box_type}`.
- `ocellus_uncore_schedule_first_group{box_type}`, for temporal configs: the
  group the latest sample started with (see below).
- `ocellus_uncore_event_info{config_id,box_type,package,group,slot,units,alias,event,umask,...} 1`:
  what each counter counts, with `filter0`/`filter1` for CHA (`filter0` only
  on Sandy Bridge-EP; `umask_ext` instead on Ice Lake-SP, Sapphire Rapids and
  Emerald Rapids), `ch_mask`/`fc_mask` for IIO, `tid_en="1"` on the CBo
  events of Sandy Bridge-EP to Broadwell-EP and the Skylake-SP CHA events that
  set it, and `thresh` and `edge_det="1"` on the Skylake-SP CHA events that set
  them.

A switch request reaching a collector cancels the sample in progress even if
that collector rejects the switch. Cancelled work publishes no counts. On
rejection, the previous config stays active. If sampling restarts off grid,
the next completed sample is marked `partial` even though the config ID is
unchanged. A successful switch removes the previous series and window until a
new sample arrives. After DELETE, built-in groups resume with the selected profile.
Free-running IIO PCIe gauges clear until two fresh readings give a delta.

Compare samples from the same run only when **both** `ocellus_uncore_config_id`
and `ocellus_uncore_config_start_timestamp_seconds` match for that box type.
The ID identifies programming. Even an identical PUT restarts counts and both
running times from zero. The request timestamp identifies that start, while
the sample timestamps describe actual collection.

For each slot in box mode, compute `Σᵢ (Δcountᵢ / Δunit_running_secondsᵢ)`.
Match `box_type`, `package`, `group` and `unit` on the same host. Require
positive time deltas. The default `"aggregate": "sum"` preserves raw summed
counts. Dividing their delta by the group running time delta is approximate
when activity and enabled times differ. For example, 100 counts in 1 s and
100 in 0.5 s give 100 + 200 = 300/s by unit, versus 200 / 0.75 ≈ 267/s from
the sum. Use enabled time for both calculations, even when scrapes skip
samples.

Temporal configs take turns in group order. Collectors targeting the same
boundary share cycle index c, the target Unix time divided by the interval.
Use this index independently of the collector sequence and actual finish time.
By default (`"temporal_start": "precession"`) the first group is c mod n for
a config with n groups. Over n consecutive complete cycles each group takes
each slice position once. Compare box types over whole multiples of the lcm
of their group counts (fixed and spatial count as 1). A burst repeating every
n cycles at the same phase can still land in one group's slice.
`ocellus_uncore_schedule_first_group{box_type}` is the group in slice 0 of a
temporal config's latest sample: slice p of each round ran group (first + p)
mod n.

`"temporal_start": "random"`, next to `"grouping": "temporal"`, moves such a
source between slices and gives the config a different `config_id`. Sample c
lies in block k = floor(c / n) and starts with group (c + r_k) mod n, where
r_k = SplitMix64(k) mod n (the SplitMix64 finalizer on the u64 k). Within a
block every group counts at every slice position once; across blocks the
position of a fixed instant moves pseudo-randomly. For balanced slice positions
across a bundle, start at a sample whose cycle
c ≡ 0 mod L_n and cover whole blocks of L_n samples, where L_n is the lcm of
the temporal group counts in the bundle. Unaligned windows can overrepresent
some positions. Neither schedule guarantees an unbiased rate for bursty loads.

## Energy and memory bandwidth

RAPL and direct-MSR MBM accumulate modular deltas from internal reads without
advancing the output sequence or changing the output interval. Rates use
actual elapsed time. A single crossing of zero works when the increment is
less than one modulus. Whole revolutions between reads are invisible. Both
gap checks include the time from the start of the previous sweep through the
end of the current sweep.

- **RAPL** uses the shortest domain wrap bound, `2^32 × joules per count /
  32,768 W`, assuming at most that average power per domain. It targets half
  the bound or the output boundary, whichever comes first. At 2⁻¹⁶ J/count
  this means a 1 s poll target and a 2 s bound. A gap reaching the bound is
  a fatal sampling error. Check [multi-die scope](docs/step0-checks.md#qpi-width-and-rapl-scope)
  before summing `ocellus_rapl_energy_joules_total` across dies.
- **Direct MSR** assumes at most 100 GiB/s per MBM domain between reads.
  The gap bound for each domain is `min(2 s, 2^width × bytes per count /
  (100 GiB/s))`. The CPUID width is capped at 62 bits. Bytes per count are
  the CPUID conversion factor divided by the number of SNC nodes per L3.
  Ocellus targets half the shortest bound (at most 1 s) to allow for jitter,
  or the output boundary if sooner. The 1 ms minimum timer delay never raises
  the bound. A gap **at or above** a domain's bound logs a warning and omits
  its bandwidth for that output window. Available occupancy and bandwidth
  from domains still within their bounds remain visible. Traffic above the
  assumption can still hide whole wraps. Occupancy alone needs no internal polls.

  At 24 bits and 64 B/count, one revolution is 1 GiB. The poll target is
  5 ms. A 10 ms gap at 100 GiB/s or a 15.625 ms gap at 64 GiB/s can hide an
  entire revolution, so both gaps suppress bandwidth. With two SNC nodes the
  effective scale is 32 B/count, the target is 2.5 ms and the bound is 5 ms.
  At 32 bits and 64 B/count, a 30 ms gap is still within the bound.
- **Mounted resctrl** supplies kernel byte counters `mbm_total_bytes` and
  `mbm_local_bytes`. Ocellus takes deltas of these 64-bit byte totals at
  output cadence, without applying the direct counter width or scale.

Both RDT backends report the wall times of the two output readings in JSONL
and Prometheus. Each reading ends one window and starts the next. Processing
after the read leaves that endpoint unchanged. Bandwidth uses monotonic time
between those readings, so a wall-clock adjustment can change the difference
between the exported timestamps without changing the rate.

### RDT availability and restart

`ocellus_rdt_memory_bandwidth_bytes_per_second` uses `package`, `die_group`,
`die`, `core`, `cpu` and `traffic`. The CPU represents a monitoring domain
that can include SMT siblings. `traffic="remote"` requires both `total` and
`local` and is `max(total − local, 0)`. `ocellus_rdt_l3_occupancy_bytes` is
an endpoint reading. Missing readings clear the affected Prometheus gauges
and yield `null` fields in a present JSONL scope. This includes resctrl
`Unavailable`, `Unassigned` or `Error` and direct QM unavailable indications.
Bandwidth needs a fresh baseline and a full valid delta. A direct QM error
or failed register read stops RDT.

With resctrl mounted, overlapping CPUs, name collisions and RMID limits can
skip domains. Task assignments in monitor or non-root control groups, or no
usable domains, prevent RDT startup. Losing CPUs drops the whole scope until
the parent holds those CPUs and no sibling claims them. Occupancy can return
one sample before bandwidth. A missing or replaced group stops RDT. Other
collectors continue. Skipped domains and stopped RDT require a restart.

Ocellus takes an exclusive, nonblocking `flock` on the resctrl mount directory
from discovery through creation, CPU assignment and any rollback. It releases
the lock after setup and reacquires it for CPU rejoin and cleanup. Contention
prevents RDT startup or stops RDT during rejoin. If cleanup cannot take the
lock, it reports the groups left in place. Coordinate writers on the same
lock and pause any that ignore it during recovery.

Linux resctrl provides neither atomic directory creation with an open handle
nor conditional `rmdir`. Ocellus watches `mon_groups` with inotify before `mkdir`
and requires an unambiguous creation event through the first open. It uses
the pinned directory for group I/O, verifies the path against it, and rechecks
`tasks`, `cpus_list` and directory identity before removal. Missing or ambiguous
evidence can leave a group for inspection. The lock is advisory. A writer
that ignores it can still change assignments or reuse a name between the
last check and the kernel operation. A reported race during removal can mean
the removal already happened. Ocellus does not retry it by name.

1. Prefer SIGINT or SIGTERM so Ocellus can attempt cleanup. Check setup and
   cleanup diagnostics. Wait for any competing lock holder to finish. If a
   watch failed, check inotify availability and limits before restarting.
2. With the owner, inspect the exact logged control and monitor paths,
   `cpus_list`, `tasks` and available RMIDs under the mount lock. Have the
   owner release conflicting live assignments. An empty group or matching
   `ocellus-*` name alone cannot establish abandonment.
3. Under the exclusive mount lock, recheck ownership and assignments. Use
   `rmdir` only on a specific monitor group confirmed abandoned. Leave other
   groups intact. Release the lock, restart Ocellus and check for skipped CPUs.

Without resctrl, check the logged packages, CPUs and `IA32_PQR_ASSOC` RMIDs
against other monitors and kernel ownership. Ocellus checks the full
processor-wide RMID field. Any nonzero initial RMID conflicts, even one
outside the L3 monitoring range or matching the proposed assignment. A
changed assignment or new resctrl mount during collection stops direct RDT.
On shutdown or failed setup Ocellus attempts to restore its MSR changes only
while resctrl remains unmounted and the written values still match. Have the
owner release live assignments. A familiar RMID alone never proves abandonment.

### RDT memory bandwidth on Skylake-SP and Cascade Lake

On a 2-socket Xeon Gold 6230R (Linux 6.8), some runs report phantom bandwidth
on many CPUs at once. Bursts of up to about 360 MB/s per CPU all count toward
node 0 (package-0 `local`, package-1 `remote`). Neither the IMC CAS counters
nor the CHA home-request counters see them. Other runs showed none for 40 hours. This matches the RMID-dependent
MBM inaccuracy Intel documents for these parts (specification update erratum
SKX99; Cascade Lake RDT reference manual 338822, sections 3.2 and 3.6).

Treat per-CPU MBM on Skylake-SP and Cascade Lake as valid only alongside an
IMC or CHA cross-check. For one-second samples on this two-socket host,
apply the following check per CPU series over windows of about 16 minutes.

1. A burst second is a sample of at least 50 MB/s.
2. A window with at least 10 burst seconds in at least 3 bursts is a
   candidate.
3. Regress the destination node's IMC read plus write bandwidth (the CPU's
   own package for `local`, the other package for `remote`) on the series
   over the window. Real traffic shows up in the IMC; a slope below 0.5 even
   at three standard errors above the estimate marks the window as phantom.

## Releases

Tagged releases publish a statically linked Linux x86_64 binary:

```sh
curl -LO https://github.com/minhuw/ocellus/releases/download/v0.1.0/ocellus
curl -LO https://github.com/minhuw/ocellus/releases/download/v0.1.0/ocellus.sha256
sha256sum -c ocellus.sha256
chmod +x ocellus
```

Each release also includes versioned aliases such as `ocellus-v0.1.0` and
`ocellus-v0.1.0.sha256`.

## Dashboards

The demo Grafana dashboards are maintained as Grafana v2 resources in
`demo/grafana/dashboards` and published to `https://ocellus.minhuw.dev`.
The website also generates classic dashboard JSON for Grafana's import dialog.

- Catalog: `https://ocellus.minhuw.dev/`
- Manifest: `https://ocellus.minhuw.dev/dashboards/index.json`
- Versioned release manifest: `https://ocellus.minhuw.dev/dashboards/v0.12.0/index.json`

Existing Grafana installations can use the manifest with file provisioning.
The default sync format is the v2 resource JSON:

```sh
npx --yes --package=github:minhuw/ocellus ocellus-sync-dashboards \
  --manifest https://ocellus.minhuw.dev/dashboards/index.json \
  --output /var/lib/grafana/dashboards/ocellus
```

Add `--interval-seconds 300` to keep syncing dashboards in a long-running process.
Use a versioned manifest URL to pin dashboards to a tagged Ocellus release.
Use `--format classic` if your Grafana provisioning flow expects classic
dashboard JSON. Classic sync rewrites import placeholders to the datasource UID
`Prometheus`; pass `--datasource-uid UID` if your Grafana datasource uses a
different UID.

The sync CLI is also available from Nix:

```sh
nix run github:minhuw/ocellus#dashboard-sync -- \
  --output /var/lib/grafana/dashboards/ocellus \
  --datasource-name VictoriaMetrics \
  --datasource-uid victoria \
  --prune
```
