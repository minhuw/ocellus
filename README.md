# ocellus

`ocellus` is a Rust hardware telemetry exporter for Intel server processors.

## Usage

`ocellus` currently reads x86 MSRs, so load the `msr` kernel module and run with root or `CAP_SYS_RAWIO`.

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

## PMU configs

On Skylake-SP, Cascade Lake, Sandy Bridge-EP, Ivy Bridge-EP, Haswell-EP,
Broadwell-EP, Ice Lake-SP, Sapphire Rapids and Emerald Rapids, daemon mode lets
a client set uncore event groups at runtime. While a box type (`cha`, `iio`,
`irp`, `imc`, `ha`) has a config, its collector counts the config's groups
instead of its default ones, and `/metrics` exports raw counts cumulative since
the config was set in place of the box type's default `ocellus_<box type>_*`
(Haswell-EP/Broadwell-EP: `ocellus_haswell_<box type>_*`; Ivy Bridge-EP HA:
`ocellus_haswell_ha_*`; Sandy Bridge-EP HA: none) metrics.

```sh
curl -X PUT localhost:8080/pmu-config -H 'Content-Type: application/json' -d '{
  "pmus": {"cha": {"groups": [{
    "filter1": {"opcodes": ["ItoM"]},
    "events": [{"alias": "tor_inserts", "source": "io", "result": "miss"}]
  }]}}
}'
```

On Skylake-SP and Cascade Lake a CHA event also takes `thresh` (0-20) and
`edge_det`: the counter then counts the cycles whose increment is at least
`thresh`, or with `edge_det` the cycles that condition turns true. Only counter
0 takes occupancy events, and it increments by at most 20 per cycle (uncore
guide 336274, 2.2.5), so the alias `counter0_occupancy` (event 0x1f) puts its
increment on counters 1-3, each with its own `thresh`: up to three thresholds
of counter 0's occupancy in one group. The comparison is per CHA and cycle, so
summed boxes give the cycles each box held at least `thresh` entries. A
`counter0_occupancy` group needs a plain `tor_occupancy` on counter 0, and
`edge_det` needs a `thresh` of at least 1. These fields are not checked on
hardware.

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
disagree, so run the checks in `docs/bdx-step0-checks.md` on a new
Broadwell-EP host before interpreting its counts.

Their IRP box has two sets of two counters, IRP0 and IRP1, which configs
address as units 0 and 1 of each package: a group takes at most 2 events and
runs on both sets unless it lists `units`. Intel's guides and event lists
allow every IRP event on counters 0-1 only, which Ocellus reads as the two
counters of a set. Aliases: `clockticks`, `coherent_ops` (`op`: `pcirdcur`,
`crd`, `drd`, `rfo`, `pcitom`, `pcidcahint`, `wbmtoi`, `clflush`),
`transactions` (`op`: `reads`, `writes`), `cache_total_occupancy` (`.ANY`)
and `lost_fwd`; other events take a raw `event` and `umask`. Two things are
unchecked on hardware (`docs/bdx-step0-checks.md` item 10): whether the
counters sit at a0/a8 (IRP0) and b0/b8 (IRP1), as Linux reads them, rather
than Intel's a0/b0 and b8/c0, and whether the two sets split the box's
traffic or both see all of it. Until item 10 has run, count with
`"aggregate": "box"` or one set's `units`; with `"aggregate": "sum"` a
group on both sets counts the box's traffic twice if both sets see all of it.

Sandy Bridge-EP and Ivy Bridge-EP take configs for `cha` (the CBo boxes),
`ha` and `imc` in the Haswell-EP shape. An IMC unit is the channel's index in its
package, 0-3 on Sandy Bridge-EP and 0-7 on Ivy Bridge-EP, and `"fixed": true`
adds DCLK. PCIe requests carry thread id 0x1e, which only the Sandy Bridge-EP
guide documents. Sandy Bridge-EP's TOR events have no `local` or `remote`
home and its filters no `nc` or `isoc`. It has one CBo filter register: a
group's `filter0` fields (`tid`, `states`) and `filter1` fields (`opcodes`,
`nid`) both fill it, each filter's `raw` gives its own fields' bits in
place, and `event_info` carries only `filter0`. On Ivy Bridge-EP the guide
and Linux put the LLC_LOOKUP state in FILTER0 bits 22:17 and the perfmon JSON
in 23:17: `states` follow the guide, and bit 23 is accepted only in
`filter0.raw`, where LLC_LOOKUP takes it as a state, until a hardware check
settles the layout (board card c55).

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
- `GET /pmu-config` returns the configs in the shape of the `PUT` reply.

