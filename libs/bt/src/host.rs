//! Bluetooth Host Controller state machine.
//!
//! Manages the pure host-side lifecycle over UART H4:
//! - Power-on sequence: `HCI_Reset` -> optional Broadcom PatchRAM (`hcd::PatchramLoader`) ->
//!   optional vendor baud-rate change (`0xFC18`) -> `Read_Local_Version_Information` ->
//!   `Read_BD_ADDR` -> `Read_Buffer_Size` -> `Set_Event_Mask` -> `Write_Simple_Pairing_Mode`
//! - Inquiry (Classic BR/EDR discovery across all three Inquiry Result event formats)
//! - Connection table (handles, peer addresses, encryption flag, in-flight ACL packet tracking)
//! - HCI command flow control (`Num_HCI_Command_Packets`, Vol 4, Part E, Sec 4.4)
//! - ACL host-to-controller flow control (`Read_Buffer_Size` + `Number_Of_Completed_Packets`,
//!   Vol 4, Part E, Sec 4.1, 7.4.5, 7.7.19)
//! - Pairing event delegation to [`PairingHandler`] and [`LinkKeyStore`]

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::h4::{self, DEFAULT_MAX_ACL_LEN, H4Decoder, PacketType};
use crate::hcd::{self, PatchramAction, PatchramConfig, PatchramLoader};
use crate::hci::{
    self, BufferSize, Command, ConnectionRole, DEFAULT_EVENT_MASK, Event, GIAC_LAP, LeScanType,
    LocalVersion, MAX_CONN_HANDLE, ScanEnable,
};
use crate::pairing::{LinkKeyStore, PairingHandler, PairingMode, PairingNotice};
use crate::{BdAddr, Error, read_u16_le};

/// Maximum simultaneous ACL connections tracked in the host connection table.
pub const MAX_CONNECTIONS: usize = 16;

/// Maximum pending HCI commands buffered in the TX command queue.
pub const MAX_PENDING_COMMANDS: usize = 32;

/// Maximum pending ACL data packets buffered while awaiting controller credits.
pub const MAX_PENDING_ACL_TX: usize = 64;

/// Maximum queued high-level [`HostEvent`]s before oldest-free drop.
pub const MAX_HOST_EVENTS: usize = 64;

/// Default fallback ACL payload MTU if `Read_Buffer_Size` has not completed yet.
pub const DEFAULT_ACL_MTU: u16 = 1021;

/// Configuration for [`Host`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostConfig {
    /// Event mask written during power-on (`Set_Event_Mask`, Vol 4, Part E, Sec 7.3.1).
    pub event_mask: u64,
    /// Whether to issue `Write_Simple_Pairing_Mode(1)` during power-on.
    pub enable_ssp: bool,
    /// SSP pairing policy.
    pub pairing_mode: PairingMode,
    /// Timeout waiting for any single init command `Command_Complete`, in milliseconds.
    pub init_cmd_timeout_ms: u64,
    /// Maximum ACL RX payload accepted by the H4 decoder.
    pub max_acl_rx_len: usize,
    /// Broadcom PatchRAM download timings.
    pub patchram: PatchramConfig,
    /// Optional Broadcom vendor baud-rate update (`0xFC18`) issued after PatchRAM/Reset.
    pub target_baudrate: Option<u32>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            event_mask: DEFAULT_EVENT_MASK,
            enable_ssp: true,
            pairing_mode: PairingMode::JustWorks,
            init_cmd_timeout_ms: 2000,
            max_acl_rx_len: DEFAULT_MAX_ACL_LEN,
            patchram: PatchramConfig::default(),
            target_baudrate: None,
        }
    }
}

/// Lifecycle state of [`Host`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    Idle,
    InitReset,
    InitPatchram,
    InitBaudrate,
    InitReadVersion,
    InitReadBdAddr,
    InitReadBufferSize,
    InitSetEventMask,
    InitWriteSspMode,
    Ready,
    Failed(Error),
}

/// Active ACL/SCO connection tracked in the host connection table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connection {
    pub handle: u16,
    pub bd_addr: BdAddr,
    pub link_type: u8,
    pub encrypted: bool,
    /// ACL data packets sent to the controller for this handle and not yet acknowledged by
    /// `Number_Of_Completed_Packets`.
    pub in_flight_acl: u16,
}

