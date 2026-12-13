use std::collections::BTreeMap;
use std::ops::Range;

use super::EXT_CAP_START;

// Links can run backwards in either list. Reserve the header before reading
// it, then claim the remaining dwords, including any partial final word.
pub(super) fn reserve(
    occupied: &mut BTreeMap<u64, u64>,
    offset: u64,
    bytes: Range<u64>,
) -> Result<(), String> {
    for word in bytes.step_by(4) {
        if let Some(owner) = occupied.insert(word, offset) {
            let list = if offset < EXT_CAP_START {
                "conventional"
            } else {
                "extended"
            };
            if owner == offset && word == offset {
                return Err(format!("{list} capability cycle at 0x{offset:x}"));
            }
            return Err(format!(
                "overlapping {list} capabilities at 0x{offset:x} and 0x{owner:x}, shared word 0x{word:x}"
            ));
        }
    }
    Ok(())
}

struct HeaderLayout {
    slots: u8,
    pointer: u64,
    first: u64,
    bridge: bool,
}

fn header_layout(
    read: &mut impl FnMut(u64) -> Result<u32, String>,
) -> Result<HeaderLayout, String> {
    // PCI_HEADER_TYPE excludes the multifunction bit. CardBus uses
    // PCI_CB_CAPABILITY_LIST and reserves the header through 0x7f.
    let kind = (read(0x0c)? >> 16) & 0x7f;
    let (slots, pointer, first) = match kind {
        0 => (6, 0x34, 0x40),
        1 => (2, 0x34, 0x40),
        2 => (1, 0x14, 0x80),
        kind => return Err(format!("invalid PCI header type 0x{kind:x}")),
    };
    Ok(HeaderLayout {
        slots,
        pointer,
        first,
        bridge: kind == 1,
    })
}

#[derive(Clone, Copy)]
pub(super) struct PcieCapability {
    at: u64,
    kind: u32,
}

impl PcieCapability {
    // linux/pci_regs.h PCI_EXP_TYPE_ROOT_PORT and PCI_EXP_TYPE_RC_EC.
    pub(super) fn has_root_registers(self) -> bool {
        matches!(self.kind, 4 | 0xa)
    }

    // PCI_EXP_TYPE_ROOT_PORT, PCI_EXP_TYPE_UPSTREAM and PCI_EXP_TYPE_DOWNSTREAM.
    pub(super) fn has_multicast_overlay(self) -> bool {
        matches!(self.kind, 4..=6)
    }

    // PCI_EXP_TYPE_RC_END and PCI_EXP_TYPE_RC_EC have no link registers.
    fn has_link(self) -> bool {
        !matches!(self.kind, 9 | 0xa)
    }

    fn length(self, flags: u32) -> Result<u64, String> {
        let slot = matches!(self.kind, 4 | 6 | 8) && flags & 0x100 != 0;
        Ok(match flags & 0xf {
            1 if self.has_root_registers() => 0x24, // through Root Status
            1 if !self.has_link() => 0x0c,          // PCI_CAP_EXP_RC_ENDPOINT_SIZEOF_V1
            1 if slot => 0x1c,
            1 => 0x14,                     // through Link Status
            2 if !self.has_link() => 0x2c, // PCI_CAP_EXP_RC_ENDPOINT_SIZEOF_V2
            2 if slot => 0x3c,
            2 => 0x34, // through Link Status 2
            version => return Err(format!("invalid PCIe capability version {version}")),
        })
    }

    pub(super) fn link_width(
        self,
        read: &mut impl FnMut(u64) -> Result<u32, String>,
    ) -> Result<u64, String> {
        let Self { at, kind } = self;
        if !self.has_link() {
            return Err(format!(
                "PCIe at 0x{at:x}: PCIe type 0x{kind:x} has no link"
            ));
        }
        // Only interpret PCI_EXP_LNKCAP after checking the whole list. Maximum
        // Link Width is static, unlike the negotiated width in PCI_EXP_LNKSTA.
        let width = (read(at + 0x0c)? >> 4) & 0x3f;
        match width {
            // enum pcie_link_width in linux/pci.h
            1 | 2 | 4 | 8 | 12 | 16 | 32 => Ok(u64::from(width)),
            _ => Err(format!("invalid maximum link width {width} at 0x{at:x}")),
        }
    }
}

