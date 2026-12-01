//! ASID allocator for user address spaces. ASID 0 is reserved for "no user space".
//! No generation rollover: allocation fails once all ASIDs are in use (65535 with 16-bit ASIDs).

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::mmu;

const WORDS: usize = 65536 / 64;
static BITMAP: [AtomicU64; WORDS] = [const { AtomicU64::new(0) }; WORDS];

pub fn alloc() -> Option<u16> {
    let limit = 1usize << mmu::asid_bits();
    for (w, word) in BITMAP.iter().enumerate().take(limit.div_ceil(64)) {
        let mut cur = word.load(Ordering::Relaxed);
        loop {
            // Bit 0 of word 0 (ASID 0) is never handed out.
            let mask = if w == 0 { cur | 1 } else { cur };
            if mask == u64::MAX {
                break;
            }
            let bit = (!mask).trailing_zeros() as usize;
            if w * 64 + bit >= limit {
                break;
            }
            match word.compare_exchange_weak(
                cur,
                cur | (1 << bit),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some((w * 64 + bit) as u16),
                Err(v) => cur = v,
            }
        }
    }
    None
}

/// Releases `asid` after flushing its TLB entries on all CPUs.
pub fn free(asid: u16) {
    if asid == 0 {
        return;
    }
    mmu::flush_tlb_asid(asid);
    BITMAP[asid as usize / 64].fetch_and(!(1 << (asid % 64)), Ordering::AcqRel);
}
