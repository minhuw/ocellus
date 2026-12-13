//! Skylake-SP and Cascade Lake encodings of PMU config requests.

mod counters;

use crate::metal::arch::skx::pmon;
use crate::metrics::cha::ChaCacheState;
use crate::metrics::cha::skx::{
    CHA_FILTER0_STATE_SHIFT, CHA_FILTER1_ALL_OPCODE_BIT, CHA_FILTER1_LOCAL_BIT,
    CHA_FILTER1_NEAR_MEMORY_BIT, CHA_FILTER1_NOT_NEAR_MEMORY_BIT, CHA_FILTER1_OPCODE0_SHIFT,
    CHA_FILTER1_OPCODE1_SHIFT, CHA_FILTER1_REMOTE_BIT,
};
use crate::pmu_config::spec::{
    Alias, BoxSpec, Encoding, EventRequest, Filter0Request, Filter1Request, GroupProgram,
    GroupRequest, LocalityRequest, Number, Param, Token, check_counter, check_event_count,
    event_encoding, join, register_field,
};
use crate::pmu_config::types::{BoxType, ChaFilters, CounterSlot, EventLabels, ProgrammedCounter};

/// "CHA counter 0 can increment by a maximum of 20 per cycle; counters 1-3 can
/// increment by 1 per cycle" (Skylake-SP uncore guide 2.2.5), so no larger
/// threshold can be met.
const CHA_THRESH_MAX: u8 = 20;
const CHA_CLOCKTICKS_EVENT: u8 = 0x00;
/// UNC_CHA_COUNTER0_OCCUPANCY: counter 0's increment, on counters 1-3, so they
/// can threshold counter 0's occupancy event (guide 2.2.5.1).
const COUNTER0_OCCUPANCY_EVENT: u8 = 0x1f;
/// Cn_MSR_PMON_CTL tid_en, bit 19 (Skylake-SP uncore guide Table 2-53): the
/// counter counts only the requests of the thread filter0.tid names.
const COUNTER_TID_ENABLE: u64 = 1 << 19;
/// Cn_MSR_PMON_BOX_FILTER0 tid [8:0], "[8:3] Core-ID, [2:0] Thread" (guide
/// Table 2-54; Linux uncore_snbep.c SKX_CHA_MSR_PMON_BOX_FILTER_TID).
const FILTER0_TID_MASK: u64 = 0x1ff;
const FILTER0_STATE_MASK: u64 = 0x3ff << CHA_FILTER0_STATE_SHIFT;
const FILTER_REGISTER_MAX: u64 = 0xffff_ffff;
const IDI_OPCODE_MAX: u64 = 0x3ff;
const IIO_FC_MASK_MAX: u8 = 0x07;
const LLC_LOOKUP_EVENT: u8 = 0x34;
const MODEL: &str = "Skylake-SP";
const TOR_OCCUPANCY_EVENT: u8 = 0x36;

const CHA: BoxSpec = BoxSpec {
    model: MODEL,
    name: "CHA",
    general_counters: 4,
    event_counters: &counters::CHA,
    aliases: CHA_ALIASES,
};

const IIO: BoxSpec = BoxSpec {
    model: MODEL,
    name: "IIO",
    general_counters: 4,
    event_counters: &counters::IIO,
    aliases: IIO_ALIASES,
};

const IRP: BoxSpec = BoxSpec {
    model: MODEL,
    name: "IRP",
    general_counters: 2,
    event_counters: &counters::IRP,
    aliases: IRP_ALIASES,
};

const IMC: BoxSpec = BoxSpec {
    model: MODEL,
    name: "IMC",
    general_counters: 4,
    event_counters: &counters::IMC,
    aliases: IMC_ALIASES,
};

// Encodings from Intel perfmon SKX/events/skylakex_uncore*.json (see
// `counters`); the comments name the events.

