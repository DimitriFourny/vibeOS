//! Pure AKF v1 mailbox fields and message packing.
//!
//! Register and mailbox facts from Hoolock m1n1 `src/akf.c` (MIT), based on Apple's
//! S5L8960X/T7000 AKF v1 block. No mailbox is driven until a safe DMA mapping API is available.

pub(super) const A2I_CONTROL: usize = 0x08;
pub(super) const A2I_SEND: usize = 0x10;
pub(super) const A2I_RECV: usize = A2I_SEND + 8;
pub(super) const I2A_CONTROL: usize = 0x20;
pub(super) const I2A_SEND: usize = 0x30;
pub(super) const I2A_RECV: usize = 0x38;

const CONTROL_ENABLE: u32 = 1;
const CONTROL_FULL: u32 = 1 << 16;
const CONTROL_EMPTY: u32 = 1 << 17;

pub(super) fn can_send(control: u32) -> bool {
    control & CONTROL_FULL == 0
}

pub(super) fn can_receive(control: u32) -> bool {
    control & CONTROL_EMPTY == 0
}

pub(super) fn enabled_control() -> u32 {
    CONTROL_ENABLE
}

pub(super) fn split_message(message: u64) -> [u32; 2] {
    [message as u32, (message >> 32) as u32]
}

pub(super) fn join_message(words: [u32; 2]) -> u64 {
    u64::from(words[0]) | (u64::from(words[1]) << 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_ready_bits_are_decoded() {
        assert!(can_send(CONTROL_ENABLE));
        assert!(!can_send(CONTROL_ENABLE | CONTROL_FULL));
        assert!(!can_receive(CONTROL_ENABLE | CONTROL_EMPTY));
        assert!(can_receive(CONTROL_ENABLE));
    }

    #[test]
    fn message_words_round_trip() {
        let msg = 0x0123_4567_89ab_cdef;
        assert_eq!(split_message(msg), [0x89ab_cdef, 0x0123_4567]);
        assert_eq!(join_message(split_message(msg)), msg);
    }

    #[test]
    fn v1_offsets_match_the_board_mailbox() {
        assert_eq!(A2I_CONTROL, 0x08);
        assert_eq!(A2I_SEND, 0x10);
        assert_eq!(A2I_RECV, A2I_SEND + 8);
        assert_eq!(I2A_CONTROL, 0x20);
        assert_eq!(I2A_SEND, 0x30);
        assert_eq!(I2A_RECV, 0x38);
        assert_eq!(enabled_control(), 1);
    }
}
