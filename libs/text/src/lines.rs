//! Reading lines from any byte source, and small allocation-free output helpers.

use alloc::vec;
use alloc::vec::Vec;

/// Splits a byte source into lines. Memory: one buffer, as large as the longest line (64 KiB
/// at least).
pub struct LineReader {
    buf: Vec<u8>,
    start: usize,
    end: usize,
    eof: bool,
}

impl Default for LineReader {
    fn default() -> Self {
        Self::new()
    }
}

impl LineReader {
    pub fn new() -> LineReader {
        LineReader {
            buf: vec![0; 64 * 1024],
            start: 0,
            end: 0,
            eof: false,
        }
    }

    /// The next line without its `\n` and whether it had one; `None` at the end. `read`
    /// fills a buffer like `Read::read` (0 = end of input).
    pub fn next_line<E>(
        &mut self,
        read: &mut dyn FnMut(&mut [u8]) -> Result<usize, E>,
    ) -> Result<Option<(&[u8], bool)>, E> {
        let mut scanned = self.start;
        loop {
            if let Some(i) = self.buf[scanned..self.end].iter().position(|&b| b == b'\n') {
                let s = self.start;
                let e = scanned + i;
                self.start = e + 1;
                return Ok(Some((&self.buf[s..e], true)));
            }
            scanned = self.end;
            if self.eof {
                if self.start == self.end {
                    return Ok(None);
                }
                let s = self.start;
                self.start = self.end;
                return Ok(Some((&self.buf[s..self.end], false)));
            }
            // Make room: move the partial line to the front, grow if it fills the buffer.
            if self.start > 0 {
                self.buf.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                scanned -= self.start;
                self.start = 0;
            }
            if self.end == self.buf.len() {
                let n = self.buf.len();
                self.buf.resize(n * 2, 0);
            }
            let n = read(&mut self.buf[self.end..])?;
            if n == 0 {
                self.eof = true;
            }
            self.end += n;
        }
    }
}

/// Splits a whole text into lines, each with its `\n` (the last one may lack it).
pub fn split_keep(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split_inclusive(|&b| b == b'\n')
}

/// Appends `n` in decimal.
pub fn push_u64(out: &mut Vec<u8>, mut n: u64) {
    let mut d = [0u8; 20];
    let mut i = d.len();
    loop {
        i -= 1;
        d[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&d[i..]);
}

/// Appends `n` right-aligned in `width` columns.
pub fn push_u64_width(out: &mut Vec<u8>, n: u64, width: usize) {
    let mut v = Vec::new();
    push_u64(&mut v, n);
    for _ in v.len()..width {
        out.push(b' ');
    }
    out.extend_from_slice(&v);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(data: &[u8], chunk: usize) -> Vec<(Vec<u8>, bool)> {
        let mut r = LineReader::new();
        let mut pos = 0;
        let mut src = |b: &mut [u8]| -> Result<usize, ()> {
            let n = chunk.min(b.len()).min(data.len() - pos);
            b[..n].copy_from_slice(&data[pos..pos + n]);
            pos += n;
            Ok(n)
        };
        let mut out = Vec::new();
        while let Some((l, nl)) = r.next_line(&mut src).unwrap() {
            out.push((l.to_vec(), nl));
        }
        out
    }

    #[test]
    fn lines() {
        for chunk in [1, 3, 7, 100_000] {
            assert_eq!(
                all(b"a\n\nbc\nd", chunk),
                [
                    (b"a".to_vec(), true),
                    (b"".to_vec(), true),
                    (b"bc".to_vec(), true),
                    (b"d".to_vec(), false)
                ]
            );
            assert_eq!(all(b"", chunk), []);
            assert_eq!(all(b"\n", chunk), [(b"".to_vec(), true)]);
        }
        let long = vec![b'x'; 300_000];
        let mut data = long.clone();
        data.push(b'\n');
        data.extend_from_slice(b"y\n");
        let got = all(&data, 5000);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, long);
        let mut v = Vec::new();
        push_u64(&mut v, 0);
        push_u64(&mut v, 1234567890123);
        push_u64_width(&mut v, 42, 5);
        assert_eq!(v, b"01234567890123   42");
    }
}