fn ht_length(command: u32) -> u64 {
    // linux/pci_regs.h HT_3BIT_CAP_MASK applies to the high command byte.
    // Bits 12:11 are interface flags, not part of the primary/secondary type.
    match command & 0xe000 {
        0x0000 => return 28, // HT_CAP_SIZEOF_LONG (primary)
        0x2000 => return 24, // HT_CAP_SIZEOF_SHORT (secondary)
        _ => {}
    }
    // Five-bit types and PCI_HT_*_SIZEOF from pci/header.h.
    match command & 0xf800 {
        0x4000 => 24,          // switch
        0x8000 => 8,           // interrupt discovery
        0x9000 | 0x9800 => 12, // UnitID clumping, extended config access
        // PCI_HT_AM_CMD_MT: only 40-bit mapping has inline DMA windows.
        0xa000 if command & 0x0600 == 0 => 12 + 8 * u64::from(command & 0xf),
        0xa000 if command & 0x0600 == 0x0200 => 16,
        0xa800 if command & 2 == 0 => 12, // HT_MSI_ADDR_LO/HI unless HT_MSI_FLAGS_FIXED
        0xb000 | 0xc000 => 12,            // DirectRoute, retry mode
        0xb800 => 16,                     // VCSet
        _ => 4,
    }
}

pub(super) fn pcie_capability(
    read: &mut impl FnMut(u64) -> Result<u32, String>,
) -> Result<Option<PcieCapability>, String> {
    // PCI_STATUS_CAP_LIST in the high half of the command/status dword.
    if read(4)? & (0x10 << 16) == 0 {
        return Ok(None);
    }
    let layout = header_layout(read)?;
    let mut at = u64::from(read(layout.pointer)? & 0xff);
    let mut occupied = BTreeMap::new();
    let mut pcie = None;
    while at != 0 {
        if at < layout.first || at & 3 != 0 {
            return Err(format!("invalid conventional capability offset 0x{at:x}"));
        }
        reserve(&mut occupied, at, at..at + 4)?;
        let header = read(at)?;
        let id = header as u8;
        let flags = header >> 16;
        // Bound known conventional records from their headers. Unrecognized
        // IDs still participate in pointer, overlap and cycle checks.
        let length = match id {
            0x01 | 0x03 | 0x0d => 8, // PM, VPD, bridge subsystem ID
            0x02 | 0x11 => 12,       // AGP, MSI-X
            0x05 => {
                // MSI address width and optional mask/pending bits
                let base = if flags & 0x100 != 0 { 20 } else { 10 };
                base + if flags & 0x80 != 0 { 4 } else { 0 }
            }
            // PCI_CAP_PCIX_SIZEOF_V0 describes type 0. Type 1 includes the
            // PCI_PCIX_BRIDGE_{UP,DOWN}STREAM_SPLIT_TRANS_CTRL dwords at +8/+12.
            0x07 if flags & 0x3000 == 0 && layout.bridge => 16,
            0x07 if flags & 0x3000 == 0 => 8,
            0x07 => 24,
            0x08 => ht_length(flags),
            0x09 => u64::from(flags & 0xff), // vendor length includes header
            0x10 => {
                let kind = (flags >> 4) & 0xf; // PCI_EXP_FLAGS_TYPE
                if !matches!(kind, 0 | 1 | 4..=0xa) {
                    return Err(format!("PCIe at 0x{at:x}: invalid PCIe type 0x{kind:x}"));
                }
                let cap = PcieCapability { at, kind };
                if let Some(other) = pcie.replace(cap) {
                    return Err(format!(
                        "duplicate PCIe capabilities at 0x{:x} and 0x{at:x}",
                        other.at
                    ));
                }
                cap.length(flags)
                    .map_err(|e| format!("PCIe at 0x{at:x}: {e}"))?
            }
            0x12 => 8,                  // through PCI_SATA_REGS
            0x13 => 6,                  // Advanced Features
            0x14 if layout.bridge => 8, // PCI_EA_FIRST_ENT_BRIDGE skips bus numbers
            0x14 => 4,
            0xff => {
                return Err(format!(
                    "invalid conventional capability header at 0x{at:x}"
                ));
            }
            _ => 4,
        };
        let mut claim = |start, end| {
            if end < at + 3 || end > EXT_CAP_START {
                return Err(format!(
                    "truncated conventional capability at 0x{at:x}, end 0x{end:x}"
                ));
            }
            reserve(&mut occupied, at, start..end)
        };
        claim(at + 4, at + length)?;
        if id == 0x12 && read(at + 4)? & 0xf == 0xf {
            claim(at + 8, at + 16)?; // PCI_SATA_REGS_INLINE
        } else if id == 0x14 {
            // PCI_EA_ES counts dwords following each Enhanced Allocation
            // entry header. No address or resource payload is needed.
            let mut entry = at + length;
            for _ in 0..(flags & 0x3f) {
                claim(entry, entry + 4)?;
                let next = entry + 4 + 4 * u64::from(read(entry)? & 7);
                claim(entry + 4, next)?;
                entry = next;
            }
        }
        at = u64::from((header >> 8) & 0xff);
    }
    Ok(pcie)
}

