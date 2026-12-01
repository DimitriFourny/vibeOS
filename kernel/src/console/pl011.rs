//! ARM PL011 UART: interrupt-driven input; output written in FIFO-sized bursts, either polled
//! (early boot, panics, power off) or by the console's drain thread, which sleeps on the TX
//! interrupt while the FIFO is busy.

use crate::mm::mmio::MmioRegion;

const DR: usize = 0x00;
const FR: usize = 0x18;
const LCR_H: usize = 0x2c;
const CR: usize = 0x30;
const IMSC: usize = 0x38;
const MIS: usize = 0x40;
const ICR: usize = 0x44;
/// Transmit interrupt (FIFO at or below its trigger level).
const INT_TX: u32 = 1 << 5;
const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;
/// Receive and receive-timeout interrupts (the timeout one fires for a partly filled FIFO).
const INT_RX: u32 = (1 << 4) | (1 << 6);
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;
const FR_TXFE: u32 = 1 << 7;
const LCR_H_FEN: u32 = 1 << 4;
const CR_UARTEN: u32 = 1;
/// PL011 FIFOs are at least 16 entries deep.
const FIFO_DEPTH: usize = 16;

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

    /// Enables the receiver and its interrupts.
    pub fn enable_rx(&self) {
        let cr = self.regs.read32(CR);
        self.regs.write32(CR, cr | CR_UARTEN | CR_TXE | CR_RXE);
        self.regs.write32(IMSC, self.regs.read32(IMSC) | INT_RX);
        // QEMU stops feeding input to a UART whose receive FIFO was reset (by `init`) until
        // the guest next reads DR; a dummy read of the empty FIFO restarts the flow.
        if self.regs.read32(FR) & FR_RXFE != 0 {
            let _ = self.regs.read32(DR);
        }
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

    /// Unmasks / masks the transmit interrupt.
    pub fn set_tx_irq(&self, on: bool) {
        let m = self.regs.read32(IMSC);
        self.regs
            .write32(IMSC, if on { m | INT_TX } else { m & !INT_TX });
    }

    /// Is a (masked-in) transmit interrupt pending? Clears it.
    pub fn take_tx_irq(&self) -> bool {
        if self.regs.read32(MIS) & INT_TX == 0 {
            return false;
        }
        self.regs.write32(ICR, INT_TX);
        true
    }

    /// Writes one burst from `next` (LF -> CRLF) into an empty FIFO: at most `FIFO_DEPTH`
    /// entries. `pending_lf` carries an LF whose CR ended the previous burst.
    pub fn write_burst(&self, next: &mut dyn FnMut() -> Option<u8>, pending_lf: &mut bool) {
        let mut room = FIFO_DEPTH;
        if *pending_lf {
            self.regs.write32(DR, b'\n' as u32);
            *pending_lf = false;
            room -= 1;
        }
        while room > 0 {
            let Some(b) = next() else { return };
            if b == b'\n' {
                self.regs.write32(DR, b'\r' as u32);
                room -= 1;
                if room == 0 {
                    *pending_lf = true;
                    return;
                }
            }
            self.regs.write32(DR, b as u32);
            room -= 1;
        }
    }

    #[inline]
    pub fn putc(&self, c: u8) {
        // The TX FIFO drains at line rate; waiting on a full FIFO is bounded and short.
        while self.regs.read32(FR) & FR_TXFF != 0 {
            core::hint::spin_loop();
        }
        self.regs.write32(DR, c as u32);
    }

    /// Writes `s` (LF -> CRLF), waiting for an empty FIFO once per `FIFO_DEPTH` bytes.
    pub fn write_bytes(&self, s: &[u8]) {
        let mut room = 0;
        let mut put = |c: u8| {
            if room == 0 {
                while self.regs.read32(FR) & FR_TXFE == 0 {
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
