//! Broadcom PatchRAM `.hcd` firmware parser, download state machine, and vendor UART commands.
//!
//! # Sources of vendor-specific facts
//! HCI vendor-specific opcodes (OGF `0x3F`, Bluetooth Core Spec v5.4 Vol 4, Part E, Sec 5.4.1)
//! and Broadcom PatchRAM bring-up constants are factual hardware parameters documented in
//! Broadcom UART controller bring-up notes and Linux `drivers/bluetooth/btbcm.c` / `hci_bcm.c`
//! (facts only; zero GPL code copied):
//! - `0xFC18`: `Update_Baudrate` — 6-byte payload `[0x00, 0x00, baud_u32_le]`
//! - `0xFC2E`: `Download_Minidriver` — 0-byte payload, followed by a short settle delay (~50 ms)
//! - `0xFC4C`: `Write_RAM` — `[addr_u32_le, data...]` (up to 255 payload bytes per record)
//! - `0xFC4E`: `Launch_RAM` — `[entry_addr_u32_le]`, followed by firmware boot settle delay (~250 ms)
//!   and a standard `HCI_Reset` (`0x0C03`, Vol 4, Part E, Sec 7.3.2)
//! - `.hcd` file layout: back-to-back HCI commands `[opcode: u16 LE, param_len: u8, params...]`
//!   without a leading H4 packet indicator byte.

use alloc::vec::Vec;

use crate::hci::{self, Command, Event};
use crate::{Error, read_u16_le};

/// Broadcom vendor-specific HCI command opcodes (OGF `0x3F`).
pub mod vendor_op {
    /// Update UART baud rate (`[0x00, 0x00, baud: u32 LE]`).
    pub const UPDATE_BAUDRATE: u16 = 0xFC18;
    /// Enter Broadcom PatchRAM download minidriver mode (0-byte payload).
    pub const DOWNLOAD_MINIDRIVER: u16 = 0xFC2E;
    /// Write a contiguous slice of firmware bytes into controller RAM (`[addr: u32 LE, data...]`).
    pub const WRITE_RAM: u16 = 0xFC4C;
    /// Launch downloaded PatchRAM firmware (`[entry_addr: u32 LE]`).
    pub const LAUNCH_RAM: u16 = 0xFC4E;
}

/// Default settle delay after `Download_Minidriver` (`0xFC2E`), in milliseconds.
pub const DEFAULT_MINIDRIVER_SETTLE_MS: u64 = 50;

/// Default settle delay after `Launch_RAM` (`0xFC4E`) before sending `HCI_Reset`, in milliseconds.
pub const DEFAULT_LAUNCH_SETTLE_MS: u64 = 250;

/// Default per-command timeout waiting for `Command_Complete`, in milliseconds.
pub const DEFAULT_CMD_TIMEOUT_MS: u64 = 2000;

/// Maximum `.hcd` image size accepted by the parser (512 KiB; BCM4345B0 images are ~89 KiB).
pub const MAX_HCD_SIZE: usize = 512 * 1024;

/// iPhone 6 (n61) BCM4345B0 Wi-Fi/BT radio module vendor variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BcmModule {
    /// Murata (`BCM.apple,n61-MUR.hcd`).
    Mur,
    /// TDK (`BCM.apple,n61-TDK.hcd`).
    Tdk,
    /// Universal Scientific Industrial (`BCM.apple,n61-USI.hcd`).
    Usi,
}

impl BcmModule {
    /// Parses a module identifier (`"MUR"`, `"TDK"`, `"USI"`, case-insensitive).
    pub fn from_name(name: &str) -> Result<Self, Error> {
        let s = name.trim();
        if s.eq_ignore_ascii_case("MUR") {
            Ok(Self::Mur)
        } else if s.eq_ignore_ascii_case("TDK") {
            Ok(Self::Tdk)
        } else if s.eq_ignore_ascii_case("USI") {
            Ok(Self::Usi)
        } else {
            Err(Error::NotFound)
        }
    }

    /// Returns the Broadcom/Apple `.hcd` patch filename for this n61 module.
    pub const fn filename(self) -> &'static str {
        match self {
            Self::Mur => "BCM.apple,n61-MUR.hcd",
            Self::Tdk => "BCM.apple,n61-TDK.hcd",
            Self::Usi => "BCM.apple,n61-USI.hcd",
        }
    }
}