/// UNC_CHA_TOR_INSERTS.* and UNC_CHA_TOR_OCCUPANCY.*: IRQ (0x01) for IA,
/// PRQ (0x04) for IO; all is ALL_IO_IA for inserts and ALL_FROM_LOC, which
/// adds EVICT (0x02), for occupancy.
const TOR_INSERT_SOURCES: Param = Param {
    field: "source",
    values: &[("ia", 0x01), ("io", 0x04), ("all", 0x05)],
};
const TOR_OCCUPANCY_SOURCES: Param = Param {
    field: "source",
    values: &[("ia", 0x01), ("io", 0x04), ("all", 0x07)],
};
const TOR_RESULTS: Param = Param {
    field: "result",
    values: &[("all", 0x30), ("hit", 0x10), ("miss", 0x20)],
};
/// UNC_CHA_LLC_LOOKUP.*
const LLC_LOOKUP_OPS: Param = Param {
    field: "op",
    values: &[
        ("any", 0x11),
        ("data_read", 0x03),
        ("write", 0x05),
        ("remote_snoop", 0x09),
        ("local", 0x31),
        ("remote", 0x91),
    ],
};
/// UNC_CHA_LLC_VICTIMS.*
const LLC_VICTIM_STATES: Param = Param {
    field: "state",
    values: &[
        ("total_m", 0x01),
        ("total_e", 0x02),
        ("total_s", 0x04),
        ("total_f", 0x08),
        ("local_m", 0x21),
        ("local_e", 0x22),
        ("local_s", 0x24),
        ("local_f", 0x28),
        ("local_all", 0x2f),
        ("remote_m", 0x81),
        ("remote_e", 0x82),
        ("remote_s", 0x84),
        ("remote_f", 0x88),
        ("remote_all", 0x8f),
    ],
};
/// UNC_CHA_SF_EVICTION.*_STATE
const SF_EVICTION_STATES: Param = Param {
    field: "state",
    values: &[("m", 0x01), ("e", 0x02), ("s", 0x04)],
};

const CHA_ALIASES: &[Alias] = &[
    // UNC_CHA_CLOCKTICKS
    Alias::new("clockticks", CHA_CLOCKTICKS_EVENT, 0x00, &[]),
    Alias::new(
        "tor_inserts",
        0x35,
        0x00,
        &[TOR_INSERT_SOURCES, TOR_RESULTS],
    ),
    Alias::new(
        "tor_occupancy",
        TOR_OCCUPANCY_EVENT,
        0x00,
        &[TOR_OCCUPANCY_SOURCES, TOR_RESULTS],
    ),
    Alias::new("counter0_occupancy", COUNTER0_OCCUPANCY_EVENT, 0x00, &[]),
    Alias::new("llc_lookup", LLC_LOOKUP_EVENT, 0x00, &[LLC_LOOKUP_OPS]),
    Alias::new("llc_victims", 0x37, 0x00, &[LLC_VICTIM_STATES]),
    Alias::new("sf_eviction", 0x3d, 0x00, &[SF_EVICTION_STATES]),
];

/// PCIe partitions 0-3 of a stack, as UNC_IIO_COMP_BUF_INSERTS.CMPD.ALL_PARTS
/// selects them. Intel lists DATA_REQ_*_CPU per partition only, and its IO
/// bandwidth metrics sum PART0-PART3.
const IIO_ALL_PARTS: u8 = 0x0f;
/// UNC_IIO_DATA_REQ_OF_CPU.*.PART*
const DATA_REQ_OF_CPU_OPS: Param = Param {
    field: "op",
    values: &[
        ("mem_write", 0x01),
        ("peer_write", 0x02),
        ("mem_read", 0x04),
        ("peer_read", 0x08),
        ("atomic", 0x10),
        ("atomiccmp", 0x20),
        ("msg", 0x40),
    ],
};
/// UNC_IIO_DATA_REQ_BY_CPU.*.PART*
const DATA_REQ_BY_CPU_OPS: Param = Param {
    field: "op",
    values: &[
        ("mem_write", 0x01),
        ("peer_write", 0x02),
        ("mem_read", 0x04),
        ("peer_read", 0x08),
        ("cfg_write", 0x10),
        ("io_write", 0x20),
        ("cfg_read", 0x40),
        ("io_read", 0x80),
    ],
};

