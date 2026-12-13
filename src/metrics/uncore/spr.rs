use std::collections::{BTreeMap, BTreeSet};

mod capabilities;

use self::capabilities::{BarSlots, reserve};
use crate::metal;
use crate::metal::pci::PciLocation;
use crate::metal::topology::{CpuTopology, TopologyLevelKind};
use crate::metrics::iio::spr::SprIioStack;
use crate::metrics::uncore::skx::{UncoreLeader, UncoreScope};
use crate::metrics::{rapl, rdt, tsc};

// Linux uncore.c uses spr_uncore_init for both SPR and EMR, with
// UNCORE_DISCOVERY_TABLE_DEVICE from uncore_discovery.h. Other Intel
// functions may have no extended space or unrelated vendor capabilities.
const UNCORE_DISCOVERY_TABLE_DEVICE: u16 = 0x09a7;
const EXT_CAP_START: u64 = 0x100;
const EXT_CONFIG_SIZE: u64 = 0x1000;
pub(crate) const IIO_BOX_TYPE: u16 = 1;
const PCU_BOX_TYPE: u16 = 4;
const IMC_BOX_TYPE: u16 = 6;
const MMIO_ACCESS_TYPE: u8 = 1;

pub const UNCORE_DISCOVERY_DVSEC_ID_PMON: u16 = 1;
pub const UNCORE_EXT_CAP_ID_DISCOVERY: u16 = 0x23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UncoreDiscoveryVsec {
    pub address: u32,
    pub cap_id: u16,
    pub cap_next: u16,
    pub entry_id: u16,
    pub tbir: u8,
}

