//! Minimal message encoding for channel protocols: fixed little-endian fields, length-prefixed
//! byte strings, and handles carried out-of-band (moved with the message).
//!
//! ```ignore
//! enum Req { Hello { version: u32 }, Surface { w: u16, h: u16, vmo: Handle } }
//! impl Message for Req {
//!     fn encode(&self, e: &mut Encoder) {
//!         match self {
//!             Req::Hello { version } => { e.u8(1); e.u32(*version); }
//!             Req::Surface { w, h, vmo } => { e.u8(2); e.u16(*w); e.u16(*h); e.handle(vmo.duplicate(SAME).unwrap()); }
//!         }
//!     }
//!     fn decode(d: &mut Decoder) -> Result<Self> {
//!         Ok(match d.u8()? {
//!             1 => Req::Hello { version: d.u32()? },
//!             2 => Req::Surface { w: d.u16()?, h: d.u16()?, vmo: d.handle()? },
//!             _ => return Err(Error::DECODE),
//!         })
//!     }
//! }
//! ```

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::handle::Handle;

pub trait Message: Sized {
    fn encode(&self, e: &mut Encoder);
    fn decode(d: &mut Decoder) -> Result<Self>;
}

#[derive(Default)]
pub struct Encoder {
    data: Vec<u8>,
    handles: Vec<Handle>,
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.data.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.data.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.data.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.data.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.u32(v as u32)
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.u64(v as u64)
    }
    pub fn f32(&mut self, v: f32) -> &mut Self {
        self.u32(v.to_bits())
    }
    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(v as u8)
    }
    /// Length-prefixed (u32) bytes.
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.data.extend_from_slice(v);
        self
    }
    pub fn str(&mut self, v: &str) -> &mut Self {
        self.bytes(v.as_bytes())
    }
    /// Moves a handle into the message (decoded in the same order).
    pub fn handle(&mut self, h: Handle) -> &mut Self {
        self.handles.push(h);
        self
    }

    pub fn finish(self) -> (Vec<u8>, Vec<Handle>) {
        (self.data, self.handles)
    }
}

pub struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    handles: alloc::collections::VecDeque<Handle>,
}

impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8], handles: Vec<Handle>) -> Self {
        Self {
            data,
            pos: 0,
            handles: handles.into(),
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(Error::DECODE)?;
        let s = self.data.get(self.pos..end).ok_or(Error::DECODE)?;
        self.pos = end;
        Ok(s)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().map_err(|_| Error::DECODE)?,
        ))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| Error::DECODE)?,
        ))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| Error::DECODE)?,
        ))
    }
    pub fn i32(&mut self) -> Result<i32> {
        self.u32().map(|v| v as i32)
    }
    pub fn i64(&mut self) -> Result<i64> {
        self.u64().map(|v| v as i64)
    }
    pub fn f32(&mut self) -> Result<f32> {
        self.u32().map(f32::from_bits)
    }
    pub fn bool(&mut self) -> Result<bool> {
        self.u8().map(|v| v != 0)
    }
    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn str(&mut self) -> Result<&'a str> {
        core::str::from_utf8(self.bytes()?).map_err(|_| Error::DECODE)
    }
    pub fn string(&mut self) -> Result<String> {
        self.str().map(String::from)
    }
    pub fn handle(&mut self) -> Result<Handle> {
        self.handles.pop_front().ok_or(Error::DECODE)
    }
    /// Bytes not consumed yet.
    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}
