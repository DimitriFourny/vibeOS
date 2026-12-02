//! Channels: message pipes carrying bytes and handles.

use alloc::vec::Vec;

use vibe_abi::{ReadResult, limits, signals};

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::msg::{Decoder, Encoder, Message};
use crate::sys;
use crate::time::Instant;

/// One endpoint of a channel.
#[derive(Debug)]
pub struct Channel(Handle);

impl Channel {
    /// A connected pair.
    pub fn create() -> Result<(Channel, Channel)> {
        let (a, b) = sys::channel_create()?;
        // SAFETY: fresh handles owned by us.
        unsafe { Ok((Channel(Handle::from_raw(a)), Channel(Handle::from_raw(b)))) }
    }

    pub fn from_handle(h: Handle) -> Self {
        Channel(h)
    }

    pub fn into_handle(self) -> Handle {
        self.0
    }

    /// Queues a message. On success the handles are moved (the vector is emptied); on error
    /// they stay in `handles` so the caller can retry.
    pub fn write(&self, data: &[u8], handles: &mut Vec<Handle>) -> Result<()> {
        let raw: Vec<u32> = handles.iter().map(|h| h.raw()).collect();
        sys::channel_write(self.0.raw(), data, &raw)?;
        for h in handles.drain(..) {
            // Now owned by the message.
            let _ = h.into_raw();
        }
        Ok(())
    }

    /// Writes, waiting while the peer's queue is full.
    pub fn write_blocking(&self, data: &[u8], handles: &mut Vec<Handle>) -> Result<()> {
        loop {
            match self.write(data, handles) {
                Err(Error::SHOULD_WAIT) => {
                    self.0
                        .wait(signals::WRITABLE | signals::PEER_CLOSED, None)?;
                }
                r => return r,
            }
        }
    }

    /// Non-blocking read into `buf` (resized to the message) and `handles` (replaced).
    /// `SHOULD_WAIT` if empty, `PEER_CLOSED` if empty and the peer is gone.
    pub fn read(&self, buf: &mut Vec<u8>, handles: &mut Vec<Handle>) -> Result<()> {
        Self::read_raw(self.0.raw(), buf, handles)
    }

    pub(crate) fn read_raw(h: u32, buf: &mut Vec<u8>, handles: &mut Vec<Handle>) -> Result<()> {
        let mut hv = [0u32; limits::MSG_HANDLES_MAX];
        if buf.capacity() < 256 {
            buf.reserve(256);
        }
        loop {
            let cap = buf.capacity();
            buf.resize(cap, 0);
            let mut actual = ReadResult::default();
            match sys::channel_read(h, buf, &mut hv, &mut actual) {
                Ok(_) => {
                    buf.truncate(actual.bytes as usize);
                    handles.clear();
                    for &raw in &hv[..actual.handles as usize] {
                        // SAFETY: the kernel just moved these handles into our table.
                        handles.push(unsafe { Handle::from_raw(raw) });
                    }
                    return Ok(());
                }
                Err(Error::BUFFER_TOO_SMALL) => {
                    // The buffer may still hold an earlier message (typed input can be a
                    // secret): grow into a new allocation and erase the old one.
                    let need = (actual.bytes as usize).max(cap * 2);
                    buf.clear();
                    crate::secret::reserve_wiped(buf, need);
                }
                Err(e) => {
                    buf.clear();
                    return Err(e);
                }
            }
        }
    }

    /// Blocking read (until a message arrives, the peer closes, or `deadline`).
    pub fn recv(
        &self,
        buf: &mut Vec<u8>,
        handles: &mut Vec<Handle>,
        deadline: Option<Instant>,
    ) -> Result<()> {
        loop {
            match self.read(buf, handles) {
                Err(Error::SHOULD_WAIT) => {
                    self.0
                        .wait(signals::READABLE | signals::PEER_CLOSED, deadline)?;
                }
                r => return r,
            }
        }
    }

    /// Encodes and sends a typed message.
    pub fn send<M: Message>(&self, m: &M) -> Result<()> {
        let mut e = Encoder::new();
        m.encode(&mut e);
        let (data, mut handles) = e.finish();
        self.write_blocking(&data, &mut handles)
    }

    /// Receives and decodes a typed message (blocking).
    pub fn receive<M: Message>(&self, deadline: Option<Instant>) -> Result<M> {
        let mut buf = Vec::new();
        let mut handles = Vec::new();
        self.recv(&mut buf, &mut handles, deadline)?;
        let mut d = Decoder::new(&buf, handles);
        M::decode(&mut d)
    }
}

impl AsHandle for Channel {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}
