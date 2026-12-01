//! virtio-input: keyboards, tablets (absolute pointers) and mice.
//!
//! The event queue is kept full of 8-byte device-writable buffers. The IRQ handler pops every
//! used buffer, converts it into an [`InputEvent`], immediately re-posts the buffer, notifies the
//! device at most once (and only if it asked, via EVENT_IDX), then publishes the batch. No
//! thread is involved, so the latency is one interrupt; QEMU drops whole event packets when it
//! finds the queue without buffers, so buffers are never held back.

use alloc::string::String;

use crate::drivers::display;
use crate::drivers::input::{self, AbsInfo, DeviceKind, InputDeviceInfo, InputEvent, ev};
use crate::info;
use crate::time;

use super::dma::DmaBuf;
use super::mmio::feature;
use super::{
    Buf, Driver, Transport, VirtioError, Virtqueue, device_id, irq_ctx, leak, register_irq,
};

pub const DRIVER: Driver = Driver {
    device_id: device_id::INPUT,
    name: "virtio-input",
    probe,
};

const CFG_SELECT: usize = 0;
const CFG_SUBSEL: usize = 1;
const CFG_SIZE: usize = 2;
const CFG_DATA: usize = 8;

const ID_NAME: u8 = 0x01;
const ID_DEVIDS: u8 = 0x03;
const EV_BITS: u8 = 0x11;
const ABS_INFO: u8 = 0x12;

const EVENT_SIZE: usize = 8;
/// Events converted per publish call (bounded stack use in the IRQ handler).
const BATCH: usize = 32;

struct VirtioInput {
    t: Transport,
    evq: Virtqueue,
    bufs: DmaBuf,
    id: u8,
    kind: DeviceKind,
    abs: [Option<AbsInfo>; 2],
}

/// Reads config "select/subsel" data into `out`, returns the size the device reported.
fn query(t: &Transport, select: u8, subsel: u8, out: &mut [u8; 128]) -> usize {
    // QEMU bumps the config generation on every select write (it raises a config-change
    // notification), so the selector is written outside the consistency loop.
    t.config_write8(CFG_SELECT, select);
    t.config_write8(CFG_SUBSEL, subsel);
    t.read_config(|t| {
        let n = (t.config_read8(CFG_SIZE) as usize).min(128);
        for (i, b) in out.iter_mut().take(n).enumerate() {
            *b = t.config_read8(CFG_DATA + i);
        }
        n
    })
}

fn bit(bits: &[u8], n: usize, i: usize) -> bool {
    i / 8 < n && bits[i / 8] & (1 << (i % 8)) != 0
}

fn abs_info(t: &Transport, axis: u8) -> Option<AbsInfo> {
    let mut b = [0u8; 128];
    if query(t, ABS_INFO, axis, &mut b) < 20 {
        return None;
    }
    let w = |i: usize| i32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    Some(AbsInfo {
        min: w(0),
        max: w(4),
        fuzz: w(8),
        flat: w(12),
        res: w(16),
    })
}

fn probe(mut t: Transport) -> Result<(), VirtioError> {
    t.negotiate(feature::RING_EVENT_IDX)?;
    let mut b = [0u8; 128];
    let n = query(&t, ID_NAME, 0, &mut b);
    // QEMU includes the C string terminator in the reported size.
    let raw = b[..n].split(|&c| c == 0).next().unwrap_or(&[]);
    let name = String::from(core::str::from_utf8(raw).unwrap_or("?"));
    let n = query(&t, ID_DEVIDS, 0, &mut b);
    let ids = if n >= 8 {
        let h = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        (h(0), h(2), h(4), h(6))
    } else {
        (0, 0, 0, 0)
    };
    let n = query(&t, EV_BITS, ev::EV_KEY as u8, &mut b);
    let keys: u32 = b[..n].iter().map(|x| x.count_ones()).sum();
    let n = query(&t, EV_BITS, ev::EV_ABS as u8, &mut b);
    let has_abs = bit(&b, n, ev::ABS_X as usize) && bit(&b, n, ev::ABS_Y as usize);
    let n = query(&t, EV_BITS, ev::EV_REL as u8, &mut b);
    let has_rel = bit(&b, n, ev::REL_X as usize) && bit(&b, n, ev::REL_Y as usize);
    let abs = if has_abs {
        [abs_info(&t, ev::ABS_X as u8), abs_info(&t, ev::ABS_Y as u8)]
    } else {
        [None, None]
    };
    let kind = if has_abs {
        DeviceKind::Tablet
    } else if has_rel {
        DeviceKind::Mouse
    } else if keys > 0 {
        DeviceKind::Keyboard
    } else {
        DeviceKind::Other
    };

    let evq = t.setup_queue(0, 64)?;
    let bufs = DmaBuf::new(evq.size() as usize * EVENT_SIZE).ok_or(VirtioError::NoMemory)?;
    let id = input::register_device(InputDeviceInfo {
        id: 0,
        kind,
        name: name.clone(),
        abs,
        keys,
        ids,
    });
    let d = leak(VirtioInput {
        t,
        evq,
        bufs,
        id,
        kind,
        abs,
    });
    register_irq(&d.t, input_irq, d)?;
    d.t.driver_ok();
    for slot in 0..d.evq.size() as usize {
        let b = [Buf::inp(d.bufs.pa(slot * EVENT_SIZE), EVENT_SIZE as u32)];
        d.evq
            .add(&b, slot)
            .map_err(|_| VirtioError::QueueUnavailable)?;
    }
    d.evq.kick();
    match abs[0].zip(abs[1]) {
        Some((x, y)) => info!(
            "virtio-input: input{} {:?} \"{}\", {} keys, abs x {}..{} y {}..{}",
            id, kind, name, keys, x.min, x.max, y.min, y.max
        ),
        None => info!(
            "virtio-input: input{} {:?} \"{}\", {} keys",
            id, kind, name, keys
        ),
    }
    Ok(())
}

fn input_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered by `probe` with a leaked `VirtioInput`.
    let d: &VirtioInput = unsafe { irq_ctx(ctx) };
    d.t.ack_interrupt();
    let now = time::now_ns();
    let screen = display::screen_size();
    let mut batch = [InputEvent::default(); BATCH];
    let mut n = 0;
    loop {
        while let Some((slot, len)) = d.evq.pop_used() {
            if len as usize >= EVENT_SIZE {
                let off = slot * EVENT_SIZE;
                let ty = d.bufs.read::<u16>(off);
                let code = d.bufs.read::<u16>(off + 2);
                let raw = d.bufs.read::<u32>(off + 4) as i32;
                let mut value = raw;
                if ty == ev::EV_ABS
                    && (code == ev::ABS_X || code == ev::ABS_Y)
                    && let (Some(info), Some((w, h))) = (d.abs[code as usize], screen)
                {
                    value = input::scale_abs(raw, &info, if code == ev::ABS_X { w } else { h });
                }
                batch[n] = InputEvent {
                    time_ns: now,
                    device: d.id,
                    kind: d.kind as u8,
                    ev_type: ty,
                    code,
                    _reserved: 0,
                    value,
                    raw,
                };
                n += 1;
            }
            // Hand the buffer straight back; cannot fail (we just freed its descriptor).
            let b = [Buf::inp(d.bufs.pa(slot * EVENT_SIZE), EVENT_SIZE as u32)];
            let _ = d.evq.add(&b, slot);
            if n == BATCH {
                input::publish(&batch);
                n = 0;
            }
        }
        if d.evq.enable_irq() {
            break;
        }
    }
    d.evq.kick();
    input::publish(&batch[..n]);
}
