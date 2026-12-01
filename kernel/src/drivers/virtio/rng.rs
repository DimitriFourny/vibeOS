//! virtio-rng: host entropy for [`crate::drivers::entropy`].

use crate::drivers::entropy;
use crate::info;
use crate::sync::Mutex;

use super::dma::DmaBuf;
use super::mmio::feature;
use super::{
    Buf, Driver, Transport, VirtioError, Virtqueue, device_id, irq_ctx, leak, register_irq,
};

pub const DRIVER: Driver = Driver {
    device_id: device_id::RNG,
    name: "virtio-rng",
    probe,
};

const CHUNK: usize = 256;
const ZEROS: [u8; CHUNK] = [0; CHUNK];

pub struct VirtioRng {
    t: Transport,
    vq: Virtqueue,
    buf: Mutex<DmaBuf>,
}

fn probe(mut t: Transport) -> Result<(), VirtioError> {
    t.negotiate(feature::RING_EVENT_IDX)?;
    let vq = t.setup_queue(0, 8)?;
    let buf = DmaBuf::new(CHUNK).ok_or(VirtioError::NoMemory)?;
    let d = leak(VirtioRng {
        t,
        vq,
        buf: Mutex::new(buf),
    });
    register_irq(&d.t, rng_irq, d)?;
    d.t.driver_ok();
    entropy::register(d);
    info!("virtio-rng: entropy source ready");
    Ok(())
}

fn rng_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered by `probe` with a leaked `VirtioRng`.
    let d: &VirtioRng = unsafe { irq_ctx(ctx) };
    d.t.ack_interrupt();
    d.vq.complete_irq();
}

impl entropy::EntropySource for VirtioRng {
    fn fill(&self, out: &mut [u8]) -> usize {
        let b = self.buf.lock();
        let mut done = 0;
        while done < out.len() {
            let want = (out.len() - done).min(CHUNK);
            let got = match self.vq.request(&[Buf::inp(b.pa(0), want as u32)]) {
                Ok(n) => (n as usize).min(want),
                Err(_) => 0,
            };
            if got == 0 {
                break;
            }
            b.read_bytes(0, &mut out[done..done + got]);
            // The bytes are about to become a key: leave no copy in the DMA buffer.
            b.write_bytes(0, &ZEROS[..got]);
            done += got;
        }
        done
    }
}