impl UncoreDiscoveryVsec {
    pub fn from_words(first: u64, second: u64) -> Self {
        Self {
            address: ((second >> 35) & ((1_u64 << 29) - 1)) as u32,
            cap_id: (first & 0xffff) as u16,
            cap_next: ((first >> 20) & 0x0fff) as u16,
            entry_id: (second & 0xffff) as u16,
            tbir: ((second >> 32) & 0x07) as u8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UncoreGlobalDiscovery {
    pub max_units: u16,
    pub stride: u8,
}

impl UncoreGlobalDiscovery {
    pub fn from_words(words: [u64; 3]) -> Self {
        Self {
            max_units: ((words[0] >> 16) & 0x03ff) as u16,
            stride: ((words[0] >> 8) & 0xff) as u8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UncoreBoxDiscovery {
    pub access_type: u8,
    pub bit_width: u8,
    pub box_control: u64,
    pub box_id: u16,
    pub box_type: u16,
    pub counter_offset: u8,
    pub control_offset: u8,
    pub num_registers: u8,
}

impl UncoreBoxDiscovery {
    pub fn from_words(words: [u64; 3]) -> Self {
        Self {
            access_type: ((words[0] >> 62) & 0x03) as u8,
            bit_width: ((words[0] >> 16) & 0xff) as u8,
            box_control: words[1],
            box_id: ((words[2] >> 16) & 0xffff) as u16,
            box_type: (words[2] & 0xffff) as u16,
            counter_offset: ((words[0] >> 24) & 0xff) as u8,
            control_offset: ((words[0] >> 8) & 0xff) as u8,
            num_registers: (words[0] & 0xff) as u8,
        }
    }

    pub fn is_valid(self) -> bool {
        self.num_registers != 0 && self.box_control != 0
    }

    pub(crate) fn check_layout(
        self,
        count: usize,
        widths: std::ops::RangeInclusive<u32>,
    ) -> Result<(), String> {
        if self.box_control == 0 {
            return Err("missing unit control base".to_string());
        }
        if usize::from(self.num_registers) < count {
            return Err(format!(
                "{} counters, expected at least {count}",
                self.num_registers
            ));
        }
        if !widths.contains(&u32::from(self.bit_width)) {
            return Err(format!(
                "counter width {}, expected {widths:?}",
                self.bit_width
            ));
        }
        Ok(())
    }

    // Only boxes usable by the requesting collector count toward coverage.
    // Types follow Linux spr_uncores in uncore_snbep.c.
    fn supported(self) -> bool {
        match self.box_type {
            IIO_BOX_TYPE => {
                self.access_type == 0 && SprIioStack::from_box_id(self.box_id).is_some()
            }
            PCU_BOX_TYPE => self.access_type == 0,
            IMC_BOX_TYPE => self.access_type == MMIO_ACCESS_TYPE,
            _ => true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct UncoreDiscoverySocketBoxes {
    pub boxes: Vec<UncoreBoxDiscovery>,
    pub scope: UncoreScope,
}

// Discovery merges MSR boxes by scope and checks box IDs and controls. IIO
// and PCU must also match that result to a separate CPU topology snapshot.
pub(crate) fn msr_boxes_by_leader(
    name: &str,
    leaders: Vec<UncoreLeader>,
    sockets: Vec<UncoreDiscoverySocketBoxes>,
) -> Result<Vec<(UncoreLeader, Vec<UncoreBoxDiscovery>)>, String> {
    let mut by_scope = BTreeMap::new();
    for UncoreDiscoverySocketBoxes { scope, mut boxes } in sockets {
        boxes.retain(|unit| unit.access_type == 0);
        if boxes.is_empty() {
            return Err(format!("no SPR/EMR {name} MSR boxes for {scope:?}"));
        }
        if by_scope.insert(scope, boxes).is_some() {
            return Err(format!(
                "duplicate SPR/EMR {name} discovery scope {scope:?}"
            ));
        }
    }
    let mut mapped = Vec::with_capacity(leaders.len());
    for leader in leaders {
        let boxes = by_scope.remove(&leader.scope).ok_or_else(|| {
            format!(
                "no matching SPR/EMR {name} boxes for CPU {} in {:?}",
                leader.cpu, leader.scope
            )
        })?;
        mapped.push((leader, boxes));
    }
    if let Some(scope) = by_scope.keys().next() {
        return Err(format!(
            "no CPU leader for SPR/EMR {name} boxes in {scope:?}"
        ));
    }
    if mapped.is_empty() {
        return Err(format!("failed to discover any SPR/EMR {name} packages"));
    }
    Ok(mapped)
}

pub fn discover_uncore_boxes(box_type: u16) -> Result<Vec<UncoreDiscoverySocketBoxes>, String> {
    let topologies = metal::topology::cpu_topologies()?;
    let mut tables = Vec::new();
    for location in
        metal::pci::find_intel_devices_matching_device_id(UNCORE_DISCOVERY_TABLE_DEVICE)?
    {
        let device = metal::pci::PciDevice::open_readonly(location)?;
        let bars = discovery_bars(device.config_size()?, |offset| device.read_u32(offset))
            .map_err(|error| format!("PCI {location} extended capability chain: {error}"))?;
        tables.extend(bars.into_iter().map(|bar| (location, bar)));
    }
    boxes_by_scope(
        box_type,
        &topologies,
        &tables,
        metal::pci::local_cpus,
        discover_uncore_boxes_from_bar,
    )
}

const EXT_CAP_ID_VSEC: u16 = 0x0b;
const INTEL_VENDOR_ID: u16 = 0x8086;

// linux/pci_regs.h PCI_SECPCI_LE_CTRL and PCI_PL_{16,32}GT_LE_CTRL.
// Linux nbio_4_3_0_{offset,sh_mask}.h shows 16-bit and 8-bit lane controls
// respectively. pciutils pcilmr uses 16-bit control/status at +8/+10.
// Keep the byte extent separate from the dword alignment of the next header.
fn lane_array(id: u16) -> Option<(&'static str, u64, u64)> {
    match id {
        0x19 => Some(("Secondary PCIe", 0x0c, 2)),
        0x26 => Some(("Physical Layer 16 GT/s", 0x20, 1)),
        0x27 => Some(("Lane Margining", 8, 4)),
        0x2a => Some(("Physical Layer 32 GT/s", 0x20, 1)),
        _ => None,
    }
}

// Mandatory registers from linux/pci_regs.h and pci/header.h.
fn capability_minimum(header: u32) -> (&'static str, u64) {
    let version = (header >> 16) & 0xf;
    match header as u16 {
        0x01 => ("AER", 0x1c + 16),                // PCI_ERR_HEADER_LOG
        0x02 | 0x08 | 0x09 => ("VC", 0x10 + 0x0c), // port and VC0
        0x03 => ("DSN", 12),
        0x04 => ("Power Budgeting", 16),
        0x05 => ("RCLINK", 16), // base before the link entries
        0x06 => ("RC Internal Link Control", 12), // link status at +0xa
        0x07 if version >= 2 => ("RCEC", 12), // PCI_RCEC_BUSN
        0x07 => ("RCEC", 8),
        0x0a => ("RCRB Header", 16), // vendor/device, capabilities and control
        EXT_CAP_ID_VSEC => ("VSEC", 8),
        0x0d => ("ACS", 8),
        0x0e => ("ARI", 8),
        0x0f => ("ATS", 8),
        0x10 => ("SR-IOV", 0x40),
        0x11 => ("MR-IOV", 8),     // through MR-IOV capabilities
        0x12 => ("Multicast", 40), // PCI_EXT_CAP_MCAST_ENDPOINT_SIZEOF
        0x13 => ("PRI", 16),
        0x15 | 0x24 => ("Resizable BAR", 12), // first capability/control pair
        0x16 => ("DPA", 16),
        0x17 => ("TPH", 12),
        0x18 => ("LTR", 8),
        0x1a => ("Protocol Multiplexing", 8), // through PMUX capabilities
        0x1b => ("PASID", 8),
        0x1c => ("LN Requester", 8), // LNR capability and control
        0x1d => ("DPC", 12),
        0x1e => ("L1 PM Substates", 16),
        0x1f => ("PTM", 12),
        0x20 => ("M-PCIe", 8),       // through M-PCIe capabilities
        0x21 => ("FRS Queuing", 16), // FRS message queue at +0xc
        0x22 => ("Readiness Time Reporting", 12), // reporting registers 1 and 2
        UNCORE_EXT_CAP_ID_DISCOVERY => ("DVSEC", 10), // two-byte DVSEC ID
        0x25 => ("DLF", 12),         // data link feature capabilities and status
        0x28 => ("Hierarchy ID", 8), // through hierarchy ID status
        0x29 => ("NPEM", 16),
        0x2e => ("DOE", 0x18),
        // Null, obsolete CAC (0x0c), AMD-reserved (0x14) and unknown IDs.
        _ => ("extended capability", 4),
    }
}

// Only count inline arrays. Mask counts before scaling in u64 so even the
// largest encoding (2048 TPH tags) can be checked against remaining space.
fn capability_extent(
    id: u16,
    minimum: u64,
    mut field: impl FnMut(u64) -> Result<u64, String>,
) -> Result<u64, String> {
    Ok(match id {
        // PCI_VC_CAP1_EVCC counts resources in addition to VC0.
        0x02 | 0x08 | 0x09 => minimum + (field(4)? & 7) * 0x0c,
        // PCI_RCLINK_ESD[15:8] link entries of PCI_RCLINK_LINK_SIZE bytes.
        0x05 => minimum + ((field(4)? >> 8) & 0xff) * 16,
        0x0d => {
            let cap = field(4)?;
            if cap & 0x20 == 0 {
                return Ok(minimum);
            }
            // PCI_ACS_EC advertises a dword vector. Zero encodes 256 bits.
            let bits = match (cap >> 8) & 0xff {
                0 => 256,
                bits => bits,
            };
            minimum + bits.div_ceil(32) * 4
        }
        // PCI_DPA_CAP_SUBSTATE_MASK encodes one less than the byte count.
        0x16 => minimum + (field(4)? & 0x1f) + 1,
        0x17 => {
            let cap = field(4)?;
            // PCI_TPH_LOC_CAP stores 16-bit tags here. PCI_TPH_ST_SIZE_SHIFT
            // in pci/header.h documents the entries-minus-one encoding.
            match cap & 0x600 {
                0x200 => minimum + (((cap >> 16) & 0x7ff) + 1) * 2,
                0 | 0x400 => minimum, // absent or in MSI-X
                _ => return Err("invalid steering tag table location".to_string()),
            }
        }
        0x1d => {
            let cap = field(4)?;
            if cap & 0x20 == 0 {
                return Ok(minimum);
            }
            // PCI_EXP_DPC_CAP_RP_EXT adds RP PIO registers, then the header,
            // optional implementation-specific word and up to four prefixes.
            let words = (cap >> 8) & 0xf;
            if !(4..=9).contains(&words) {
                return Err(format!("invalid RP PIO log size {words}"));
            }
            0x20 + words * 4
        }
        _ => minimum,
    })
}

fn discovery_bars(
    config_size: u64,
    mut read: impl FnMut(u64) -> Result<u32, String>,
) -> Result<Vec<u64>, String> {
    if config_size == EXT_CAP_START {
        return Ok(Vec::new());
    }
    let end = config_size.min(EXT_CONFIG_SIZE);
    // Function-dependent records, Resizable BARs and PMON may share config words.
    let mut cache = BTreeMap::new();
    let mut read = |at| {
        if let Some(&word) = cache.get(&at) {
            return Ok(word);
        }
        let word = read(at)?;
        cache.insert(at, word);
        Ok(word)
    };
    let mut pcie = None;
    let mut sriov = Vec::new();
    let mut resizable_bars = Vec::new();
    let mut intel_dvsecs = Vec::new();
    let mut occupied = BTreeMap::new();
    let mut offset = EXT_CAP_START;
    loop {
        if offset < EXT_CAP_START || offset + 4 > end || offset & 3 != 0 {
            return Err(format!(
                "invalid capability offset 0x{offset:x} in 0x{end:x} bytes of config space"
            ));
        }
        reserve(&mut occupied, offset, offset..offset + 4)?;
        let header = read(offset)?;
        if header == 0 && offset == EXT_CAP_START {
            break;
        }
        if header == 0 || header as u16 == u16::MAX {
            return Err(format!(
                "invalid capability header 0x{header:x} at 0x{offset:x}"
            ));
        }
        let id = header as u16;
        let lanes = lane_array(id);
        let (name, minimum) = match lanes {
            Some((name, base, stride)) => (name, base + stride),
            None => capability_minimum(header),
        };
        if minimum > end - offset {
            return Err(format!(
                "truncated {name} at 0x{offset:x} in 0x{end:x} bytes of config space"
            ));
        }
        reserve(&mut occupied, offset, offset + 4..offset + minimum)?;
        let context = |error| format!("{name} at 0x{offset:x}: {error}");
        // PCI_ERR_CAP_TLP_PFX (pci/header.h) advertises four dwords at
        // +0x38 even on functions without the preceding root registers.
        let length = if id == 0x01 && read(offset + 0x18).map_err(context)? & (1 << 11) != 0 {
            0x38 + 4 * 4
        } else if matches!(id, 0x01 | 0x12) || lanes.is_some() {
            let cap = match pcie {
                Some(cap) => cap,
                None => {
                    let cap = capabilities::pcie_capability(&mut read).map_err(context)?;
                    pcie = Some(cap);
                    cap
                }
            };
            if let Some((_, base, stride)) = lanes {
                let cap = cap.ok_or_else(|| {
                    context("missing conventional list or missing PCIe capability".to_string())
                })?;
                base + cap.link_width(&mut read).map_err(context)? * stride
            } else if id == 0x12 {
                // pci/header.h PCI_MCAST_OVL_BAR is a 64-bit port register at +0x28.
                if cap.is_some_and(capabilities::PcieCapability::has_multicast_overlay) {
                    0x28 + 8
                } else {
                    minimum
                }
            } else if cap.is_some_and(capabilities::PcieCapability::has_root_registers) {
                // linux/pci_regs.h PCI_ERR_ROOT_COMMAND, STATUS and ERR_SRC.
                0x34 + 4
            } else {
                minimum
            }
        } else if matches!(id, EXT_CAP_ID_VSEC | UNCORE_EXT_CAP_ID_DISCOVERY) {
            // PCI_VNDR_HEADER_LEN and PCI_DVSEC_HEADER1_LEN include the header.
            // Only DVSEC designates a vendor (PCI_DVSEC_HEADER1_VID).
            let header1 = read(offset + 4).map_err(context)?;
            let length = u64::from(header1 >> 20);
            if id == UNCORE_EXT_CAP_ID_DISCOVERY && header1 as u16 == INTEL_VENDOR_ID {
                intel_dvsecs.push((offset, header, length));
            }
            length
        } else if matches!(id, 0x15 | 0x24) {
            // Only the first PCI_REBAR_CTRL supplies NBAR. Both standard
            // and SR-IOV VF arrays have at most six capability/control pairs.
            let first = read(offset + 8).map_err(context)?;
            let count = u64::from((first >> 5) & 7);
            if !(1..=6).contains(&count) {
                return Err(context(format!("invalid BAR count {count}")));
            }
            resizable_bars.push((offset, id, count));
            4 + count * 8
        } else {
            capability_extent(id, minimum, |relative| {
                if relative > minimum - 4 {
                    return Err(format!("size field at +0x{relative:x} outside record"));
                }
                read(offset + relative).map(u64::from)
            })
            .map_err(context)?
        };
        if length < minimum || length > end - offset {
            return Err(format!(
                "invalid {name} length 0x{length:x} at 0x{offset:x} in 0x{end:x} bytes of config space"
            ));
        }
        let rest = offset + minimum.next_multiple_of(4);
        reserve(&mut occupied, offset, rest..offset + length)?;
        if matches!(id, 0x02 | 0x08 | 0x09) {
            capabilities::reserve_vc_tables(&mut occupied, offset, end, &mut read)
                .map_err(context)?;
        } else if id == 0x10 {
            sriov.push(offset);
        }
        let next = u64::from(header >> 20);
        if next == 0 {
            break;
        }
        offset = next;
    }

    // Read subsequent controls only after bounding the full array and
    // checking all links for overlap, including links into the last pair.
    for (offset, id, count) in resizable_bars {
        let name = if id == 0x24 {
            "VF Resizable BAR"
        } else {
            "Resizable BAR"
        };
        let context = |at, error| format!("{name} at 0x{offset:x}, control 0x{at:x}: {error}");
        let mut entries = Vec::new();
        for entry in 0..count {
            let at = offset + 8 + entry * 8;
            let index = (read(at).map_err(|e| context(at, e))? & 7) as u8; // PCI_REBAR_CTRL_BAR_IDX
            if index >= 6 {
                return Err(context(at, format!("invalid BAR index {index}")));
            }
            if entries.iter().any(|&(_, seen)| seen == index) {
                return Err(context(at, format!("duplicate BAR index {index}")));
            }
            entries.push((at, index));
        }
        // The SR-IOV capability may follow the VF Resizable BAR record.
        let slots = if id == 0x24 {
            match sriov.as_slice() {
                [base] => BarSlots::Vf(*base),
                [] => return Err(format!("{name} at 0x{offset:x}: missing SR-IOV capability")),
                _ => {
                    return Err(format!(
                        "{name} at 0x{offset:x}: duplicate SR-IOV capabilities"
                    ));
                }
            }
        } else {
            BarSlots::Standard
        };
        for (at, index) in entries {
            slots
                .memory_bar(index, &mut read)
                .map_err(|e| context(at, e))?;
        }
    }

    for offset in sriov {
        // PCI_SRIOV_CAP_VFM advertises the array independently of VF enablement.
        let cap = read(offset + 4).map_err(|e| format!("SR-IOV at 0x{offset:x}: {e}"))?;
        if cap & 1 == 0 {
            continue;
        }
        // PCI_SRIOV_VFM_BIR selects a standard BAR of the physical function.
        // The remaining bits are the byte offset within that BAR.
        let at = offset + 0x3c;
        let context = |error| {
            format!("SR-IOV at 0x{offset:x}, VF Migration State Array Offset at 0x{at:x}: {error}")
        };
        let index = (read(at).map_err(context)? & 7) as u8;
        if index >= 6 {
            return Err(context(format!("invalid BAR index {index}")));
        }
        BarSlots::Standard
            .memory_bar(index, &mut read)
            .map_err(context)?;
    }

    // Validate the entire chain before interpreting a payload as a BAR pointer.
    let mut bars = Vec::new();
    for (offset, header, length) in intel_dvsecs {
        // PCI_DVSEC_HEADER2_ID is only two bytes. If the config space ends
        // there, use the dword ending at the ID instead of reading past it.
        let entry = if end - offset < 12 {
            read(offset + 6)? >> 16
        } else {
            read(offset + 8)?
        };
        if entry as u16 != UNCORE_DISCOVERY_DVSEC_ID_PMON {
            continue;
        }
        if length < 16 {
            return Err(format!("truncated PMON DVSEC at 0x{offset:x}"));
        }
        let second = u64::from(entry) | (u64::from(read(offset + 12)?) << 32);
        let vsec = UncoreDiscoveryVsec::from_words(u64::from(header), second);
        let bar = discovery_bar(vsec, &mut read)
            .map_err(|error| format!("PMON DVSEC at 0x{offset:x}: {error}"))?;
        bars.push(bar);
    }
    Ok(bars)
}

pub fn decode_discovery_bar(low: u32, high: u32) -> u64 {
    (u64::from(low) | (u64::from(high) << 32)) & !0xfff
}

#[derive(Clone, Copy)]
struct BoxSource {
    location: PciLocation,
    bar: u64,
    scope: UncoreScope,
    unit: UncoreBoxDiscovery,
}

impl std::fmt::Display for BoxSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.unit.box_type {
            IMC_BOX_TYPE => "IMC",
            PCU_BOX_TYPE => "PCU",
            IIO_BOX_TYPE => "IIO",
            _ => "PMON",
        };
        write!(
            f,
            "PCI {} BAR 0x{:x} {name} box ID {} in {:?} (base 0x{:x})",
            self.location, self.bar, self.unit.box_id, self.scope, self.unit.box_control
        )
    }
}

// Inclusive ranges in one address space. MMIO uses byte addresses, while
// each MSR occupies a single 32-bit register number regardless of data width.
#[derive(Default)]
struct RegisterAssignments {
    ranges: BTreeMap<u64, (u64, &'static str, BoxSource)>,
}

impl RegisterAssignments {
    fn check_fixed_msrs(&self) -> Result<(), String> {
        let check = |address, fixed: std::fmt::Arguments<'_>| {
            if let Some((_, role, owner)) = self.ranges.get(&address) {
                return Err(format!("{owner}: {role} at 0x{address:x} overlaps {fixed}"));
            }
            Ok(())
        };
        for (address, name) in [
            (rdt::IA32_PQR_ASSOC, "RDT IA32_PQR_ASSOC"),
            (rdt::IA32_QM_EVTSEL, "RDT IA32_QM_EVTSEL"),
            (rdt::IA32_QM_CTR, "RDT IA32_QM_CTR"),
            (rdt::MSR_RMID_SNC_CONFIG, "RDT MSR_RMID_SNC_CONFIG"),
            (rapl::MSR_RAPL_POWER_UNIT, "RAPL MSR_RAPL_POWER_UNIT"),
            (rapl::MSR_PKG_ENERGY_STATUS, "RAPL MSR_PKG_ENERGY_STATUS"),
            (rapl::MSR_DRAM_ENERGY_STATUS, "RAPL MSR_DRAM_ENERGY_STATUS"),
            (tsc::IA32_TSC, "IA32_TSC"),
        ] {
            check(address, format_args!("{name}"))?;
        }
        crate::metrics::irp::spr::check_fixed_msrs(check)?;
        crate::metrics::cha::spr::check_fixed_msrs(check)?;
        // Only IIO can occupy its own fixed slots. from_discovery already
        // verified the exact stack map, including the derived addresses.
        crate::metrics::iio::spr::check_fixed_msrs(|address, fixed| {
            if let Some((_, _, owner)) = self.ranges.get(&address)
                && owner.unit.box_type != IIO_BOX_TYPE
            {
                check(address, fixed)?;
            }
            Ok(())
        })
    }

    // Disjoint assignments either straddle our first byte or start inside
    // the range. Report the first conflict even for a multi-register table.
    fn overlap(&self, start: u64, last: u64) -> Option<(u64, &'static str, BoxSource)> {
        let (&address, &(_, role, owner)) = self
            .ranges
            .range(..start)
            .next_back()
            .filter(|(_, (end, _, _))| *end >= start)
            .or_else(|| self.ranges.range(start..=last).next())?;
        Some((address, role, owner))
    }

    fn assign(&mut self, owner: BoxSource) -> Result<(), String> {
        let unit = owner.unit;
        if let Some((_, _, other)) = self.ranges.get(&unit.box_control)
            && other.unit.box_control == unit.box_control
        {
            return Err(format!(
                "boxes share control 0x{:x} (also assigned to {other})",
                unit.box_control
            ));
        }
        let mut claim = |role: &'static str, offset: u64, size: u64| {
            let overflow = || format!("{role} address overflow at offset 0x{offset:x} size {size}");
            let start = unit.box_control.checked_add(offset).ok_or_else(overflow)?;
            let last = start.checked_add(size - 1).ok_or_else(overflow)?;
            if matches!(unit.box_type, IIO_BOX_TYPE | PCU_BOX_TYPE) && last > u64::from(u32::MAX) {
                return Err(format!("{role} MSR 0x{last:x} exceeds 32 bits"));
            }
            if let Some((other_start, other_role, other)) = self.overlap(start, last) {
                return Err(format!(
                    "{role} at 0x{start:x} (offset 0x{offset:x}) overlaps {other_role} at 0x{other_start:x} of {other}"
                ));
            }
            self.ranges.insert(start, (last, role, owner));
            Ok(())
        };
        match unit.box_type {
            IMC_BOX_TYPE => crate::metrics::imc::spr::validate_registers(unit, claim),
            PCU_BOX_TYPE => crate::metrics::pcu::spr::validate_registers(unit, claim),
            IIO_BOX_TYPE => SprIioStack::from_discovery(unit, owner.scope)?
                .ok_or_else(|| "unsupported IIO stack".to_string())?
                .validate_registers(claim),
            _ => claim("unit control", 0, 1),
        }
    }
}

/// Verify identity across all tables before the collectors select their units.
fn boxes_by_scope(
    box_type: u16,
    topologies: &[CpuTopology],
    tables: &[(PciLocation, u64)],
    mut local_cpus: impl FnMut(PciLocation) -> Result<Vec<u32>, String>,
    mut read_table: impl FnMut(u64, u16) -> Result<DiscoveryTable, String>,
) -> Result<Vec<UncoreDiscoverySocketBoxes>, String> {
    let mut bars = BTreeMap::new();
    let mut registers = BTreeMap::<_, RegisterAssignments>::new();
    let mut sockets = Vec::<UncoreDiscoverySocketBoxes>::new();
    let mut ids = BTreeMap::new();
    let mut device_scopes = BTreeMap::new();
    for &(location, bar) in tables {
        if let Some((_, other)) = bars.get(&bar) {
            return Err(format!(
                "duplicate PMON discovery BAR 0x{bar:x} at PCI {other} and {location}"
            ));
        }
        let context = |error| format!("PCI {location} PMON discovery BAR 0x{bar:x}: {error}");
        let DiscoveryTable { last, mut boxes } = read_table(bar, box_type).map_err(context)?;
        bars.insert(bar, (last, location));
        boxes.retain(|unit| unit.supported());
        if boxes.is_empty() {
            continue;
        }
        let scope = match device_scopes.entry(location) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let cpus = local_cpus(location).map_err(context)?;
                *entry.insert(scope_from_local_cpus(&cpus, topologies).map_err(context)?)
            }
        };
        for unit in &boxes {
            // Intel 642245, Table 1-14: unit ID identifies the instance of
            // this unit type. Different tables can describe the same scope.
            let id = unit.box_id;
            let owner = BoxSource {
                location,
                bar,
                scope,
                unit: *unit,
            };
            if let Some(other) = ids.insert((scope, unit.box_type, id), owner) {
                return Err(format!(
                    "duplicate box type {} ID {id}: {other} and {owner}",
                    unit.box_type
                ));
            }
            // MSR numbers repeat on other dies. MMIO addresses are physical.
            let msr_scope = (unit.access_type == 0).then_some(scope);
            registers
                .entry((unit.access_type, msr_scope))
                .or_default()
                .assign(owner)
                .map_err(|error| format!("{owner}: {error}"))?;
        }
        // Keep all claims for later BARs, but only the requested type can
        // contribute boxes or satisfy coverage for this collector.
        boxes.retain(|unit| unit.box_type == box_type);
        if boxes.is_empty() {
            continue;
        }
        // IIO selects one entry per scope. IMC config IDs instead follow
        // table order within a package, even when its dies are interleaved.
        if box_type != IMC_BOX_TYPE
            && let Some(socket) = sockets.iter_mut().find(|socket| socket.scope == scope)
        {
            socket.boxes.extend(boxes);
        } else {
            sockets.push(UncoreDiscoverySocketBoxes { scope, boxes });
        }
    }
    // Tables occupy physical MMIO even if no box survived filtering. Walk
    // their addresses in order without changing the order of config IDs.
    let mmio = registers.get(&(MMIO_ACCESS_TYPE, None));
    let mut previous = None;
    for (bar, (last, location)) in bars {
        if let Some((base, end, other)) = previous
            && bar <= end
        {
            return Err(format!(
                "PCI {location} discovery table BAR 0x{bar:x} overlaps PCI {other} discovery table BAR 0x{base:x} ending at 0x{end:x}"
            ));
        }
        previous = Some((bar, last, location));
        if let Some(mmio) = mmio
            && let Some((start, role, owner)) = mmio.overlap(bar, last)
        {
            return Err(format!(
                "{owner}: {role} at 0x{start:x} overlaps PCI {location} discovery table BAR 0x{bar:x} ending at 0x{last:x}"
            ));
        }
    }
    // Check after merging so a discovered IIO conflict names both PCI sources.
    for ((access_type, _), assignments) in registers {
        if access_type == 0 {
            assignments.check_fixed_msrs()?;
        }
    }
    for topology in topologies {
        let scope = uncore_scope_from_topology(topology)?;
        if !sockets.iter().any(|socket| socket.scope == scope) {
            return Err(format!(
                "missing SPR/EMR PMON boxes of type {box_type} for {scope:?}"
            ));
        }
    }
    Ok(sockets)
}

pub(crate) fn scope_from_local_cpus(
    local_cpus: &[u32],
    topologies: &[CpuTopology],
) -> Result<UncoreScope, String> {
    let cpus = local_cpus.iter().copied().collect::<BTreeSet<_>>();
    let mut missing = cpus.clone();
    let mut scopes = BTreeSet::new();
    for topology in topologies
        .iter()
        .filter(|topology| cpus.contains(&topology.cpu))
    {
        scopes.insert(uncore_scope_from_topology(topology)?);
        missing.remove(&topology.cpu);
    }
    if !missing.is_empty() {
        return Err(format!("no CPU topology for local CPUs {missing:?}"));
    }
    match scopes.len() {
        0 => Err("empty local CPU affinity".to_string()),
        1 => Ok(scopes.pop_first().unwrap()),
        _ => Err(format!(
            "ambiguous affinity: local CPUs {cpus:?} span scopes {scopes:?}"
        )),
    }
}

fn uncore_scope_from_topology(topology: &CpuTopology) -> Result<UncoreScope, String> {
    Ok(UncoreScope {
        die_group_id: topology.level_id(TopologyLevelKind::DieGroup),
        die_id: topology.level_id(TopologyLevelKind::Die),
        package_id: topology
            .level_id(TopologyLevelKind::Package)
            .ok_or_else(|| format!("CPU {} topology is missing package level", topology.cpu))?,
    })
}

fn discovery_bar(
    vsec: UncoreDiscoveryVsec,
    mut read: impl FnMut(u64) -> Result<u32, String>,
) -> Result<u64, String> {
    // Linux uncore_discovery_pci accepts only the BAR indicator here.
    if vsec.address != 0 || vsec.tbir > 5 {
        return Err(format!(
            "invalid table offset 0x{:x} or BAR index {}",
            vsec.address, vsec.tbir
        ));
    }
    let (low, high) = BarSlots::Standard.memory_bar(vsec.tbir, &mut read)?;
    let bar = decode_discovery_bar(low, high);
    if bar == 0 {
        return Err(format!("unassigned BAR {}", vsec.tbir));
    }
    Ok(bar)
}

#[derive(Debug)]
struct DiscoveryTable {
    last: u64,
    boxes: Vec<UncoreBoxDiscovery>,
}

fn discover_uncore_boxes_from_bar(bar: u64, box_type: u16) -> Result<DiscoveryTable, String> {
    let mmio = metal::mmio::Mmio::open(bar)?;
    read_discovery_table(bar, box_type, |offset| read_discovery_words(&mmio, offset))
}

fn read_discovery_table(
    bar: u64,
    box_type: u16,
    mut read: impl FnMut(u64) -> Result<[u64; 3], String>,
) -> Result<DiscoveryTable, String> {
    // Both the global header and each descriptor contain three u64 words.
    // Check the header before reading it, then bound all descriptor reads.
    let header_last = bar
        .checked_add(23)
        .ok_or_else(|| "discovery header address overflow".to_string())?;
    let global = UncoreGlobalDiscovery::from_words(read(0)?);
    if global.max_units != 0 && global.stride < 3 {
        return Err(format!(
            "invalid discovery stride {} words for {} units, expected at least 3",
            global.stride, global.max_units
        ));
    }
    let stride = u64::from(global.stride) * 8;
    let last = u64::from(global.max_units)
        .checked_mul(stride)
        .and_then(|offset| header_last.checked_add(offset))
        .ok_or_else(|| format!("discovery table address overflow for {global:?}"))?;
    let mut boxes = Vec::new();

    for slot in 1..=global.max_units {
        let words = read(u64::from(slot) * stride)?;
        // The third word alone can identify a supported MSR box.
        if words == [0; 3] {
            continue;
        }

        let box_pmu = UncoreBoxDiscovery::from_words(words);
        // IIO and PCU share the scope's MSR space, even across BARs. Keep
        // malformed descriptors for validation with their scope and source.
        let relevant = match box_type {
            IIO_BOX_TYPE | PCU_BOX_TYPE => matches!(box_pmu.box_type, IIO_BOX_TYPE | PCU_BOX_TYPE),
            IMC_BOX_TYPE => box_pmu.box_type == IMC_BOX_TYPE,
            _ => {
                box_pmu.box_type == box_type
                    && box_pmu.is_valid()
                    && box_pmu.bit_width <= 64
                    && box_pmu.num_registers >= 4
            }
        };
        if relevant {
            boxes.push(box_pmu);
        }
    }

    Ok(DiscoveryTable { last, boxes })
}

fn read_discovery_words(mmio: &metal::mmio::Mmio, offset: u64) -> Result<[u64; 3], String> {
    Ok([
        mmio.read_u64(offset)?,
        mmio.read_u64(offset + 8)?,
        mmio.read_u64(offset + 16)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::topology::TopologyLevel;

    const A: PciLocation = PciLocation {
        group: 0,
        bus: 0x7f,
        device: 5,
        function: 0,
    };
    const B: PciLocation = PciLocation { bus: 0xff, ..A };

    fn topology(cpu: u32, package: u32) -> CpuTopology {
        CpuTopology {
            cpu,
            levels: vec![TopologyLevel {
                id: package,
                kind: TopologyLevelKind::Package,
                shift: 3,
            }],
            x2apic_id: cpu,
        }
    }

    fn fixture_table(bar: u64, boxes: Vec<UncoreBoxDiscovery>) -> DiscoveryTable {
        DiscoveryTable {
            last: bar + (boxes.len() as u64 + 1) * 24 - 1,
            boxes,
        }
    }

    fn iio(id: u16) -> UncoreBoxDiscovery {
        UncoreBoxDiscovery::from_words([
            4 | (2 << 8) | (48 << 16) | (8 << 24),
            0x3000 + u64::from(id) * 0x10,
            1 | (u64::from(id) << 16),
        ])
    }

    #[test]
    fn affinity_must_identify_exactly_one_complete_scope_in_either_order() {
        let topologies = [topology(0, 0), topology(8, 1)];
        let map = |cpus: Vec<u32>| {
            boxes_by_scope(
                1,
                &topologies,
                &[(A, 0x1000)],
                |_| Ok(cpus.clone()),
                |bar, _| Ok(fixture_table(bar, vec![iio(0)])),
            )
            .unwrap_err()
        };
        let error = map(vec![0, 8]);
        assert_eq!(error, map(vec![8, 0]));
        assert!(
            error.contains("ambiguous")
                && error.contains("0000:7f:05.0")
                && error.contains("package_id: 1"),
            "{error}"
        );
        assert!(map(vec![]).contains("empty local CPU"));
        assert!(map(vec![9]).contains("no CPU topology"));
        assert!(map(vec![0, 9]).contains("no CPU topology"));
        assert!(map(vec![0]).contains("missing SPR/EMR PMON boxes of type 1"));

        for kind in [TopologyLevelKind::Die, TopologyLevelKind::DieGroup] {
            let mut dies = [topology(0, 0), topology(8, 0)];
            for (id, cpu) in dies.iter_mut().enumerate() {
                cpu.levels.push(TopologyLevel {
                    id: id as u32,
                    kind,
                    shift: 2,
                });
            }
            assert!(
                scope_from_local_cpus(&[8, 0], &dies)
                    .unwrap_err()
                    .contains("ambiguous")
            );
        }
        let mut invalid = topology(8, 0);
        invalid.levels.clear();
        assert!(
            scope_from_local_cpus(&[0, 8], &[topology(0, 0), invalid])
                .unwrap_err()
                .contains("CPU 8")
        );
    }

    #[test]
    fn merges_distinct_stacks_and_keeps_the_same_msr_on_other_packages() {
        let cpus = [topology(0, 0), topology(1, 0), topology(8, 1)];
        let mut tables = [(A, 0x1000), (B, 0x2000), (B, 0x3000)];
        for local in [[0, 1], [1, 0]] {
            tables.reverse();
            let mut probes = 0;
            let mut sockets = boxes_by_scope(
                1,
                &cpus,
                &tables,
                |device| {
                    probes += 1;
                    Ok(if device == A { vec![8] } else { local.to_vec() })
                },
                |bar, _| {
                    let boxes = if bar == 0x2000 {
                        vec![iio(3), iio(2)]
                    } else {
                        vec![iio(0)]
                    };
                    Ok(fixture_table(bar, boxes))
                },
            )
            .unwrap();
            assert_eq!(probes, 2);
            assert_eq!(sockets.len(), 2);
            sockets.sort_by_key(|socket| socket.scope);
            sockets[0].boxes.sort_by_key(|unit| unit.box_id);
            assert_eq!(sockets[0].scope.package_id, 0);
            assert_eq!(sockets[0].boxes, [iio(0), iio(2), iio(3)]);
            assert_eq!(sockets[1].scope.package_id, 1);
            assert_eq!(sockets[1].boxes, [iio(0)]);
        }
    }

    #[test]
    fn rejects_unique_iio_control_belonging_to_another_stack() {
        let mut unit = iio(0);
        unit.box_control = 0x3010;
        let error = boxes_by_scope(
            1,
            &[topology(8, 3)],
            &[(A, 0x1000)],
            |_| Ok(vec![8]),
            |bar, _| Ok(fixture_table(bar, vec![unit])),
        )
        .unwrap_err();
        for detail in [
            "0000:7f:05.0",
            "BAR 0x1000",
            "IIO",
            "ID 0",
            "package_id: 3",
            "0x3010",
            "expected 0x3000",
        ] {
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn malformed_iio_entries_cannot_disappear_behind_a_valid_stack() {
        let layout = 4 | (2 << 8) | (48 << 16) | (8 << 24);
        let discover = |entry| {
            boxes_by_scope(
                IIO_BOX_TYPE,
                &[topology(8, 3)],
                &[(A, 0x1000)],
                |_| Ok(vec![8]),
                |bar, kind| {
                    read_discovery_table(bar, kind, |offset| {
                        Ok(match offset {
                            0 => [(2 << 16) | (4 << 8), 0, 0],
                            32 => [layout, 0x30b0, 1 | (11 << 16)],
                            64 => entry,
                            _ => panic!("unexpected discovery offset {offset}"),
                        })
                    })
                },
            )
        };
        for (entry, detail) in [
            ([layout, 0, 1], "expected 0x3000"),
            ([layout - 1, 0x3000, 1], "3 counters"),
            ([layout + (17 << 16), 0x3000, 1], "width 65"),
        ] {
            let error = discover(entry).unwrap_err();
            assert!(error.contains("ID 0") && error.contains(detail), "{error}");
        }
        for access in 1..=3_u64 {
            let sockets = discover([layout | (access << 62), 0x3010, 1]).unwrap();
            assert_eq!(sockets[0].boxes, [iio(11)]);
        }
    }

    #[test]
    fn rejects_repeated_tables_and_conflicting_units_within_or_across_tables() {
        let cpus = [topology(0, 0)];
        for other in [A, B] {
            let mut reads = 0;
            let error = boxes_by_scope(
                1,
                &cpus,
                &[(A, 0x1000), (other, 0x1000)],
                |_| Ok(vec![0]),
                |bar, _| {
                    reads += 1;
                    Ok(fixture_table(bar, vec![iio(0)]))
                },
            )
            .unwrap_err();
            assert!(
                error.contains("duplicate PMON discovery BAR 0x1000"),
                "{error}"
            );
            assert_eq!(reads, 1);
        }
        for (unit, reason) in [
            (iio(0), "duplicate box"),
            (
                UncoreBoxDiscovery {
                    box_id: 0,
                    ..iio(1)
                },
                "duplicate box",
            ),
            (
                UncoreBoxDiscovery {
                    box_id: 1,
                    ..iio(0)
                },
                "share control",
            ),
        ] {
            for split in [false, true] {
                let error = boxes_by_scope(
                    1,
                    &cpus,
                    &[(A, 0x1000), (B, 0x2000)],
                    |_| Ok(vec![0]),
                    |bar, _| {
                        let boxes = if !split {
                            vec![iio(0), unit]
                        } else if bar == 0x1000 {
                            vec![iio(0)]
                        } else {
                            vec![unit]
                        };
                        Ok(fixture_table(bar, boxes))
                    },
                )
                .unwrap_err();
                assert!(error.contains(reason) && error.contains("PCI"), "{error}");
            }
        }
    }

    #[test]
    fn unsupported_stacks_do_not_cover_a_missing_scope() {
        for unsupported in [
            iio(12),
            UncoreBoxDiscovery {
                access_type: 1,
                ..iio(0)
            },
        ] {
            let error = boxes_by_scope(
                1,
                &[topology(0, 0), topology(8, 1)],
                &[(A, 0x1000), (B, 0x2000)],
                |location| Ok(if location == A { vec![0] } else { vec![8] }),
                |bar, _| {
                    let unit = if bar == 0x1000 { iio(0) } else { unsupported };
                    Ok(fixture_table(bar, vec![unit]))
                },
            )
            .unwrap_err();
            assert!(
                error.contains("missing") && error.contains("package_id: 1"),
                "{error}"
            );
        }
    }

    fn descriptor(kind: u16, id: u16, base: u64, control: u8, counter: u8) -> [u64; 3] {
        [
            4 | (u64::from(control) << 8)
                | (48 << 16)
                | (u64::from(counter) << 24)
                | (u64::from(kind == IMC_BOX_TYPE) << 62),
            base,
            u64::from(kind) | (u64::from(id) << 16),
        ]
    }

    fn read_entries(bar: u64, kind: u16, entries: &[[u64; 3]]) -> Result<DiscoveryTable, String> {
        read_discovery_table(bar, kind, |offset| {
            Ok(if offset == 0 {
                [(entries.len() as u64) << 16 | (3 << 8), 0, 0]
            } else {
                entries[offset as usize / 24 - 1]
            })
        })
    }

    fn discover_entries(
        kind: u16,
        entries: &[[u64; 3]],
    ) -> Result<Vec<UncoreDiscoverySocketBoxes>, String> {
        boxes_by_scope(
            kind,
            &[topology(8, 3)],
            &[(A, 0x1000)],
            |_| Ok(vec![8]),
            |bar, kind| read_entries(bar, kind, entries),
        )
    }

    #[test]
    fn identity_only_msr_boxes_are_checked_in_either_order_by_both_collectors() {
        let stack = descriptor(IIO_BOX_TYPE, 1, 0x3010, 2, 8);
        let pcu = descriptor(PCU_BOX_TYPE, 1, 0x4000, 2, 8);
        for (kind, good) in [(IIO_BOX_TYPE, stack), (PCU_BOX_TYPE, pcu)] {
            for (bad, identity, reason) in [
                ([0, 0, 0x70004], "PCU box ID 7", "missing unit control base"),
                ([0, 0, 1], "IIO box ID 0", "expected 0x3000"),
            ] {
                for entries in [[good, bad], [bad, good]] {
                    let error = discover_entries(kind, &entries).unwrap_err();
                    for detail in [
                        "0000:7f:05.0",
                        "BAR 0x1000",
                        "package_id: 3",
                        identity,
                        reason,
                    ] {
                        assert!(error.contains(detail), "{error}");
                    }
                }
            }
            let ignored = [good, [0; 3], [0, 0, 42], [0, 0, 0xc0001], [0, 0, 6]];
            let sockets = discover_entries(kind, &ignored).unwrap();
            assert_eq!(sockets[0].boxes, [UncoreBoxDiscovery::from_words(good)]);
        }
    }

    #[test]
    fn rejects_pcu_alias_of_live_rmid_before_probe() {
        let pcu = [0x08300204, 0xc8f, 4];
        let error = discover_entries(PCU_BOX_TYPE, &[pcu]).unwrap_err();
        for detail in ["PCU box ID 0", "unit control", "0xc8f", "IA32_PQR_ASSOC"] {
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn rejects_imc_alias_of_discovery_header_before_probe() {
        let channel = descriptor(IMC_BOX_TYPE, 1, 0x1000, 0x40, 8);
        let unsupported = [channel[0] & !(3 << 62), 0, 7 << 16 | 6];
        let error = discover_entries(IMC_BOX_TYPE, &[channel, [0; 3], unsupported]).unwrap_err();
        for detail in ["IMC box ID 1", "unit control", "0x1000", "discovery table"] {
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn rejects_iio_pcu_msr_collisions_in_either_order_within_and_across_bars() {
        let stack = [0x08300204, 0x3000, 1];
        for (pcu, address) in [
            ([0x08300204, 0x3000, 4], "0x3000"),
            // Only one derived register overlaps in each of these cases.
            (descriptor(PCU_BOX_TYPE, 0, 0x2ff0, 2, 0x15), "0x3005"),
            (descriptor(PCU_BOX_TYPE, 0, 0x2ff0, 0x1b, 8), "0x300b"),
            (descriptor(PCU_BOX_TYPE, 0, 0x37f0, 2, 0xe), "0x3800"),
            (descriptor(PCU_BOX_TYPE, 0, 0x37f0, 0x1f, 8), "0x380f"),
        ] {
            for kind in [IIO_BOX_TYPE, PCU_BOX_TYPE] {
                let mut tables = [(A, 0x1000), (B, 0x2000)];
                for entries in [[stack, pcu], [pcu, stack]] {
                    let same = discover_entries(kind, &entries).unwrap_err();
                    let split = boxes_by_scope(
                        kind,
                        &[topology(8, 3)],
                        &tables,
                        |_| Ok(vec![8]),
                        |bar, kind| {
                            read_entries(bar, kind, &[if bar == 0x1000 { stack } else { pcu }])
                        },
                    )
                    .unwrap_err();
                    tables.reverse();
                    assert!(split.contains("BAR 0x2000"), "{split}");
                    for error in [same, split] {
                        assert!(
                            error.contains("share control") || error.contains("overlaps"),
                            "{error}"
                        );
                        for detail in ["IIO box ID 0", "PCU box ID 0", "BAR 0x1000", address] {
                            assert!(error.contains(detail), "{error}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_static_msr_conflicts_even_if_the_table_omits_the_owner() {
        let stack = descriptor(IIO_BOX_TYPE, 1, 0x3010, 2, 8);
        for (pcu, owner, address) in [
            (descriptor(4, 0, 0xc8d, 4, 8), "IA32_QM_EVTSEL", "0xc8d"),
            (descriptor(4, 0, 0xc8e, 2, 8), "IA32_QM_CTR", "0xc8e"),
            ([0x08300204, 0xc8f, 4], "IA32_PQR_ASSOC", "0xc8f"),
            ([0x08300204, 0xca0, 4], "MSR_RMID_SNC_CONFIG", "0xca0"),
            ([0x08300204, 0x606, 4], "MSR_RAPL_POWER_UNIT", "0x606"),
            ([0x08300204, 0x611, 4], "MSR_PKG_ENERGY_STATUS", "0x611"),
            ([0x08300204, 0x619, 4], "MSR_DRAM_ENERGY_STATUS", "0x619"),
            ([0x08300204, 0x10, 4], "IA32_TSC", "0x10"),
            (descriptor(4, 0, 0xc80, 0xf, 2), "IA32_PQR_ASSOC", "0xc8f"),
            (descriptor(4, 0, 0xc80, 2, 0xf), "IA32_PQR_ASSOC", "0xc8f"),
            // The fourth control is cleared and the third counter is read.
            (descriptor(4, 0, 0xc80, 0xa, 2), "IA32_QM_EVTSEL", "0xc8d"),
            (descriptor(4, 0, 0x600, 2, 0x17), "DRAM_ENERGY", "0x619"),
            (descriptor(4, 0, 0x6, 8, 2), "IA32_TSC", "0x10"),
            ([0x08300204, 0x3400, 4], "IRP stack 0", "0x3400"),
            // A disjoint base can still put a control or counter on an IRP MSR.
            (descriptor(4, 0, 0x33f0, 0xd, 2), "IRP stack 0", "0x3400"),
            (descriptor(4, 0, 0x33f0, 2, 0x13), "IRP stack 0", "0x3403"),
            (descriptor(4, 0, 0x34a1, 3, 0x18), "IRP stack 11", "0x34b9"),
            (descriptor(4, 0, 0x2000, 2, 8), "CHA 0", "0x2000"),
            (descriptor(4, 0, 0x1ff0, 2, 0x15), "CHA 0", "0x2005"),
            (descriptor(4, 0, 0x1ff0, 2, 0x1b), "CHA 0", "0x200b"),
            (descriptor(4, 0, 0x27fc, 6, 2), "CHA 127", "0x27fe"),
            (descriptor(4, 0, 0x2ff0, 2, 0xd), "CHA count", "0x2ffe"),
            (descriptor(4, 0, 0x3000, 2, 8), "IIO box ID 0", "0x3000"),
            (descriptor(4, 0, 0x30bb, 2, 8), "IIO box ID 11", "0x30bb"),
            (descriptor(4, 0, 0x37f0, 2, 0xe), "IIO box ID 0", "0x3800"),
            (descriptor(4, 0, 0x38bf, 2, 8), "IIO box ID 11", "0x38bf"),
        ] {
            let error = discover_entries(PCU_BOX_TYPE, &[pcu]).unwrap_err();
            for detail in [
                "PCI 0000:7f:05.0",
                "BAR 0x1000",
                "package_id: 3",
                "PCU box ID 0",
                owner,
                address,
            ] {
                assert!(error.contains(detail), "{pcu:x?}: {error}");
            }
            for kind in [PCU_BOX_TYPE, IIO_BOX_TYPE] {
                for entries in [[pcu, stack], [stack, pcu]] {
                    assert_eq!(discover_entries(kind, &entries).unwrap_err(), error);
                }
            }
        }
    }

    #[test]
    fn static_msr_checks_preserve_disjoint_and_inactive_slots() {
        for pcu in [
            [0x08300204, 0x1c00, 4],
            [0x08400204, 0x1c10, 4],
            // Sparse registers around the CPU collectors, including a fourth
            // (unread) counter on IA32_QM_EVTSEL.
            descriptor(4, 0, 0xc80, 2, 0xa),
            descriptor(4, 0, 0x600, 2, 8),
            // Only the unused fourth counter would hit IIO stack 1's unit
            // control or IRP stack 0's first counter, respectively.
            descriptor(4, 0, 0x2ff0, 2, 0x1d),
            descriptor(4, 0, 0x3404, 6, 1),
            // 0x340e is not used for IIO clockticks.
            descriptor(4, 0, 0x3401, 3, 0xb),
            descriptor(4, 0, 0x27ff, 2, 8),
            descriptor(4, 0, 0x34c0, 2, 8),
        ] {
            let sockets = discover_entries(PCU_BOX_TYPE, &[pcu, [0; 3]]).unwrap();
            assert_eq!(sockets[0].boxes, [UncoreBoxDiscovery::from_words(pcu)]);
        }
        let pcu = descriptor(PCU_BOX_TYPE, 0, 0x1c00, 2, 8);
        let error = discover_entries(PCU_BOX_TYPE, &[pcu, [0, 0, 4]]).unwrap_err();
        assert!(error.contains("duplicate box type 4 ID 0"), "{error}");
    }

    #[test]
    fn disjoint_msr_boxes_can_reuse_ids_and_repeat_in_other_scopes() {
        let stack = descriptor(IIO_BOX_TYPE, 0, 0x3000, 2, 8);
        // PCU's unused fourth counter would alias IIO's first PCIe counter.
        let pcu = descriptor(PCU_BOX_TYPE, 0, 0x37f0, 2, 0xd);
        let imc = descriptor(IMC_BOX_TYPE, 0, 0x3000, 0x40, 8);
        for (kind, requested, other) in [(IIO_BOX_TYPE, stack, pcu), (PCU_BOX_TYPE, pcu, stack)] {
            let sockets = boxes_by_scope(
                kind,
                &[topology(0, 0), topology(8, 1)],
                &[(A, 0x1000), (B, 0x2000)],
                |device| Ok(vec![if device == A { 0 } else { 8 }]),
                |bar, kind| read_entries(bar, kind, &[stack, pcu, imc]),
            )
            .unwrap();
            assert_eq!(sockets.len(), 2);
            for socket in sockets {
                assert_eq!(socket.boxes, [UncoreBoxDiscovery::from_words(requested)]);
            }
            assert!(discover_entries(kind, &[requested]).is_ok());
            let error = discover_entries(kind, &[other]).unwrap_err();
            assert!(error.contains(&format!("missing SPR/EMR PMON boxes of type {kind}")));
        }
        let conflict = descriptor(PCU_BOX_TYPE, 0, 0x3000, 2, 8);
        let sockets = discover_entries(IMC_BOX_TYPE, &[stack, conflict, imc]).unwrap();
        assert_eq!(sockets[0].boxes, [UncoreBoxDiscovery::from_words(imc)]);
    }

    #[test]
    fn msr_discovery_skips_unrelated_devices_but_checks_the_other_supported_type() {
        let stack = descriptor(IIO_BOX_TYPE, 0, 0x3000, 2, 8);
        let pcu = descriptor(PCU_BOX_TYPE, 0, 0x700, 2, 8);
        let unrelated = [
            descriptor(IMC_BOX_TYPE, 0, 0x3000, 0x40, 8),
            descriptor(42, 0, 0x3000, 2, 8),
            descriptor(IIO_BOX_TYPE, 12, 0x3000, 2, 8),
            [pcu[0] | (1 << 62), pcu[1], pcu[2]],
        ];
        for (kind, good, mut bad) in [(IIO_BOX_TYPE, stack, pcu), (PCU_BOX_TYPE, pcu, stack)] {
            boxes_by_scope(
                kind,
                &[topology(8, 3)],
                &[(A, 0x1000), (B, 0x2000)],
                |device| {
                    assert_eq!(device, A);
                    Ok(vec![8])
                },
                |bar, kind| match bar {
                    0x1000 => read_entries(bar, kind, &[good]),
                    _ => read_entries(bar, kind, &unrelated),
                },
            )
            .unwrap();
            bad[0] -= 1;
            let error = discover_entries(kind, &[good, bad]).unwrap_err();
            assert!(error.contains("3 counters"), "{error}");
        }
    }

    #[test]
    fn malformed_imc_and_pcu_entries_cannot_hide_beside_a_valid_box() {
        for (kind, control, counter) in [(IMC_BOX_TYPE, 0x40, 8), (PCU_BOX_TYPE, 2, 8)] {
            let good = descriptor(kind, 1, 0x4000, control, counter);
            let [layout, base, id] = descriptor(kind, 7, 0x2000, control, counter);
            for (bad, reason) in [
                ([layout, 0, id], "0x0"),
                ([layout - 4, base, id], "0 counters"),
                ([layout - 1, base, id], "3 counters"),
                ([layout - (48 << 16), base, id], "width 0"),
                ([layout + (17 << 16), base, id], "width 65"),
                ([layout & !(0xff << 8), base, id], "control"),
                ([layout & !(0xff << 24), base, id], "counter"),
            ] {
                for entries in [[good, bad], [bad, good]] {
                    let error = discover_entries(kind, &entries).unwrap_err();
                    for detail in [
                        "0000:7f:05.0",
                        "BAR 0x1000",
                        "package_id: 3",
                        "ID 7",
                        reason,
                    ] {
                        assert!(error.contains(detail), "{error}");
                    }
                }
            }
            for access in 0..=3_u64 {
                if access != layout >> 62 {
                    let unsupported = [(layout & !(3 << 62)) | (access << 62), 0, id];
                    let sockets = discover_entries(kind, &[good, [0; 3], unsupported]).unwrap();
                    assert_eq!(sockets[0].boxes, [UncoreBoxDiscovery::from_words(good)]);
                }
            }
        }
    }

    #[test]
    fn rejects_distinct_bases_mapping_to_the_same_controls_and_counters() {
        for (kind, first, second, address) in [
            (
                IMC_BOX_TYPE,
                descriptor(IMC_BOX_TYPE, 2, 0x10000, 0x40, 0x80),
                descriptor(IMC_BOX_TYPE, 3, 0x10010, 0x30, 0x70),
                "0x10040",
            ),
            (
                PCU_BOX_TYPE,
                descriptor(PCU_BOX_TYPE, 2, 0x700, 4, 12),
                descriptor(PCU_BOX_TYPE, 3, 0x702, 2, 10),
                "0x704",
            ),
            // Distinct controls can still alias counters.
            (
                IMC_BOX_TYPE,
                descriptor(IMC_BOX_TYPE, 2, 0x10000, 0x40, 0x80),
                descriptor(IMC_BOX_TYPE, 3, 0x10020, 0x40, 0x60),
                "0x10080",
            ),
            (
                PCU_BOX_TYPE,
                descriptor(PCU_BOX_TYPE, 2, 0x700, 4, 12),
                descriptor(PCU_BOX_TYPE, 3, 0x702, 6, 10),
                "0x70c",
            ),
        ] {
            let error = discover_entries(kind, &[first, second]).unwrap_err();
            for detail in ["ID 2", "ID 3", "overlaps", address] {
                assert!(error.contains(detail), "{error}");
            }
        }
    }

    #[test]
    fn checks_each_imc_range_against_an_empty_table_in_either_order() {
        // The other BAR contains only the header at 0x2000..=0x2017.
        let discover = |tables: &[_], base| {
            boxes_by_scope(
                IMC_BOX_TYPE,
                &[topology(8, 3)],
                tables,
                |device| {
                    assert_eq!(device, A);
                    Ok(vec![8])
                },
                |bar, kind| {
                    if bar == 0x1000 {
                        read_entries(bar, kind, &[descriptor(kind, 1, base, 0x80, 0xc0)])
                    } else {
                        read_entries(bar, kind, &[])
                    }
                },
            )
        };
        let mut tables = [(A, 0x1000), (B, 0x2000)];
        for (base, role) in [
            (0x2000 - 3, "unit control"),
            (0x2000 - 0x8f, "control"),
            (0x2000 - 0xdf, "counter"),
            (0x2000 - 0x57, "fixed control"),
            (0x2017 - 0x38, "fixed counter"),
        ] {
            let error = discover(&tables, base).unwrap_err();
            tables.reverse();
            assert_eq!(error, discover(&tables, base).unwrap_err());
            for detail in ["0000:7f:05.0", "0000:ff:05.0", "BAR 0x2000", "0x2017"] {
                assert!(error.contains(detail), "{error}");
            }
            assert!(error.contains(&format!(": {role} at")), "{error}");
        }
        // Immediately before, immediately after, and a table in the unused
        // gap between the fixed control and the programmable controls.
        for base in [0x2000 - 0xe0, 0x2018, 0x2000 - 0x58] {
            let sockets = discover(&tables, base).unwrap();
            assert_eq!(sockets[0].boxes[0].box_control, base);
        }
    }

    #[test]
    fn protects_final_slot_even_when_the_other_table_or_slot_is_filtered() {
        let mut tables = [(A, 0x1000), (B, 0x2000)];
        let unrelated = descriptor(PCU_BOX_TYPE, 0, 0x1c00, 2, 8);
        let other = descriptor(IMC_BOX_TYPE, 0, 0x8000, 0x40, 8);
        for first in [other, unrelated] {
            let mut cpus = vec![topology(0, 0)];
            if first == other {
                cpus.push(topology(8, 1));
            }
            for last in [[0; 3], unrelated] {
                let discover = |tables: &[_], base| {
                    boxes_by_scope(
                        IMC_BOX_TYPE,
                        &cpus,
                        tables,
                        |device| Ok(vec![if device == A { 0 } else { 8 }]),
                        |bar, kind| {
                            if bar == 0x1000 {
                                let channel = descriptor(kind, 0, base, 0x40, 8);
                                return read_entries(bar, kind, &[channel]);
                            }
                            read_discovery_table(bar, kind, |offset| {
                                Ok(match offset {
                                    0 => [(3 << 16) | (8 << 8), 0, 0],
                                    64 => first,
                                    128 => [0; 3],
                                    192 => last,
                                    _ => panic!("unexpected offset {offset}"),
                                })
                            })
                        },
                    )
                };
                let error = discover(&tables, 0x20d7).unwrap_err();
                tables.reverse();
                assert_eq!(error, discover(&tables, 0x20d7).unwrap_err());
                for detail in ["IMC box ID 0", "BAR 0x1000", "BAR 0x2000", "0x20d7"] {
                    assert!(error.contains(detail), "{error}");
                }
                assert_eq!(discover(&tables, 0x20d8).unwrap().len(), cpus.len());
            }
        }
    }

    #[test]
    fn checks_table_extents_in_address_order_even_for_msr_discovery() {
        let discover = |tables: &[_], count, stride| {
            boxes_by_scope(
                PCU_BOX_TYPE,
                &[topology(0, 0)],
                tables,
                |device| {
                    assert_eq!(device, B);
                    Ok(vec![0])
                },
                |bar, kind| {
                    if bar == 0x5000 {
                        return read_entries(bar, kind, &[[0x08300204, 0x1c00, 4]]);
                    }
                    read_discovery_table(bar, kind, |offset| {
                        Ok(if offset == 0 {
                            [(count << 16) | (stride << 8), 0, 0]
                        } else {
                            [0; 3]
                        })
                    })
                },
            )
        };
        let mut tables = [(A, 0x1000), (B, 0x5000)];
        let error = discover(&tables, 512_u64, 4_u64).unwrap_err();
        tables.reverse();
        assert_eq!(error, discover(&tables, 512, 4).unwrap_err());
        for detail in ["BAR 0x1000", "BAR 0x5000", "overlaps", "0x5017"] {
            assert!(error.contains(detail), "{error}");
        }
        // 409 * 5 words plus the last three words is exactly 16 KiB.
        assert_eq!(discover(&tables, 409, 5).unwrap().len(), 1);
    }

    #[test]
    fn checks_table_overflow_before_reading_the_affected_records() {
        let error = read_discovery_table(u64::MAX - 22, IMC_BOX_TYPE, |_| {
            panic!("overflowing header must not be read")
        })
        .unwrap_err();
        assert!(error.contains("header address overflow"), "{error}");

        let header = [(1023 << 16) | (255 << 8), 0, 0];
        let base = u64::MAX - 1023 * 255 * 8 - 23;
        let error = read_discovery_table(base + 1, IMC_BOX_TYPE, |offset| {
            assert_eq!(offset, 0);
            Ok(header)
        })
        .unwrap_err();
        assert!(error.contains("table address overflow"), "{error}");
        let table = read_discovery_table(base, IMC_BOX_TYPE, |offset| {
            Ok(if offset == 0 { header } else { [0; 3] })
        })
        .unwrap();
        assert_eq!(table.last, u64::MAX);
    }

    #[test]
    fn rejects_short_table_strides_before_reading_any_unit() {
        for stride in 0..3 {
            let error = read_discovery_table(0x1000, IMC_BOX_TYPE, |offset| {
                assert_eq!(offset, 0);
                Ok([(1 << 16) | (stride << 8), 0, 0])
            })
            .unwrap_err();
            assert!(error.contains("stride"), "{error}");
        }
        assert!(
            read_discovery_table(0x1000, IMC_BOX_TYPE, |_| Ok([0; 3]))
                .unwrap()
                .boxes
                .is_empty()
        );
    }

    #[test]
    fn rejects_incompatible_widths_and_overflow_of_used_registers() {
        let mut wide = descriptor(IMC_BOX_TYPE, 0, 0x10000, 0x40, 8);
        wide[0] += 16 << 16;
        for (kind, entry, detail) in [
            (IMC_BOX_TYPE, wide, "width 64"),
            // The last byte must fit even when the start address fits.
            (
                IMC_BOX_TYPE,
                descriptor(IMC_BOX_TYPE, 0, u64::MAX - 0x9e, 0x40, 0x80),
                "overflow",
            ),
            (
                IMC_BOX_TYPE,
                descriptor(IMC_BOX_TYPE, 0, u64::MAX - 0x50, 0x40, 8),
                "fixed control address overflow",
            ),
            (
                PCU_BOX_TYPE,
                descriptor(PCU_BOX_TYPE, 0, u64::from(u32::MAX) - 9, 2, 8),
                "0x100000000",
            ),
        ] {
            let error = discover_entries(kind, &[entry]).unwrap_err();
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn checks_partial_overlaps_and_cross_role_aliases_within_a_box() {
        for (kind, control, counter, detail) in [
            (IMC_BOX_TYPE, 3, 0x80, "unit control"),
            (IMC_BOX_TYPE, 0x40, 0x4f, "overlaps control"),
            (IMC_BOX_TYPE, 0x40, 0x19, "fixed counter"),
            (IMC_BOX_TYPE, 0x45, 8, "fixed control"),
            (PCU_BOX_TYPE, 2, 5, "overlaps counter"),
        ] {
            let entry = descriptor(kind, 0, 0x4000, control, counter);
            let error = discover_entries(kind, &[entry]).unwrap_err();
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn checks_mmio_across_devices_and_msr_only_within_scope() {
        let other = PciLocation { function: 1, ..A };
        let discover = |kind, entries: [[u64; 3]; 2], separate_scopes| {
            let cpus = [topology(0, 0), topology(8, u32::from(separate_scopes))];
            boxes_by_scope(
                kind,
                &cpus,
                &[(A, 0x1000), (other, 0x2000)],
                |device| Ok(vec![if device == A { 0 } else { 8 }]),
                |bar, kind| read_entries(bar, kind, &[entries[usize::from(bar == 0x2000)]]),
            )
        };
        let first = descriptor(IMC_BOX_TYPE, 0, 0x10000, 0x40, 8);
        for (base, role) in [
            (0x10027, "counter"),
            (0x10036, "fixed counter"),
            (0x10057, "fixed control"),
        ] {
            let second = descriptor(IMC_BOX_TYPE, 1, base, 0x60, 0x80);
            for entries in [[first, second], [second, first]] {
                let error = discover(IMC_BOX_TYPE, entries, true).unwrap_err();
                for detail in ["0000:7f:05.0", "0000:7f:05.1", role, "unit control"] {
                    assert!(error.contains(detail), "{error}");
                }
            }
        }
        // Adjacent channels on one bus, including unaligned register accesses.
        let second = descriptor(IMC_BOX_TYPE, 1, 0x10058, 0x41, 9);
        assert_eq!(
            discover(IMC_BOX_TYPE, [first, second], false)
                .unwrap()
                .len(),
            2
        );

        let first = descriptor(PCU_BOX_TYPE, 0, 0x700, 4, 12);
        for base in [0x707, 0x70e] {
            let second = descriptor(PCU_BOX_TYPE, 1, base, 0x12, 0x18);
            let error = discover(PCU_BOX_TYPE, [first, second], false).unwrap_err();
            assert!(
                error.contains("unit control") && error.contains("overlaps"),
                "{error}"
            );
            assert_eq!(
                discover(PCU_BOX_TYPE, [first, second], true).unwrap().len(),
                2
            );
        }
        let mut wide = first;
        wide[0] += 16 << 16;
        assert_eq!(discover(PCU_BOX_TYPE, [wide, wide], true).unwrap().len(), 2);
    }

    #[test]
    fn keeps_imc_channels_in_discovery_order_for_config_ids() {
        let channels = [3, 0, 1].map(|id| {
            UncoreBoxDiscovery::from_words(descriptor(
                IMC_BOX_TYPE,
                id,
                0xf002_2800 + u64::from(id) * 0x1000,
                0x40,
                8,
            ))
        });
        let mut dies = [topology(0, 0), topology(1, 0)];
        for cpu in &mut dies {
            cpu.levels.push(TopologyLevel {
                id: cpu.cpu,
                kind: TopologyLevelKind::Die,
                shift: 1,
            });
        }
        let tables = [(A, 0x1000), (B, 0x2000), (A, 0x3000)];
        let discover = |last| {
            boxes_by_scope(
                6,
                &dies,
                &tables,
                |device| Ok(vec![u32::from(device == B)]),
                |bar, _| {
                    let channel = match bar {
                        0x1000 => channels[0],
                        0x2000 => channels[1],
                        _ => last,
                    };
                    Ok(fixture_table(bar, vec![channel]))
                },
            )
        };
        let ordered = discover(channels[2])
            .unwrap()
            .into_iter()
            .flat_map(|socket| socket.boxes)
            .collect::<Vec<_>>();
        assert_eq!(ordered, channels);
        assert!(discover(channels[0]).unwrap_err().contains("duplicate box"));
    }

    #[test]
    fn rejects_same_physical_imc_on_two_scopes() {
        let channel =
            UncoreBoxDiscovery::from_words(descriptor(IMC_BOX_TYPE, 0, 0xf002_2800, 0x40, 8));
        let error = boxes_by_scope(
            6,
            &[topology(0, 0), topology(8, 1)],
            &[(A, 0x1000), (B, 0x2000)],
            |location| Ok(if location == A { vec![0] } else { vec![8] }),
            |bar, _| Ok(fixture_table(bar, vec![channel])),
        )
        .unwrap_err();
        assert!(error.contains("share control 0xf0022800"), "{error}");
    }

    fn bars(size: u64, registers: &[(u64, u32)]) -> Result<Vec<u64>, String> {
        // Fail on a repeated read even if the cycle guard regresses.
        let mut words = registers.iter().copied().collect::<BTreeMap<_, _>>();
        discovery_bars(size, |offset| {
            words
                .remove(&offset)
                .ok_or_else(|| format!("I/O error at 0x{offset:x}"))
        })
    }

    fn pcie_function(kind: u32) -> [(u64, u32); 4] {
        let bridge = matches!(kind, 4..=8);
        [
            (4, 0x0010_0000),
            (0x0c, u32::from(bridge) << 16),
            (0x34, 0x40),
            (0x40, (kind << 20) | 0x0002_0010),
        ]
    }

    fn endpoint_bars(size: u64, registers: &[(u64, u32)]) -> Result<Vec<u64>, String> {
        let mut words = pcie_function(0).to_vec();
        words.extend_from_slice(registers);
        bars(size, &words)
    }

    fn pcie_link(width: u32) -> Vec<(u64, u32)> {
        let mut words = pcie_function(0).to_vec();
        words.push((0x4c, (width << 4) | 3));
        words
    }

    #[test]
    fn rejects_link_into_secondary_pcie_lane_controls() {
        let mut record = pcie_link(4);
        record.extend([
            (0x100, 0x1101_0019),
            (0x110, 0x0001_abcd),
            (0x50, 0x0013_0000), // negotiated x1
        ]);
        let error = bars(0x1000, &record).unwrap_err();
        for detail in ["overlap", "0x100", "0x110"] {
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn bounds_every_lane_array_in_both_link_directions() {
        for (id, lengths) in [
            (0x19, [14, 20, 44]),
            (0x26, [33, 36, 48]),
            (0x27, [12, 24, 72]),
            (0x2a, [33, 36, 48]),
        ] {
            for (width, length) in [1, 4, 16].into_iter().zip(lengths) {
                let header = 0x0001_0000 | id;
                let end = 0x100_u64 + length;
                let next = end.next_multiple_of(4);
                let mut words = pcie_link(width);
                words.push((0x100, header));
                assert_eq!(bars(end, &words), Ok(vec![]), "{words:x?}");
                let error = bars(end - 1, &words).unwrap_err();
                assert!(error.contains("0x100") && !error.contains("I/O"), "{error}");
                for at in [next, next - 4] {
                    let mut forward = pcie_link(width);
                    forward.push((0x100, header | (at as u32) << 20));
                    let mut backward = pcie_link(width);
                    backward.extend([
                        (0x100, 0x0001_abcd | ((at + 0x100) as u32) << 20),
                        (at + 0x100, 0x2001_abcd),
                        (0x200, header),
                    ]);
                    if at == next {
                        forward.push((at, 0x0001_abcd));
                        assert_eq!(bars(at + 4, &forward), Ok(vec![]));
                        assert_eq!(bars(at + 0x104, &backward), Ok(vec![]));
                    } else {
                        for chain in [forward, backward] {
                            let error = bars(0x1000, &chain).unwrap_err();
                            assert!(error.contains("overlap"), "{chain:x?}: {error}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn shares_one_conventional_walk_and_header_across_lanes_rebar_and_pmon() {
        for (kind, pointer) in [(0x80, 0x34), (0x81, 0x34), (0x82, 0x14)] {
            let words = [
                (4, 0x0010_0000),
                (0x0c, kind << 16),
                (pointer, 0x1234_00f8),
                (0xf8, 0x8001), // PM ends at the conventional space limit
                (0x80, 0x0002_b410),
                (0x8c, 0xfffc_0045), // maximum x4
                (0xb4, 0x00cd),      // unknown, adjacent to the PCIe v2 record
                (0x100, 0x1141_0019),
                (0x114, 0x1381_0026),
                (0x138, 0x1501_0027),
                (0x150, 0x1741_002a),
                (0x174, 0x1801_0015),
                (0x17c, 0x20),
                (0x180, 0x0001_0023),
                (0x184, 0x0101_8086),
                (0x188, 1),
                (0x18c, 0),
                (0x10, 0x1000),
            ];
            assert_eq!(bars(0x190, &words), Ok(vec![0x1000]));
            let mut with_aer = words.to_vec();
            with_aer[13].1 = 0x1901_0023;
            with_aer.extend([(0x190, 0x0001_0001), (0x1a8, 0)]);
            assert_eq!(bars(0x1bc, &with_aer), Ok(vec![0x1000]));
            for &(at, _) in &words[..7] {
                let mut missing = words.to_vec();
                missing.retain(|&(offset, _)| offset != at);
                let error = bars(0x190, &missing).unwrap_err();
                assert!(error.contains(&format!("I/O error at 0x{at:x}")), "{error}");
            }
        }
    }

    #[test]
    fn requires_a_unique_link_in_a_well_formed_conventional_list() {
        let check = |kind: u32, pointer, caps: &[(u64, u32)]| {
            let mut words = vec![
                (0x100, 0x0001_0027),
                (4, 0x0010_0000),
                (0x0c, kind << 16),
                (if kind == 2 { 0x14 } else { 0x34 }, pointer),
            ];
            words.extend_from_slice(caps);
            bars(0x1000, &words)
        };
        for (kind, start, caps, detail) in [
            (0, 0, vec![], "missing PCIe"),
            (0, 0x38, vec![], "offset"),
            (0, 0x41, vec![], "offset"),
            (1, 0x40, vec![(0x40, 0x8101)], "offset"),
            (2, 0x7c, vec![], "offset"),
            (3, 0x40, vec![], "header type"),
            (0, 0x40, vec![(0x40, 1)], "missing PCIe"),
            (0, 0x40, vec![(0x40, u32::MAX)], "invalid"),
            (0, 0x40, vec![(0x40, 0x10)], "version"),
            (0, 0x40, vec![(0x40, 0x0092_0010)], "no link"),
            (0, 0x40, vec![(0x40, 0x00a2_0010)], "no link"),
            (0, 0xf4, vec![(0xf4, 0x0001_0010)], "truncated"),
            (0, 0xd0, vec![(0xd0, 0x0002_0010)], "truncated"),
            (0, 0x40, vec![(0x40, 0x4042)], "cycle"),
            (0, 0x40, vec![(0x40, 0x0002_8010), (0x80, 0x4001)], "cycle"),
            (0, 0x40, vec![(0x40, 0x0002_4c10)], "overlap"),
            (1, 0x40, vec![(0x40, 0x0182_7410)], "overlap"), // bridge slot
            (1, 0x40, vec![(0x40, 0x0041_6010)], "overlap"), // Root Status
            (
                0,
                0x4c,
                vec![(0x4c, 0x4001), (0x40, 0x0002_0010)],
                "overlap",
            ),
            (0, 0x40, vec![(0x40, 0x0010_4c09)], "overlap"),
            (0, 0x40, vec![(0x40, 0x0180_5405)], "overlap"),
            (
                0,
                0x40,
                vec![(0x40, 0x0002_8010), (0x80, 0x0001_0010)],
                "duplicate",
            ),
        ] {
            let error = check(kind, start, &caps).unwrap_err();
            assert!(
                error.contains(detail) && error.contains("Lane Margining"),
                "{error}"
            );
        }
        let error = bars(0x1000, &[(0x100, 0x0001_0019), (4, 0)]).unwrap_err();
        assert!(error.contains("missing conventional"), "{error}");
        for width in [0, 3, 5, 24, 33, 63] {
            let error = check(0, 0x40, &[(0x40, 0x0002_0010), (0x4c, width << 4)]).unwrap_err();
            assert!(error.contains("maximum link width"), "{error}");
        }
        for width in [2, 8, 12, 32] {
            assert_eq!(
                check(0, 0xec, &[(0xec, 0x0001_0010), (0xf8, width << 4)]),
                Ok(vec![])
            );
        }
    }

    #[test]
    fn conventional_inline_data_cannot_supply_a_pcie_header() {
        let mut words = [
            (0x100, 0x0001_0019),
            (4, 0x0010_0000),
            (0x0c, 0x0001_0000),
            (0x34, 0x40),
            (0x40, 0x0002_6014), // two bridge EA entries, following bus numbers
            (0x48, 2),
            (0x54, 2),
            (0x60, 0x0042_0010),
            (0x6c, 0x40),
        ];
        assert_eq!(bars(0x114, &words), Ok(vec![]));
        words[6].1 = 3;
        assert!(bars(0x114, &words).unwrap_err().contains("overlap"));
        words[4] = (0x40, 0x4812); // external SATA registers
        words[5] = (0x44, 0);
        words[6] = (0x54, 0x40);
        words[7].0 = 0x48;
        assert_eq!(bars(0x114, &words), Ok(vec![]));
        words[5].1 = 0xf; // inline SATA registers
        assert!(bars(0x114, &words).unwrap_err().contains("overlap"));
    }

    #[test]
    fn hypertransport_payload_cannot_supply_pcie_link_width() {
        for (command, end) in [
            (0x0000, 0x5c), // primary
            (0x1fff, 0x5c), // non-type command bits set
            (0x2000, 0x58), // secondary
            (0x3fff, 0x58),
            (0x4000, 0x58), // switch
            (0x8000, 0x48), // interrupt discovery
            (0x8800, 0x44), // revision ID
            (0x9000, 0x4c), // UnitID clumping
            (0x9800, 0x4c), // extended configuration access
            (0xa000, 0x4c), // 40-bit address mapping
            (0xa002, 0x5c), // two DMA windows
            (0xa202, 0x50), // 64-bit address mapping uses indexed data
            (0xa801, 0x4c), // programmable MSI mapping
            (0xa803, 0x44), // fixed MSI mapping
            (0xb000, 0x4c), // DirectRoute
            (0xb800, 0x50), // VCSet
            (0xc000, 0x4c), // retry mode
            (0xf800, 0x44), // unknown subtype
        ] {
            let check = |next: u32| {
                let mut words = pcie_function(0).to_vec();
                words[3].0 = u64::from(next);
                words.extend([
                    (0x40, (command << 16) | (next << 8) | 0x08),
                    (u64::from(next) + 0x0c, 0x40), // plausible x4 link
                    (0x100, 0x0001_0019),
                ]);
                bars(0x114, &words)
            };
            assert_eq!(check(end), Ok(vec![]), "HT command 0x{command:x}");
            for next in (0x44..end).step_by(4) {
                let error = check(next).unwrap_err();
                assert!(
                    error.contains("Secondary PCIe at 0x100: overlapping conventional")
                        && error.contains(&format!("0x{next:x} and 0x40")),
                    "HT command 0x{command:x}: {error}"
                );
            }
        }
    }

    #[test]
    fn hypertransport_interfaces_bound_backward_links_and_config_end() {
        for (command, length) in [(0x0000, 28), (0x2000, 24)] {
            let ht = (command << 16) | 0x08;
            let backward = |at| {
                let mut words = pcie_function(4).to_vec();
                words[2].1 = at;
                words[3].0 = u64::from(at);
                words[3].1 |= 0x4000; // PCIe points back to HT
                words.extend([(0x40, ht), (0x100, 0x0001_0012)]);
                bars(0x130, &words)
            };
            assert_eq!(backward(0x40 + length), Ok(vec![]));
            let error = backward(0x40 + length - 4).unwrap_err();
            assert!(
                error.contains("Multicast at 0x100: overlapping conventional"),
                "{error}"
            );

            let trailing = |at: u32| {
                let mut words = pcie_function(0xa).to_vec(); // event collector, no link
                words[3].1 |= at << 8;
                words.extend([(0x100, 0x0001_0001), (0x118, 0), (u64::from(at), ht)]);
                bars(0x138, &words)
            };
            assert_eq!(trailing(0x100 - length), Ok(vec![]));
            let error = trailing(0x104 - length).unwrap_err();
            assert!(
                error.contains("AER at 0x100: truncated conventional"),
                "{error}"
            );
        }
    }

    #[test]
    fn rejects_link_to_upper_dword_in_resizable_bar() {
        let record = [
            (0x100, 0x0001_0015),
            (0x108, 0x21),
            (0x0c, 0),
            (0x10, 0x1004),
            (0x14, 0x2000),
        ];
        let error = bars(0x1000, &record).unwrap_err();
        for detail in ["Resizable BAR", "0x108", "BAR 1", "upper", "BAR 0"] {
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn walks_only_advertised_extended_headers_and_pmon_payloads() {
        assert_eq!(bars(0x100, &[]), Ok(vec![]));
        assert_eq!(bars(0x1000, &[(0x100, 0)]), Ok(vec![]));
        assert_eq!(
            endpoint_bars(0x1000, &[(0x100, 0x0001_0001), (0x118, 0)]),
            Ok(vec![])
        );
        let registers = [
            (0x100, 0x3001_0001),
            (0x118, 0),
            (0x300, 0x2001_0023),
            (0x304, 0x00c1_8086),
            (0x308, 2), // unrelated DVSEC
            (0x200, 0xffc1_0023),
            (0x204, 0x0101_8086),
            (0x208, 1),
            (0x20c, 2),
            (0x10, 0),
            (0x14, 0),
            (0x18, 0xf000_0004),
            (0x1c, 0x1234),
            (0xffc, 0x0001_abcd), // unknown capability, final header fits exactly
        ];
        assert_eq!(
            endpoint_bars(0x1000, &registers),
            Ok(vec![0x1234_f000_0000])
        );
    }

    #[test]
    fn multicast_overlay_bar_dwords_cannot_be_capability_headers() {
        for kind in [4, 5, 6] {
            for at in [0x128, 0x12c] {
                let mut words = pcie_function(kind).to_vec();
                words.extend([
                    (0x100, (at as u32) << 20 | 0x0001_0012),
                    (at, 0x0001_0003), // plausible DSN inside the Overlay BAR
                ]);
                let expected = format!(
                    "overlapping extended capabilities at 0x{at:x} and 0x100, shared word 0x{at:x}"
                );
                assert_eq!(bars(0x1000, &words).unwrap_err(), expected);
                words.pop(); // Reject before reading either BAR dword.
                assert_eq!(bars(0x1000, &words).unwrap_err(), expected);
            }
        }
    }

    #[test]
    fn multicast_extent_depends_on_port_type_in_both_directions() {
        for (kind, length) in [(0, 40), (1, 40), (9, 40), (4, 48), (5, 48), (6, 48)] {
            let end = 0x100 + length;
            let mut words = pcie_function(kind).to_vec();
            words.push((0x100, 0x0001_0012));
            assert_eq!(bars(end, &words), Ok(vec![]));
            let error = bars(end - 1, &words).unwrap_err();
            assert!(
                error.contains("Multicast") && error.contains("0x100"),
                "{error}"
            );
            words[4].1 |= (end as u32) << 20;
            words.push((end, 0x0001_0003));
            assert_eq!(bars(end + 12, &words), Ok(vec![]));

            let backward = |at: u64| {
                let mut words = pcie_function(kind).to_vec();
                words.extend([
                    (0x100, 0x2001_abcd),
                    (0x200, (at as u32) << 20 | 0x0001_0003),
                    (at, 0x0001_0012),
                ]);
                bars(0x20c, &words)
            };
            assert_eq!(backward(0x200 - length), Ok(vec![]));
            for overlap in [4, 8] {
                let error = backward(0x200 - length + overlap).unwrap_err();
                assert!(
                    error.contains("overlap") && error.contains("0x200"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn pcix_v0_bridge_controls_cannot_supply_the_multicast_port_type() {
        let check = |kind, next: u32| {
            let mut words = pcie_function(kind).to_vec();
            words[3].0 = u64::from(next);
            words.extend([(0x40, (next << 8) | 0x07), (0x100, 0x0001_0012)]);
            bars(0x130, &words)
        };
        assert_eq!(check(0, 0x48), Ok(vec![]));
        assert_eq!(check(4, 0x50), Ok(vec![]));
        for at in [0x48, 0x4c] {
            let error = check(4, at).unwrap_err();
            assert!(
                error.contains("Multicast at 0x100") && error.contains("overlap"),
                "{error}"
            );
        }
    }

    #[test]
    fn multicast_propagates_conventional_list_errors() {
        let mut words = pcie_function(4).to_vec();
        words.push((0x100, 0x0001_0012));
        for &(at, _) in &words[..4] {
            let mut missing = words.clone();
            missing.retain(|&(offset, _)| offset != at);
            let error = bars(0x130, &missing).unwrap_err();
            assert_eq!(error, format!("Multicast at 0x100: I/O error at 0x{at:x}"));
        }
        words[3].1 = 0x0042_4010;
        let error = bars(0x130, &words).unwrap_err();
        assert!(
            error.contains("Multicast at 0x100") && error.contains("cycle"),
            "{error}"
        );
    }

    #[test]
    fn aer_root_error_registers_cannot_be_capability_headers() {
        for kind in [4, 0xa] {
            for at in [0x12c, 0x130, 0x134] {
                let mut words = pcie_function(kind).to_vec();
                words.extend([
                    (0x100, (at as u32) << 20 | 0x0001_0001),
                    (0x118, 0),
                    (at, 0x0001_abcd),
                ]);
                let expected = format!(
                    "overlapping extended capabilities at 0x{at:x} and 0x100, shared word 0x{at:x}"
                );
                assert_eq!(bars(0x1000, &words).unwrap_err(), expected);
                words.pop(); // Reject the link before reading the root register.
                assert_eq!(bars(0x1000, &words).unwrap_err(), expected);
            }
        }
    }

    #[test]
    fn aer_extent_depends_on_function_and_prefix_without_reading_link_width() {
        for (kind, cap, length) in [
            (0, 0, 0x2c),
            (9, 0, 0x2c), // integrated endpoint
            (4, 0, 0x38),
            (0xa, 0, 0x38), // event collector
            (0, 0x800, 0x48),
            (4, 0x800, 0x48),
            (0xa, 0x800, 0x48),
        ] {
            let mut words = pcie_function(kind).to_vec();
            let base = 0x1000 - length;
            words.extend([
                (0x100, (base as u32) << 20 | 0x0001_abcd),
                (base, 0x0002_0001),
                (base + 0x18, cap),
            ]);
            assert_eq!(bars(0x1000, &words), Ok(vec![]), "{words:x?}");
            let error = bars(0xfff, &words).unwrap_err();
            assert!(error.contains("AER") && !error.contains("I/O"), "{error}");

            let next = 0x100 + length;
            let mut forward = pcie_function(kind).to_vec();
            forward.extend([
                (0x100, (next as u32) << 20 | 0x0002_0001),
                (0x118, cap),
                (next, 0x0001_abcd),
            ]);
            assert_eq!(bars(next + 4, &forward), Ok(vec![]), "{forward:x?}");

            // A backward link places AER just before an already visited header.
            let backward = |start: u64| {
                let mut words = pcie_function(kind).to_vec();
                words.extend([
                    (0x100, 0x2001_abcd),
                    (0x200, (start as u32) << 20 | 0x0001_abcd),
                    (start, 0x0002_0001),
                    (start + 0x18, cap),
                ]);
                bars(0x1000, &words)
            };
            assert_eq!(backward(0x200 - length), Ok(vec![]));
            let error = backward(0x204 - length).unwrap_err();
            assert!(
                error.contains("overlap") && error.contains("0x200"),
                "{error}"
            );
        }
    }

    #[test]
    fn aer_distinguishes_absent_pcie_from_invalid_or_unreadable_lists() {
        let aer = [(0x100, 0x0001_0001), (0x118, 0)];
        assert_eq!(bars(0x12c, &[aer[0], aer[1], (4, 0)]), Ok(vec![]));
        let mut words = pcie_function(4).to_vec();
        words.extend(aer);
        for &(at, _) in &words[..4] {
            let mut missing = words.clone();
            missing.retain(|&(offset, _)| offset != at);
            let error = bars(0x138, &missing).unwrap_err();
            assert_eq!(error, format!("AER at 0x100: I/O error at 0x{at:x}"));
        }
        words[3].1 = 0x0001; // only a conventional PM capability
        assert_eq!(bars(0x12c, &words), Ok(vec![]));
        for (header, detail) in [
            (0x0042_4010, "cycle"),
            (0x0042_6010, "overlap"),
            (0x0042_8010, "I/O error at 0x80"),
            (0x0040_0010, "version"),
            (0x00f2_0010, "type"),
        ] {
            words[3].1 = header;
            let error = bars(0x138, &words).unwrap_err();
            assert!(
                error.contains("AER at 0x100") && error.contains(detail),
                "{error}"
            );
        }
    }

    #[test]
    fn aer_bounds_conventional_functions_without_link_registers() {
        for (flags, at) in [(0x91, 0xf4), (0xa1, 0xdc), (0x92, 0xd4), (0xa2, 0xd4)] {
            let mut words = [
                (4, 0x0010_0000),
                (0x0c, 0),
                (0x34, at),
                (u64::from(at), flags << 16 | 0x10),
                (0x100, 0x0001_0001),
                (0x118, 0),
            ];
            assert_eq!(bars(0x138, &words), Ok(vec![]));
            words[2].1 += 4;
            words[3].0 += 4;
            let error = bars(0x138, &words).unwrap_err();
            assert!(error.contains("truncated conventional"), "{error}");
        }
    }

    #[test]
    fn bounds_advertised_aer_prefix_log_at_config_end() {
        let mut chain = [(0x100, 0xfd41_0003), (0xfd4, 0x0002_0001), (0xfec, 0x800)];
        let error = bars(0x1000, &chain).unwrap_err();
        for detail in ["AER", "0xfd4", "0x48"] {
            assert!(error.contains(detail), "{error}");
        }
        chain[2].1 = 0;
        assert_eq!(endpoint_bars(0x1000, &chain), Ok(vec![]));
        chain[2].1 = 0x1000; // Completion timeout logging alone adds no prefix log.
        assert_eq!(endpoint_bars(0x1000, &chain), Ok(vec![]));
        let error = bars(0x1000, &chain[..2]).unwrap_err();
        assert_eq!(error, "AER at 0xfd4: I/O error at 0xfec");

        let exact = [(0x100, 0xfb81_0003), (0xfb8, 0x0002_0001), (0xfd0, 0x800)];
        assert_eq!(bars(0x1000, &exact), Ok(vec![]));
        assert!(bars(0xfff, &exact).unwrap_err().contains("AER length"));
    }

    #[test]
    fn advertised_aer_prefix_log_blocks_forward_and_backward_overlap() {
        let forward = [(0x100, 0x1442_0001), (0x118, 0x800)];
        assert_eq!(
            bars(0x1000, &forward).unwrap_err(),
            "overlapping extended capabilities at 0x144 and 0x100, shared word 0x144"
        );
        let mut backward = [
            (0x100, 0x2001_abcd),
            (0x200, 0x1bc1_abcd),
            (0x1bc, 0x0002_0001),
            (0x1d4, 0x800),
        ];
        assert_eq!(
            bars(0x1000, &backward).unwrap_err(),
            "overlapping extended capabilities at 0x1bc and 0x200, shared word 0x200"
        );
        backward[3].1 = 0;
        assert_eq!(endpoint_bars(0x1000, &backward), Ok(vec![]));
        assert_eq!(
            bars(
                0x14c,
                &[(0x100, 0x1482_0001), (0x118, 0x800), (0x148, 0x0001_abcd)]
            ),
            Ok(vec![])
        );
    }

    #[test]
    fn rejects_header_only_pl32_at_the_end_of_config_space() {
        let error = bars(0x1000, &[(0x100, 0xffc1_0003), (0xffc, 0x0001_002a)]).unwrap_err();
        for detail in ["truncated", "32 GT/s", "0xffc"] {
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn only_intel_dvsec_entry_one_selects_a_pmon_bar() {
        for length in [12, 10, 16] {
            let foreign = [
                (0x100, 0x0001_0023),
                (0x104, (length << 20) | 0x0001_1e98),
                (0x108, 1),
            ];
            assert_eq!(bars(0x100 + u64::from(length), &foreign), Ok(vec![]));
            // No foreign payload or BAR is readable. Intel PMON uses version zero.
            let chain = [
                (0x100, 0x1101_0023),
                foreign[1],
                foreign[2],
                (0x110, 0x23),
                (0x114, 0x0101_8086),
                (0x118, 1),
                (0x11c, 5),
                (0x0c, 0),
                (0x10, 0),
                (0x14, 0),
                (0x18, 0),
                (0x1c, 0),
                (0x20, 0),
                (0x24, 0xf000_0008),
            ];
            assert_eq!(bars(0x120, &chain), Ok(vec![0xf000_0000]));
        }
    }

    #[test]
    fn validates_foreign_dvsec_lengths_before_skipping_the_record() {
        for (size, length) in [(0x1000, 0), (0x1000, 9), (0x10c, 13), (u64::MAX, 0xfff)] {
            let header = [(0x100, 0x0001_0023), (0x104, (length << 20) | 0x1e98)];
            let error = bars(size, &header).unwrap_err();
            assert!(
                error.contains("invalid DVSEC length") && error.contains("0x100"),
                "{error}"
            );
        }
        let overlap = [(0x100, 0x10c1_0023), (0x104, 0x00d1_1e98)];
        let error = bars(0x1000, &overlap).unwrap_err();
        assert!(
            error.contains("overlap") && error.contains("0x10c"),
            "{error}"
        );
    }

    #[test]
    fn bounds_the_two_byte_intel_entry_id_at_the_exact_end() {
        // A ten-byte DVSEC ends halfway through the last aligned dword.
        let mut record = [0x23, 0, 0, 0, 0x86, 0x80, 0xa1, 0, 2, 0];
        let discover = |bytes: &[u8]| {
            discovery_bars(0x100 + bytes.len() as u64, |offset| {
                let start = (offset - 0x100) as usize;
                Ok(u32::from_le_bytes(
                    bytes[start..start + 4].try_into().unwrap(),
                ))
            })
        };
        assert_eq!(discover(&record), Ok(vec![]));
        record[8] = 1;
        assert!(discover(&record).unwrap_err().contains("truncated PMON"));
    }

    #[test]
    fn bounds_vendor_records_before_decoding_or_following_links() {
        for id in [0x0b, 0x23] {
            let mut chain = [
                (0x100, 0x2001_abcd),
                (0x200, 0x1f01_abcd),
                (0x1f0, 0x0001_0000 | id),
                (0x1f4, 0x0101_1e98),
            ];
            assert_eq!(bars(0x204, &chain), Ok(vec![]));
            chain[3].1 = 0x0111_8086;
            let error = bars(0x204, &chain).unwrap_err();
            for detail in ["overlap", "0x1f0", "0x200"] {
                assert!(error.contains(detail), "{error}");
            }
            let error =
                bars(0x110, &[(0x100, 0x10c1_0000 | id), (0x104, 0x0101_8086)]).unwrap_err();
            assert!(
                error.contains("overlap") && error.contains("0x10c"),
                "{error}"
            );
        }
    }

    #[test]
    fn dsn_payload_cannot_be_a_capability_header() {
        let error = bars(0x1000, &[(0x100, 0x1081_0003), (0x108, 0x0001_0001)]).unwrap_err();
        for detail in ["overlap", "0x100", "0x108"] {
            assert!(error.contains(detail), "{error}");
        }
        assert_eq!(
            endpoint_bars(
                0x1000,
                &[(0x100, 0x10c1_0003), (0x10c, 0x0001_0001), (0x124, 0)]
            ),
            Ok(vec![])
        );
    }

    #[test]
    fn vc_entries_cannot_be_capability_headers() {
        let mut chain = [
            (0x100, 0x11c1_0002),
            (0x104, 1),
            (0x11c, 0x0001_0001),
            (0x140, 0),
            (0x110, 0),
        ];
        let error = bars(0x1000, &chain).unwrap_err();
        for detail in ["overlap", "0x100", "0x11c"] {
            assert!(error.contains(detail), "{error}");
        }
        chain[0].1 = 0x1281_0002;
        let mut chain = chain.to_vec();
        chain.push((0x128, 0x0001_0001));
        assert_eq!(endpoint_bars(0x1000, &chain), Ok(vec![]));
    }

    #[test]
    fn bounds_vc_arbitration_tables_without_claiming_gaps() {
        for id in [2, 8, 9] {
            // Two low-priority VCs, 32 phases at +0x40. The second
            // resource advertises 128 phases of two bits at +0x80.
            let mut words = [
                (0x100, 0x0001_0000 | id),
                (0x104, 0x411),
                (0x108, 0x0400_0002),
                (0x110, 0),
                (0x11c, 0x0800_0016),
            ];
            assert_eq!(bars(0x1a0, &words), Ok(vec![]));
            let error = bars(0x19f, &words).unwrap_err();
            assert!(error.contains("arbitration table"), "{error}");
            for at in [0x140, 0x15c, 0x180, 0x19c] {
                words[0].1 = (at << 20) | 0x0001_0000 | id;
                let error = bars(0x1000, &words).unwrap_err();
                assert!(error.contains("overlap"), "{error}");
            }
            words[0].1 = 0x1601_0000 | id;
            let mut adjacent = words.to_vec();
            adjacent.extend([(0x160, 0x1a01_abcd), (0x1a0, 0x0001_abcd)]);
            assert_eq!(bars(0x1a4, &adjacent), Ok(vec![]));
            words[4].1 = 0x0500_0020; // intersects the VC table
            assert!(bars(0x1000, &words).unwrap_err().contains("overlap"));
            let error = bars(0x1000, &words[..4]).unwrap_err();
            assert!(error.contains("I/O error at 0x11c"), "{error}");
        }
    }

    #[test]
    fn vc_resource_table_cannot_cover_a_previously_visited_record() {
        let mut chain = [
            (0x100, 0x2001_abcd),
            (0x200, 0x1801_abcd),
            (0x180, 0x0001_0002),
            (0x184, 0xc00),       // eight bits per phase
            (0x190, 0x0400_0006), // 64 phases from 0x1c0
        ];
        assert_eq!(bars(0x204, &chain), Ok(vec![]));
        chain[4].1 = 0x0400_0020;
        let error = bars(0x1000, &chain).unwrap_err();
        assert!(
            error.contains("overlap") && error.contains("0x200"),
            "{error}"
        );
        chain[4].1 = 0x20; // zero table offset
        assert_eq!(bars(0x204, &chain), Ok(vec![]));
    }

    #[test]
    fn rejects_invalid_or_duplicate_resizable_bar_indexes() {
        for header in [0x0001_0015, 0x0001_0024] {
            for (last, reason) in [
                (7, "invalid BAR index 7"),
                (6, "invalid BAR index 6"),
                (0x100, "duplicate BAR index 0"),
            ] {
                let record = [(0x100, header), (0x108, 0x40), (0x110, last)];
                let error = bars(0x1000, &record).unwrap_err();
                for detail in ["Resizable BAR", "0x100", "0x110", reason] {
                    assert!(error.contains(detail), "{error}");
                }
            }
        }
    }

    // Leave all six memory BARs disabled. Place the SR-IOV header before a
    // VF record so its last control can still end exactly at config end.
    fn disabled_bar_slots(id: u16) -> (u64, Vec<(u64, u32)>) {
        let (base, first, mut words) = match id {
            0x15 => (0x100, 0x10, vec![(0x0c, 0)]),
            0x24 => (0x140, 0x124, vec![(0x100, 0x1401_0010), (0x104, 0)]),
            _ => unreachable!(),
        };
        words.extend((0..6).map(|index| (first + index * 4, 0)));
        (base, words)
    }

    #[test]
    fn resolves_every_resizable_bar_pair_in_its_own_slot_array() {
        for id in [0x15, 0x24] {
            let first = if id == 0x15 { 0x10 } else { 0x124 };
            for index in 0..5 {
                let (base, mut record) = disabled_bar_slots(id);
                let low = first + u64::from(index) * 4;
                for (at, word) in &mut record {
                    if *at == low {
                        *word = 0xc;
                    } else if *at == low + 4 {
                        *word = 0x1004; // high word looks like another pair
                    }
                }
                record.extend([
                    (base, 0x0001_0000 | u32::from(id)),
                    (base + 8, 0x20 | index),
                ]);
                assert_eq!(bars(base + 12, &record), Ok(vec![]));
                record.last_mut().unwrap().1 += 1;
                let error = bars(base + 12, &record).unwrap_err();
                assert!(
                    error.contains(&format!("upper dword of 64-bit BAR {index}")),
                    "{error}"
                );
                // A later control can point into a pair too, even in reverse order.
                record.last_mut().unwrap().1 = 0x40 | if index < 4 { 5 } else { 0 };
                record.push((base + 16, index + 1));
                let error = bars(base + 20, &record).unwrap_err();
                assert!(
                    error.contains("upper") && error.contains(&format!("0x{:x}", base + 16)),
                    "{error}"
                );
            }
            for (value, detail) in [
                (1, "invalid memory"),
                (2, "invalid memory"),
                (4, "truncated"),
                (5, "invalid memory"),
                (6, "invalid memory"),
            ] {
                let (base, mut record) = disabled_bar_slots(id);
                record.last_mut().unwrap().1 = value;
                record.extend([(base, 0x0001_0000 | u32::from(id)), (base + 8, 0x25)]);
                let error = bars(base + 12, &record).unwrap_err();
                assert!(error.contains(detail) && error.contains("BAR 5"), "{error}");
            }
        }
    }

    #[test]
    fn sriov_migration_rejects_nonexistent_bar_indexes() {
        for index in [7, 6] {
            let words = [(0x100, 0x0001_0010), (0x104, 1), (0x13c, index)];
            let error = bars(0x1000, &words).unwrap_err();
            for detail in [
                "SR-IOV at 0x100",
                "VF Migration State Array",
                "0x13c",
                &format!("invalid BAR index {index}"),
            ] {
                assert!(error.contains(detail), "{error}");
            }
        }
    }

    #[test]
    fn sriov_migration_resolves_only_advertised_pf_memory_bars() {
        let header = (0x100, 0x0001_0010);
        assert_eq!(bars(0x140, &[header, (0x104, 4)]), Ok(vec![]));
        let record = |index: u32, kind: u32, bar4, bar5| {
            [
                header,
                (0x104, 1),
                (0x13c, 0x8000 | index),
                (0x0c, kind << 16),
                (0x10, 4),
                (0x14, 1),
                (0x18, 0),
                (0x1c, 0),
                (0x20, bar4),
                (0x24, bar5),
            ]
        };
        let words = record(0, 0, 0, 0);
        // Include only the first 64-bit BAR and fail each required read in turn.
        let words = &words[..6];
        for len in 1..words.len() {
            let error = bars(0x140, &words[..len]).unwrap_err();
            let missing = format!("I/O error at 0x{:x}", words[len].0);
            assert!(
                error.contains("SR-IOV at 0x100") && error.contains(&missing),
                "{error}"
            );
        }
        assert_eq!(bars(0x140, words), Ok(vec![]));
        assert_eq!(bars(0x140, &record(4, 0, 4, 1)), Ok(vec![]));
        for (kind, bar4, bar5, reason) in [
            (3, 0, 0, "invalid PCI header type"),
            (1, 0, 0, "invalid BAR index 5 for 2 slots"),
            (0, 4, 0, "upper dword of 64-bit BAR 4"),
            (0, 2, 0, "invalid memory BAR 4"),
            (0, 0, 1, "invalid memory BAR 5"),
            (0, 0, 2, "invalid memory BAR 5"),
            (0, 0, 4, "truncated 64-bit BAR 5"),
            (0, 0, 6, "invalid memory BAR 5"),
        ] {
            let error = bars(0x140, &record(5, kind, bar4, bar5)).unwrap_err();
            assert!(error.contains("0x13c") && error.contains(reason), "{error}");
        }
    }

    #[test]
    fn sriov_migration_shares_pf_bar_reads_across_backward_links() {
        let words = [
            (0x100, 0x2001_0015),
            (0x108, 0x25),
            (0x200, 0x1401_0010),
            (0x204, 1),
            (0x23c, 0x805), // offset plus PF BAR 5
            (0x140, 0x0001_0023),
            (0x144, 0x0101_8086),
            (0x148, 1),
            (0x14c, 5),
            (0x0c, 0),
            (0x10, 0),
            (0x14, 0),
            (0x18, 0),
            (0x1c, 0),
            (0x20, 0),
            (0x24, 0x2000),
        ];
        assert_eq!(bars(0x240, &words), Ok(vec![0x2000]));
    }

    #[test]
    fn vf_rebar_requires_its_own_unambiguous_sriov_even_when_listed_first() {
        let mut words = vec![
            (0x100, 0x0001_0024),
            (0x108, 0x21),
            (0x0c, 0),
            (0x10, 4),
            (0x14, 0),
        ];
        let error = bars(0x1000, &words).unwrap_err();
        assert!(error.contains("missing SR-IOV"), "{error}");
        words[0].1 = 0x2001_0024;
        words.extend([(0x200, 0x0001_0010), (0x204, 0), (0x224, 0)]);
        let error = bars(0x240, &words).unwrap_err();
        assert!(
            error.contains("VF Resizable BAR") && error.contains("0x228"),
            "{error}"
        );
        words.push((0x228, 0));
        assert_eq!(bars(0x240, &words), Ok(vec![]));
        words[3].1 = 0; // PF BAR 1 now valid, VF BAR 1 now an upper half
        words[7].1 = 4;
        let error = bars(0x240, &words).unwrap_err();
        assert!(error.contains("upper dword"), "{error}");
        words[5].1 = 0x1401_0010;
        words.extend([(0x140, 0x0001_0010), (0x144, 0)]);
        let error = bars(0x240, &words).unwrap_err();
        assert!(error.contains("duplicate SR-IOV"), "{error}");
    }

    #[test]
    fn ordinary_rebar_obeys_header_slot_limits_and_propagates_read_errors() {
        for (kind, count) in [(0, 6), (0x81, 2), (0x82, 1)] {
            let mut words = vec![
                (0x100, 0x0001_0015),
                (0x108, 0x20 | count),
                (0x0c, kind << 16),
            ];
            let error = bars(0x10c, &words).unwrap_err();
            assert!(error.contains("invalid BAR index"), "{error}");
            words[1].1 -= 1;
            let error = bars(0x10c, &words).unwrap_err();
            assert!(error.contains("I/O error at 0x10"), "{error}");
            words.extend((0..count).map(|i| (0x10 + 4 * u64::from(i), 0)));
            assert_eq!(bars(0x10c, &words), Ok(vec![]));
            words.last_mut().unwrap().1 = 4;
            let error = bars(0x10c, &words).unwrap_err();
            assert!(error.contains("truncated 64-bit BAR"), "{error}");
        }
    }

    #[test]
    fn bounds_resizable_bar_arrays_before_reading_through_the_sixth_control() {
        for header in [0x0001_0015, 0x0001_0024] {
            let mut record = [
                (0x100, header),
                (0x108, 0xc0),
                (0x110, 1),
                (0x118, 2),
                (0x120, 3),
                (0x128, 4),
                (0x130, 5),
            ];
            let error = bars(0x133, &record[..2]).unwrap_err();
            assert!(
                error.contains("invalid Resizable BAR length 0x34"),
                "{error}"
            );
            let error = bars(0x134, &record[..6]).unwrap_err();
            assert!(error.contains("I/O error at 0x130"), "{error}");
            let (base, mut complete) = disabled_bar_slots(header as u16);
            complete.extend(record.map(|(at, value)| (at - 0x100 + base, value)));
            assert_eq!(bars(base + 0x34, &complete), Ok(vec![]));
            for (last, reason) in [(7, "invalid BAR index 7"), (0x204, "duplicate BAR index 4")] {
                record[6].1 = last;
                let error = bars(0x134, &record).unwrap_err();
                assert!(error.contains("0x130") && error.contains(reason), "{error}");
            }
        }
    }

    #[test]
    fn adjacent_and_backward_resizable_bar_records_have_independent_indexes() {
        // The VF record ends exactly where the previously visited VSEC begins.
        // Even with Intel and entry 1 in its payload, a VSEC is not a DVSEC.
        let (_, mut records) = disabled_bar_slots(0x15);
        records.extend([
            (0x100, 0x1281_0015),
            (0x108, 0x40),
            (0x110, 5),
            (0x114, 0x1381_0024),
            (0x11c, 0x45),
            (0x124, 0),
            (0x128, 0x1141_000b),
            (0x12c, 0x0101_8086),
            (0x130, 1),
            (0x138, 0x0001_0010),
            (0x13c, 0),
        ]);
        records.extend((0..6).map(|index| (0x15c + index * 4, 0)));
        assert_eq!(bars(0x178, &records), Ok(vec![]));
    }

    #[test]
    fn resizable_bar_entries_cannot_be_capability_headers() {
        let mut chain = [
            (0x100, 0x10c1_0015),
            (0x108, 0x40),
            (0x10c, 0x0001_0001),
            (0x110, 1),
            (0x12c, 0),
            (0x10, 0),
            (0x14, 0),
        ];
        let error = bars(0x1000, &chain).unwrap_err();
        for detail in ["overlap", "0x100", "0x10c"] {
            assert!(error.contains(detail), "{error}");
        }
        chain[0].1 = 0x1141_0015;
        chain[2].0 = 0x114;
        assert_eq!(endpoint_bars(0x1000, &chain), Ok(vec![]));
    }

    #[test]
    fn reserves_declared_arrays_through_the_last_byte() {
        for (id, field, length) in [
            (0x02, (0x104, 0), 0x1c), // VC0 only
            (0x02, (0x104, 1), 0x28),
            (0x08, (0x104, 2), 0x34), // MFVC
            (0x09, (0x104, 7), 0x70), // VC9
            (0x05, (0x104, 0), 16),   // RCLINK without entries
            (0x05, (0x104, 0x1234_0201), 48),
            (0x0d, (0x104, 0xff00), 8), // no ACS egress control
            (0x0d, (0x104, 0x2020), 12),
            (0x0d, (0x104, 0x2120), 16),
            (0x0d, (0x104, 0x0020), 40), // 256 bits
            (0x15, (0x108, 0x20), 12),
            (0x15, (0x108, 0x25), 12), // BAR 5
            (0x24, (0x108, 0x25), 12),
            (0x15, (0x108, 0x40), 20),
            (0x24, (0x108, 0x1fc0), 52), // six VF BARs
            (0x16, (0x104, 0), 17),      // one DPA substate
            (0x16, (0x104, 31), 48),
            (0x17, (0x104, 0), 12),
            (0x17, (0x104, 0x07ff_0400), 12), // tags in MSI-X
            (0x17, (0x104, 0x200), 14),       // one inline tag
            (0x17, (0x104, 0x0002_0200), 18),
            (0x1d, (0x104, 0), 12), // no DPC root port extensions
            (0x1d, (0x104, 0x420), 48),
            (0x1d, (0x104, 0x920), 68),
        ] {
            let header = 0x0001_0000 | id;
            let (base, layout) = match id {
                0x15 | 0x24 => disabled_bar_slots(id as u16),
                _ => (0x100, vec![]),
            };
            let end = base + length;
            let mut record = vec![(base, header), (base + field.0 - 0x100, field.1)];
            record.extend(layout);
            if matches!(id, 0x15 | 0x24) {
                for index in 1..(length - 4) / 8 {
                    record.push((base + 8 + index * 8, index as u32));
                }
            }
            if matches!(id, 0x02 | 0x08 | 0x09) {
                record.extend((0..=field.1).map(|index| (0x110 + u64::from(index) * 12, 0)));
            }
            assert_eq!(bars(end, &record), Ok(vec![]), "{record:x?}");
            let error = bars(end - 1, &record).unwrap_err();
            assert!(
                error.contains(&format!("0x{base:x}")),
                "{record:x?}: {error}"
            );

            let next = end.next_multiple_of(4);
            let link = |at: u64| (base, header | ((at as u32) << 20));
            let mut chain = record.clone();
            chain[0] = link(next);
            chain.push((next, 0x0001_abcd));
            assert_eq!(bars(0x1000, &chain), Ok(vec![]), "{record:x?}");
            // The walker must reject the link before reading the shared word.
            record[0] = link(next - 4);
            if record[1].0 != next - 4 {
                record.retain(|&(at, _)| at != next - 4);
            }
            let error = bars(0x1000, &record).unwrap_err();
            assert!(error.contains("overlap"), "{record:x?}: {error}");
        }
    }

    #[test]
    fn rejects_invalid_counts_and_unreadable_size_fields() {
        for (id, field, detail) in [
            (0x15, (0x108, 0), "BAR count"),
            (0x24, (0x108, 0xe0), "BAR count"),
            (0x15, (0x108, 0x26), "BAR index"),
            (0x24, (0x108, 0x27), "BAR index"),
            (0x17, (0x104, 0x600), "table location"),
            (0x1d, (0x104, 0x20), "log size"),
            (0x1d, (0x104, 0x320), "log size"),
            (0x1d, (0x104, 0xa20), "log size"),
            (0x05, (0x104, 0xff00), "length"),
            (0x17, (0x104, 0x07ff_0200), "length"),
        ] {
            let error = bars(u64::MAX, &[(0x100, 0x0001_0000 | id), field]).unwrap_err();
            assert!(error.contains(detail) && error.contains("0x100"), "{error}");
        }
        for (id, at) in [(2, 0x104), (0x15, 0x108)] {
            let record = [(0x100, 0x0001_0000 | id)];
            assert!(bars(at + 3, &record).unwrap_err().contains("truncated"));
            let error = bars(0x1000, &record).unwrap_err();
            assert!(error.contains(&format!("I/O error at 0x{at:x}")), "{error}");
        }
    }

    #[test]
    fn backward_vc_array_must_end_before_the_visited_header() {
        let mut chain = [
            (0x100, 0x2001_abcd),
            (0x200, 0x1d81_000f),
            (0x1d8, 0x0001_0002),
            (0x1dc, 1),
            (0x1e8, 0),
            (0x1f4, 0),
        ];
        assert_eq!(bars(0x1000, &chain), Ok(vec![]));
        chain[3].1 = 2;
        let error = bars(0x1000, &chain).unwrap_err();
        for detail in ["overlap", "0x1d8", "0x200"] {
            assert!(error.contains(detail), "{error}");
        }
    }

    #[test]
    fn checks_known_capability_extents_even_at_the_end_of_the_chain() {
        for (header, length) in [
            (0x0001_0001, 0x2c), // AER through the header log
            (0x0001_0003, 12),   // DSN
            (0x0001_0004, 16),   // Power Budgeting
            (0x0001_0006, 12),   // RC Internal Link Control
            (0x0001_0007, 8),    // RCEC bitmap
            (0x0002_0007, 12),   // RCEC with bus numbers
            (0x0001_000a, 16),   // RCRB Header
            (0x0001_000e, 8),    // ARI
            (0x0001_000f, 8),    // ATS
            (0x0001_0010, 64),   // SR-IOV
            (0x0001_0011, 8),    // MR-IOV capabilities
            (0x0001_0012, 40),   // Multicast endpoint
            (0x0001_0013, 16),   // PRI
            (0x0001_0018, 8),    // LTR
            (0x0001_0019, 14),   // Secondary PCIe, one lane
            (0x0001_001a, 8),    // PMUX capabilities
            (0x0001_001b, 8),    // PASID
            (0x0001_001c, 8),    // LN Requester
            (0x0001_001e, 16),   // L1 PM Substates
            (0x0001_001f, 12),   // PTM
            (0x0001_0020, 8),    // M-PCIe capabilities
            (0x0001_0021, 16),   // FRS Queuing
            (0x0001_0022, 12),   // Readiness Time Reporting
            (0x0001_0025, 12),   // Data Link Feature
            (0x0001_0026, 33),   // Physical Layer 16 GT/s, one lane
            (0x0001_0027, 12),   // Lane Margining, one lane
            (0x0001_0028, 8),    // Hierarchy ID status
            (0x0001_0029, 16),   // NPEM
            (0x0001_002a, 33),   // Physical Layer 32 GT/s, one lane
            (0x0001_002e, 24),   // DOE
        ] {
            let end = 0x100 + length;
            let record = |header| {
                let mut words = vec![(0x100, header)];
                if matches!(header as u16, 1 | 0x12) {
                    words.extend(pcie_function(0));
                    if header as u16 == 1 {
                        words.push((0x118, 0));
                    }
                } else if header as u16 == 0x10 {
                    words.push((0x104, 0));
                } else if matches!(header as u16, 0x19 | 0x26 | 0x27 | 0x2a) {
                    words.extend(pcie_link(1));
                }
                words
            };
            assert_eq!(bars(end, &record(header)), Ok(vec![]));
            let error = bars(end - 1, &record(header)).unwrap_err();
            assert!(
                error.contains("truncated") && error.contains("0x100"),
                "{error}"
            );
            let aligned = end.next_multiple_of(4);
            let link = |at: u64| record(header | ((at as u32) << 20));
            let mut chain = link(aligned);
            chain.push((aligned, 0x0001_abcd));
            assert_eq!(bars(aligned + 4, &chain), Ok(vec![]));
            let next = aligned - 4;
            let error = bars(0x1000, &link(next)).unwrap_err();
            assert!(
                error.contains("overlap") && error.contains(&format!("0x{next:x}")),
                "{error}"
            );
        }
    }

    #[test]
    fn permits_null_reserved_and_unknown_headers_at_the_last_word() {
        for id in [0x00, 0x0c, 0x14, 0xabcd] {
            assert_eq!(
                bars(0x1000, &[(0x100, 0xffc1_0003), (0xffc, 0x0001_0000 | id)]),
                Ok(vec![])
            );
        }
    }

    #[test]
    fn backward_links_must_keep_both_records_disjoint() {
        // Skip an unknown capability and visit a DSN immediately before ATS.
        let mut chain = [
            (0x100, 0x2001_abcd),
            (0x200, 0x1f41_000f),
            (0x1f4, 0x0001_0003),
        ];
        assert_eq!(bars(0x1000, &chain), Ok(vec![]));
        chain[2].1 = 0x0001_0004; // Power Budgeting extends into ATS
        let error = bars(0x1000, &chain).unwrap_err();
        for detail in ["overlap", "0x1f4", "0x200"] {
            assert!(error.contains(detail), "{error}");
        }
        chain[2].1 = 0x2041_0003; // DSN links back into the ATS payload
        let error = bars(0x1000, &chain).unwrap_err();
        assert!(
            error.contains("overlap") && error.contains("0x204"),
            "{error}"
        );
    }

    #[test]
    fn vsec_occupies_its_declared_bytes_including_partial_words() {
        let mut chain = [
            (0x100, 0x1101_000b),
            (0x104, 0x00d1_8086),
            (0x110, 0x0001_0003),
        ];
        assert_eq!(bars(0x11c, &chain), Ok(vec![]));
        chain[0].1 = 0x10c1_000b;
        let error = bars(0x1000, &chain).unwrap_err();
        assert!(
            error.contains("overlap") && error.contains("0x10c"),
            "{error}"
        );

        let header = (0x100, 0x0001_000b);
        assert_eq!(bars(0x108, &[header, (0x104, 0x0081_8086)]), Ok(vec![]));
        for (size, length) in [(0x1000, 0), (0x1000, 7), (0x10c, 13), (0x1000, 0xfff)] {
            let error = bars(size, &[header, (0x104, length << 20)]).unwrap_err();
            assert!(
                error.contains("invalid VSEC length") && error.contains("0x100"),
                "{error}"
            );
        }
        let error = bars(0x104, &[header]).unwrap_err();
        assert!(
            error.contains("truncated VSEC") && error.contains("0x100"),
            "{error}"
        );
    }

    #[test]
    fn rejects_self_loops_and_cycles_back_to_the_first_capability() {
        for chain in [
            vec![(0x100, 0x1001_0001), (0x118, 0)],
            vec![
                (0x100, 0x2001_0001),
                (0x118, 0),
                (0x200, 0x1001_0001),
                (0x218, 0),
            ],
        ] {
            let error = endpoint_bars(0x1000, &chain).unwrap_err();
            assert!(
                error.contains("cycle") && error.contains("0x100"),
                "{error}"
            );
        }
    }

    #[test]
    fn rejects_malformed_offsets_dangling_headers_and_unreadable_payloads() {
        for next in [0x80_u32, 0x102, 0x201, 0xfff] {
            let error =
                endpoint_bars(0x1000, &[(0x100, (next << 20) | 1), (0x118, 0)]).unwrap_err();
            assert!(
                error.contains(&format!("invalid capability offset 0x{next:x}")),
                "{error}"
            );
        }
        assert!(
            endpoint_bars(0x200, &[(0x100, 0x2001_0001), (0x118, 0)])
                .unwrap_err()
                .contains("invalid capability offset")
        );
        for header in [0, 0x0001_ffff, u32::MAX] {
            assert!(
                endpoint_bars(0x1000, &[(0x100, 0x2001_0001), (0x118, 0), (0x200, header)])
                    .unwrap_err()
                    .contains("invalid capability header")
            );
        }
        assert!(
            endpoint_bars(0x1000, &[(0x100, 0x2001_0001), (0x118, 0)])
                .unwrap_err()
                .contains("I/O error at 0x200")
        );
        let mut dvsec = [(0x100, 0x23), (0x104, 0x0101_8086), (0x108, 1)];
        assert!(
            bars(0x10c, &dvsec)
                .unwrap_err()
                .contains("invalid DVSEC length")
        );
        assert!(
            bars(0x1000, &dvsec)
                .unwrap_err()
                .contains("I/O error at 0x10c")
        );
        dvsec[1].1 = 0x00c1_8086;
        assert!(bars(0x1000, &dvsec).unwrap_err().contains("truncated PMON"));
        let overlap = [(0x100, 0x1081_0023), (0x104, 0x00c1_8086), (0x108, 2)];
        assert!(bars(0x1000, &overlap).unwrap_err().contains("overlapping"));
        for (bir, low) in [
            (6, 0),
            (5, 4),
            (0, 1),
            (0, 0),
            (0, 0xf000_0006),
            (8, 0xf000_0000),
        ] {
            let mut slots = vec![0; bir as usize];
            slots.push(low);
            let error = pmon_bar(0, bir, &slots).unwrap_err();
            assert!(error.contains("BAR") && error.contains("0x100"), "{error}");
        }
    }

    #[test]
    fn rejects_pmon_on_an_upper_dword_regardless_of_its_value() {
        for high in [0x1000, 0x1004, 0x1008, 0, u32::MAX] {
            let registers = [
                (0x100, 0x0001_0023),
                (0x104, 0x0101_8086),
                (0x108, 1),
                (0x10c, 1),
                (0x0c, 0),
                (0x10, 4),
                (0x14, high),
                (0x18, 0x2000),
            ];
            let error = bars(0x110, &registers).unwrap_err();
            for detail in ["PMON DVSEC at 0x100", "BAR 1", "upper", "BAR 0"] {
                assert!(error.contains(detail), "{error}");
            }
        }
    }

    #[test]
    fn pmon_records_share_bar_reads_in_capability_order() {
        let mut registers = [
            (0x100, 0x1301_0023),
            (0x104, 0x0101_8086),
            (0x108, 1),
            (0x10c, 4),
            (0x130, 0x1101_0023),
            (0x134, 0x0101_8086),
            (0x138, 1),
            (0x13c, 2),
            (0x110, 0x1201_0023),
            (0x114, 0x0101_8086),
            (0x118, 1),
            (0x11c, 0),
            (0x120, 0x0001_0023),
            (0x124, 0x0101_8086),
            (0x128, 1),
            (0x12c, 4),
            (0x0c, 0x0080_0000), // multifunction endpoint
            (0x10, 4),
            (0x14, 0x1004), // high word resembling another 64-bit BAR
            (0x18, 0x2008),
            (0x1c, 0x1005), // I/O BAR with bit 2 set
            (0x20, 0x300c),
            (0x24, 0x4000),
        ];
        let last = 0x4000_0000_3000;
        assert_eq!(
            bars(0x140, &registers),
            Ok(vec![last, 0x2000, 0x1004_0000_0000, last])
        );
        registers[15].1 = 5;
        let error = bars(0x140, &registers).unwrap_err();
        for detail in ["PMON DVSEC at 0x120", "BAR 5", "upper", "BAR 4"] {
            assert!(error.contains(detail), "{error}");
        }
    }

    fn pmon_bar(header_type: u8, bir: u32, slots: &[u32]) -> Result<Vec<u64>, String> {
        let mut registers = vec![
            (0x100, 0x23),
            (0x104, 0x0101_8086),
            (0x108, 1),
            (0x10c, bir),
            (0x0c, u32::from(header_type) << 16),
        ];
        registers.extend(
            slots
                .iter()
                .enumerate()
                .map(|(i, &word)| (0x10 + 4 * i as u64, word)),
        );
        bars(0x110, &registers)
    }

    #[test]
    fn pmon_bar_walk_respects_header_layout_and_pair_boundaries() {
        assert_eq!(pmon_bar(0x81, 0, &[4, 1]), Ok(vec![0x1_0000_0000]));
        assert_eq!(pmon_bar(1, 1, &[0, 0x1000]), Ok(vec![0x1000]));
        assert_eq!(pmon_bar(2, 0, &[0x2000]), Ok(vec![0x2000]));
        for (kind, slots) in [(0, 6), (0x81, 2), (2, 1)] {
            let mut words = vec![0; slots as usize];
            words[slots as usize - 1] = 4;
            let error = pmon_bar(kind, slots - 1, &words).unwrap_err();
            assert!(error.contains("truncated 64-bit BAR"), "{error}");
            let error = pmon_bar(kind, slots, &[]).unwrap_err();
            assert!(error.contains("BAR index"), "{error}");
        }
        let error = pmon_bar(3, 0, &[]).unwrap_err();
        assert!(error.contains("header type"), "{error}");
    }

    #[test]
    fn pmon_bar_walk_checks_predecessor_widths_and_propagates_read_errors() {
        let mut slots = [0, 0x100c, 0x2004, 0x3001, 0x4000, 0x5000];
        assert_eq!(pmon_bar(0, 5, &slots), Ok(vec![0x5000]));
        let error = pmon_bar(0, 2, &slots).unwrap_err();
        assert!(error.contains("upper dword of 64-bit BAR 1"), "{error}");
        for malformed in [0x1002, 0x1006, 0x100e] {
            slots[1] = malformed;
            let error = pmon_bar(0, 5, &slots).unwrap_err();
            assert!(error.contains("invalid memory BAR 1"), "{error}");
        }
        for (bir, words) in [(2, [0x1000]), (0, [4])] {
            let error = pmon_bar(0, bir, &words).unwrap_err();
            assert!(error.contains("I/O error at 0x14"), "{error}");
        }
    }

    #[test]
    fn accepts_memory_bars_up_to_the_last_available_slot() {
        for (index, low, high, expected) in [
            (5, 0xf000_0000, None, 0xf000_0000),
            (5, 0xf000_0008, None, 0xf000_0000), // prefetchable
            (4, 0x0000_0004, Some(1), 0x1_0000_0000),
            (4, 0xf000_000c, Some(2), 0x2_f000_0000),
        ] {
            let mut slots = vec![0; index as usize];
            slots.push(low);
            slots.extend(high);
            assert_eq!(pmon_bar(0, index, &slots), Ok(vec![expected]));
        }
    }

    #[test]
    fn decodes_uncore_discovery_vsec() {
        let first = u64::from(UNCORE_EXT_CAP_ID_DISCOVERY) | (0x120_u64 << 20);
        let second = UNCORE_DISCOVERY_DVSEC_ID_PMON as u64 | (5_u64 << 32) | (0x12345_u64 << 35);

        let vsec = UncoreDiscoveryVsec::from_words(first, second);

        assert_eq!(vsec.cap_id, UNCORE_EXT_CAP_ID_DISCOVERY);
        assert_eq!(vsec.cap_next, 0x120);
        assert_eq!(vsec.entry_id, UNCORE_DISCOVERY_DVSEC_ID_PMON);
        assert_eq!(vsec.tbir, 5);
        assert_eq!(vsec.address, 0x12345);
    }

    #[test]
    fn decodes_uncore_discovery_box() {
        let words = [
            4_u64 | (0x20_u64 << 8) | (48_u64 << 16) | (0x08_u64 << 24) | (1_u64 << 62),
            0x22800,
            6 | (10_u64 << 16),
        ];

        let box_pmu = UncoreBoxDiscovery::from_words(words);

        assert_eq!(box_pmu.num_registers, 4);
        assert_eq!(box_pmu.control_offset, 0x20);
        assert_eq!(box_pmu.bit_width, 48);
        assert_eq!(box_pmu.counter_offset, 0x08);
        assert_eq!(box_pmu.access_type, 1);
        assert_eq!(box_pmu.box_control, 0x22800);
        assert_eq!(box_pmu.box_type, 6);
        assert_eq!(box_pmu.box_id, 10);
    }

    #[test]
    fn decodes_64_bit_discovery_bar() {
        assert_eq!(decode_discovery_bar(0xf000_0004, 0x1234), 0x1234_f000_0000);
        assert_eq!(decode_discovery_bar(0xf000_0000, 0), 0xf000_0000);
    }
}
