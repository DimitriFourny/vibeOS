//! Randomness for the stack, seeded by the caller (the kernel feeds host entropy; tests feed a
//! fixed seed): a xorshift generator for ports, DHCP transaction ids and jitter, and keyed
//! SipHash-1-3 for TCP initial sequence numbers (RFC 6528), so ISNs of different connections
//! are unrelated even to an observer who sees many of them.

pub struct Rng {
    state: u64,
    key: (u64, u64),
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        let mut r = Rng {
            state: seed | 1,
            key: (0, 0),
        };
        // Spread the seed so similar seeds give unrelated keys.
        for _ in 0..4 {
            r.next_u64();
        }
        r.key = (r.next_u64(), r.next_u64());
        r
    }

    pub fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    /// Uniform-ish value in `0..n` (`n > 0`).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    /// Keyed hash of `data`.
    pub fn hash(&self, data: &[u8]) -> u64 {
        siphash13(self.key, data)
    }
}

fn siphash13(key: (u64, u64), data: &[u8]) -> u64 {
    let mut v0 = 0x736f_6d65_7073_6575 ^ key.0;
    let mut v1 = 0x646f_7261_6e64_6f6d ^ key.1;
    let mut v2 = 0x6c79_6765_6e65_7261 ^ key.0;
    let mut v3 = 0x7465_6462_7974_6573 ^ key.1;
    macro_rules! round {
        () => {
            v0 = v0.wrapping_add(v1);
            v1 = v1.rotate_left(13) ^ v0;
            v0 = v0.rotate_left(32);
            v2 = v2.wrapping_add(v3);
            v3 = v3.rotate_left(16) ^ v2;
            v0 = v0.wrapping_add(v3);
            v3 = v3.rotate_left(21) ^ v0;
            v2 = v2.wrapping_add(v1);
            v1 = v1.rotate_left(17) ^ v2;
            v2 = v2.rotate_left(32);
        };
    }
    let (chunks, rem) = data.as_chunks::<8>();
    for c in chunks {
        let m = u64::from_le_bytes(*c);
        v3 ^= m;
        round!();
        v0 ^= m;
    }
    let mut last = [0u8; 8];
    last[..rem.len()].copy_from_slice(rem);
    last[7] = data.len() as u8;
    let m = u64::from_le_bytes(last);
    v3 ^= m;
    round!();
    v0 ^= m;
    v2 ^= 0xff;
    round!();
    round!();
    round!();
    v0 ^ v1 ^ v2 ^ v3
}
