//! Named services: how processes find each other.
//!
//! `register(name)` creates a channel pair; the kernel keeps one end in the registry and the
//! server gets the other (the *listener*). `connect(name)` creates a fresh channel pair, sends
//! the server end to the listener as a message (8 bytes: client pid, LE + 1 handle) and gives
//! the client end to the caller. When the listener is closed the name disappears.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use vibe_abi::{limits, rights};

use super::channel::{Channel, Message};
use super::{Error, HandleEntry, KResult};
use crate::sync::SpinLock;

type Name = Vec<u8>;

static REGISTRY: SpinLock<BTreeMap<Name, Arc<Channel>>> = SpinLock::new(BTreeMap::new());

/// Rights of the channel ends handed out by `connect`.
pub const CHANNEL_RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;
/// Rights of a listener (read-only endpoint).
pub const LISTENER_RIGHTS: u32 = rights::BASIC | rights::READ;

pub fn validate_name(name: &[u8]) -> KResult<()> {
    if name.is_empty() || name.len() > limits::SERVICE_NAME_MAX {
        return Err(Error::INVALID);
    }
    if !name
        .iter()
        .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    {
        return Err(Error::INVALID);
    }
    Ok(())
}

/// Registers `name`; returns the listener endpoint.
pub fn register(name: &[u8]) -> KResult<Arc<Channel>> {
    validate_name(name)?;
    let (kernel_end, listener) = Channel::create();
    let stale = {
        let mut reg = REGISTRY.lock();
        if reg.get(name).is_some_and(|k| !k.peer_closed()) {
            return Err(Error::ALREADY_EXISTS);
        }
        // Forget every name whose listener is gone, not just this one: names are unbounded,
        // so dead entries would otherwise pile up in the kernel heap forever.
        let dead: Vec<Name> = reg
            .iter()
            .filter(|(_, k)| k.peer_closed())
            .map(|(n, _)| n.clone())
            .collect();
        let stale: Vec<Arc<Channel>> = dead.iter().filter_map(|n| reg.remove(n)).collect();
        reg.insert(name.to_vec(), kernel_end);
        stale
    };
    drop(stale);
    Ok(listener)
}

/// Connects to `name`; returns the client endpoint.
pub fn connect(name: &[u8], client_pid: u64) -> KResult<Arc<Channel>> {
    validate_name(name)?;
    let k = {
        let mut reg = REGISTRY.lock();
        match reg.get(name) {
            Some(k) if !k.peer_closed() => k.clone(),
            Some(_) => {
                let stale = reg.remove(name);
                drop(reg);
                drop(stale);
                return Err(Error::NOT_FOUND);
            }
            None => return Err(Error::NOT_FOUND),
        }
    };
    let (client, server) = Channel::create();
    let msg = Message::new(
        client_pid.to_le_bytes().to_vec(),
        vec![HandleEntry::new(server, CHANNEL_RIGHTS)],
        None,
    )?;
    match k.write(msg) {
        Ok(()) => Ok(client),
        Err((Error::PEER_CLOSED, _)) => Err(Error::NOT_FOUND),
        Err((e, _)) => Err(e),
    }
}

/// Registered names (tests / diagnostics).
pub fn count() -> usize {
    REGISTRY
        .lock()
        .values()
        .filter(|k| !k.peer_closed())
        .count()
}
