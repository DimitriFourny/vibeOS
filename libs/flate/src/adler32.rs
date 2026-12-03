//! Adler-32 (RFC 1950 section 8.2): the zlib stream checksum.

const BASE: u32 = 65521;
/// The most bytes summed before `b` could overflow 32 bits (RFC 1950's NMAX).
const NMAX: usize = 5552;

/// A running Adler-32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Adler32 {
    a: u32,
    b: u32,
}

impl Default for Adler32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Adler32 {
    pub const fn new() -> Self {
        Adler32 { a: 1, b: 0 }
    }

    pub fn update(&mut self, data: &[u8]) {
        let (mut a, mut b) = (self.a, self.b);
        for chunk in data.chunks(NMAX) {
            for &x in chunk {
                a += x as u32;
                b += a;
            }
            a %= BASE;
            b %= BASE;
        }
        self.a = a;
        self.b = b;
    }

    pub fn value(&self) -> u32 {
        (self.b << 16) | self.a
    }
}

/// The Adler-32 of `data`.
pub fn adler32(data: &[u8]) -> u32 {
    let mut s = Adler32::new();
    s.update(data);
    s.value()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        // Long runs of 0xff: the NMAX bound keeps the sums in range.
        let ff = std::vec![0xffu8; 100_000];
        let mut a = 1u64;
        let mut b = 0u64;
        for &x in &ff {
            a = (a + x as u64) % 65521;
            b = (b + a) % 65521;
        }
        assert_eq!(adler32(&ff), ((b << 16) | a) as u32);
        let mut s = Adler32::new();
        s.update(&ff[..12345]);
        s.update(&ff[12345..]);
        assert_eq!(s.value(), adler32(&ff));
    }
}
