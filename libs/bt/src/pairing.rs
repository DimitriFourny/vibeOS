//! Classic Bluetooth Secure Simple Pairing (SSP) and link key storage.
//!
//! Reference: Bluetooth Core Specification v5.4:
//! - Vol 2, Part C, Sec 4.2.7 (Simple Pairing)
//! - Vol 4, Part E, Sec 7.1.10–7.1.13 (`Link_Key` and `PIN_Code` replies)
//! - Vol 4, Part E, Sec 7.1.29–7.1.31 (`IO_Capability` and `User_Confirmation` replies)
//! - Vol 4, Part E, Sec 7.7.22–7.7.24, 7.7.40–7.7.45 (Pairing HCI events)
//!
//! All elliptic-curve Diffie-Hellman and key derivation for BR/EDR SSP is performed inside the
//! Bluetooth controller; the host answers IO capability, user confirmation, and link-key events
//! and persists link keys through [`LinkKeyStore`].

use alloc::vec::Vec;

use crate::hci::{AuthRequirements, Command, Event, IoCapability};
use crate::{BdAddr, Error};

/// Default capacity of [`MemoryLinkKeyStore`].
pub const DEFAULT_KEY_STORE_CAP: usize = 32;

/// Stored BR/EDR link key record (Vol 4, Part E, Sec 7.7.24).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkKeyRecord {
    /// 128-bit link key provided by the controller in `Link_Key_Notification`.
    pub key: [u8; 16],
    /// Key type octet (e.g., `0x04` Unauthenticated P-192, `0x05` Authenticated P-192,
    /// `0x07` Unauthenticated P-256, `0x08` Authenticated P-256).
    pub key_type: u8,
}

/// Persistence interface for BR/EDR link keys.
///
/// The host library never touches filesystems or secret stores directly; callers implement this
/// trait to persist paired devices across reboots.
pub trait LinkKeyStore {
    /// Looks up a stored link key for `addr`.
    fn get(&self, addr: &BdAddr) -> Option<LinkKeyRecord>;
    /// Inserts or replaces the link key for `addr`.
    fn put(&mut self, addr: BdAddr, record: LinkKeyRecord);
    /// Removes any stored link key for `addr`.
    fn remove(&mut self, addr: &BdAddr);
}

/// Bounded in-memory [`LinkKeyStore`] suitable for tests or ephemeral sessions.
#[derive(Debug, Clone)]
pub struct MemoryLinkKeyStore {
    entries: Vec<(BdAddr, LinkKeyRecord)>,
    capacity: usize,
}

impl Default for MemoryLinkKeyStore {
    fn default() -> Self {
        Self::new(DEFAULT_KEY_STORE_CAP)
    }
}

impl MemoryLinkKeyStore {
    /// Creates an empty store holding at most `capacity` device entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    /// Number of stored link keys.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if no link keys are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl LinkKeyStore for MemoryLinkKeyStore {
    fn get(&self, addr: &BdAddr) -> Option<LinkKeyRecord> {
        self.entries
            .iter()
            .find(|(a, _)| a == addr)
            .map(|(_, rec)| *rec)
    }

    fn put(&mut self, addr: BdAddr, record: LinkKeyRecord) {
        if let Some((_, existing)) = self.entries.iter_mut().find(|(a, _)| *a == addr) {
            *existing = record;
            return;
        }
        if self.entries.len() >= self.capacity {
            // Evict the oldest entry to stay strictly bounded.
            self.entries.remove(0);
        }
        self.entries.push((addr, record));
    }

    fn remove(&mut self, addr: &BdAddr) {
        self.entries.retain(|(a, _)| a != addr);
    }
}

/// Host SSP pairing policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PairingMode {
    /// "Just Works": advertises `NoInputNoOutput` (`0x03`) and auto-confirms numeric requests.
    #[default]
    JustWorks,
    /// Numeric Comparison: advertises `DisplayYesNo` (`0x01`) and asks the caller to confirm the
    /// 6-digit value via [`PairingHandler::confirm_numeric`].
    NumericComparison,
}

/// Pairing notification surfaced to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingNotice {
    /// Peer asked for numeric comparison; caller must answer with `confirm_numeric(bd_addr, accept)`.
    ConfirmNumeric { bd_addr: BdAddr, numeric_value: u32 },
    /// Legacy peer requested a PIN code; caller must answer with `reply_pin_code` or `reject_pin_code`.
    PinCodeRequested { bd_addr: BdAddr },
    /// Controller generated a new link key and it was stored in [`LinkKeyStore`].
    LinkKeyStored { bd_addr: BdAddr, key_type: u8 },
    /// Controller reported completion of Secure Simple Pairing.
    SimplePairingComplete { bd_addr: BdAddr, status: u8 },
}