const IIO_ALIASES: &[Alias] = &[
    // UNC_IIO_CLOCKTICKS
    Alias::new("clockticks", 0x01, 0x00, &[]),
    // UNC_IIO_COMP_BUF_INSERTS.CMPD.ALL_PARTS
    Alias {
        ch_mask: IIO_ALL_PARTS,
        fc_mask: 0x04,
        ..Alias::new("comp_buf_inserts", 0xc2, 0x03, &[])
    },
    // UNC_IIO_COMP_BUF_OCCUPANCY.CMPD.ALL_PARTS
    Alias {
        fc_mask: 0x04,
        ..Alias::new("comp_buf_occupancy", 0xd5, 0x0f, &[])
    },
    Alias {
        ch_mask: IIO_ALL_PARTS,
        fc_mask: 0x07,
        ..Alias::new("data_req_of_cpu", 0x83, 0x00, &[DATA_REQ_OF_CPU_OPS])
    },
    Alias {
        ch_mask: IIO_ALL_PARTS,
        fc_mask: 0x07,
        ..Alias::new("data_req_by_cpu", 0xc0, 0x00, &[DATA_REQ_BY_CPU_OPS])
    },
];

/// UNC_I_COHERENT_OPS.*
const COHERENT_OPS: Param = Param {
    field: "op",
    values: &[
        ("pcirdcur", 0x01),
        ("crd", 0x02),
        ("drd", 0x04),
        ("rfo", 0x08),
        ("pcitom", 0x10),
        ("pcidcahint", 0x20),
        ("wbmtoi", 0x40),
        ("clflush", 0x80),
    ],
};

const IRP_ALIASES: &[Alias] = &[
    // UNC_I_CLOCKTICKS
    Alias::new("clockticks", 0x01, 0x00, &[]),
    // UNC_I_FAF_INSERTS
    Alias::new("faf_inserts", 0x18, 0x00, &[]),
    // UNC_I_FAF_OCCUPANCY
    Alias::new("faf_occupancy", 0x19, 0x00, &[]),
    Alias::new("coherent_ops", 0x10, 0x00, &[COHERENT_OPS]),
];

/// UNC_M_CAS_COUNT.RD, .WR and .ALL
const CAS_COUNT_OPS: Param = Param {
    field: "op",
    values: &[("rd", 0x03), ("wr", 0x0c), ("all", 0x0f)],
};

const IMC_ALIASES: &[Alias] = &[
    Alias::new("cas_count", 0x04, 0x00, &[CAS_COUNT_OPS]),
    // UNC_M_RPQ_INSERTS
    Alias::new("rpq_inserts", 0x10, 0x00, &[]),
    // UNC_M_RPQ_OCCUPANCY
    Alias::new("rpq_occupancy", 0x80, 0x00, &[]),
    // UNC_M_WPQ_INSERTS
    Alias::new("wpq_inserts", 0x20, 0x00, &[]),
    // UNC_M_WPQ_OCCUPANCY
    Alias::new("wpq_occupancy", 0x81, 0x00, &[]),
];

/// Cn_MSR_PMON_BOX_FILTER0.state bits by name, after the Skylake-SP uncore
/// guide's FILTER0 field definitions (table 2-54).
const FILTER0_STATES: [(&str, ChaCacheState); 8] = [
    ("I", ChaCacheState::I),
    ("SF_S", ChaCacheState::SfS),
    ("SF_E", ChaCacheState::SfE),
    ("SF_H", ChaCacheState::SfH),
    ("S", ChaCacheState::S),
    ("E", ChaCacheState::E),
    ("M", ChaCacheState::M),
    ("F", ChaCacheState::F),
];

/// IDI opcodes of the IRQ, from the Skylake-SP uncore guide's table 3-1,
/// "Opcode Match by IDI Packet Type (relevant to IRQ) for
/// Cn_MSR_PMON_BOX_FILTER.opc". Opcodes of the other queues are raw values.
const IDI_OPCODES: [(&str, u16); 23] = [
    ("RFO", 0x200),
    ("CRd", 0x201),
    ("DRd", 0x202),
    ("PRd", 0x207),
    ("WCiLF", 0x20c),
    ("WCiL", 0x20d),
    ("UCRdF", 0x20e),
    ("WiL", 0x20f),
    ("RdCur", 0x21e),
    ("WbPushHint", 0x243),
    ("WbMtoI", 0x244),
    ("WbMtoE", 0x245),
    ("WbEFtoI", 0x246),
    ("WbEFtoE", 0x247),
    ("ItoM", 0x248),
    ("LlcPrefRFO", 0x258),
    ("LlcPrefCode", 0x259),
    ("LlcPrefData", 0x25a),
    ("IntLog", 0x279),
    ("IntPhy", 0x27a),
    ("IntPriUp", 0x27b),
    ("SplitLock", 0x27e),
    ("Lock", 0x27f),
];