A config exports, from its first sample on:

- `ocellus_uncore_count_total{box_type,package,unit,group,slot}`: the raw
  count; `unit` is the box id, or `sum` for `"aggregate": "sum"`.
- `ocellus_uncore_running_seconds_total{box_type,package,group}`: how long the
  group has counted.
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

A delta of a box type's counts is valid only between two samples with equal
`ocellus_uncore_config_id` and equal
`ocellus_uncore_config_start_timestamp_seconds`: setting a config, even the
same one again, restarts its counts from 0. Rates are Δcount / Δrunning
seconds of the counter's group.

Collectors sample from one whole multiple of the measure interval (in Unix
time) to the next, so the samples of all box types cover the same intervals
to within a few milliseconds.

Temporal groups take turns within each sample, in group order from a first
group that is the same for every collector. By default
(`"temporal_start": "precession"`) each sample starts one group later than the
one before: sample c, the one that ends c measure intervals after the Unix
epoch (its Unix second at a 1 s interval), starts with group c mod n, where n
is the box type's temporal group count. Any n consecutive samples give every
group every slice position once, so a rate is unbiased over any window of a
whole multiple of n samples; comparing box types takes a whole multiple of the
lcm of their counts (fixed and spatial configs count as 1). A source whose
period is a multiple of n stays in one group's slice.
`ocellus_uncore_schedule_first_group{box_type}` is the group in slice 0 of a
temporal config's latest sample: slice p of each round ran group (first + p)
mod n.

`"temporal_start": "random"`, next to `"grouping": "temporal"`, moves such a
source between slices and gives the config a different `config_id`. Sample c
lies in block k = floor(c / n) and starts with group (c + r_k) mod n, where
r_k = SplitMix64(k) mod n (the SplitMix64 finalizer on the u64 k). Within a
block every group counts at every slice position once; across blocks the
position of a fixed instant moves pseudo-randomly. Rates are then unbiased
only over aligned windows: a window must start at a sample whose cycle
c ≡ 0 mod L_n and cover whole blocks of L_n samples, where L_n is the lcm of
the temporal group counts in the bundle. An unaligned window covers some
group-slot pairs more often than others, so a burst of B counts at a fixed
phase of each sample biases a group's rate by up to ±B/m per second over a
window of m blocks of n 1 s samples. No randomized schedule can keep every
sliding window balanced: if both of two windows of n samples that overlap by
n - 1 are balanced, the sample that enters repeats the one that leaves, so the
schedule repeats every n samples, the fixed rotation that a source with a
period of a multiple of n locks to.

Under either rule single samples swing where a group meets a source locked to
a phase of the interval.

## RDT memory bandwidth on Skylake-SP and Cascade Lake

`ocellus_rdt_memory_bandwidth_bytes_per_second` exports resctrl's MBM counts
unchanged (106,496 B per count on the host below). On a 2-socket Xeon Gold 6230R
(Linux 6.8), some runs report phantom bandwidth on many CPUs at once: bursts
of up to about 360 MB/s per CPU, all counted toward node 0 (package-0 `local`,
package-1 `remote`), that neither the IMC CAS counters nor the CHA home-request
counters see. Other runs showed none for 40 hours. This matches the RMID-dependent
MBM inaccuracy Intel documents for these parts (specification update erratum
SKX99; Cascade Lake RDT reference manual 338822, sections 3.2 and 3.6).

Treat per-CPU MBM on Skylake-SP and Cascade Lake as valid only alongside an
IMC or CHA cross-check. One detection method, per CPU series over windows of
about 16 minutes:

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
