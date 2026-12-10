//! Interrupt-driven Apple S5L UART driver (`apple,t7000-uart` / `apple,s5l-uart`).
//!
//! Hardware facts come from `t7000-n61.pp.dts` (`serial1` at `0x20a0c4000`, `reg-io-width = <4>`,
//! AIC IRQ 159 level, 16-byte FIFOs, `uart-has-rtscts`, 24 MHz reference clock) and the public
//! Samsung S3C/S5P UART register map.

use alloc::boxed::Box;
use core::time::Duration;

use crate::dtb::{self, IrqSpec, Node};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock, WaitQueue};
use crate::time::Instant;
use crate::{info, irq, sched, warn};

const ULCON: usize = 0x00;
const UCON: usize = 0x04;
const UFCON: usize = 0x08;
const UMCON: usize = 0x0C;
const UTRSTAT: usize = 0x10;
const UERSTAT: usize = 0x14;
const UFSTAT: usize = 0x18;
#[allow(dead_code)]
const UMSTAT: usize = 0x1C;
const UTXH: usize = 0x20;
const URXH: usize = 0x24;
const UBRDIV: usize = 0x28;
const UFRACVAL: usize = 0x2C;

const ULCON_8N1: u32 = 0x03;

const UCON_RX_MODE: u32 = 1 << 0;
const UCON_TX_MODE: u32 = 1 << 2;
const UCON_RXTO_ENA: u32 = 1 << 9;
const UCON_RXTHRESH_ENA: u32 = 1 << 12;
const UCON_TXTHRESH_ENA: u32 = 1 << 13;

const UFCON_FIFO_EN: u32 = 1 << 0;
const UFCON_RX_RESET: u32 = 1 << 1;
const UFCON_TX_RESET: u32 = 1 << 2;
const UFCON_RX_TRIG: u32 = 0x1 << 4; // 4 bytes
const UFCON_TX_TRIG: u32 = 0x0 << 6; // empty

const UMCON_RTS: u32 = 1 << 0;
const UMCON_AFC: u32 = 1 << 4;

#[allow(dead_code)]
const UTRSTAT_RXDR: u32 = 1 << 0;
#[allow(dead_code)]
const UTRSTAT_TXFE: u32 = 1 << 1;
const UTRSTAT_TXE: u32 = 1 << 2;
const UTRSTAT_RXTHRESH: u32 = 1 << 4;
const UTRSTAT_TXTHRESH: u32 = 1 << 5;
const UTRSTAT_MODEM: u32 = 1 << 6;
const UTRSTAT_RXTO: u32 = 1 << 9;
const UTRSTAT_W1C_MASK: u32 = UTRSTAT_RXTHRESH | UTRSTAT_TXTHRESH | UTRSTAT_MODEM | UTRSTAT_RXTO;

const UFSTAT_RX_COUNT_MASK: u32 = 0x0f;
const UFSTAT_TX_COUNT_SHIFT: u32 = 4;
const UFSTAT_TX_COUNT_MASK: u32 = 0x0f;
const UFSTAT_RX_FULL: u32 = 1 << 8;
const UFSTAT_TX_FULL: u32 = 1 << 9;

#[allow(dead_code)]
const UMSTAT_CTS: u32 = 1 << 0;

const FIFO_SIZE: usize = 16;
const RING_CAP: usize = 4096;
const MAX_IRQ_RX_READS: usize = 64;
const MAX_IRQ_TX_WRITES: usize = 16;
const DEFAULT_BT_BAUD: u32 = 115_200;

/// Raw 32-bit register access (`reg-io-width = <4>`).
pub(crate) trait UartIo {
    fn read32(&self, off: usize) -> u32;
    fn write32(&self, off: usize, val: u32);
}

impl UartIo for MmioRegion {
    #[inline]
    fn read32(&self, off: usize) -> u32 {
        MmioRegion::read32(self, off)
    }

    #[inline]
    fn write32(&self, off: usize, val: u32) {
        MmioRegion::write32(self, off, val)
    }
}