pub(super) fn program_group(
    box_type: BoxType,
    group: &GroupRequest,
    path: &str,
) -> Result<GroupProgram, String> {
    let skx_box = match box_type {
        BoxType::Cha => &CHA,
        BoxType::Iio => &IIO,
        BoxType::Irp => &IRP,
        BoxType::Imc => &IMC,
        BoxType::Ha => return Err(format!("{path}: Skylake-SP has no ha boxes")),
    };
    check_event_count(skx_box, group, path)?;
    let mut tid = Tid::default();
    let filters = if box_type == BoxType::Cha {
        let filter0;
        (filter0, tid) = self::filter0(group.filter0.as_ref(), path)?;
        Some(ChaFilters {
            filter0,
            filter1: filter1(group.filter1.as_ref(), path)?,
        })
    } else {
        for (field, given) in [
            ("filter0", group.filter0.is_some()),
            ("filter1", group.filter1.is_some()),
        ] {
            if given {
                return Err(format!("{path}.{field}: only CHA groups take filters"));
            }
        }
        None
    };
    if group.fixed && box_type != BoxType::Imc {
        return Err(format!(
            "{path}.fixed: only IMC boxes have a fixed counter on Skylake-SP"
        ));
    }

    let mut counters = Vec::new();
    let mut counter0 = None;
    let mut mirror = None;
    let mut tid_used = false;
    for (slot, event) in group.events.iter().enumerate() {
        let Some(event) = event else {
            continue;
        };
        let event_path = format!("{path}.events[{slot}]");
        let encoding = encoding(skx_box, box_type, event, &event_path)?;
        check_counter(skx_box, &encoding, slot, &event_path)?;
        if let Some(filters) = filters {
            check_cha_filters(&encoding, filters, &event_path)?;
        }
        if event.tid_en {
            if box_type != BoxType::Cha {
                return Err(format!("{event_path}.tid_en: only CHA events take tid_en"));
            }
            if tid == Tid::None {
                return Err(format!(
                    "{event_path}.tid_en: the group's filter0 sets no tid"
                ));
            }
            tid_used = true;
        }
        let threshold = threshold(event, encoding.event, slot, &event_path)?;
        if encoding.event == COUNTER0_OCCUPANCY_EVENT && box_type == BoxType::Cha {
            if slot == 0 {
                return Err(format!(
                    "{event_path}: COUNTER0_OCCUPANCY (event 0x1f) mirrors counter 0, so it counts only on counters 1-3"
                ));
            }
            mirror.get_or_insert(event_path.clone());
        }
        if slot == 0 {
            counter0 = Some((encoding.event, threshold));
        }
        let mut labels = labels(box_type, &encoding, filters);
        threshold.add_labels(&mut labels);
        // Labelled only where set, so configs without it keep their labels.
        let tid_enable = if event.tid_en {
            labels.insert("tid_en".to_string(), "1".to_string());
            COUNTER_TID_ENABLE
        } else {
            0
        };
        counters.push(ProgrammedCounter {
            slot: CounterSlot::General(slot as u8),
            control: control(box_type, &encoding) | threshold.control() | tid_enable,
            labels,
        });
    }
    if tid == Tid::Named && !tid_used {
        return Err(format!(
            "{path}.filter0: sets a tid, but no event sets tid_en"
        ));
    }
    if let Some(mirror) = mirror
        && counter0 != Some((TOR_OCCUPANCY_EVENT, Threshold::default()))
    {
        return Err(format!(
            "{mirror}: COUNTER0_OCCUPANCY (event 0x1f) needs a plain TOR_OCCUPANCY (event 0x36, no thresh or edge_det) on counter 0"
        ));
    }
    if group.fixed {
        counters.push(ProgrammedCounter {
            slot: CounterSlot::Fixed,
            control: u64::from(pmon::FIXED_COUNTER_ENABLE),
            labels: EventLabels::from([("alias".to_string(), "dclk".to_string())]),
        });
    }

    Ok(GroupProgram { counters, filters })
}