/// Pure function selecting the iPhone 6 (n61) `.hcd` filename for a module name (`MUR`/`TDK`/`USI`).
pub fn select_hcd_filename(module_name: &str) -> Result<&'static str, Error> {
    Ok(BcmModule::from_name(module_name)?.filename())
}

/// Builds the Broadcom vendor-specific `Update_Baudrate` (`0xFC18`) command.
///
/// Payload layout (6 bytes): `[0x00, 0x00, baud_u32_le[0..4]]`.
pub fn encode_update_baudrate(baud: u32) -> Result<Command, Error> {
    if baud == 0 {
        return Err(Error::OutOfRange);
    }
    let b = baud.to_le_bytes();
    Ok(Command::Raw {
        opcode: vendor_op::UPDATE_BAUDRATE,
        params: alloc::vec![0x00, 0x00, b[0], b[1], b[2], b[3]],
    })
}

/// One parsed HCI command record from a Broadcom `.hcd` patch file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HcdRecord<'a> {
    pub opcode: u16,
    pub params: &'a [u8],
}

impl HcdRecord<'_> {
    /// Converts this `.hcd` record into an owned [`Command::Raw`].
    pub fn to_command(self) -> Command {
        Command::Raw {
            opcode: self.opcode,
            params: self.params.to_vec(),
        }
    }
}

/// Zero-copy iterator over records in a Broadcom `.hcd` image.
#[derive(Debug, Clone)]
pub struct HcdIter<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> HcdIter<'a> {
    /// Creates an iterator starting at byte 0 of `data`.
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    /// Current byte offset into the `.hcd` buffer.
    pub const fn offset(&self) -> usize {
        self.offset
    }
}

impl<'a> Iterator for HcdIter<'a> {
    type Item = Result<HcdRecord<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset == self.data.len() {
            return None;
        }
        if self.offset + 3 > self.data.len() {
            self.offset = self.data.len();
            return Some(Err(Error::BufferTooShort));
        }
        let opcode = match read_u16_le(self.data, self.offset) {
            Ok(v) => v,
            Err(e) => {
                self.offset = self.data.len();
                return Some(Err(e));
            }
        };
        let param_len = self.data[self.offset + 2] as usize;
        let payload_start = self.offset + 3;
        let payload_end = match payload_start.checked_add(param_len) {
            Some(end) if end <= self.data.len() => end,
            _ => {
                self.offset = self.data.len();
                return Some(Err(Error::InvalidLength));
            }
        };
        let params = &self.data[payload_start..payload_end];
        self.offset = payload_end;

        // Validate minimum address payload for Write_RAM and Launch_RAM records.
        if (opcode == vendor_op::WRITE_RAM || opcode == vendor_op::LAUNCH_RAM) && params.len() < 4 {
            return Some(Err(Error::InvalidLength));
        }

        Some(Ok(HcdRecord { opcode, params }))
    }
}

/// Parses and validates all records in a Broadcom `.hcd` patch file.
///
/// Rejects empty files, oversized files (> [`MAX_HCD_SIZE`]), truncated headers/payloads,
/// and malformed `Write_RAM` / `Launch_RAM` records with fewer than 4 address bytes.
pub fn parse_hcd(data: &[u8]) -> Result<Vec<HcdRecord<'_>>, Error> {
    if data.is_empty() {
        return Err(Error::BufferTooShort);
    }
    if data.len() > MAX_HCD_SIZE {
        return Err(Error::OutOfRange);
    }
    let mut records = Vec::new();
    for item in HcdIter::new(data) {
        records.push(item?);
    }
    if records.is_empty() {
        return Err(Error::InvalidFormat);
    }
    Ok(records)
}

/// Timing configuration for [`PatchramLoader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchramConfig {
    /// Delay after `Download_Minidriver` (`0xFC2E`) `Command_Complete` before first record.
    pub minidriver_settle_ms: u64,
    /// Delay after `Launch_RAM` (`0xFC4E`) `Command_Complete` before `HCI_Reset`.
    pub launch_settle_ms: u64,
    /// Timeout waiting for any single `Command_Complete`.
    pub cmd_timeout_ms: u64,
}

impl Default for PatchramConfig {
    fn default() -> Self {
        Self {
            minidriver_settle_ms: DEFAULT_MINIDRIVER_SETTLE_MS,
            launch_settle_ms: DEFAULT_LAUNCH_SETTLE_MS,
            cmd_timeout_ms: DEFAULT_CMD_TIMEOUT_MS,
        }
    }
}