/// One discovered peer from Classic Inquiry (`0x02`, `0x22`, or `0x2F`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub bd_addr: BdAddr,
    pub page_scan_repetition_mode: u8,
    pub class_of_device: [u8; 3],
    pub clock_offset: u16,
    pub rssi: Option<i8>,
    pub eir_data: Option<Vec<u8>>,
}

/// Raw HCI ACL packet delivered by or submitted to [`Host`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclPacket {
    pub handle: u16,
    /// 2-bit Packet Boundary flag (Vol 4, Part E, Sec 5.4.2).
    pub pb_flag: u8,
    /// 2-bit Broadcast flag (Vol 4, Part E, Sec 5.4.2).
    pub bc_flag: u8,
    pub data: Vec<u8>,
}

impl AclPacket {
    /// Encodes the 4-byte HCI ACL header followed by `data` (without leading H4 indicator).
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        if self.handle > MAX_CONN_HANDLE || self.pb_flag > 3 || self.bc_flag > 3 {
            return Err(Error::OutOfRange);
        }
        if self.data.len() > u16::MAX as usize {
            return Err(Error::InvalidLength);
        }
        let handle_flags =
            self.handle | ((self.pb_flag as u16) << 12) | ((self.bc_flag as u16) << 14);
        let mut out = Vec::with_capacity(4 + self.data.len());
        out.extend_from_slice(&handle_flags.to_le_bytes());
        out.extend_from_slice(&(self.data.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.data);
        Ok(out)
    }

    /// Decodes an HCI ACL packet (without leading H4 indicator).
    pub fn decode(raw: &[u8]) -> Result<Self, Error> {
        if raw.len() < 4 {
            return Err(Error::BufferTooShort);
        }
        let hf = read_u16_le(raw, 0)?;
        let len = read_u16_le(raw, 2)? as usize;
        if raw.len() != 4 + len {
            return Err(Error::InvalidLength);
        }
        Ok(Self {
            handle: hf & 0x0FFF,
            pb_flag: ((hf >> 12) & 0x03) as u8,
            bc_flag: ((hf >> 14) & 0x03) as u8,
            data: raw[4..].to_vec(),
        })
    }
}

/// High-level events produced by [`Host`] for the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// Power-on initialization completed; controller is ready for use.
    Ready {
        version: LocalVersion,
        bd_addr: BdAddr,
        buffer_size: BufferSize,
    },
    /// Host UART should be switched to `baud` after Broadcom `Update_Baudrate` succeeded.
    BaudrateUpdated(u32),
    /// Classic inquiry found a peer device.
    InquiryResult(DiscoveredDevice),
    /// Classic inquiry finished.
    InquiryComplete { status: u8 },
    /// Remote device requested an incoming connection.
    ConnectionRequest {
        bd_addr: BdAddr,
        class_of_device: [u8; 3],
        link_type: u8,
    },
    /// Connection attempt succeeded or failed.
    ConnectionComplete {
        status: u8,
        handle: u16,
        bd_addr: BdAddr,
    },
    /// Active connection disconnected.
    DisconnectionComplete {
        status: u8,
        handle: u16,
        reason: u8,
    },
    /// Remote friendly name response arrived.
    RemoteNameComplete {
        status: u8,
        bd_addr: BdAddr,
        name: Vec<u8>,
    },
    /// Pairing notice requiring caller attention or reporting a newly stored link key.
    Pairing(PairingNotice),
    /// Decoded HCI event passed through for LE advertising reports or caller inspection.
    HciEvent(Event),
    /// Incoming ACL data packet (ready to pass to [`crate::l2cap::L2capManager`]).
    AclData(AclPacket),
}

/// Pure Bluetooth Host Controller state machine.
#[derive(Debug)]
pub struct Host {
    cfg: HostConfig,
    state: HostState,
    decoder: H4Decoder,
    tx_bytes: Vec<u8>,
    cmd_queue: VecDeque<Command>,
    cmd_credits: u8,
    acl_tx_queue: VecDeque<AclPacket>,
    acl_mtu: u16,
    acl_total_credits: u16,
    acl_credits: u16,
    connections: Vec<Connection>,
    patchram: Option<PatchramLoader>,
    pairing: PairingHandler,
    events: VecDeque<HostEvent>,
    local_version: Option<LocalVersion>,
    local_addr: Option<BdAddr>,
    buffer_size: Option<BufferSize>,
    inquiry_active: bool,
    init_deadline_ms: Option<u64>,
    dropped_events: u64,
}

