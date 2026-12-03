//! ARM PL011 UART: interrupt-driven input; output written a FIFO burst at a time by whoever
//! holds the console's transmitter (see `console`), the transmit interrupt telling when the
//! FIFO has room again or kicking the console's drain thread.

use core::arch::asm;

use crate::mm::mmio::MmioRegion;

const DR: usize = 0x00;
const FR: usize = 0x18;
const LCR_H: usize = 0x2c;
const CR: usize = 0x30;
const IMSC: usize = 0x38;
const RIS: usize = 0x3c;
const MIS: usize = 0x40;
const ICR: usize = 0x44;
/// Transmit interrupt (FIFO at or below its trigger level).
pub const INT_TX: u32 = 1 << 5;
const FR_RXFE: u32 = 1 << 4;
/// Receive and receive-timeout interrupts (the timeout one fires for a partly filled FIFO).
const INT_RX: u32 = (1 << 4) | (1 << 6);
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;
const FR_TXFE: u32 = 1 << 7;
const LCR_H_FEN: u32 = 1 << 4;
const CR_UARTEN: u32 = 1;
/// PL011 FIFOs are at least 16 entries deep.
pub const FIFO_DEPTH: usize = 16;

#[derive(Clone, Copy)]
pub struct Pl011 {
    regs: MmioRegion,
}

impl Pl011 {
    pub fn new(regs: MmioRegion) -> Self {
        Self { regs }
    }

    /// Enables the FIFOs so output can be written in bursts. Every register access is a
    /// trap under virtualization, so polling once per burst instead of per byte halves the
    /// cost of console output.
    pub fn init(&self) {
        let cr = self.regs.read32(CR);
        let lcr = self.regs.read32(LCR_H);
        if lcr & LCR_H_FEN == 0 {
            // The line control register may only change while the UART is disabled.
            self.regs.write32(CR, cr & !CR_UARTEN);
            self.regs.write32(LCR_H, lcr | LCR_H_FEN);
            self.regs.write32(CR, cr);
        }
    }

    /// The interrupt mask register (the console keeps a copy, so changing it costs one write).
    pub fn imsc(&self) -> u32 {
        self.regs.read32(IMSC)
    }

    pub fn set_imsc(&self, imsc: u32) {
        self.regs.write32(IMSC, imsc);
    }

    /// Enables the receiver and its interrupts; returns the new interrupt mask.
    pub fn enable_rx(&self, imsc: u32) -> u32 {
        let cr = self.regs.read32(CR);
        self.regs.write32(CR, cr | CR_UARTEN | CR_TXE | CR_RXE);
        self.set_imsc(imsc | INT_RX);
        // QEMU stops feeding input to a UART whose receive FIFO was reset (by `init`) until
        // the guest next reads DR; a dummy read of the empty FIFO restarts the flow.
        if self.regs.read32(FR) & FR_RXFE != 0 {
            let _ = self.regs.read32(DR);
        }
        imsc | INT_RX
    }

    /// Next received byte, if any (the RX interrupt clears once the FIFO is drained).
    pub fn read_byte(&self) -> Option<u8> {
        if self.regs.read32(FR) & FR_RXFE != 0 {
            return None;
        }
        Some(self.regs.read32(DR) as u8)
    }

    pub fn ack_rx(&self) {
        self.regs.write32(ICR, INT_RX);
    }

    /// The transmit FIFO is empty (a burst of `FIFO_DEPTH` bytes fits).
    pub fn tx_empty(&self) -> bool {
        self.regs.read32(FR) & FR_TXFE != 0
    }

    /// Is a masked-in transmit interrupt pending?
    pub fn tx_irq_pending(&self) -> bool {
        self.regs.read32(MIS) & INT_TX != 0
    }

    /// Is the transmit interrupt latched, masked in or not? (Unmasking it then interrupts.)
    pub fn tx_irq_latched(&self) -> bool {
        self.regs.read32(RIS) & INT_TX != 0
    }

    pub fn clear_tx_irq(&self) {
        self.regs.write32(ICR, INT_TX);
    }

    /// Writes `b` (at most `FIFO_DEPTH` bytes, already translated) into an empty FIFO, and
    /// waits until the writes are complete: the next burst may come from another CPU.
    pub fn write_fifo(&self, b: &[u8]) {
        debug_assert!(b.len() <= FIFO_DEPTH);
        #[cfg(feature = "selftest")]
        super::tests::writing(b);
        for &c in b {
            self.regs.write32(DR, c as u32);
        }
        // SAFETY: a barrier only (device writes complete before the transmitter is released).
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }

    /// Writes `s` (LF -> CRLF), polling for an empty FIFO once per `FIFO_DEPTH` bytes: the
    /// panic path, which owns nothing.
    pub fn write_bytes(&self, s: &[u8]) {
        let mut room = 0;
        let mut put = |c: u8| {
            if room == 0 {
                while !self.tx_empty() {
                    core::hint::spin_loop();
                }
                room = FIFO_DEPTH;
            }
            self.regs.write32(DR, c as u32);
            room -= 1;
        };
        for &b in s {
            if b == b'\n' {
                put(b'\r');
            }
            put(b);
        }
    }
}

impl core::fmt::Write for Pl011 {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write_bytes(s.as_bytes());
        Ok(())
    }
}