/// Observable state of [`PatchramLoader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchramState {
    /// Validated and ready; caller has not invoked [`PatchramLoader::start`] yet.
    Idle,
    /// Waiting for `Command_Complete` for `Download_Minidriver` (`0xFC2E`).
    WaitMinidriver,
    /// Waiting for minidriver settle delay to elapse.
    MinidriverSettle,
    /// Streaming `.hcd` records; waiting for `Command_Complete` for the current record.
    WaitRecord { index: usize, opcode: u16 },
    /// Waiting for post-`Launch_RAM` firmware boot settle delay to elapse.
    LaunchSettle,
    /// Waiting for `Command_Complete` for the post-download `HCI_Reset` (`0x0C03`).
    WaitPostReset,
    /// PatchRAM sequence finished cleanly.
    Done,
    /// PatchRAM failed (error stored).
    Failed(Error),
}

/// Next step returned by [`PatchramLoader`] to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchramAction {
    /// No action needed yet (keep feeding events or waiting for the next deadline).
    None,
    /// Transmit this HCI command to the controller.
    SendCommand(Command),
    /// Wait until monotonic timestamp `deadline_ms`, then call [`PatchramLoader::tick`].
    WaitUntil(u64),
    /// PatchRAM download and post-reset completed successfully.
    Done,
}

#[derive(Debug, Clone)]
struct OwnedRecord {
    opcode: u16,
    params: Vec<u8>,
}

/// Caller-driven Broadcom PatchRAM download state machine.
///
/// Sequence:
/// 1. Send `Download_Minidriver` (`0xFC2E`) and wait for `Command_Complete` (status `0x00`).
/// 2. Wait `minidriver_settle_ms`.
/// 3. For every record in the `.hcd` image (`Write_RAM` `0xFC4C`, ..., `Launch_RAM` `0xFC4E`),
///    send the HCI command and wait for its `Command_Complete` (status `0x00`).
/// 4. After `Launch_RAM` (`0xFC4E`) (or the final record), wait `launch_settle_ms`.
/// 5. Send standard `HCI_Reset` (`0x0C03`) and wait for `Command_Complete` (status `0x00`).
#[derive(Debug)]
pub struct PatchramLoader {
    cfg: PatchramConfig,
    records: Vec<OwnedRecord>,
    next_index: usize,
    state: PatchramState,
    deadline_ms: Option<u64>,
}

impl PatchramLoader {
    /// Parses and validates `hcd_bytes` and constructs a loader with default timings.
    pub fn new(hcd_bytes: &[u8]) -> Result<Self, Error> {
        Self::with_config(hcd_bytes, PatchramConfig::default())
    }

    /// Parses and validates `hcd_bytes` and constructs a loader with custom timings.
    pub fn with_config(hcd_bytes: &[u8], cfg: PatchramConfig) -> Result<Self, Error> {
        let parsed = parse_hcd(hcd_bytes)?;
        let records = parsed
            .into_iter()
            .map(|r| OwnedRecord {
                opcode: r.opcode,
                params: r.params.to_vec(),
            })
            .collect();
        Ok(Self {
            cfg,
            records,
            next_index: 0,
            state: PatchramState::Idle,
            deadline_ms: None,
        })
    }

    /// Current loader state.
    pub const fn state(&self) -> PatchramState {
        self.state
    }

    /// Total number of HCI command records parsed from the `.hcd` file.
    pub fn total_records(&self) -> usize {
        self.records.len()
    }

    /// Number of `.hcd` records already completed (acknowledged by `Command_Complete`).
    pub const fn records_completed(&self) -> usize {
        self.next_index
    }

    /// Next monotonic deadline (`ms`) at which [`tick`](Self::tick) will either advance a settle
    /// timer or fire a command timeout.
    pub const fn next_deadline(&self) -> Option<u64> {
        self.deadline_ms
    }

    /// Starts the PatchRAM sequence by emitting `Download_Minidriver` (`0xFC2E`).
    pub fn start(&mut self, now_ms: u64) -> Result<Command, Error> {
        if self.state != PatchramState::Idle {
            return Err(Error::InvalidState);
        }
        self.state = PatchramState::WaitMinidriver;
        self.deadline_ms = Some(now_ms.saturating_add(self.cfg.cmd_timeout_ms));
        Ok(Command::Raw {
            opcode: vendor_op::DOWNLOAD_MINIDRIVER,
            params: Vec::new(),
        })
    }

