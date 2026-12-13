# Step 0: smoke check of Ocellus on a new host

`scripts/step0_smoke.py` (Python 3 standard library only) checks, on a
host's first allocation, that the running daemon sees the host, that every
collector of the CPU family samples every package, that the family's PMU
configs program and count, and that IMC, RAPL and DMA counts match known
volumes.

## Running it

As root on the host, with the daemon (Rhea's unit `rhea-telemetry-ocellus`)
on `127.0.0.1:8080`:

```sh
python3 -I scripts/step0_smoke.py --out /tmp/step0-$(hostname)
```

It writes `report.json` (per check: `name`, `status` pass/fail/skip,
`measured`, `expected`, `note`, and `expected_skip` for skips) and
`summary.txt` to `--out` (default `/tmp/ocellus-step0-<host>-<UTC time>`).
It exits 0 if every check passed or was an expected skip, 1 otherwise, and 2
if it refused to start: it starts only if `GET /pmu-config` is `{}`. On the
host it only sets PMU configs and runs two bounded `dd` loads, about a
minute in all. It deletes every config it set, also on an error, Ctrl-C or
SIGTERM; `bundle.delete` records the DELETE and the `GET` after it.

`--base-url`, `--unit`, `--proc-root`, `--sys-root`, `--journal-file`
(instead of `journalctl`) and `--no-load` make it testable;
`python3 -I scripts/test_step0_smoke.py` runs it against a fake daemon and
fake `/proc` and `/sys`. `--hold-seconds` (30), `--idle-seconds` (10),
`--imc-gib` (8), `--dma-mib` (4096) and `--disk` (default: the largest
non-removable disk in `lsblk`, NVMe first) size the checks.

## The checks

1. **`identity`**: model, stepping and sockets from `/proc/cpuinfo`, the
   kernel, `ocellus_collector_info`, `processor_info`, `ocellus_info`, and
   the unit's MainPID and binary. 0x2D SNB, 0x3E IVB, 0x3F HSX, 0x4F BDX,
   0x55 SKX (CLX from stepping 5), 0x6A ICX, 0x8F SPR, 0xCF EMR; on any other
   model nothing else runs. It fails if `processor_info` names another model.
   `mem_channels` is the populated DDR channels per package from EDAC
   (`/sys/devices/system/edac/mc`), if its sockets are the packages.
2. **`collectors.*`**: each collector of the family gains samples over two
   intervals, is not stopped and exports every package; the SNB HA, which has
   no default group, exports no series. RDT: L3 occupancy
   everywhere; MBM on BDX and later exactly when `/proc/cpuinfo` has
   `cqm_mbm_total` or `cqm_mbm_local`, never on HSX. `collectors.journal`
   lists the `skipping ... collector` lines of the unit's current
   invocation and passes if each is expected (below). An interconnect skip
   fails unless no links were found; Ocellus's per-link lines (`skipping ...
   UPI link ...`, for a link function without the PMU registers) are not
   collector skips.
3. **`bundle.*`**: the family's bundle (below) is PUT, all box types with
   `"aggregate": "box"`, and held 30 s. `bundle.put` and `bundle.event_info`
   record the request, the `config_id`s and the `ocellus_uncore_event_info`
   labels. `bundle.series`: every series of every package and unit that
   event_info names exists and never decreases, the config ids stay, clock
   series tick, and every group's running seconds are > 0. On SKX, CLX and
   ICX, an IIO/IRP unit whose stack the kernel marks absent
   (`/sys/devices/uncore_iio_<n>/die<package>` missing, or root bus 00 on
   another than the bus-00 stack) is listed in `absent_stacks` and its clock
   need not tick; on SPR/EMR, where the kernel places no stacks, a clock
   that does not tick is an unexpected skip.
   `bundle.precession` compares `ocellus_uncore_schedule_first_group{box_type="cha"}`
   with `round(window end / interval)` mod the group count for observed CHA
   windows. This estimates the target cycle from actual completion. Inspect
   late finishes and `ocellus_sample_window_partial` before interpreting a
   mismatch. For aligned comparisons use consecutive full cycles and check
   `ocellus_samples_total` for repeated or missed observations.
4. **`imc.default_write_bytes`**: `dd if=/dev/zero of=/dev/null bs=1G count=8
   iflag=fullblock`, pinned to the last CPU of package 0, under the default
   groups: package 0's `*imc_write_bytes_per_second` integrated over the
   load, minus its level over the 10 s before. Each read zero-fills dd's
   1 GiB buffer, larger than any LLC (EMR: 320 MB), so nearly every line
   reaches DRAM, and writing to /dev/null touches no memory: DRAM writes are
   the bytes dd copied, less at most one LLC, plus up to 1 GiB of page
   zeroing on first touch. **`imc.channels`** runs the load again under the
   bundle: `cas_count wr` x 64 summed over package 0's channels must be in
   the band, and no populated channel may stay below 5% of an even share
   (with sub-NUMA clustering, only the load node's channels must). The
   populated channels come from EDAC, mapped to Ocellus unit ids on SKX,
   CLX, ICX (MC x 3 + channel) and SNB, HSX, BDX (MC x 4 + channel), and
   channels without a DIMM are listed in `empty`. Without EDAC, or on IVB,
   SPR and EMR, silent channels are an unexpected skip: they may be empty
   slots (see `dmidecode -t memory`, whose locators do not name the
   channel).
5. **`rapl.<domain>.<package>`**: Ocellus's package and DRAM energy over the
   idle window and the load against `/sys/class/powercap/intel-rapl:*`,
   read at each new RAPL sample and scaled to the samples' span, within 5%.
   A ratio within 5% of 2^n, n != 0, is reported as a unit bug.
6. **`dma`**: `dd if=<disk> of=/dev/null bs=1M count=4096 iflag=direct` under
   the bundle. O_DIRECT skips the page cache, so the device DMA-writes each
   byte once, in full lines, into dd's buffer. SKX and later: `data_req_of_cpu
   mem_write` (4 B units, as in Intel's IO bandwidth metrics) of the stack
   with the largest delta, which must be on the disk's package (from its PCI
   path's `local_cpulist`). SNB to BDX: CBo PCIe-write TOR inserts x 64,
   with and without the IO thread id, and on HSX/BDX IRP `coherent_ops
   pcitom` per set and summed; any of them in the band on the disk's package
   passes. This broad band cannot establish the opcode, TID or IRP split.
   Counts are net of their rate during the hold, per group running second.
   For a precise comparison, normalize each box delta by its matching positive
   `ocellus_uncore_unit_running_seconds_total` delta before summing rates.
   Stay within one config ID and start time.
7. **Family notes**: the open hardware questions below, untested, in the
   report and summary.

The band of checks 4 and 6 is 0.5-2x: it catches a missing x64, a wrong
package or a dead channel, not a calibration error.

## Bundles

One temporal CHA/CBo config, fixed configs for the rest; every group passes
the validators of `src/pmu_config/spec`.

| Family | CHA/CBo groups | Other box types |
| --- | --- | --- |
| SNB, IVB | PCIItoM, PCIRdCur: `tor_occupancy`, `tor_inserts` (kind opcode, tid 0x1e); LLC lookup (SNB `data_read`, IVB `any`) on I,S,E,M,F; PCIItoM without tid | `imc` cas_count rd, wr, DCLK; `ha` SNB txr_ad snp, requests all, clockticks; IVB snoop_resp rspi, rsps, rspcnflct, requests all |
| HSX, BDX | ItoM, PCIRdCur: occupancy and inserts with tid 0x3e, inserts without; PCIItoM occupancy and inserts, LLC lookup `any` | `imc` as SNB; `ha` clockticks, snoop_resp rspi, rsps, rspifwd; `irp` clockticks, coherent_ops pcitom, both sets |
| SKX, CLX | ItoM, RdCur: io occupancy, inserts all and miss; LLC lookup `any`, all states | `imc` as SNB; `iio` data_req_of_cpu mem_write, mem_read, clockticks; `irp` clockticks, coherent_ops pcitom |
| ICX | opcode ITOM, PCIRDCUR: as SKX; LLC lookup `data_read` | `imc` cas_count rd, wr, clockticks, fixed; `iio`, `irp` as SKX |
| SPR, EMR | as ICX without LLC lookup (experimental only) | `imc` as ICX; `iio` as SKX; `irp` clockticks, faf_inserts |

The PCIe-write opcodes follow Intel PCM (`src/pcm-pcie.h`): PCIItoM (0x19c)
on Jaketown and Ivytown, where PCM also adds PCIWiLF and the NS writes; ItoM
(0x1c8) on Haswell-EP and Broadwell-EP, where it adds RFO. Whether BDX uses
ItoM or PCIItoM is BDX item 2.

## Expected skips

| Family | Collector skips expected by the smoke script |
| --- | --- |
| SNB | IIO, IRP, RDT |
| IVB | IIO, RDT |
| HSX, BDX | IIO (HSX also has no MBM) |
| SKX, CLX, ICX, SPR, EMR | HA |

Any family may skip interconnect where no links are found and any
`rapl.*` domain powercap lacks; `--no-load` skips `dma`, `imc.channels` and
`imc.default_write_bytes`. Ocellus has an SNB IRP collector
(`src/metrics/irp/snb.rs`, device 0x3c40, no source cited): if it samples,
`collectors.irp` fails until that device is explained (card c59).

## Open questions per family

Offline tests with synthetic registers, clocks and PCI topologies check the
chosen control words, arithmetic and error paths. They cannot settle the
hardware questions below. These checks go beyond the smoke script. Record
model, stepping, topology, firmware and kernel. Use one PMU owner, repeat a
known load with an idle control, and compare matched windows. Keep existing
encodings when results are inconclusive. Do not experiment with reserved bits
on a production host.

### CHA and legacy box controls

- **SKX/CLX CHA** — Intel 336274 table 1-6 describes counter control bit 20 as
  overflow enable, while the CHA-specific table 2-53 marks it reserved.
  Ocellus sets it in both built-in and configured groups. `UNIT_CTL` bits
  17:16 are a separate field, already set to `11` as in table 1-4. Leave them
  unchanged. Compare matched clockticks and known-volume TOR inserts with a
  validated reference that leaves bit 20 clear. Check control readback, count
  rates and overflow status separately. Equal short counts cannot establish
  interrupt behavior. Distinguishing overflow enable from an ignored bit
  requires evidence at overflow, such as a controlled lab comparison of
  overflow status and interrupt delivery.
- **SNB/HSX CBo** — check the reserved counter bit 20 independently on each
  generation. Built-in groups set it and PMU configs leave it clear. Compare
  the same event, slot, opcode and TID filters under repeatable full-line DMA.
  Verify readback and idle-subtracted inserts per line. A discrepancy with
  otherwise identical controls warrants investigation on that stepping.
- **IVB IMC** — Intel 329468 and Linux `IVBEP_PMON_BOX_CTL_INT` disagree on
  box control bits 17:16. Ocellus follows Linux and leaves both clear.
  Compare a vendor-validated reference using the guide's setting with the
  current freeze/reset sequence. Check for stationary counters while frozen,
  zero after reset and write CAS × 64 tracking a known streaming write after
  resume. A plausible running count alone does not verify freeze or reset.

Other SNB/IVB checks include PCIe TID 0x1e on IVB, TID with opcode, opcode
with NID, SNB IMC reset bits and IVB LLC_LOOKUP state bit 23 (perfmon JSON
only). Check UBOX package mapping with a package-local load on each socket.
Neither family has a public XSNP event. IVB HA `snoop_resp` measures responses
received by the home agent. On SKX/CLX [cross-check MBM against IMC or CHA](../README.md#rdt-memory-bandwidth-on-skylake-sp-and-cascade-lake).

### I/O attribution and units

- **SPR/EMR discovery** — compare the `local_cpulist` of each relevant Intel
  `0x09a7` PMON discovery device with online CPU package/die topology. Check
  that each applicable scope has its boxes exactly once, including stacks
  spread over multiple tables. Match a single-port transfer to its expected
  stack and package. Empty, unknown or cross-scope CPU lists and duplicate
  assignments need investigation. A logged CHA count probe can cover missing
  or unreadable CAPID data, but cannot resolve conflicting device affinities.
- **ICX/SPR free-running IIO** — Ocellus uses 32 B/count (also on EMR), as in
  Linux `uncore_snbep.c` and `snr_uncore_iio_freerunning_events` reused by ICX
  and SPR. Compare the 4 B references in Intel 642245 p. 42 and 817509 p. 164.
  On an otherwise idle port transfer a known payload in one direction at a
  time. After the baseline, divide net payload bytes by the corresponding raw
  free-running delta. For 1 GiB expect about 33,554,432 counts at 32 B or
  268,435,456 at 4 B. Equivalently integrate the idle-subtracted
  `ocellus_iio_pcie_read_bytes_per_second` (also `ocellus_iio_pcie_write_bytes_per_second`
  where exposed) over actual read intervals. An eightfold excess suggests
  4 B/count. Check direction and port isolation before attributing a mismatch.
  The smoke script's programmable `data_req_of_cpu` measures a different
  counter. Its 4 B conversion does not settle the free-running unit.
- **HSX/BDX IRP** — follow [Broadwell checks, item 10](bdx-step0-checks.md).
  Linux commit `41a134a5830a` and Ocellus use `a0/a8/b0/b8` versus
  `a0/b0/b8/c0` in Intel 331051 table 2-144 and 334291. Verify all four
  clock counters, then alternate clock and traffic events to check which
  control drives each offset. Count the same full-line DMA event on IRP0
  and IRP1 in box mode. Vary the source port. If each set accounts for the
  full input, use one. If their sum alone follows the input, the sets split
  traffic. Equal rates alone could also mean an even split.

### QPI width and RAPL scope

- **SNB/IVB QPI RX** — Intel 327043 and 329468 include DRS and NCB in
  `G0.DATA` and their headers in `G0.NON_DATA`. Ocellus counts each G0
  category once, removing the overlap with G1/G2. A synthetic 100 DRS plus
  50 NCB data flits gives 150 RX data flits. The separate conversion to
  payload assumes full width (8 B/data flit). Compare known remote cache-line
  traffic and peer TX against RX on one link with independently verified
  full-width and sustained L0p transfers. For 64 B, eight data flits support
  8 B/flit and sixteen support 4 B/flit. Mixed-width results cannot resolve
  this from L0p cycle fraction alone, since idle cycles carry no payload.
- **Multi-die RAPL** — Ocellus reads `MSR_PKG_ENERGY_STATUS` (MSR 611h) on a
  leader per package/die-group/die. Distinct labels may alias one register.
  Compare near-simultaneous modular deltas at idle and under a load pinned
  first to one die, then another. Check individual and summed joules against
  an independently scoped package reference. Lockstep readings that each
  match package energy suggest aliases, so count one. Distinct load-following
  readings whose sum matches package energy support separate domains. Verify
  the reference scope first, since powercap may read the same MSR.

ICX built-in CHA groups include IA ITOM and IA/IO WbMtoI, listed only as
experimental on ICX. Some SPR/EMR defaults also lack public non-experimental
encodings. A smoke pass alone cannot establish their event semantics.
