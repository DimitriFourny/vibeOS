//! Named services: `register` a name and accept connections, or `connect` to a name.
//!
//! ```ignore
//! // server
//! let l = service::register("compositor")?;
//! loop { let (ch, client_pid) = l.accept()?; /* serve ch */ }
//! // client
//! let ch = service::connect("compositor")?;
//! ```

use alloc::vec::Vec;

use vibe_abi::signals;

use crate::channel::Channel;
use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;
use crate::time::Instant;

/// A registered service name; closing it unregisters the name.
#[derive(Debug)]
pub struct Listener(Channel);

pub fn register(name: &str) -> Result<Listener> {
    let h = sys::service_register(name)?;
    // SAFETY: fresh handle owned by us.
    Ok(Listener(Channel::from_handle(unsafe {
        Handle::from_raw(h)
    })))
}

pub fn connect(name: &str) -> Result<Channel> {
    let h = sys::service_connect(name)?;
    // SAFETY: fresh handle owned by us.
    Ok(Channel::from_handle(unsafe { Handle::from_raw(h) }))
}

impl Listener {
    /// Next pending connection without blocking: `(channel, client pid)`.
    pub fn try_accept(&self) -> Result<(Channel, u64)> {
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        self.0.read(&mut buf, &mut hs)?;
        let pid = buf
            .get(..8)
            .map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
        let h = hs.pop().ok_or(Error::BAD_STATE)?;
        Ok((Channel::from_handle(h), pid))
    }

    /// Waits for the next connection.
    pub fn accept(&self) -> Result<(Channel, u64)> {
        self.accept_deadline(None)
    }

    pub fn accept_deadline(&self, deadline: Option<Instant>) -> Result<(Channel, u64)> {
        loop {
            match self.try_accept() {
                Err(Error::SHOULD_WAIT) => {
                    self.0.as_handle().wait(signals::READABLE, deadline)?;
                }
                r => return r,
            }
        }
    }
}

impl AsHandle for Listener {
    fn as_handle(&self) -> &Handle {
        self.0.as_handle()
    }
}
