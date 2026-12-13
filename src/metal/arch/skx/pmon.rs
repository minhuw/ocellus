const COUNTER_ENABLE_BIT: u32 = 1 << 22;
const COUNTER_OVERFLOW_ENABLE_BIT: u32 = 1 << 20;
const COUNTER_RESET_BIT: u32 = 1 << 17;
const FIXED_COUNTER_ENABLE_BIT: u32 = 1 << 22;
const FIXED_COUNTER_RESET_BIT: u32 = 1 << 19;
pub(crate) const IIO_CHANNEL_MASK_SHIFT: u32 = 36;
const IIO_FUNCTION_CLASS_MASK_SHIFT: u32 = 44;
const UNIT_COUNTER_RESET_BIT: u32 = 1 << 1;
const UNIT_CONTROL_RESET_BIT: u32 = 1 << 0;
const UNIT_FREEZE_BIT: u32 = 1 << 8;

/// The upper bits required by a box must survive both freeze and unfreeze.
#[derive(Clone, Copy)]
pub(crate) struct UnitControl {
    pub freeze: u32,
    pub freeze_and_reset: u32,
    pub unfreeze: u32,
}

impl UnitControl {
    const fn new(unfreeze: u32) -> Self {
        let freeze = unfreeze | UNIT_FREEZE_BIT;
        Self {
            freeze,
            freeze_and_reset: freeze | UNIT_CONTROL_RESET_BIT | UNIT_COUNTER_RESET_BIT,
            unfreeze,
        }
    }
}

pub(crate) const PLAIN_UNIT: UnitControl = UnitControl::new(0);
pub(crate) const FREEZE_ENABLE_UNIT: UnitControl = UnitControl::new(1 << 16);
const RESERVED_BITS_UNIT: UnitControl = UnitControl::new(0b11 << 16);

/// Added to a counter control value to reset the counter as it is programmed.
pub const COUNTER_RESET: u32 = COUNTER_RESET_BIT;
/// Counter control fields that shape the incoming increment (Skylake-SP uncore
/// guide Table 1-6): count only cycles whose increment is >= .thresh, and with
/// .edge_det only the cycles that condition turns true.
pub const COUNTER_EDGE_DETECT: u32 = 1 << 18;
pub const COUNTER_THRESHOLD_SHIFT: u32 = 24;
pub const FIXED_COUNTER_ENABLE: u32 = FIXED_COUNTER_ENABLE_BIT;
/// Added to the fixed counter's control value to reset it as it is programmed.
pub const FIXED_COUNTER_RESET: u32 = FIXED_COUNTER_RESET_BIT;
pub const FIXED_COUNTER_RESET_AND_ENABLE: u32 = FIXED_COUNTER_RESET_BIT | FIXED_COUNTER_ENABLE_BIT;
pub const UNIT_FREEZE: u32 = RESERVED_BITS_UNIT.freeze;
pub const UNIT_FREEZE_AND_RESET: u32 = RESERVED_BITS_UNIT.freeze_and_reset;
pub const UNIT_UNFREEZE: u32 = RESERVED_BITS_UNIT.unfreeze;

pub fn counter_control(event: u8, umask: u8, overflow_enabled: bool) -> u32 {
    counter_control_without_reset(event, umask, overflow_enabled) | COUNTER_RESET_BIT
}

/// `counter_control` without the reset bit.
pub fn counter_control_without_reset(event: u8, umask: u8, overflow_enabled: bool) -> u32 {
    let overflow = if overflow_enabled {
        COUNTER_OVERFLOW_ENABLE_BIT
    } else {
        0
    };

    u32::from(event) | (u32::from(umask) << 8) | overflow | COUNTER_ENABLE_BIT
}

pub fn iio_counter_control(
    event: u8,
    umask: u8,
    channel_mask: u8,
    function_class_mask: u8,
    overflow_enabled: bool,
) -> u64 {
    iio_counter_control_without_reset(
        event,
        umask,
        channel_mask,
        function_class_mask,
        overflow_enabled,
    ) | u64::from(COUNTER_RESET_BIT)
}

/// `iio_counter_control` without the reset bit.
pub fn iio_counter_control_without_reset(
    event: u8,
    umask: u8,
    channel_mask: u8,
    function_class_mask: u8,
    overflow_enabled: bool,
) -> u64 {
    u64::from(counter_control_without_reset(
        event,
        umask,
        overflow_enabled,
    )) | (u64::from(channel_mask) << IIO_CHANNEL_MASK_SHIFT)
        | (u64::from(function_class_mask) << IIO_FUNCTION_CLASS_MASK_SHIFT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_counter_control() {
        assert_eq!(
            counter_control(0x10, 0x20, true),
            0x10 | (0x20 << 8) | (1 << 17) | (1 << 20) | (1 << 22)
        );
    }

    #[test]
    fn encodes_counter_control_without_reset() {
        assert_eq!(
            counter_control_without_reset(0x10, 0x20, true),
            counter_control(0x10, 0x20, true) & !(1 << 17)
        );
        assert_eq!(
            iio_counter_control_without_reset(0x41, 0x20, 0xff, 0x07, true),
            iio_counter_control(0x41, 0x20, 0xff, 0x07, true) & !(1 << 17)
        );
        assert_eq!(
            FIXED_COUNTER_ENABLE,
            FIXED_COUNTER_RESET_AND_ENABLE & !(1 << 19)
        );
    }

    #[test]
    fn encodes_unit_control() {
        assert_eq!(UNIT_FREEZE, 0x30100);
        assert_eq!(UNIT_FREEZE_AND_RESET, 0x30103);
        assert_eq!(UNIT_UNFREEZE, 0x30000);
    }

    #[test]
    fn encodes_iio_counter_control() {
        assert_eq!(
            iio_counter_control(0x41, 0x20, 0xff, 0x07, true),
            u64::from(counter_control(0x41, 0x20, true)) | (0xff_u64 << 36) | (0x07_u64 << 44)
        );
    }
}