impl Default for Host {
    fn default() -> Self {
        Self::new(HostConfig::default())
    }
}

impl Host {
    /// Creates a new idle [`Host`]. Call [`power_on`](Self::power_on) to start bring-up.
    pub fn new(cfg: HostConfig) -> Self {
        Self {
            decoder: H4Decoder::new(cfg.max_acl_rx_len),
            pairing: PairingHandler::new(cfg.pairing_mode),
            cfg,
            state: HostState::Idle,
            tx_bytes: Vec::new(),
            cmd_queue: VecDeque::new(),
            cmd_credits: 1,
            acl_tx_queue: VecDeque::new(),
            acl_mtu: DEFAULT_ACL_MTU,
            acl_total_credits: 0,
            acl_credits: 0,
            connections: Vec::new(),
            patchram: None,
            events: VecDeque::new(),
            local_version: None,
            local_addr: None,
            buffer_size: None,
            inquiry_active: false,
            init_deadline_ms: None,
            dropped_events: 0,
        }
    }

    /// Current host lifecycle state.
    pub const fn state(&self) -> HostState {
        self.state
    }

    /// Controller version read during power-on, once available.
    pub const fn local_version(&self) -> Option<LocalVersion> {
        self.local_version
    }

    /// Controller `BD_ADDR` read during power-on, once available.
    pub const fn local_addr(&self) -> Option<BdAddr> {
        self.local_addr
    }

    /// Controller buffer limits read during power-on, once available.
    pub const fn buffer_size(&self) -> Option<BufferSize> {
        self.buffer_size
    }

    /// Maximum single HCI ACL payload length reported by the controller.
    pub const fn acl_mtu(&self) -> u16 {
        self.acl_mtu
    }

    /// Remaining ACL transmit buffer credits available right now.
    pub const fn acl_credits(&self) -> u16 {
        self.acl_credits
    }

    /// Total ACL transmit buffer credits reported by `Read_Buffer_Size`.
    pub const fn acl_total_credits(&self) -> u16 {
        self.acl_total_credits
    }

    /// Number of queued ACL packets waiting for controller credits.
    pub fn pending_acl_tx(&self) -> usize {
        self.acl_tx_queue.len()
    }

    /// True while a Classic inquiry procedure is active.
    pub const fn inquiry_active(&self) -> bool {
        self.inquiry_active
    }

    /// Active connection table slice.
    pub fn connections(&self) -> &[Connection] {
        &self.connections
    }

    /// Looks up an active connection by 12-bit HCI handle.
    pub fn connection(&self, handle: u16) -> Option<&Connection> {
        self.connections.iter().find(|c| c.handle == handle)
    }

    /// H4 streaming decoder diagnostics.
    pub fn h4_stats(&self) -> h4::DecoderStats {
        self.decoder.stats()
    }