fn encoding(
    skx_box: &BoxSpec,
    box_type: BoxType,
    event: &EventRequest,
    path: &str,
) -> Result<Encoding, String> {
    if box_type != BoxType::Iio {
        for (field, given) in [
            ("ch_mask", event.ch_mask.is_some()),
            ("fc_mask", event.fc_mask.is_some()),
        ] {
            if given {
                return Err(format!("{path}.{field}: only IIO events take a {field}"));
            }
        }
    }

    let mut encoding = event_encoding(skx_box, event, path)?;
    if let Some(ch_mask) = &event.ch_mask {
        encoding.ch_mask = register_field(ch_mask, u8::MAX, &format!("{path}.ch_mask"))?;
    }
    if let Some(fc_mask) = &event.fc_mask {
        encoding.fc_mask = register_field(fc_mask, IIO_FC_MASK_MAX, &format!("{path}.fc_mask"))?;
    }

    Ok(encoding)
}

fn check_cha_filters(encoding: &Encoding, filters: ChaFilters, path: &str) -> Result<(), String> {
    // LLC_LOOKUP: "One must ALWAYS set umask bit 0 and select a state or
    // states to match. Otherwise, the event will count nothing." (Skylake-SP
    // uncore guide, CHA event list)
    if encoding.event == LLC_LOOKUP_EVENT {
        if encoding.umask & 0x01 == 0 {
            return Err(format!(
                "{path}: LLC_LOOKUP (event 0x34) counts nothing without umask bit 0"
            ));
        }
        if filters.filter0 & FILTER0_STATE_MASK == 0 {
            return Err(format!(
                "{path}: LLC_LOOKUP (event 0x34) counts nothing without filter0 states"
            ));
        }
    }

    Ok(())
}

/// Where a filter0 value's tid comes from: none, the tid field, or tid bits of
/// a raw value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tid {
    #[default]
    None,
    Named,
    Raw,
}

/// The filter0 value, by default 0, and its tid. A named tid needs an event
/// with tid_en; a raw value's tid bits allow tid_en but, as before tid_en
/// existed, need none.
fn filter0(request: Option<&Filter0Request>, path: &str) -> Result<(u64, Tid), String> {
    let Some(request) = request else {
        return Ok((0, Tid::None));
    };
    let path = format!("{path}.filter0");
    if let Some(raw) = &request.raw {
        if request.states.is_some() || request.tid.is_some() {
            return Err(format!("{path}: raw excludes states and tid"));
        }
        let value = raw_filter(raw, &format!("{path}.raw"))?;
        let tid = if value & FILTER0_TID_MASK != 0 {
            Tid::Raw
        } else {
            Tid::None
        };
        return Ok((value, tid));
    }
    if request.states.is_none() && request.tid.is_none() {
        return Err(format!("{path}: needs states, tid or raw"));
    }

    let mut value = 0;
    if let Some(states) = &request.states {
        value |= filter0_states(states, &path)?;
    }
    if let Some(tid) = &request.tid {
        if tid.0 > FILTER0_TID_MASK {
            return Err(format!(
                "{path}.tid: must be at most {FILTER0_TID_MASK:#05x}, got {:#x}",
                tid.0
            ));
        }
        value |= tid.0;
    }
    let tid = if request.tid.is_some() {
        Tid::Named
    } else {
        Tid::None
    };

    Ok((value, tid))
}

fn filter0_states(states: &[String], path: &str) -> Result<u64, String> {
    if states.is_empty() {
        return Err(format!("{path}.states: must not be empty"));
    }

    let mut bits = 0;
    for (index, name) in states.iter().enumerate() {
        let state = FILTER0_STATES
            .iter()
            .find(|(state, _)| state == name)
            .map(|(_, state)| *state)
            .ok_or_else(|| {
                format!(
                    "{path}.states[{index}]: unknown state \"{name}\" (states: {})",
                    join(FILTER0_STATES.iter().map(|(state, _)| state))
                )
            })?;
        bits |= state.filter0_bits();
    }

    Ok(u64::from(bits) << CHA_FILTER0_STATE_SHIFT)
}

