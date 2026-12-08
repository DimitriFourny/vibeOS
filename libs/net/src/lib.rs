//! # vibe-net — the vibeOS network stack
//!
//! A pure library (`no_std` + `alloc`, no globals, no clock, no randomness of its own, no
//! floating point) linked into the kernel and tested on the host. The caller feeds it time
//! (`now`, monotonic nanoseconds), received frames and a seed; it hands back frames to send
//! and the next instant it needs to be called again.
//!
//! | layer | what |
//! |---|---|
//! | Ethernet II, ARP | up to [`MAX_IFACES`] Ethernet interfaces, each with its own MAC, MTU, link state, IPv4 config, neighbour cache ([`arp`]) and DHCP client ([`dhcp`]) |
//! | IPv4 | no options sent, DF always set and IP ID 0 (RFC 6864: atomic datagrams), **no fragmentation**: fragments are dropped (counted); connected + metric-ordered default routing; weak host model on receive |
//! | ICMP | echo replies, echo "ping sockets", destination-unreachable to sockets |
//! | UDP | datagram sockets, port-unreachable replies |
//! | TCP | full state machine ([`tcp`]): MSS, window scaling, RFC 6298 RTO, NewReno, SACK-less OOO reassembly, zero-window probes, TIME-WAIT, RST/challenge ACKs, bounded listen backlog and half-open queue |
//! | DHCPv4 | client ([`dhcp`]), one per Ethernet interface |
//! | loopback | 127.0.0.0/8 and every interface's own address |
//!
//! ## Driving it (no polling)
//!
//! ```text
//! on frame received:   stack.ingest(frame, now)
//! after any event:     stack.process(&mut link, now)    // timers, loopback, transmit
//!                      stack.take_events(..)            // sockets whose readiness changed
//!                      arm a one-shot timer for stack.next_deadline()
//! ```
//! An idle stack (no traffic, DHCP bound) has no deadline earlier than the lease's T1.
//!
//! Sockets are named by [`SocketId`]s; every call that can make progress returns
//! [`Error::WouldBlock`] instead of blocking. Memory is bounded: a fixed number of sockets,
//! fixed-size per-socket buffers allocated only while a connection can use them, bounded
//! queues everywhere else (overflow drops and counts).

#![no_std]

extern crate alloc;

pub mod addr;
pub mod arp;
pub mod dhcp;
pub mod ring;
pub mod rng;
mod stack;
pub mod tcp;
pub mod wire;

pub use addr::{IpAddr, Ipv4Addr, MacAddr, SocketAddr};
pub use stack::{
    Config, Counters, DEFAULT_METRIC, DatagramMeta, IfaceId, IfaceInfo, Kind, Link, MAX_IFACES,
    NoLink, Readiness, RouteEntry, Shutdown, SocketId, SocketInfo, SocketSummary, Stack,
};

/// Errors of socket and configuration calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Nothing can be done now; wait for the socket's readiness to change.
    WouldBlock,
    /// Bad argument (address family, size, ...).
    Invalid,
    /// The call does not apply in the socket's state (listen on a connected socket, ...).
    BadState,
    /// The local address/port is taken.
    AddrInUse,
    NotConnected,
    /// The peer refused the connection (RST in reply to our SYN), or a port is unreachable.
    Refused,
    /// The connection was reset by the peer.
    Reset,
    /// The peer stopped answering (retransmissions exhausted).
    TimedOut,
    /// No route to the destination (no address, no gateway, ARP failed, ICMP unreachable).
    Unreachable,
    /// No network interface (no NIC, networking disabled, link down).
    NetDown,
    /// Socket table full or buffer budget exhausted.
    NoBuffers,
    /// Memory ran out (no page for a buffer, no block for a datagram).
    NoMemory,
    /// The datagram is larger than the path allows (no fragmentation).
    TooBig,
    /// Sending after shutdown, or the connection is closed.
    Closed,
    /// No such socket (stale id).
    BadSocket,
}