    /// Number of high-level host events dropped due to queue overflow.
    pub const fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// Drains all encoded H4 UART bytes ready to write to the serial controller.
    pub fn take_tx(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.tx_bytes)
    }

    /// Pops the next queued high-level [`HostEvent`].
    pub fn next_event(&mut self) -> Option<HostEvent> {
        self.events.pop_front()
    }

    /// Next monotonic deadline (`ms`) for bring-up timers or timeouts.
    pub fn next_deadline(&self) -> Option<u64> {
        if self.state == HostState::InitPatchram {
            self.patchram.as_ref().and_then(PatchramLoader::next_deadline)
        } else {
            self.init_deadline_ms
        }
    }

    /// Starts the power-on initialization sequence.
    ///
    /// If `patchram_hcd` is `Some(bytes)`, the image is validated immediately and downloaded
    /// via [`PatchramLoader`] right after the initial `HCI_Reset`.
    pub fn power_on(&mut self, patchram_hcd: Option<&[u8]>, now_ms: u64) -> Result<(), Error> {
        let loader = match patchram_hcd {
            Some(bytes) => Some(PatchramLoader::with_config(bytes, self.cfg.patchram)?),
            None => None,
        };
        self.decoder.reset_partial();
        self.tx_bytes.clear();
        self.cmd_queue.clear();
        self.acl_tx_queue.clear();
        self.connections.clear();
        self.events.clear();
        self.cmd_credits = 1;
        self.acl_credits = 0;
        self.acl_total_credits = 0;
        self.acl_mtu = DEFAULT_ACL_MTU;
        self.local_version = None;
        self.local_addr = None;
        self.buffer_size = None;
        self.inquiry_active = false;
        self.patchram = loader;

        self.state = HostState::InitReset;
        self.init_deadline_ms = Some(now_ms.saturating_add(self.cfg.init_cmd_timeout_ms));
        self.queue_command(Command::Reset)
    }

    /// Feeds incoming raw UART bytes from the controller and processes any complete H4 frames.
    pub fn feed_rx(
        &mut self,
        bytes: &[u8],
        now_ms: u64,
        keys: &mut dyn LinkKeyStore,
    ) -> Result<(), Error> {
        self.decoder.push(bytes);
        while let Some(frame) = self.decoder.next_frame() {
            match frame.packet_type {
                PacketType::Event => {
                    if let Ok(ev) = Event::decode(&frame.payload) {
                        self.handle_hci_event(ev, now_ms, keys)?;
                    }
                }
                PacketType::Acl => {
                    if let Ok(pkt) = AclPacket::decode(&frame.payload) {
                        self.push_event(HostEvent::AclData(pkt));
                    }
                }
                PacketType::Command | PacketType::Sco => {}
            }
        }
        Ok(())
    }

    /// Advances bring-up timers and checks command timeouts at monotonic timestamp `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Result<(), Error> {
        match self.state {
            HostState::InitPatchram => {
                let action = {
                    let loader = self.patchram.as_mut().ok_or(Error::InvalidState)?;
                    match loader.tick(now_ms) {
                        Ok(a) => a,
                        Err(e) => {
                            self.state = HostState::Failed(e);
                            return Err(e);
                        }
                    }
                };
                self.apply_patchram_action(action, now_ms)
            }
            HostState::InitReset
            | HostState::InitBaudrate
            | HostState::InitReadVersion
            | HostState::InitReadBdAddr
            | HostState::InitReadBufferSize
            | HostState::InitSetEventMask
            | HostState::InitWriteSspMode => {
                if let Some(dl) = self.init_deadline_ms
                    && now_ms >= dl
                {
                    self.init_deadline_ms = None;
                    self.state = HostState::Failed(Error::Timeout);
                    return Err(Error::Timeout);
                }
                Ok(())
            }
            HostState::Failed(e) => Err(e),
            HostState::Idle | HostState::Ready => Ok(()),
        }
    }

    /// Starts Classic BR/EDR device discovery using GIAC (`0x9E8B33`).
    pub fn start_inquiry(&mut self, inquiry_length: u8, num_responses: u8) -> Result<(), Error> {
        self.require_ready()?;
        self.inquiry_active = true;
        self.queue_command(Command::Inquiry {
            lap: GIAC_LAP,
            inquiry_length,
            num_responses,
        })
    }

    /// Cancels an active Classic inquiry.
    pub fn cancel_inquiry(&mut self) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(Command::InquiryCancel)
    }

    /// Initiates a BR/EDR ACL connection to `bd_addr`.
    pub fn create_connection(
        &mut self,
        bd_addr: BdAddr,
        packet_type: u16,
        page_scan_repetition_mode: u8,
        clock_offset: u16,
        allow_role_switch: bool,
    ) -> Result<(), Error> {
        self.require_ready()?;
        if self.connections.len() >= MAX_CONNECTIONS {
            return Err(Error::CapacityExceeded);
        }
        self.queue_command(Command::CreateConnection {
            bd_addr,
            packet_type,
            page_scan_repetition_mode,
            clock_offset,
            allow_role_switch,
        })
    }

    /// Accepts an incoming BR/EDR connection request.
    pub fn accept_connection(&mut self, bd_addr: BdAddr, role: ConnectionRole) -> Result<(), Error> {
        self.require_ready()?;
        if self.connections.len() >= MAX_CONNECTIONS {
            return Err(Error::CapacityExceeded);
        }
        self.queue_command(Command::AcceptConnectionRequest { bd_addr, role })
    }

    /// Rejects an incoming BR/EDR connection request.
    pub fn reject_connection(&mut self, bd_addr: BdAddr, reason: u8) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(Command::RejectConnectionRequest { bd_addr, reason })
    }

    /// Disconnects an active connection handle.
    pub fn disconnect(&mut self, handle: u16, reason: u8) -> Result<(), Error> {
        self.require_ready()?;
        if self.connection(handle).is_none() {
            return Err(Error::NotFound);
        }
        self.queue_command(Command::Disconnect { handle, reason })
    }

    /// Requests the remote device's friendly name.
    pub fn request_remote_name(
        &mut self,
        bd_addr: BdAddr,
        page_scan_repetition_mode: u8,
        clock_offset: u16,
    ) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(Command::RemoteNameRequest {
            bd_addr,
            page_scan_repetition_mode,
            clock_offset,
        })
    }

    /// Configures Classic inquiry/page scan discoverability and connectability.
    pub fn write_scan_enable(&mut self, scan_enable: ScanEnable) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(Command::WriteScanEnable { scan_enable })
    }

    /// Configures LE passive/active scanning parameters.
    pub fn le_set_scan_parameters(
        &mut self,
        scan_type: LeScanType,
        scan_interval: u16,
        scan_window: u16,
        own_address_type: u8,
        scanning_filter_policy: u8,
    ) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(Command::LeSetScanParameters {
            scan_type,
            scan_interval,
            scan_window,
            own_address_type,
            scanning_filter_policy,
        })
    }

    /// Enables or disables LE scanning.
    pub fn le_set_scan_enable(
        &mut self,
        enable: bool,
        filter_duplicates: bool,
    ) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(Command::LeSetScanEnable {
            enable,
            filter_duplicates,
        })
    }

    /// Answers a [`PairingNotice::ConfirmNumeric`] prompt.
    pub fn confirm_numeric(&mut self, bd_addr: BdAddr, accept: bool) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(PairingHandler::confirm_numeric(bd_addr, accept))
    }

    /// Answers a [`PairingNotice::PinCodeRequested`] prompt with a 1..=16 byte PIN.
    pub fn reply_pin_code(&mut self, bd_addr: BdAddr, pin: &[u8]) -> Result<(), Error> {
        self.require_ready()?;
        let cmd = PairingHandler::reply_pin_code(bd_addr, pin)?;
        self.queue_command(cmd)
    }

    /// Rejects a [`PairingNotice::PinCodeRequested`] prompt.
    pub fn reject_pin_code(&mut self, bd_addr: BdAddr) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(PairingHandler::reject_pin_code(bd_addr))
    }

    /// Queues an arbitrary HCI command (subject to controller command credits).
    pub fn send_command(&mut self, cmd: Command) -> Result<(), Error> {
        self.require_ready()?;
        self.queue_command(cmd)
    }

    /// Queues an ACL data packet for an active connection, subject to controller ACL credits.
    ///
    /// Returns [`Error::OutOfRange`] if `pkt.data.len() > acl_mtu`, [`Error::NotFound`] if the
    /// handle is not connected, or [`Error::CapacityExceeded`] if the TX ACL queue is full.
    pub fn send_acl(&mut self, pkt: AclPacket) -> Result<(), Error> {
        self.require_ready()?;
        if pkt.data.len() > self.acl_mtu as usize {
            return Err(Error::OutOfRange);
        }
        if self.connection(pkt.handle).is_none() {
            return Err(Error::NotFound);
        }
        if self.acl_tx_queue.len() >= MAX_PENDING_ACL_TX {
            return Err(Error::CapacityExceeded);
        }
        self.acl_tx_queue.push_back(pkt);
        self.flush_acl()?;
        Ok(())
    }

    fn require_ready(&self) -> Result<(), Error> {
        if self.state == HostState::Ready {
            Ok(())
        } else {
            Err(Error::InvalidState)
        }
    }

    fn queue_command(&mut self, cmd: Command) -> Result<(), Error> {
        if self.cmd_queue.len() >= MAX_PENDING_COMMANDS {
            return Err(Error::CapacityExceeded);
        }
        self.cmd_queue.push_back(cmd);
        self.flush_commands()
    }

    fn flush_commands(&mut self) -> Result<(), Error> {
        while self.cmd_credits > 0 {
            let Some(cmd) = self.cmd_queue.pop_front() else {
                break;
            };
            let encoded = cmd.encode()?;
            h4::encode_frame(PacketType::Command, &encoded, &mut self.tx_bytes)?;
            self.cmd_credits -= 1;
        }
        Ok(())
    }

    fn flush_acl(&mut self) -> Result<(), Error> {
        while self.acl_credits > 0 {
            let Some(pkt) = self.acl_tx_queue.pop_front() else {
                break;
            };
            let Some(conn) = self.connections.iter_mut().find(|c| c.handle == pkt.handle) else {
                // Connection closed while packet sat in queue; discard without spending credit.
                continue;
            };
            let encoded = pkt.encode()?;
            h4::encode_frame(PacketType::Acl, &encoded, &mut self.tx_bytes)?;
            self.acl_credits -= 1;
            conn.in_flight_acl = conn.in_flight_acl.saturating_add(1);
        }
        Ok(())
    }

    fn push_event(&mut self, ev: HostEvent) {
        if self.events.len() >= MAX_HOST_EVENTS {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return;
        }
        self.events.push_back(ev);
    }

    fn handle_hci_event(
        &mut self,
        ev: Event,
        now_ms: u64,
        keys: &mut dyn LinkKeyStore,
    ) -> Result<(), Error> {
        // Update HCI command flow-control credits first (Vol 4, Part E, Sec 4.4).
        match &ev {
            Event::CommandComplete {
                num_hci_command_packets,
                ..
            } => {
                self.cmd_credits = *num_hci_command_packets;
            }
            Event::CommandStatus {
                num_hci_command_packets,
                ..
            } => {
                self.cmd_credits = *num_hci_command_packets;
            }
            _ => {}
        }

        // Route bring-up events while initializing.
        if !matches!(self.state, HostState::Ready | HostState::Idle) {
            self.handle_init_event(&ev, now_ms)?;
            self.flush_commands()?;
            return Ok(());
        }

        // Pairing events (SSP + legacy PIN + link keys).
        if let Some(action) = self.pairing.handle_event(&ev, keys) {
            if let Some(cmd) = action.command {
                self.queue_command(cmd)?;
            }
            if let Some(notice) = action.notice {
                self.push_event(HostEvent::Pairing(notice));
            }
            self.flush_commands()?;
            return Ok(());
        }

        // Steady-state events.
        match ev {
            Event::InquiryComplete { status } => {
                self.inquiry_active = false;
                self.push_event(HostEvent::InquiryComplete { status });
            }
            Event::InquiryResult(list) => {
                for e in list {
                    self.push_event(HostEvent::InquiryResult(DiscoveredDevice {
                        bd_addr: e.bd_addr,
                        page_scan_repetition_mode: e.page_scan_repetition_mode,
                        class_of_device: e.class_of_device,
                        clock_offset: e.clock_offset,
                        rssi: None,
                        eir_data: None,
                    }));
                }
            }
            Event::InquiryResultWithRssi(list) => {
                for e in list {
                    self.push_event(HostEvent::InquiryResult(DiscoveredDevice {
                        bd_addr: e.bd_addr,
                        page_scan_repetition_mode: e.page_scan_repetition_mode,
                        class_of_device: e.class_of_device,
                        clock_offset: e.clock_offset,
                        rssi: Some(e.rssi),
                        eir_data: None,
                    }));
                }
            }
            Event::ExtendedInquiryResult(e) => {
                self.push_event(HostEvent::InquiryResult(DiscoveredDevice {
                    bd_addr: e.bd_addr,
                    page_scan_repetition_mode: e.page_scan_repetition_mode,
                    class_of_device: e.class_of_device,
                    clock_offset: e.clock_offset,
                    rssi: Some(e.rssi),
                    eir_data: Some(e.eir_data.to_vec()),
                }));
            }
            Event::ConnectionRequest {
                bd_addr,
                class_of_device,
                link_type,
            } => {
                self.push_event(HostEvent::ConnectionRequest {
                    bd_addr,
                    class_of_device,
                    link_type,
                });
            }
            Event::ConnectionComplete {
                status,
                handle,
                bd_addr,
                link_type,
                encryption_enabled,
            } => {
                if status == hci::status::SUCCESS
                    && self.connection(handle).is_none()
                    && self.connections.len() < MAX_CONNECTIONS
                {
                    self.connections.push(Connection {
                        handle,
                        bd_addr,
                        link_type,
                        encrypted: encryption_enabled,
                        in_flight_acl: 0,
                    });
                }
                self.push_event(HostEvent::ConnectionComplete {
                    status,
                    handle,
                    bd_addr,
                });
            }
            Event::DisconnectionComplete {
                status,
                handle,
                reason,
            } => {
                if status == hci::status::SUCCESS {
                    if let Some(pos) = self.connections.iter().position(|c| c.handle == handle) {
                        let removed = self.connections.swap_remove(pos);
                        // Reclaim controller buffers flushed upon disconnection (Vol 4, Part E, Sec 7.7.5).
                        self.acl_credits = self
                            .acl_credits
                            .saturating_add(removed.in_flight_acl)
                            .min(self.acl_total_credits);
                    }
                    self.acl_tx_queue.retain(|p| p.handle != handle);
                }
                self.push_event(HostEvent::DisconnectionComplete {
                    status,
                    handle,
                    reason,
                });
                self.flush_acl()?;
            }
            Event::NumberOfCompletedPackets(entries) => {
                for entry in entries {
                    let reclaim = if let Some(conn) =
                        self.connections.iter_mut().find(|c| c.handle == entry.handle)
                    {
                        let r = entry.count.min(conn.in_flight_acl);
                        conn.in_flight_acl -= r;
                        r
                    } else {
                        0
                    };
                    self.acl_credits = self
                        .acl_credits
                        .saturating_add(reclaim)
                        .min(self.acl_total_credits);
                }
                self.flush_acl()?;
            }
            Event::RemoteNameRequestComplete {
                status,
                bd_addr,
                name,
            } => {
                self.push_event(HostEvent::RemoteNameComplete {
                    status,
                    bd_addr,
                    name,
                });
            }
            Event::CommandComplete {
                opcode,
                return_params,
                ..
            } => {
                if opcode == hci::op::INQUIRY_CANCEL
                    && return_params.first() == Some(&hci::status::SUCCESS)
                {
                    self.inquiry_active = false;
                }
                self.push_event(HostEvent::HciEvent(Event::CommandComplete {
                    num_hci_command_packets: self.cmd_credits,
                    opcode,
                    return_params,
                }));
            }
            other => {
                self.push_event(HostEvent::HciEvent(other));
            }
        }

        self.flush_commands()?;
        Ok(())
    }

    fn handle_init_event(&mut self, ev: &Event, now_ms: u64) -> Result<(), Error> {
        if self.state == HostState::InitPatchram {
            let action = {
                let loader = self.patchram.as_mut().ok_or(Error::InvalidState)?;
                match loader.on_event(ev, now_ms) {
                    Ok(a) => a,
                    Err(e) => {
                        self.state = HostState::Failed(e);
                        return Err(e);
                    }
                }
            };
            return self.apply_patchram_action(action, now_ms);
        }

        let Event::CommandComplete {
            opcode,
            return_params,
            ..
        } = ev
        else {
            return Ok(());
        };

        let check_status = |params: &[u8]| -> Result<(), Error> {
            let s = *params.first().ok_or(Error::BufferTooShort)?;
            if s == hci::status::SUCCESS {
                Ok(())
            } else {
                Err(Error::HciStatus(s))
            }
        };

        match self.state {
            HostState::InitReset if *opcode == hci::op::RESET => {
                if let Err(e) = check_status(return_params) {
                    self.fail_init(e);
                    return Err(e);
                }
                if let Some(loader) = self.patchram.as_mut() {
                    let first = loader.start(now_ms)?;
                    self.state = HostState::InitPatchram;
                    self.init_deadline_ms = None;
                    self.queue_command(first)?;
                } else {
                    self.start_post_patchram(now_ms)?;
                }
            }
            HostState::InitBaudrate if *opcode == hcd::vendor_op::UPDATE_BAUDRATE => {
                if let Err(e) = check_status(return_params) {
                    self.fail_init(e);
                    return Err(e);
                }
                if let Some(baud) = self.cfg.target_baudrate {
                    self.push_event(HostEvent::BaudrateUpdated(baud));
                }
                self.enter_init_step(
                    HostState::InitReadVersion,
                    Command::ReadLocalVersion,
                    now_ms,
                )?;
            }
            HostState::InitReadVersion if *opcode == hci::op::READ_LOCAL_VERSION => {
                let ver = match LocalVersion::parse(return_params) {
                    Ok(v) if v.status == hci::status::SUCCESS => v,
                    Ok(v) => {
                        self.fail_init(Error::HciStatus(v.status));
                        return Err(Error::HciStatus(v.status));
                    }
                    Err(e) => {
                        self.fail_init(e);
                        return Err(e);
                    }
                };
                self.local_version = Some(ver);
                self.enter_init_step(HostState::InitReadBdAddr, Command::ReadBdAddr, now_ms)?;
            }
            HostState::InitReadBdAddr if *opcode == hci::op::READ_BD_ADDR => {
                let addr = match hci::parse_read_bd_addr(return_params) {
                    Ok((hci::status::SUCCESS, a)) => a,
                    Ok((s, _)) => {
                        self.fail_init(Error::HciStatus(s));
                        return Err(Error::HciStatus(s));
                    }
                    Err(e) => {
                        self.fail_init(e);
                        return Err(e);
                    }
                };
                self.local_addr = Some(addr);
                self.enter_init_step(
                    HostState::InitReadBufferSize,
                    Command::ReadBufferSize,
                    now_ms,
                )?;
            }
            HostState::InitReadBufferSize if *opcode == hci::op::READ_BUFFER_SIZE => {
                let bs = match BufferSize::parse(return_params) {
                    Ok(b) if b.status == hci::status::SUCCESS => b,
                    Ok(b) => {
                        self.fail_init(Error::HciStatus(b.status));
                        return Err(Error::HciStatus(b.status));
                    }
                    Err(e) => {
                        self.fail_init(e);
                        return Err(e);
                    }
                };
                if bs.acl_data_packet_len == 0 || bs.total_num_acl_packets == 0 {
                    self.fail_init(Error::InvalidFormat);
                    return Err(Error::InvalidFormat);
                }
                self.buffer_size = Some(bs);
                self.acl_mtu = bs.acl_data_packet_len;
                self.acl_total_credits = bs.total_num_acl_packets;
                self.acl_credits = bs.total_num_acl_packets;
                self.enter_init_step(
                    HostState::InitSetEventMask,
                    Command::SetEventMask {
                        mask: self.cfg.event_mask,
                    },
                    now_ms,
                )?;
            }
            HostState::InitSetEventMask if *opcode == hci::op::SET_EVENT_MASK => {
                if let Err(e) = check_status(return_params) {
                    self.fail_init(e);
                    return Err(e);
                }
                if self.cfg.enable_ssp {
                    self.enter_init_step(
                        HostState::InitWriteSspMode,
                        Command::WriteSimplePairingMode { enabled: true },
                        now_ms,
                    )?;
                } else {
                    self.finish_init();
                }
            }
            HostState::InitWriteSspMode if *opcode == hci::op::WRITE_SIMPLE_PAIRING_MODE => {
                if let Err(e) = check_status(return_params) {
                    self.fail_init(e);
                    return Err(e);
                }
                self.finish_init();
            }
            HostState::Failed(e) => return Err(e),
            _ => {}
        }

        Ok(())
    }

    fn apply_patchram_action(&mut self, action: PatchramAction, now_ms: u64) -> Result<(), Error> {
        match action {
            PatchramAction::None | PatchramAction::WaitUntil(_) => Ok(()),
            PatchramAction::SendCommand(cmd) => self.queue_command(cmd),
            PatchramAction::Done => {
                self.patchram = None;
                self.start_post_patchram(now_ms)
            }
        }
    }

    fn start_post_patchram(&mut self, now_ms: u64) -> Result<(), Error> {
        if let Some(baud) = self.cfg.target_baudrate {
            let cmd = hcd::encode_update_baudrate(baud)?;
            self.enter_init_step(HostState::InitBaudrate, cmd, now_ms)
        } else {
            self.enter_init_step(
                HostState::InitReadVersion,
                Command::ReadLocalVersion,
                now_ms,
            )
        }
    }

    fn enter_init_step(
        &mut self,
        next: HostState,
        cmd: Command,
        now_ms: u64,
    ) -> Result<(), Error> {
        self.state = next;
        self.init_deadline_ms = Some(now_ms.saturating_add(self.cfg.init_cmd_timeout_ms));
        self.queue_command(cmd)
    }

    fn finish_init(&mut self) {
        self.state = HostState::Ready;
        self.init_deadline_ms = None;
        if let (Some(version), Some(bd_addr), Some(buffer_size)) =
            (self.local_version, self.local_addr, self.buffer_size)
        {
            self.push_event(HostEvent::Ready {
                version,
                bd_addr,
                buffer_size,
            });
        }
    }

    fn fail_init(&mut self, err: Error) {
        self.state = HostState::Failed(err);
        self.init_deadline_ms = None;
    }
}