/// The filter1 value, by default the one the CHA collector programs: both
/// localities, all opcodes, near and not-near memory.
fn filter1(request: Option<&Filter1Request>, path: &str) -> Result<u64, String> {
    let Some(request) = request else {
        return Ok(filter1_value(LocalityRequest::All, &[]));
    };
    let path = format!("{path}.filter1");
    for (field, given) in [
        ("nid", request.nid.is_some()),
        ("nc", request.nc),
        ("isoc", request.isoc),
    ] {
        if given {
            return Err(format!("{path}.{field}: not supported on {MODEL}"));
        }
    }
    if let Some(raw) = &request.raw {
        if request.opcodes.is_some() || request.locality.is_some() {
            return Err(format!("{path}: raw excludes opcodes and locality"));
        }
        return raw_filter(raw, &format!("{path}.raw"));
    }

    let mut opcodes = Vec::new();
    if let Some(tokens) = &request.opcodes {
        if tokens.is_empty() || tokens.len() > 2 {
            return Err(format!(
                "{path}.opcodes: takes 1 or 2 opcodes, got {}",
                tokens.len()
            ));
        }
        for (index, token) in tokens.iter().enumerate() {
            opcodes.push(opcode(token, &format!("{path}.opcodes[{index}]"))?);
        }
    }

    Ok(filter1_value(
        request.locality.unwrap_or_default(),
        &opcodes,
    ))
}

fn filter1_value(locality: LocalityRequest, opcodes: &[u16]) -> u64 {
    let locality = match locality {
        LocalityRequest::All => CHA_FILTER1_REMOTE_BIT | CHA_FILTER1_LOCAL_BIT,
        LocalityRequest::Local => CHA_FILTER1_LOCAL_BIT,
        LocalityRequest::Remote => CHA_FILTER1_REMOTE_BIT,
    };
    let all_opcodes = if opcodes.is_empty() {
        CHA_FILTER1_ALL_OPCODE_BIT
    } else {
        0
    };
    let opcode0 = opcodes.first().copied().unwrap_or(0);
    let opcode1 = opcodes.get(1).copied().unwrap_or(0);

    u64::from(
        locality
            | all_opcodes
            | CHA_FILTER1_NEAR_MEMORY_BIT
            | CHA_FILTER1_NOT_NEAR_MEMORY_BIT
            | (u32::from(opcode0) << CHA_FILTER1_OPCODE0_SHIFT)
            | (u32::from(opcode1) << CHA_FILTER1_OPCODE1_SHIFT),
    )
}

fn opcode(token: &Token, path: &str) -> Result<u16, String> {
    match token {
        Token::Integer(value) if *value <= IDI_OPCODE_MAX => Ok(*value as u16),
        Token::Integer(value) => Err(format!("{path}: opcodes are 10 bits, got {value:#x}")),
        Token::Name(name) => IDI_OPCODES
            .iter()
            .find(|(opcode, _)| opcode == name)
            .map(|(_, value)| *value)
            .ok_or_else(|| {
                format!(
                    "{path}: unknown Skylake-SP opcode \"{name}\" (opcodes: {})",
                    join(IDI_OPCODES.iter().map(|(opcode, _)| opcode))
                )
            }),
    }
}

fn raw_filter(value: &Number, path: &str) -> Result<u64, String> {
    if value.0 > FILTER_REGISTER_MAX {
        return Err(format!(
            "{path}: filter registers are 32 bits, got {:#x}",
            value.0
        ));
    }

    Ok(value.0)
}

fn control(box_type: BoxType, encoding: &Encoding) -> u64 {
    if box_type == BoxType::Iio {
        pmon::iio_counter_control_without_reset(
            encoding.event,
            encoding.umask,
            encoding.ch_mask,
            encoding.fc_mask,
            true,
        )
    } else {
        u64::from(pmon::counter_control_without_reset(
            encoding.event,
            encoding.umask,
            true,
        ))
    }
}

/// The .thresh and .edge_det fields of a CHA counter control; other boxes
/// never get here with them (`spec::reject_thresholds`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Threshold {
    thresh: u8,
    edge_det: bool,
}