/// Output of processing a pairing-related HCI event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingAction {
    /// Immediate HCI command to transmit back to the controller, if any.
    pub command: Option<Command>,
    /// High-level notice for the caller, if any.
    pub notice: Option<PairingNotice>,
}

/// Stateless-policy SSP and legacy PIN responder.
#[derive(Debug, Clone, Copy)]
pub struct PairingHandler {
    mode: PairingMode,
}

impl Default for PairingHandler {
    fn default() -> Self {
        Self::new(PairingMode::JustWorks)
    }
}

impl PairingHandler {
    /// Creates a pairing handler using `mode`.
    pub const fn new(mode: PairingMode) -> Self {
        Self { mode }
    }

    /// Returns the active [`PairingMode`].
    pub const fn mode(&self) -> PairingMode {
        self.mode
    }

    /// Updates the active [`PairingMode`].
    pub fn set_mode(&mut self, mode: PairingMode) {
        self.mode = mode;
    }

    /// Handles a pairing-related HCI event. Returns `None` if `ev` is not a pairing event.
    pub fn handle_event(
        &self,
        ev: &Event,
        store: &mut dyn LinkKeyStore,
    ) -> Option<PairingAction> {
        match ev {
            Event::IoCapabilityRequest { bd_addr } => {
                let (io_capability, auth_requirements) = match self.mode {
                    PairingMode::JustWorks => (
                        IoCapability::NoInputNoOutput,
                        AuthRequirements::GeneralBondingNoMitm,
                    ),
                    PairingMode::NumericComparison => (
                        IoCapability::DisplayYesNo,
                        AuthRequirements::GeneralBondingMitm,
                    ),
                };
                Some(PairingAction {
                    command: Some(Command::IoCapabilityRequestReply {
                        bd_addr: *bd_addr,
                        io_capability,
                        oob_data_present: false,
                        auth_requirements,
                    }),
                    notice: None,
                })
            }
            Event::UserConfirmationRequest {
                bd_addr,
                numeric_value,
            } => match self.mode {
                PairingMode::JustWorks => Some(PairingAction {
                    command: Some(Command::UserConfirmationRequestReply { bd_addr: *bd_addr }),
                    notice: None,
                }),
                PairingMode::NumericComparison => Some(PairingAction {
                    command: None,
                    notice: Some(PairingNotice::ConfirmNumeric {
                        bd_addr: *bd_addr,
                        numeric_value: *numeric_value,
                    }),
                }),
            },
            Event::LinkKeyRequest { bd_addr } => {
                let cmd = match store.get(bd_addr) {
                    Some(rec) => Command::LinkKeyRequestReply {
                        bd_addr: *bd_addr,
                        link_key: rec.key,
                    },
                    None => Command::LinkKeyRequestNegativeReply { bd_addr: *bd_addr },
                };
                Some(PairingAction {
                    command: Some(cmd),
                    notice: None,
                })
            }
            Event::LinkKeyNotification {
                bd_addr,
                link_key,
                key_type,
            } => {
                store.put(
                    *bd_addr,
                    LinkKeyRecord {
                        key: *link_key,
                        key_type: *key_type,
                    },
                );
                Some(PairingAction {
                    command: None,
                    notice: Some(PairingNotice::LinkKeyStored {
                        bd_addr: *bd_addr,
                        key_type: *key_type,
                    }),
                })
            }
            Event::PinCodeRequest { bd_addr } => Some(PairingAction {
                command: None,
                notice: Some(PairingNotice::PinCodeRequested { bd_addr: *bd_addr }),
            }),
            Event::SimplePairingComplete { status, bd_addr } => Some(PairingAction {
                command: None,
                notice: Some(PairingNotice::SimplePairingComplete {
                    bd_addr: *bd_addr,
                    status: *status,
                }),
            }),
            _ => None,
        }
    }

    /// Builds a `User_Confirmation_Request_Reply` or `_Negative_Reply` command.
    pub const fn confirm_numeric(bd_addr: BdAddr, accept: bool) -> Command {
        if accept {
            Command::UserConfirmationRequestReply { bd_addr }
        } else {
            Command::UserConfirmationRequestNegativeReply { bd_addr }
        }
    }

    /// Builds a `PIN_Code_Request_Reply` command for a 1..=16-byte PIN.
    pub fn reply_pin_code(bd_addr: BdAddr, pin: &[u8]) -> Result<Command, Error> {
        if pin.is_empty() || pin.len() > 16 {
            return Err(Error::OutOfRange);
        }
        let mut buf = [0u8; 16];
        buf[..pin.len()].copy_from_slice(pin);
        Ok(Command::PinCodeRequestReply {
            bd_addr,
            pin_len: pin.len() as u8,
            pin_code: buf,
        })
    }

    /// Builds a `PIN_Code_Request_Negative_Reply` command.
    pub const fn reject_pin_code(bd_addr: BdAddr) -> Command {
        Command::PinCodeRequestNegativeReply { bd_addr }
    }
}
