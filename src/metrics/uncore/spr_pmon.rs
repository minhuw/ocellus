//! SPR/EMR PMON words. Each collector supplies its register access and width.

pub(crate) const UNIT_UNFREEZE: u32 = 0;
pub(crate) const UNIT_FREEZE: u32 = 1 << 0;
const CONTROL_RESET: u32 = 1 << 8;
const COUNTER_RESET: u32 = 1 << 9;

/// UPI issues both resets in one PCI write.
pub(crate) const UNIT_FREEZE_AND_RESET: u32 = UNIT_FREEZE | CONTROL_RESET | COUNTER_RESET;

/// CHA, PCU and configured IMC start with the control reset.
pub(crate) const RESET_SEQUENCE: [u32; 2] =
    [UNIT_FREEZE | CONTROL_RESET, UNIT_FREEZE | COUNTER_RESET];
/// IIO, IRP and default IMC issue a separate freeze first.
pub(crate) const FREEZE_AND_RESET_SEQUENCE: [u32; 3] =
    [UNIT_FREEZE, RESET_SEQUENCE[0], RESET_SEQUENCE[1]];

pub(crate) fn write_sequence(
    words: &[u32],
    write: impl FnMut(u32) -> Result<(), String>,
) -> Result<(), String> {
    words.iter().copied().try_for_each(write)
}

/// Low bits of an active counter. Slot selection and extended fields are unit-specific.
pub(crate) fn counter_control(event: u8, umask: u8) -> u32 {
    u32::from(event) | (u32::from(umask) << 8)
}

/// ICX shares these extended fields but supplies its own low control bits.
pub(crate) fn cha_counter_control(select: u32, umask_ext: u32) -> u64 {
    u64::from(select) | (u64::from(umask_ext) << 32)
}

/// ICX and SPR/EMR have 12 channel bits. SKX starts the function class at bit 44.
pub(crate) fn iio_counter_control(select: u32, channel_mask: u16, function_class_mask: u8) -> u64 {
    u64::from(select) | (u64::from(channel_mask) << 36) | (u64::from(function_class_mask) << 48)
}

#[cfg(test)]
pub(crate) mod fixtures {
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::{Value, json};

    use crate::arch::IntelServerCpuModel;
    use crate::metrics::uncore::config::general_controls;
    use crate::pmu_config::spec;
    use crate::pmu_config::types::{BoxType, PmuTopology};

    /// Validate one group on a synthetic unit and return its controls before reset.
    fn controls(model: IntelServerCpuModel, box_type: BoxType, events: Value) -> Vec<u64> {
        let topology = PmuTopology {
            units: BTreeMap::from([(box_type, BTreeMap::from([(0, BTreeSet::from([0]))]))]),
        };
        let request = serde_json::from_value(json!({
            "pmus": {(box_type.label()): {"groups": [{"events": events}]}}
        }))
        .unwrap();
        let configs = spec::validate(request, &topology, model).unwrap();
        general_controls(&configs[0].program.groups[0], 4, 0)
    }

    pub(crate) fn cha_controls(model: IntelServerCpuModel, umask_ext: u32) -> Vec<u64> {
        controls(
            model,
            BoxType::Cha,
            json!([
                {"event": "0x36", "umask": 4, "umask_ext": umask_ext},
                {"alias": "tor_inserts", "source": "io", "result": "hit", "opcode": "PCIRDCUR"},
                {"alias": "clockticks"}, null
            ]),
        )
    }

    pub(crate) fn iio_controls(model: IntelServerCpuModel) -> Vec<u64> {
        controls(
            model,
            BoxType::Iio,
            json!([
                {"event": "0x83", "umask": 1, "ch_mask": "0xfff", "fc_mask": 7},
                {"alias": "data_req_of_cpu", "op": "mem_read"},
                null, {"alias": "clockticks"}
            ]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_split_resets_in_order_and_stops_at_the_first_error() {
        for (sequence, expected) in [
            (&RESET_SEQUENCE[..], &[0x101, 0x201][..]),
            (&FREEZE_AND_RESET_SEQUENCE[..], &[0x001, 0x101, 0x201][..]),
        ] {
            for fail_at in 0..=expected.len() {
                let mut attempts = Vec::new();
                let result = write_sequence(sequence, |word| {
                    attempts.push(word);
                    if attempts.len() == fail_at + 1 {
                        return Err("unit write failed".into());
                    }
                    Ok(())
                });
                if fail_at == expected.len() {
                    assert_eq!(result, Ok(()));
                    assert_eq!(attempts, expected);
                } else {
                    assert_eq!(result, Err("unit write failed".into()));
                    assert_eq!(attempts, expected[..=fail_at]);
                }
            }
        }
    }

    #[test]
    fn packs_only_the_event_and_umask_bytes() {
        assert_eq!(counter_control(0xfe, 0x81), 0x81fe);
        assert_eq!(counter_control(0, 0xff), 0xff00);
        assert_eq!(counter_control(0xff, 0), 0xff);
    }
}