/// Computes `(UBRDIV, UFRACVAL)` for an S5L UART reference clock `clk_hz` and `baud`.
pub fn compute_baud_divisors(clk_hz: u32, baud: u32) -> Option<(u32, u32)> {
    if baud == 0 {
        return None;
    }
    let quot = (u64::from(clk_hz) + u64::from(baud) / 2) / u64::from(baud);
    if quot < 16 {
        return None;
    }
    let div = quot / 16 - 1;
    if div > u64::from(u16::MAX) {
        return None;
    }
    Some((div as u32, (quot % 16) as u32))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IrqOutcome {
    pub rx_ready: bool,
    pub tx_space: bool,
}

struct RingBuf<const N: usize> {
    buf: [u8; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> RingBuf<N> {
    const fn new() -> Self {
        Self {
            buf: [0; N],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    const fn len(&self) -> usize {
        self.len
    }

    const fn free(&self) -> usize {
        N - self.len
    }

    const fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn clear(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.len = 0;
    }

    fn push(&mut self, byte: u8) -> bool {
        if self.len == N {
            return false;
        }
        self.buf[self.tail] = byte;
        self.tail = (self.tail + 1) % N;
        self.len += 1;
        true
    }

    fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let b = self.buf[self.head];
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(b)
    }
}

fn rx_fifo_count(ufstat: u32) -> usize {
    if ufstat & UFSTAT_RX_FULL != 0 {
        FIFO_SIZE
    } else {
        (ufstat & UFSTAT_RX_COUNT_MASK) as usize
    }
}

fn tx_fifo_free(ufstat: u32) -> usize {
    if ufstat & UFSTAT_TX_FULL != 0 {
        0
    } else {
        let used = ((ufstat >> UFSTAT_TX_COUNT_SHIFT) & UFSTAT_TX_COUNT_MASK) as usize;
        FIFO_SIZE.saturating_sub(used)
    }
}

/// Core S5L UART state machine with bounded RX/TX rings and no allocation or logging.
pub(crate) struct UartCore<I: UartIo> {
    io: I,
    clk_hz: u32,
    ucon: u32,
    rx: RingBuf<RING_CAP>,
    tx: RingBuf<RING_CAP>,
    rx_overflow: u64,
    rx_errors: u64,
}

impl<I: UartIo> UartCore<I> {
    pub(crate) fn new(io: I, clk_hz: u32) -> Self {
        Self {
            io,
            clk_hz,
            ucon: 0,
            rx: RingBuf::new(),
            tx: RingBuf::new(),
            rx_overflow: 0,
            rx_errors: 0,
        }
    }

    pub(crate) fn init_hw(&mut self, baud: u32, rtscts: bool) -> Result<(), &'static str> {
        let (ubrdiv, ufracval) =
            compute_baud_divisors(self.clk_hz, baud).ok_or("s5l-uart: invalid baud divisor")?;
        self.rx.clear();
        self.tx.clear();
        self.rx_overflow = 0;
        self.rx_errors = 0;

        self.ucon = 0;
        self.io.write32(UCON, 0);
        self.io.write32(UMCON, 0);
        self.io.write32(ULCON, ULCON_8N1);
        self.io.write32(UBRDIV, ubrdiv);
        self.io.write32(UFRACVAL, ufracval);
        self.io.write32(
            UFCON,
            UFCON_FIFO_EN | UFCON_RX_RESET | UFCON_TX_RESET | UFCON_RX_TRIG | UFCON_TX_TRIG,
        );
        self.io
            .write32(UFCON, UFCON_FIFO_EN | UFCON_RX_TRIG | UFCON_TX_TRIG);
        let _ = self.io.read32(UERSTAT);
        self.io.write32(UTRSTAT, UTRSTAT_W1C_MASK);

        let umcon = if rtscts {
            UMCON_RTS | UMCON_AFC
        } else {
            UMCON_RTS
        };
        self.io.write32(UMCON, umcon);

        self.ucon = UCON_RX_MODE | UCON_TX_MODE | UCON_RXTO_ENA | UCON_RXTHRESH_ENA;
        self.io.write32(UCON, self.ucon);
        Ok(())
    }

    pub(crate) fn set_baud_regs(&mut self, baud: u32) -> Result<(), &'static str> {
        let (ubrdiv, ufracval) =
            compute_baud_divisors(self.clk_hz, baud).ok_or("s5l-uart: invalid baud divisor")?;
        let saved_ucon = self.ucon;
        self.io.write32(UCON, 0);
        self.io.write32(UBRDIV, ubrdiv);
        self.io.write32(UFRACVAL, ufracval);
        self.io.write32(UCON, saved_ucon);
        Ok(())
    }

    pub(crate) fn shutdown_hw(&mut self) {
        self.ucon = 0;
        self.io.write32(UCON, 0);
        self.io.write32(UMCON, 0);
        self.io.write32(UFCON, UFCON_RX_RESET | UFCON_TX_RESET);
        self.io.write32(UTRSTAT, UTRSTAT_W1C_MASK);
        self.rx.clear();
        self.tx.clear();
    }

    #[inline]
    pub(crate) fn rx_is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    #[inline]
    pub(crate) fn tx_is_empty(&self) -> bool {
        self.tx.is_empty()
    }

    #[inline]
    pub(crate) fn tx_free(&self) -> usize {
        self.tx.free()
    }

    #[inline]
    pub(crate) fn is_tx_idle(&self) -> bool {
        self.tx.is_empty() && (self.io.read32(UTRSTAT) & UTRSTAT_TXE) != 0
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn rx_len(&self) -> usize {
        self.rx.len()
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn rx_overflow(&self) -> u64 {
        self.rx_overflow
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn io(&self) -> &I {
        &self.io
    }

    pub(crate) fn pop_rx(&mut self, out: &mut [u8]) -> usize {
        let mut count = 0;
        while count < out.len() {
            let Some(b) = self.rx.pop() else {
                break;
            };
            out[count] = b;
            count += 1;
        }
        count
    }

    /// Enqueues as much of `data` as fits into the TX ring, primes the TX FIFO up to available
    /// room, and arms `UCON_TXTHRESH_ENA` if bytes remain queued in the ring.
    pub(crate) fn enqueue_tx(&mut self, data: &[u8]) -> usize {
        let mut pushed = 0;
        while pushed < data.len() && self.tx.push(data[pushed]) {
            pushed += 1;
        }
        self.pump_tx_fifo();
        self.sync_tx_irq_mask();
        pushed
    }

    fn pump_tx_fifo(&mut self) -> bool {
        if self.tx.is_empty() {
            return false;
        }
        let free = tx_fifo_free(self.io.read32(UFSTAT)).min(MAX_IRQ_TX_WRITES);
        let mut wrote = false;
        for _ in 0..free {
            let Some(b) = self.tx.pop() else {
                break;
            };
            self.io.write32(UTXH, u32::from(b));
            wrote = true;
        }
        wrote
    }

    fn sync_tx_irq_mask(&mut self) {
        let want = if self.tx.is_empty() {
            self.ucon & !UCON_TXTHRESH_ENA
        } else {
            self.ucon | UCON_TXTHRESH_ENA
        };
        if want != self.ucon {
            self.ucon = want;
            self.io.write32(UCON, self.ucon);
        }
    }

    /// Bounded interrupt handler: drains up to 64 RX bytes, fills up to 16 TX bytes, masks
    /// `UCON_TXTHRESH_ENA` when the TX ring becomes empty, and W1C-clears latched `UTRSTAT` bits.
    pub(crate) fn handle_irq(&mut self) -> IrqOutcome {
        let _utrstat = self.io.read32(UTRSTAT);
        if self.io.read32(UERSTAT) != 0 {
            self.rx_errors = self.rx_errors.saturating_add(1);
        }

        let mut outcome = IrqOutcome::default();

        for _ in 0..MAX_IRQ_RX_READS {
            if rx_fifo_count(self.io.read32(UFSTAT)) == 0 {
                break;
            }
            let b = (self.io.read32(URXH) & 0xff) as u8;
            if !self.rx.push(b) {
                self.rx_overflow = self.rx_overflow.saturating_add(1);
            }
            outcome.rx_ready = true;
        }

        if self.pump_tx_fifo() {
            outcome.tx_space = true;
        }

        // Auto-mask TX threshold interrupt when TX ring is empty so level-triggered AIC IRQ 159
        // cannot storm once the TX FIFO drains.
        self.sync_tx_irq_mask();
        self.io.write32(UTRSTAT, UTRSTAT_W1C_MASK);

        outcome
    }
}

/// Device-tree GPIO reference `(phandle, pin, active_low)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpioSpec {
    pub phandle: u32,
    pub pin: u32,
    pub active_low: bool,
}

/// Bluetooth board parameters discovered from the `serial1/bluetooth` DT child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BtUartConfig {
    pub initial_baud: u32,
    pub shutdown_gpio: Option<GpioSpec>,
    pub device_wakeup_gpio: Option<GpioSpec>,
}

/// Interrupt-driven Apple S5L UART device handle.
pub struct S5lUartDriver<I: UartIo> {
    core: SpinLock<UartCore<I>>,
    rx_wait: WaitQueue,
    tx_wait: WaitQueue,
    irq: Option<IrqSpec>,
}

pub type S5lUart = S5lUartDriver<MmioRegion>;

static BT_UART: Once<Box<S5lUart>> = Once::new();

impl<I: UartIo> S5lUartDriver<I> {
    pub(crate) fn new(io: I, clk_hz: u32, irq: Option<IrqSpec>) -> Self {
        Self {
            core: SpinLock::new(UartCore::new(io, clk_hz)),
            rx_wait: WaitQueue::new(),
            tx_wait: WaitQueue::new(),
            irq,
        }
    }

    pub(crate) fn init_hw(&self, baud: u32, rtscts: bool) -> Result<(), &'static str> {
        self.core.lock().init_hw(baud, rtscts)
    }

    pub(crate) fn on_irq(&self) {
        let outcome = self.core.lock().handle_irq();
        if outcome.rx_ready {
            self.rx_wait.wake_all();
        }
        if outcome.tx_space {
            self.tx_wait.wake_all();
        }
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn with_io<R>(&self, f: impl FnOnce(&I) -> R) -> R {
        let guard = self.core.lock();
        f(guard.io())
    }

    /// Blocks until at least one RX byte is available or `deadline` expires.
    pub fn read_timeout(&self, out: &mut [u8], deadline: Instant) -> usize {
        if out.is_empty() {
            return 0;
        }
        if !self
            .rx_wait
            .wait_until_deadline(|| !self.core.lock().rx_is_empty(), Some(deadline))
        {
            return 0;
        }
        self.core.lock().pop_rx(out)
    }

    /// Queues all bytes of `data` for transmission before `deadline`, sleeping on `tx_wait`
    /// whenever the 4 KiB TX ring is full.
    pub fn write_all(&self, data: &[u8], deadline: Instant) -> Result<(), &'static str> {
        let mut sent = 0;
        while sent < data.len() {
            let n = self.core.lock().enqueue_tx(&data[sent..]);
            sent += n;
            if sent == data.len() {
                return Ok(());
            }
            if !self
                .tx_wait
                .wait_until_deadline(|| self.core.lock().tx_free() > 0, Some(deadline))
            {
                return Err("s5l-uart: TX timeout");
            }
        }
        Ok(())
    }

    /// Drains any pending TX bytes and shifts to `baud` before `deadline`.
    pub fn set_baud(&self, baud: u32, deadline: Instant) -> Result<(), &'static str> {
        if !self
            .tx_wait
            .wait_until_deadline(|| self.core.lock().tx_is_empty(), Some(deadline))
        {
            return Err("s5l-uart: TX drain timeout before baud change");
        }
        loop {
            if self.core.lock().is_tx_idle() {
                break;
            }
            if Instant::now() >= deadline {
                return Err("s5l-uart: TXE timeout before baud change");
            }
            sched::sleep(Duration::from_millis(1));
        }
        self.core.lock().set_baud_regs(baud)
    }

    /// Disables UART interrupts, deasserts flow control, and unregisters the AIC IRQ.
    pub fn shutdown(&self) {
        self.core.lock().shutdown_hw();
        if let Some(spec) = self.irq {
            irq::unregister(spec.intid);
        }
    }
}

fn uart_irq_handler(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is a leaked/`Once`-owned `&'static S5lUart` pointer valid for the kernel's
    // lifetime, registered via `irq::register_spec`.
    let uart = unsafe { &*(ctx as *const S5lUart) };
    uart.on_irq();
}

fn node_is_enabled(node: &Node<'_>) -> bool {
    node.prop_str("status").is_none_or(|s| s != "disabled")
}

fn is_bluetooth_child(child: &Node<'_>) -> bool {
    child.name() == "bluetooth"
        || child.is_compatible("apple,n61-bcm4345b0-bt")
        || child.is_compatible("apple,n102-bcm4345b1-bt")
}

fn parse_gpio_spec(node: &Node<'_>, prop_name: &str) -> Option<GpioSpec> {
    let bytes = node.prop(prop_name)?;
    if bytes.len() < 8 {
        return None;
    }
    let phandle = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let pin = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let flags = if bytes.len() >= 12 {
        u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]])
    } else {
        0
    };
    Some(GpioSpec {
        phandle,
        pin,
        active_low: (flags & 1) != 0,
    })
}