impl Threshold {
    fn control(self) -> u64 {
        let edge_det = if self.edge_det {
            pmon::COUNTER_EDGE_DETECT
        } else {
            0
        };

        u64::from((u32::from(self.thresh) << pmon::COUNTER_THRESHOLD_SHIFT) | edge_det)
    }

    /// Labels only what is set, so configs without them keep their labels.
    fn add_labels(self, labels: &mut EventLabels) {
        if self.thresh != 0 {
            labels.insert("thresh".to_string(), format!("{:#04x}", self.thresh));
        }
        if self.edge_det {
            labels.insert("edge_det".to_string(), "1".to_string());
        }
    }
}

fn threshold(event: &EventRequest, code: u8, slot: usize, path: &str) -> Result<Threshold, String> {
    let thresh = match &event.thresh {
        Some(thresh) => register_field(thresh, CHA_THRESH_MAX, &format!("{path}.thresh"))?,
        None => 0,
    };
    if thresh > 1 && code == CHA_CLOCKTICKS_EVENT {
        return Err(format!(
            "{path}.thresh: CLOCKTICKS (event 0x00) can increment by at most 1 per cycle, got {thresh}"
        ));
    }
    // Only 0x1f compares counter 0's increment on counters 1-3 (guide 2.2.5.1).
    if thresh > 1 && slot != 0 && code != COUNTER0_OCCUPANCY_EVENT {
        return Err(format!(
            "{path}.thresh: event {code:#04x} on counter {slot} can increment by at most 1 per cycle, got {thresh}"
        ));
    }
    // "edge_det is in series following thresh ... the thresh field must be set
    // to a non-0 value" (guide Table 1-6).
    if event.edge_det && thresh == 0 {
        return Err(format!(
            "{path}.edge_det: needs a thresh of at least 1, which edge detection follows"
        ));
    }

    Ok(Threshold {
        thresh,
        edge_det: event.edge_det,
    })
}

fn labels(box_type: BoxType, encoding: &Encoding, filters: Option<ChaFilters>) -> EventLabels {
    let mut labels = EventLabels::from([
        ("alias".to_string(), encoding.alias.to_string()),
        ("event".to_string(), format!("{:#04x}", encoding.event)),
        ("umask".to_string(), format!("{:#04x}", encoding.umask)),
    ]);
    if box_type == BoxType::Iio {
        labels.insert("ch_mask".to_string(), format!("{:#04x}", encoding.ch_mask));
        labels.insert("fc_mask".to_string(), format!("{:#04x}", encoding.fc_mask));
    }
    if let Some(filters) = filters {
        labels.insert("filter0".to_string(), format!("{:#x}", filters.filter0));
        labels.insert("filter1".to_string(), format!("{:#x}", filters.filter1));
    }

    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_tables_are_sorted_and_fit_the_boxes() {
        for skx_box in [CHA, IIO, IRP, IMC] {
            assert!(
                skx_box
                    .event_counters
                    .windows(2)
                    .all(|pair| pair[0].0 < pair[1].0),
                "{}",
                skx_box.name
            );
            assert!(
                skx_box.event_counters.iter().all(
                    |(_, counters)| *counters != 0 && counters >> skx_box.general_counters == 0
                ),
                "{}",
                skx_box.name
            );
        }
    }

    #[test]
    fn aliases_name_listed_events_and_distinct_values() {
        for skx_box in [CHA, IIO, IRP, IMC] {
            for (index, alias) in skx_box.aliases.iter().enumerate() {
                assert!(
                    skx_box
                        .event_counters
                        .binary_search_by_key(&alias.event, |(event, _)| *event)
                        .is_ok(),
                    "{} {}",
                    skx_box.name,
                    alias.name
                );
                assert!(
                    skx_box.aliases[..index]
                        .iter()
                        .all(|earlier| earlier.name != alias.name),
                    "{} {}",
                    skx_box.name,
                    alias.name
                );
            }
        }
        for (index, (name, value)) in IDI_OPCODES.iter().enumerate() {
            assert!(*value <= IDI_OPCODE_MAX as u16, "{name}");
            assert!(
                IDI_OPCODES[..index]
                    .iter()
                    .all(|(earlier, earlier_value)| earlier != name && earlier_value != value),
                "{name}"
            );
        }
    }
}