// Linux drivers/pci/vc.c, pci_vc_do_save_buffer (VC, VC9 and MFVC).
// Table offsets are relative to the capability in units of 16 bytes. Only
// claim the advertised tables, since the space between them may be unused.
pub(super) fn reserve_vc_tables(
    occupied: &mut BTreeMap<u64, u64>,
    at: u64,
    end: u64,
    read: &mut impl FnMut(u64) -> Result<u32, String>,
) -> Result<(), String> {
    let mut table = |cap: u32, phase_mask: u32, bits: u64| {
        let offset = u64::from(cap >> 24) * 16;
        if offset == 0 {
            return Ok(());
        }
        // Highest supported phase count, including time-based 128-phase.
        let phases = match cap & phase_mask {
            0x20.. => 256,
            0x08..=0x1f => 128,
            0x04..=0x07 => 64,
            0x02 => 32,
            _ => 0,
        };
        let start = at + offset;
        let size = phases * bits / 8;
        if size == 0 || start + size > end {
            return Err(format!(
                "invalid arbitration table at 0x{start:x}, size 0x{size:x}"
            ));
        }
        reserve(occupied, at, start..start + size)
    };
    let cap = read(at + 4)?;
    let extended = cap & 7;
    let low_priority = (cap >> 4) & 7;
    if low_priority > extended {
        return Err(format!(
            "invalid low priority VC count {low_priority} for {extended} extended VCs"
        ));
    }
    // The VC arbitration table uses four bits per low-priority VC including
    // VC0. Resource tables instead use the port's encoded entry width.
    if low_priority != 0 {
        table(read(at + 8)?, 0x0e, 4 * u64::from(low_priority + 1))?;
    }
    let bits = 1 << ((cap >> 10) & 3);
    for index in 0..=extended {
        let resource = read(at + 0x10 + u64::from(index) * 12)?;
        table(resource, 0x3e, bits)?;
    }
    Ok(())
}

pub(super) enum BarSlots {
    Standard,
    Vf(u64),
}

impl BarSlots {
    pub(super) fn memory_bar(
        &self,
        target: u8,
        read: &mut impl FnMut(u64) -> Result<u32, String>,
    ) -> Result<(u32, u32), String> {
        let (base, slots) = match self {
            Self::Standard => (0x10, header_layout(read)?.slots),
            Self::Vf(sriov) => (sriov + 0x24, 6), // PCI_SRIOV_BAR, PCI_SRIOV_NUM_BARS
        };
        if target >= slots {
            return Err(format!("invalid BAR index {target} for {slots} slots"));
        }
        // PCI_BASE_ADDRESS_MEM_TYPE_64 consumes the next dword regardless of
        // its contents. PCIe reserves memory types 01 and 11.
        let mut index = 0;
        loop {
            let offset = base + u64::from(index) * 4;
            let low = read(offset)?;
            let width = match low & 7 {
                0 => 1,                       // 32-bit memory or unused
                1 | 5 if index < target => 1, // I/O, bit 2 is address data
                4 if index + 1 < slots => 2,
                4 => return Err(format!("truncated 64-bit BAR {index}")),
                _ => return Err(format!("invalid memory BAR {index}: 0x{low:x}")),
            };
            if index == target {
                let high = if width == 2 { read(offset + 4)? } else { 0 };
                return Ok((low, high));
            }
            if index + width > target {
                return Err(format!(
                    "BAR {target} is the upper dword of 64-bit BAR {index}"
                ));
            }
            index += width;
        }
    }
}