fn apply_pinmux(node: &Node<'_>) {
    let fdt = dtb::get();
    let Some(prop) = node.prop("pinctrl-0") else {
        return;
    };
    for cell in prop.as_chunks::<4>().0 {
        let ph = u32::from_be_bytes(*cell);
        let Some(pins) = fdt.find_phandle(ph).and_then(|n| n.prop("pinmux")) else {
            warn!("s5l-uart: pinctrl-0 {:#x} has no pinmux", ph);
            continue;
        };
        for pin_cell in pins.as_chunks::<4>().0 {
            let v = u32::from_be_bytes(*pin_cell);
            let (pin, func) = (v & 0xffff, v >> 16);
            match super::pinctrl::set_function(pin, func) {
                Some((before, after)) => {
                    info!(
                        "s5l-uart: pin {} func {} {:#x}->{:#x}",
                        pin, func, before, after
                    );
                }
                None => warn!("s5l-uart: pin {} not muxed (no pinctrl)", pin),
            }
        }
    }
}

fn find_bluetooth_uart<'a>(fdt: &'a dtb::Fdt) -> Option<(Node<'a>, Node<'a>)> {
    fdt.find_compatible("apple,t7000-uart")
        .chain(fdt.find_compatible("apple,s5l-uart"))
        .filter(node_is_enabled)
        .find_map(|uart| {
            let bt = uart.children().find(is_bluetooth_child)?;
            Some((uart, bt))
        })
}