    /// Feeds an HCI event into the loader and returns the next [`PatchramAction`].
    pub fn on_event(&mut self, ev: &Event, now_ms: u64) -> Result<PatchramAction, Error> {
        let Event::CommandComplete {
            opcode,
            return_params,
            ..
        } = ev
        else {
            return Ok(PatchramAction::None);
        };

        let expected = match self.state {
            PatchramState::WaitMinidriver => vendor_op::DOWNLOAD_MINIDRIVER,
            PatchramState::WaitRecord { opcode: op, .. } => op,
            PatchramState::WaitPostReset => hci::op::RESET,
            PatchramState::Idle
            | PatchramState::MinidriverSettle
            | PatchramState::LaunchSettle
            | PatchramState::Done => return Ok(PatchramAction::None),
            PatchramState::Failed(err) => return Err(err),
        };

        if *opcode != expected {
            return Ok(PatchramAction::None);
        }

        let status = *return_params.first().ok_or_else(|| {
            self.fail(Error::BufferTooShort);
            Error::BufferTooShort
        })?;
        if status != hci::status::SUCCESS {
            let err = Error::HciStatus(status);
            self.fail(err);
            return Err(err);
        }

        match self.state {
            PatchramState::WaitMinidriver => {
                if self.cfg.minidriver_settle_ms > 0 {
                    let until = now_ms.saturating_add(self.cfg.minidriver_settle_ms);
                    self.state = PatchramState::MinidriverSettle;
                    self.deadline_ms = Some(until);
                    Ok(PatchramAction::WaitUntil(until))
                } else {
                    Ok(self.emit_next_record(now_ms))
                }
            }
            PatchramState::WaitRecord { opcode: sent_op, .. } => {
                self.next_index += 1;
                if sent_op == vendor_op::LAUNCH_RAM || self.next_index >= self.records.len() {
                    if self.cfg.launch_settle_ms > 0 {
                        let until = now_ms.saturating_add(self.cfg.launch_settle_ms);
                        self.state = PatchramState::LaunchSettle;
                        self.deadline_ms = Some(until);
                        Ok(PatchramAction::WaitUntil(until))
                    } else {
                        Ok(self.emit_post_reset(now_ms))
                    }
                } else {
                    Ok(self.emit_next_record(now_ms))
                }
            }
            PatchramState::WaitPostReset => {
                self.state = PatchramState::Done;
                self.deadline_ms = None;
                Ok(PatchramAction::Done)
            }
            _ => Ok(PatchramAction::None),
        }
    }

    /// Advances timers and checks for command timeouts at monotonic time `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Result<PatchramAction, Error> {
        let Some(deadline) = self.deadline_ms else {
            return match self.state {
                PatchramState::Failed(err) => Err(err),
                PatchramState::Done => Ok(PatchramAction::Done),
                _ => Ok(PatchramAction::None),
            };
        };

        if now_ms < deadline {
            return Ok(PatchramAction::None);
        }

        match self.state {
            PatchramState::MinidriverSettle => Ok(self.emit_next_record(now_ms)),
            PatchramState::LaunchSettle => Ok(self.emit_post_reset(now_ms)),
            PatchramState::WaitMinidriver
            | PatchramState::WaitRecord { .. }
            | PatchramState::WaitPostReset => {
                self.fail(Error::Timeout);
                Err(Error::Timeout)
            }
            PatchramState::Failed(err) => Err(err),
            PatchramState::Done => Ok(PatchramAction::Done),
            PatchramState::Idle => Ok(PatchramAction::None),
        }
    }

    fn emit_next_record(&mut self, now_ms: u64) -> PatchramAction {
        if self.next_index >= self.records.len() {
            return self.emit_post_reset(now_ms);
        }
        let rec = &self.records[self.next_index];
        let cmd = Command::Raw {
            opcode: rec.opcode,
            params: rec.params.clone(),
        };
        self.state = PatchramState::WaitRecord {
            index: self.next_index,
            opcode: rec.opcode,
        };
        self.deadline_ms = Some(now_ms.saturating_add(self.cfg.cmd_timeout_ms));
        PatchramAction::SendCommand(cmd)
    }

    fn emit_post_reset(&mut self, now_ms: u64) -> PatchramAction {
        self.state = PatchramState::WaitPostReset;
        self.deadline_ms = Some(now_ms.saturating_add(self.cfg.cmd_timeout_ms));
        PatchramAction::SendCommand(Command::Reset)
    }

    fn fail(&mut self, err: Error) {
        self.state = PatchramState::Failed(err);
        self.deadline_ms = None;
    }
}