/// Discovers the enabled Apple S5L UART hosting a `bluetooth` child node, powers its PMGR domain,
/// configures pinmux and registers, and enables AIC IRQ delivery.
pub fn init_bluetooth_uart() -> Result<(&'static S5lUart, BtUartConfig), &'static str> {
    if BT_UART.get().is_some() {
        return Err("s5l-uart: already initialized");
    }

    let fdt = dtb::get();
    let (uart_node, bt_node) =
        find_bluetooth_uart(fdt).ok_or("s5l-uart: no enabled UART with bluetooth child in DT")?;

    let (pa, len) = uart_node.reg().next().ok_or("s5l-uart: missing reg")?;
    let spec = uart_node
        .interrupts()
        .next()
        .ok_or("s5l-uart: missing interrupts")?;
    let clk_hz = uart_node
        .prop_u32("clocks")
        .and_then(|ph| fdt.find_phandle(ph))
        .and_then(|clock| clock.prop_u32("clock-frequency"))
        .ok_or("s5l-uart: missing clock-frequency")?;
    let rtscts = uart_node.prop("uart-has-rtscts").is_some();

    let bt_cfg = BtUartConfig {
        initial_baud: bt_node.prop_u32("current-speed").unwrap_or(DEFAULT_BT_BAUD),
        shutdown_gpio: parse_gpio_spec(&bt_node, "shutdown-gpios"),
        device_wakeup_gpio: parse_gpio_spec(&bt_node, "device-wakeup-gpios"),
    };

    super::pmgr::power_on(&uart_node).map_err(|_| "s5l-uart: pmgr power_on failed")?;
    apply_pinmux(&uart_node);

    let map_len = (len as usize).max(0x1000);
    let regs = mm::ioremap(pa as usize, map_len).map_err(|_| "s5l-uart: ioremap failed")?;

    let uart = Box::new(S5lUartDriver::new(regs, clk_hz, Some(spec)));
    uart.init_hw(bt_cfg.initial_baud, rtscts)?;

    if BT_UART.set(uart).is_err() {
        return Err("s5l-uart: concurrent initialization");
    }
    let uart_ref: &'static S5lUart = BT_UART
        .get()
        .expect("BT_UART initialized just above");
    let ctx = core::ptr::from_ref(uart_ref) as usize;

    if irq::register_spec(spec, uart_irq_handler, ctx).is_err() {
        uart_ref.core.lock().shutdown_hw();
        return Err("s5l-uart: irq::register_spec failed");
    }
    irq::set_name(spec.intid, "s5l-uart1");

    info!(
        "s5l-uart: {} at {:#x} irq={} clk={} baud={} rtscts={}",
        uart_node.name(),
        pa,
        spec.intid,
        clk_hz,
        bt_cfg.initial_baud,
        rtscts
    );
    Ok((uart_ref, bt_cfg))
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn s5l_uart_ring_and_irq() {
        use alloc::collections::VecDeque;
        use alloc::vec::Vec;
        use core::cell::RefCell;

        assert_eq!(compute_baud_divisors(24_000_000, 115_200), Some((12, 0)));
        assert_eq!(compute_baud_divisors(24_000_000, 921_600), Some((0, 10)));
        assert_eq!(compute_baud_divisors(24_000_000, 1_500_000), Some((0, 0)));
        assert_eq!(compute_baud_divisors(24_000_000, 2_000_000), None);
        assert_eq!(compute_baud_divisors(24_000_000, 0), None);
        assert_eq!(compute_baud_divisors(24_000_000, 1), None);

        struct FakeUartIo {
            regs: RefCell<[u32; 12]>,
            rx_fifo: RefCell<VecDeque<u8>>,
            tx_fifo: RefCell<VecDeque<u8>>,
            tx_full_override: RefCell<bool>,
        }

        impl FakeUartIo {
            fn new() -> Self {
                Self {
                    regs: RefCell::new([0; 12]),
                    rx_fifo: RefCell::new(VecDeque::new()),
                    tx_fifo: RefCell::new(VecDeque::new()),
                    tx_full_override: RefCell::new(false),
                }
            }

            fn reg(&self, off: usize) -> u32 {
                self.regs.borrow()[off / 4]
            }

            fn push_rx(&self, bytes: &[u8]) {
                self.rx_fifo.borrow_mut().extend(bytes);
                let mut regs = self.regs.borrow_mut();
                regs[UTRSTAT / 4] |= UTRSTAT_RXTHRESH | UTRSTAT_RXTO;
            }

            fn drain_tx(&self) -> Vec<u8> {
                let mut fifo = self.tx_fifo.borrow_mut();
                fifo.drain(..).collect()
            }
        }

        impl UartIo for FakeUartIo {
            fn read32(&self, off: usize) -> u32 {
                match off {
                    UFSTAT => {
                        let rx_len = self.rx_fifo.borrow().len();
                        let tx_len = self.tx_fifo.borrow().len();
                        let mut v = 0u32;
                        if rx_len >= FIFO_SIZE {
                            v |= UFSTAT_RX_FULL;
                        } else {
                            v |= (rx_len as u32) & UFSTAT_RX_COUNT_MASK;
                        }
                        if *self.tx_full_override.borrow() || tx_len >= FIFO_SIZE {
                            v |= UFSTAT_TX_FULL;
                        } else {
                            v |= ((tx_len as u32) & UFSTAT_TX_COUNT_MASK) << UFSTAT_TX_COUNT_SHIFT;
                        }
                        v
                    }
                    URXH => u32::from(self.rx_fifo.borrow_mut().pop_front().unwrap_or(0)),
                    UTRSTAT => {
                        let mut v = self.regs.borrow()[UTRSTAT / 4];
                        if !self.rx_fifo.borrow().is_empty() {
                            v |= UTRSTAT_RXDR;
                        }
                        if self.tx_fifo.borrow().is_empty() {
                            v |= UTRSTAT_TXFE | UTRSTAT_TXE;
                        }
                        v
                    }
                    _ => self.regs.borrow()[off / 4],
                }
            }

            fn write32(&self, off: usize, val: u32) {
                match off {
                    UTXH => {
                        self.tx_fifo.borrow_mut().push_back((val & 0xff) as u8);
                    }
                    UTRSTAT => {
                        self.regs.borrow_mut()[UTRSTAT / 4] &= !(val & UTRSTAT_W1C_MASK);
                    }
                    _ => {
                        self.regs.borrow_mut()[off / 4] = val;
                    }
                }
            }
        }

        let mut core = UartCore::new(FakeUartIo::new(), 24_000_000);
        core.init_hw(115_200, true).expect("init_hw");
        assert_eq!(core.io().reg(ULCON), ULCON_8N1);
        assert_eq!(core.io().reg(UBRDIV), 12);
        assert_eq!(core.io().reg(UFRACVAL), 0);
        assert_eq!(
            core.io().reg(UFCON),
            UFCON_FIFO_EN | UFCON_RX_TRIG | UFCON_TX_TRIG
        );
        assert_eq!(core.io().reg(UMCON), UMCON_RTS | UMCON_AFC);
        assert_eq!(
            core.io().reg(UCON),
            UCON_RX_MODE | UCON_TX_MODE | UCON_RXTO_ENA | UCON_RXTHRESH_ENA
        );

        // Bounded RX drain <= 64 reads per IRQ and W1C clearing.
        let incoming: Vec<u8> = (0u8..80).collect();
        core.io().push_rx(&incoming);
        let out1 = core.handle_irq();
        assert_eq!(out1, IrqOutcome { rx_ready: true, tx_space: false });
        assert_eq!(core.rx_len(), 64);
        assert_eq!(core.io().rx_fifo.borrow().len(), 16);
        assert_eq!(core.io().reg(UTRSTAT) & UTRSTAT_W1C_MASK, 0);

        let out2 = core.handle_irq();
        assert!(out2.rx_ready);
        assert_eq!(core.rx_len(), 80);
        assert_eq!(core.io().rx_fifo.borrow().len(), 0);

        let mut drained = [0u8; 80];
        assert_eq!(core.pop_rx(&mut drained), 80);
        assert_eq!(drained, incoming.as_slice());

        // RX ring 4096-byte overflow tracking.
        for batch in 0..64 {
            let chunk = [batch as u8; 64];
            core.io().push_rx(&chunk);
            let _ = core.handle_irq();
        }
        assert_eq!(core.rx_len(), RING_CAP);
        assert_eq!(core.rx_overflow(), 0);
        core.io().push_rx(&[0xaa; 10]);
        let _ = core.handle_irq();
        assert_eq!(core.rx_len(), RING_CAP);
        assert_eq!(core.rx_overflow(), 10);
        let mut scratch = [0u8; 4096];
        assert_eq!(core.pop_rx(&mut scratch), RING_CAP);

        // Bounded TX fill <= 16 bytes per IRQ and auto-masking of UCON_TXTHRESH_ENA.
        *core.io().tx_full_override.borrow_mut() = true;
        let payload: Vec<u8> = (0u8..40).collect();
        assert_eq!(core.enqueue_tx(&payload), 40);
        assert_ne!(core.io().reg(UCON) & UCON_TXTHRESH_ENA, 0);

        *core.io().tx_full_override.borrow_mut() = false;
        let t1 = core.handle_irq();
        assert_eq!(t1, IrqOutcome { rx_ready: false, tx_space: true });
        assert_eq!(core.io().drain_tx(), &payload[..16]);
        assert_ne!(core.io().reg(UCON) & UCON_TXTHRESH_ENA, 0);

        let t2 = core.handle_irq();
        assert!(t2.tx_space);
        assert_eq!(core.io().drain_tx(), &payload[16..32]);
        assert_ne!(core.io().reg(UCON) & UCON_TXTHRESH_ENA, 0);

        let t3 = core.handle_irq();
        assert!(t3.tx_space);
        assert_eq!(core.io().drain_tx(), &payload[32..40]);
        assert_eq!(core.io().reg(UCON) & UCON_TXTHRESH_ENA, 0);
        assert!(core.tx_is_empty());

        core.set_baud_regs(921_600).expect("set_baud_regs");
        assert_eq!(core.io().reg(UBRDIV), 0);
        assert_eq!(core.io().reg(UFRACVAL), 10);
        assert_eq!(
            core.io().reg(UCON),
            UCON_RX_MODE | UCON_TX_MODE | UCON_RXTO_ENA | UCON_RXTHRESH_ENA
        );
    }
);
