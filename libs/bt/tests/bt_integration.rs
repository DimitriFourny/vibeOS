//! Comprehensive host-side test suite for `vibe-bt`.
//!
//! Every golden wire byte vector cites its exact Bluetooth Core Specification v5.4
//! (or Bluetooth HID Profile v1.1.1 / USB HID 1.11) volume, part, and section.

use vibe_bt::h4::{self, H4Decoder, PacketType};
use vibe_bt::hcd::{
    BcmModule, PatchramAction, PatchramConfig, PatchramLoader, PatchramState,
    encode_update_baudrate, parse_hcd, select_hcd_filename, vendor_op,
};
use vibe_bt::hci::{
    AuthRequirements, BufferSize, Command, CompletedPacketsEntry, ConnectionRole,
    DEFAULT_EVENT_MASK, Event, GIAC_LAP, IoCapability, LeMetaEvent, LeScanType, LocalVersion,
    ScanEnable, evt, op, status,
};
use vibe_bt::hid::{
    self, EvdevEvent, HandshakeResult, HidBootDecoder, HidEvent, HidProtocol, decode_handshake,
    encode_set_protocol, evdev, hid_usage_to_evdev, to_evdev_batch,
};
use vibe_bt::host::{AclPacket, Host, HostConfig, HostEvent, HostState};
use vibe_bt::l2cap::{
    AclReassembler, ChannelState, ConfigOption, L2capEvent, L2capManager, SignalCommand,
    cfg_result, cid, conn_result, fragment_pdu, info_result, info_type, pb, psm,
};
use vibe_bt::pairing::{LinkKeyRecord, LinkKeyStore, MemoryLinkKeyStore, PairingMode, PairingNotice};
use vibe_bt::{BdAddr, Error};

/// Helper: wraps an HCI event packet `[code, len, params...]` in an H4 Event frame (`0x04`).
fn h4_event(code: u8, params: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(2 + params.len());
    pkt.push(code);
    pkt.push(params.len() as u8);
    pkt.extend_from_slice(params);
    h4::frame_bytes(PacketType::Event, &pkt).unwrap()
}

/// Helper: builds an H4 `Command_Complete` event (`0x0E`, Vol 4, Part E, Sec 7.7.14).
fn h4_cmd_complete(opcode: u16, ret: &[u8]) -> Vec<u8> {
    let mut params = Vec::with_capacity(3 + ret.len());
    params.push(1); // Num_HCI_Command_Packets = 1
    params.extend_from_slice(&opcode.to_le_bytes());
    params.extend_from_slice(ret);
    h4_event(evt::COMMAND_COMPLETE, &params)
}

/// Helper: builds a synthetic `.hcd` image with `n` Write_RAM records and 1 Launch_RAM record.
fn synthetic_hcd(write_count: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..write_count {
        let addr = 0x0020_0000u32 + (i as u32) * 4;
        out.extend_from_slice(&vendor_op::WRITE_RAM.to_le_bytes());
        out.push(8); // 4-byte addr + 4-byte payload
        out.extend_from_slice(&addr.to_le_bytes());
        out.extend_from_slice(&[0xAA, 0xBB, 0xCC, i as u8]);
    }
    out.extend_from_slice(&vendor_op::LAUNCH_RAM.to_le_bytes());
    out.push(4);
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out
}

// ================================================================================================
// 1. H4 Framing & Streaming Resynchronization (Core Spec v5.4, Vol 4, Part A, Sec 2)
// ================================================================================================

#[test]
fn h4_streaming_and_resync_on_garbage() {
    // Vol 4, Part A, Sec 2: 0x04 = Event, 0x0E = Command_Complete, len = 4, num=1, op=0x0C03, status=0x00
    let valid_ev = h4_cmd_complete(op::RESET, &[status::SUCCESS]);
    assert_eq!(valid_ev, vec![0x04, 0x0E, 0x04, 0x01, 0x03, 0x0C, 0x00]);

    // Prefix with unknown garbage bytes AND a bogus ACL indicator (0x02) declaring length 0xFFFF (> 256)
    // followed immediately by the valid Command_Complete event.
    let mut stream = Vec::new();
    stream.extend_from_slice(&[0x00, 0xFF, 0x77]); // unknown indicator bytes
    stream.extend_from_slice(&[0x02, 0x40, 0x20, 0xFF, 0xFF]); // bogus ACL header len=65535 > max
    stream.extend_from_slice(&valid_ev);

    let mut dec = H4Decoder::new(256);
    // Feed one byte at a time to exercise streaming across every state boundary.
    for &b in &stream {
        dec.push(&[b]);
    }

    let frame = dec.next_frame().expect("should resync and decode valid event");
    assert_eq!(frame.packet_type, PacketType::Event);
    assert_eq!(frame.payload, vec![0x0E, 0x04, 0x01, 0x03, 0x0C, 0x00]);
    assert!(dec.next_frame().is_none());

    let st = dec.stats();
    assert_eq!(st.length_errors, 1);
    assert!(st.dropped_bytes >= 4);
}

#[test]
fn h4_resync_when_valid_event_starts_inside_bogus_acl_header() {
    // Suppose noise starts with 0x02, then 0x04 0x0E 0x04 0x01 (so ACL len = 0x0104 = 260 > max 64).
    // Replaying the 4 header bytes must immediately recognize 0x04 as the real Event start!
    let valid_ev = h4_cmd_complete(op::RESET, &[status::SUCCESS]);
    let mut stream = vec![0x02];
    stream.extend_from_slice(&valid_ev);

    let mut dec = H4Decoder::new(64);
    dec.push(&stream);
    let frame = dec.next_frame().expect("replay should recover embedded event");
    assert_eq!(frame.packet_type, PacketType::Event);
    assert_eq!(frame.payload, &valid_ev[1..]);
    assert_eq!(dec.stats().length_errors, 1);
}

// ================================================================================================
// 2. Golden HCI Command Encoders (Core Spec v5.4, Vol 4, Part E, Sec 7)
// ================================================================================================

#[test]
fn hci_command_golden_bytes() {
    // Vol 4, Part E, Sec 7.3.2: HCI_Reset (OGF 0x03, OCF 0x0003 -> 0x0C03)
    assert_eq!(Command::Reset.encode().unwrap(), vec![0x03, 0x0C, 0x00]);

    // Vol 4, Part E, Sec 7.4.1: HCI_Read_Local_Version_Information (0x1001)
    assert_eq!(
        Command::ReadLocalVersion.encode().unwrap(),
        vec![0x01, 0x10, 0x00]
    );

    // Vol 4, Part E, Sec 7.4.5: HCI_Read_Buffer_Size (0x1005)
    assert_eq!(
        Command::ReadBufferSize.encode().unwrap(),
        vec![0x05, 0x10, 0x00]
    );

    // Vol 4, Part E, Sec 7.4.6: HCI_Read_BD_ADDR (0x1009)
    assert_eq!(Command::ReadBdAddr.encode().unwrap(), vec![0x09, 0x10, 0x00]);

    // Vol 4, Part E, Sec 7.3.1: HCI_Set_Event_Mask (0x0C01)
    assert_eq!(
        Command::SetEventMask {
            mask: 0x0000_1FFF_FFFF_FFFF
        }
        .encode()
        .unwrap(),
        vec![0x01, 0x0C, 0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x1F, 0x00, 0x00]
    );

    // Vol 4, Part E, Sec 7.3.18: HCI_Write_Scan_Enable (0x0C1A)
    assert_eq!(
        Command::WriteScanEnable {
            scan_enable: ScanEnable::InquiryAndPage
        }
        .encode()
        .unwrap(),
        vec![0x1A, 0x0C, 0x01, 0x03]
    );

    // Vol 4, Part E, Sec 7.3.59: HCI_Write_Simple_Pairing_Mode (0x0C56)
    assert_eq!(
        Command::WriteSimplePairingMode { enabled: true }
            .encode()
            .unwrap(),
        vec![0x56, 0x0C, 0x01, 0x01]
    );

    // Vol 4, Part E, Sec 7.1.1: HCI_Inquiry (0x0401) with GIAC 0x9E8B33, len=8 (10.24s), unlimited
    assert_eq!(
        Command::Inquiry {
            lap: GIAC_LAP,
            inquiry_length: 0x08,
            num_responses: 0x00,
        }
        .encode()
        .unwrap(),
        vec![0x01, 0x04, 0x05, 0x33, 0x8B, 0x9E, 0x08, 0x00]
    );
    assert_eq!(
        Command::Inquiry {
            lap: GIAC_LAP,
            inquiry_length: 0x31,
            num_responses: 0,
        }
        .encode(),
        Err(Error::OutOfRange)
    );

    // Vol 4, Part E, Sec 7.1.2: HCI_Inquiry_Cancel (0x0402)
    assert_eq!(
        Command::InquiryCancel.encode().unwrap(),
        vec![0x02, 0x04, 0x00]
    );

    // Vol 4, Part E, Sec 7.1.5: HCI_Create_Connection (0x0405)
    let peer = BdAddr::from_le_bytes([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
    assert_eq!(
        Command::CreateConnection {
            bd_addr: peer,
            packet_type: 0xCC18,
            page_scan_repetition_mode: 0x01,
            clock_offset: 0x1234,
            allow_role_switch: true,
        }
        .encode()
        .unwrap(),
        vec![
            0x05, 0x04, 0x0D, // opcode + len=13
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, // BD_ADDR
            0x18, 0xCC, // Packet_Type
            0x01, // Page_Scan_Repetition_Mode
            0x00, // Reserved
            0x34, 0x12, // Clock_Offset
            0x01, // Allow_Role_Switch
        ]
    );

    // Vol 4, Part E, Sec 7.1.6: HCI_Disconnect (0x0406)
    assert_eq!(
        Command::Disconnect {
            handle: 0x0040,
            reason: status::REMOTE_USER_TERMINATED,
        }
        .encode()
        .unwrap(),
        vec![0x06, 0x04, 0x03, 0x40, 0x00, 0x13]
    );

    // Vol 4, Part E, Sec 7.1.8: HCI_Accept_Connection_Request (0x0409)
    assert_eq!(
        Command::AcceptConnectionRequest {
            bd_addr: peer,
            role: ConnectionRole::Central,
        }
        .encode()
        .unwrap(),
        vec![0x09, 0x04, 0x07, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x00]
    );

    // Vol 4, Part E, Sec 7.1.19: HCI_Remote_Name_Request (0x0419)
    assert_eq!(
        Command::RemoteNameRequest {
            bd_addr: peer,
            page_scan_repetition_mode: 0x02,
            clock_offset: 0x80AB,
        }
        .encode()
        .unwrap(),
        vec![
            0x19, 0x04, 0x0A, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x02, 0x00, 0xAB, 0x80
        ]
    );

    // Vol 4, Part E, Sec 7.8.10: HCI_LE_Set_Scan_Parameters (0x200B)
    assert_eq!(
        Command::LeSetScanParameters {
            scan_type: LeScanType::Active,
            scan_interval: 0x0010,
            scan_window: 0x0010,
            own_address_type: 0x00,
            scanning_filter_policy: 0x00,
        }
        .encode()
        .unwrap(),
        vec![0x0B, 0x20, 0x07, 0x01, 0x10, 0x00, 0x10, 0x00, 0x00, 0x00]
    );

    // Vol 4, Part E, Sec 7.8.11: HCI_LE_Set_Scan_Enable (0x200C)
    assert_eq!(
        Command::LeSetScanEnable {
            enable: true,
            filter_duplicates: true,
        }
        .encode()
        .unwrap(),
        vec![0x0C, 0x20, 0x02, 0x01, 0x01]
    );

    // Vol 4, Part E, Sec 7.1.29: HCI_IO_Capability_Request_Reply (0x042B)
    assert_eq!(
        Command::IoCapabilityRequestReply {
            bd_addr: peer,
            io_capability: IoCapability::NoInputNoOutput,
            oob_data_present: false,
            auth_requirements: AuthRequirements::GeneralBondingNoMitm,
        }
        .encode()
        .unwrap(),
        vec![
            0x2B, 0x04, 0x09, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x03, 0x00, 0x04
        ]
    );

    // Vol 4, Part E, Sec 7.1.30: HCI_User_Confirmation_Request_Reply (0x042C)
    assert_eq!(
        Command::UserConfirmationRequestReply { bd_addr: peer }
            .encode()
            .unwrap(),
        vec![0x2C, 0x04, 0x06, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
    );

    // Broadcom vendor Update_Baudrate (0xFC18) -> 3,000,000 bps = 0x002DC6C0
    assert_eq!(
        encode_update_baudrate(3_000_000).unwrap().encode().unwrap(),
        vec![0x18, 0xFC, 0x06, 0x00, 0x00, 0xC0, 0xC6, 0x2D, 0x00]
    );
    assert_eq!(encode_update_baudrate(0), Err(Error::OutOfRange));
}

// ================================================================================================
// 3. Golden HCI Event Decoders (Core Spec v5.4, Vol 4, Part E, Sec 7.7)
// ================================================================================================

#[test]
fn hci_event_golden_decoders() {
    let addr = BdAddr::from_le_bytes([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);

    // Vol 4, Part E, Sec 7.7.14 + Sec 7.4.1: Command_Complete for Read_Local_Version
    let ev = Event::decode(&[
        0x0E, 0x0C, 0x01, 0x01, 0x10, 0x00, 0x08, 0x34, 0x12, 0x08, 0x0F, 0x00, 0x78, 0x56,
    ])
    .unwrap();
    match ev {
        Event::CommandComplete {
            num_hci_command_packets,
            opcode,
            return_params,
        } => {
            assert_eq!(num_hci_command_packets, 1);
            assert_eq!(opcode, op::READ_LOCAL_VERSION);
            let v = LocalVersion::parse(&return_params).unwrap();
            assert_eq!(v.company_id, 0x000F); // Broadcom
            assert_eq!(v.hci_version, 0x08);
            assert_eq!(v.hci_subversion, 0x1234);
            assert_eq!(v.lmp_subversion, 0x5678);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // Vol 4, Part E, Sec 7.7.15: Command_Status (0x0F)
    let ev = Event::decode(&[0x0F, 0x04, 0x00, 0x01, 0x01, 0x04]).unwrap();
    assert_eq!(
        ev,
        Event::CommandStatus {
            status: 0x00,
            num_hci_command_packets: 1,
            opcode: op::INQUIRY,
        }
    );

    // Vol 4, Part E, Sec 7.7.2 & Sec 5.2: Inquiry_Result (0x02), 2 interleaved responses (1 + 2*14 = 29 bytes)
    let mut inq = vec![0x02, 29, 0x02];
    inq.extend_from_slice(&[
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x01, 0x00, 0x00, 0x40, 0x05, 0x00, 0x10, 0x00,
    ]);
    inq.extend_from_slice(&[
        0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x02, 0x00, 0x00, 0x80, 0x05, 0x00, 0x20, 0x80,
    ]);
    let Event::InquiryResult(entries) = Event::decode(&inq).unwrap() else {
        panic!("expected InquiryResult");
    };
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].class_of_device, [0x40, 0x05, 0x00]); // HID keyboard CoD
    assert_eq!(entries[1].bd_addr, addr);
    assert_eq!(entries[1].clock_offset, 0x8020);

    // Vol 4, Part E, Sec 7.7.33: Inquiry_Result_with_RSSI (0x22), 1 entry (1 + 14 = 15 bytes)
    let rssi_pkt = [
        0x22, 15, 0x01, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01, 0x00, 0x40, 0x05, 0x00, 0x34,
        0x12, 0xC4, // -60 dBm
    ];
    let Event::InquiryResultWithRssi(rssi) = Event::decode(&rssi_pkt).unwrap() else {
        panic!("expected InquiryResultWithRssi");
    };
    assert_eq!(rssi.len(), 1);
    assert_eq!(rssi[0].rssi, -60);
    assert_eq!(rssi[0].clock_offset, 0x1234);

    // Vol 4, Part E, Sec 7.7.38: Extended_Inquiry_Result (0x2F), 255-byte payload
    let mut eir = vec![0x2F, 255, 0x01];
    eir.extend_from_slice(&addr.to_le_bytes());
    eir.extend_from_slice(&[0x01, 0x00, 0x40, 0x05, 0x00, 0x11, 0x22, 0xD0]); // -48 dBm
    let mut eir_data = [0u8; 240];
    eir_data[..6].copy_from_slice(&[0x05, 0x09, b'K', b'B', b'D', b'1']);
    eir.extend_from_slice(&eir_data);
    let Event::ExtendedInquiryResult(ext) = Event::decode(&eir).unwrap() else {
        panic!("expected ExtendedInquiryResult");
    };
    assert_eq!(ext.bd_addr, addr);
    assert_eq!(ext.rssi, -48);
    assert_eq!(&ext.eir_data[..6], &[0x05, 0x09, b'K', b'B', b'D', b'1']);

    // Vol 4, Part E, Sec 7.7.19: Number_Of_Completed_Packets (0x13) with 2 handles
    let nocp = Event::decode(&[0x13, 0x09, 0x02, 0x40, 0x00, 0x03, 0x00, 0x41, 0x00, 0x01, 0x00])
        .unwrap();
    assert_eq!(
        nocp,
        Event::NumberOfCompletedPackets(vec![
            CompletedPacketsEntry {
                handle: 0x0040,
                count: 3
            },
            CompletedPacketsEntry {
                handle: 0x0041,
                count: 1
            },
        ])
    );

    // Vol 4, Part E, Sec 7.7.7: Remote_Name_Request_Complete (0x07), 255-byte payload
    let mut rnr = vec![0x07, 255, 0x00];
    rnr.extend_from_slice(&addr.to_le_bytes());
    let mut name_buf = [0u8; 248];
    name_buf[..8].copy_from_slice(b"MagicKbd");
    rnr.extend_from_slice(&name_buf);
    assert_eq!(
        Event::decode(&rnr).unwrap(),
        Event::RemoteNameRequestComplete {
            status: 0,
            bd_addr: addr,
            name: b"MagicKbd".to_vec(),
        }
    );

    // Vol 4, Part E, Sec 7.7.65.2: LE Meta Advertising Report (0x3E, subevent 0x02)
    let adv_pkt = [
        0x3E, 15, // Event=LE_Meta, len=15
        0x02, // Subevent=LE_Advertising_Report
        0x01, // Num_Reports=1
        0x00, // Event_Type=ADV_IND
        0x01, // Address_Type=Random
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, // Address
        0x03, // Length_Data=3
        0x02, 0x01, 0x06, // AD Flags
        0xBA, // RSSI = -70 dBm
    ];
    let Event::LeMeta(LeMetaEvent::AdvertisingReport(reports)) = Event::decode(&adv_pkt).unwrap()
    else {
        panic!("expected LE Advertising Report");
    };
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].data, vec![0x02, 0x01, 0x06]);
    assert_eq!(reports[0].rssi, -70);

    // Vol 4, Part E, Sec 7.7.40 & 7.7.42: IO_Capability_Request (0x31) & User_Confirmation_Request (0x33)
    let mut ioc = vec![0x31, 0x06];
    ioc.extend_from_slice(&addr.to_le_bytes());
    assert_eq!(
        Event::decode(&ioc).unwrap(),
        Event::IoCapabilityRequest { bd_addr: addr }
    );

    let mut ucr = vec![0x33, 0x0A];
    ucr.extend_from_slice(&addr.to_le_bytes());
    ucr.extend_from_slice(&123_456u32.to_le_bytes());
    assert_eq!(
        Event::decode(&ucr).unwrap(),
        Event::UserConfirmationRequest {
            bd_addr: addr,
            numeric_value: 123_456,
        }
    );
}

// ================================================================================================
// 4. Broadcom PatchRAM State Machine & Module Picker
// ================================================================================================

#[test]
fn hcd_module_picker_and_truncation_checks() {
    assert_eq!(select_hcd_filename("MUR").unwrap(), "BCM.apple,n61-MUR.hcd");
    assert_eq!(select_hcd_filename("tdk").unwrap(), "BCM.apple,n61-TDK.hcd");
    assert_eq!(select_hcd_filename(" USI ").unwrap(), "BCM.apple,n61-USI.hcd");
    assert_eq!(BcmModule::from_name("MUR").unwrap(), BcmModule::Mur);
    assert_eq!(select_hcd_filename("XYZ"), Err(Error::NotFound));

    // Empty .hcd rejected
    assert_eq!(parse_hcd(&[]), Err(Error::BufferTooShort));

    // Truncated header (only 2 bytes)
    assert_eq!(parse_hcd(&[0x4C, 0xFC]), Err(Error::BufferTooShort));

    // Truncated payload (declares 8 bytes, only 4 present)
    assert_eq!(
        parse_hcd(&[0x4C, 0xFC, 0x08, 0x00, 0x00, 0x20, 0x00]),
        Err(Error::InvalidLength)
    );

    // Write_RAM with fewer than 4 address bytes rejected
    assert_eq!(
        parse_hcd(&[0x4C, 0xFC, 0x02, 0x00, 0x00]),
        Err(Error::InvalidLength)
    );
}

#[test]
fn patchram_happy_path_and_timeout() {
    let image = synthetic_hcd(3);
    let cfg = PatchramConfig {
        minidriver_settle_ms: 50,
        launch_settle_ms: 250,
        cmd_timeout_ms: 1000,
    };

    // Happy path
    let mut loader = PatchramLoader::with_config(&image, cfg).unwrap();
    assert_eq!(loader.total_records(), 4);

    let first = loader.start(100).unwrap();
    assert_eq!(first.opcode(), vendor_op::DOWNLOAD_MINIDRIVER);
    assert_eq!(loader.state(), PatchramState::WaitMinidriver);

    // Ack Download_Minidriver -> settle wait until t=160
    let cc_mini = Event::CommandComplete {
        num_hci_command_packets: 1,
        opcode: vendor_op::DOWNLOAD_MINIDRIVER,
        return_params: vec![status::SUCCESS],
    };
    assert_eq!(
        loader.on_event(&cc_mini, 110).unwrap(),
        PatchramAction::WaitUntil(160)
    );
    assert_eq!(loader.tick(159).unwrap(), PatchramAction::None);

    // At t=160, emit Write_RAM #0
    let PatchramAction::SendCommand(mut cmd) = loader.tick(160).unwrap() else {
        panic!("expected first Write_RAM");
    };
    assert_eq!(cmd.opcode(), vendor_op::WRITE_RAM);

    // Stream Write_RAM #0, #1, #2 -> Launch_RAM
    for expected_next in [
        vendor_op::WRITE_RAM,
        vendor_op::WRITE_RAM,
        vendor_op::LAUNCH_RAM,
    ] {
        let cc = Event::CommandComplete {
            num_hci_command_packets: 1,
            opcode: cmd.opcode(),
            return_params: vec![status::SUCCESS],
        };
        let PatchramAction::SendCommand(next_cmd) = loader.on_event(&cc, 200).unwrap() else {
            panic!("expected next record");
        };
        assert_eq!(next_cmd.opcode(), expected_next);
        cmd = next_cmd;
    }

    // Ack Launch_RAM -> wait 250 ms settle delay
    let cc_launch = Event::CommandComplete {
        num_hci_command_packets: 1,
        opcode: vendor_op::LAUNCH_RAM,
        return_params: vec![status::SUCCESS],
    };
    assert_eq!(
        loader.on_event(&cc_launch, 300).unwrap(),
        PatchramAction::WaitUntil(550)
    );
    assert_eq!(loader.tick(549).unwrap(), PatchramAction::None);

    // At t=550, emit post-patch HCI Reset
    assert_eq!(
        loader.tick(550).unwrap(),
        PatchramAction::SendCommand(Command::Reset)
    );
    let cc_reset = Event::CommandComplete {
        num_hci_command_packets: 1,
        opcode: op::RESET,
        return_params: vec![status::SUCCESS],
    };
    assert_eq!(loader.on_event(&cc_reset, 560).unwrap(), PatchramAction::Done);
    assert_eq!(loader.state(), PatchramState::Done);
    assert_eq!(loader.records_completed(), 4);

    // Timeout path: record without Command_Complete -> Error::Timeout
    let mut loader2 = PatchramLoader::with_config(&image, cfg).unwrap();
    let _ = loader2.start(0).unwrap();
    assert_eq!(
        loader2.on_event(&cc_mini, 10).unwrap(),
        PatchramAction::WaitUntil(60)
    );
    let PatchramAction::SendCommand(_) = loader2.tick(60).unwrap() else {
        panic!("expected Write_RAM");
    };
    // No Command_Complete arrives before t=1060
    assert_eq!(loader2.tick(1059).unwrap(), PatchramAction::None);
    assert_eq!(loader2.tick(1060), Err(Error::Timeout));
    assert_eq!(loader2.state(), PatchramState::Failed(Error::Timeout));
}

// ================================================================================================
// 5. L2CAP Reassembly Bad-Length Checks & Signaling Golden Vectors (Vol 3, Part A)
// ================================================================================================

#[test]
fn l2cap_reassembly_bounds_and_bad_lengths() {
    let mut r = AclReassembler::new(32);

    // 1. First fragment shorter than 4-byte L2CAP header
    assert_eq!(
        r.push(&AclPacket {
            handle: 0x0040,
            pb_flag: pb::FIRST_AUTO_FLUSH,
            bc_flag: 0,
            data: vec![0x04, 0x00, 0x01],
        }),
        Err(Error::BufferTooShort)
    );

    // 2. Declared L2CAP length exceeds max_sdu_len (33 > 32)
    assert_eq!(
        r.push(&AclPacket {
            handle: 0x0040,
            pb_flag: pb::FIRST_AUTO_FLUSH,
            bc_flag: 0,
            data: vec![33, 0x00, 0x40, 0x00, 0xAA, 0xBB],
        }),
        Err(Error::InvalidLength)
    );

    // 3. First fragment carries MORE payload bytes than declared L2CAP length (4 > 2)
    assert_eq!(
        r.push(&AclPacket {
            handle: 0x0040,
            pb_flag: pb::FIRST_AUTO_FLUSH,
            bc_flag: 0,
            data: vec![0x02, 0x00, 0x40, 0x00, 1, 2, 3, 4],
        }),
        Err(Error::InvalidLength)
    );

    // 4. Continuing fragment with no active first fragment
    assert_eq!(
        r.push(&AclPacket {
            handle: 0x0040,
            pb_flag: pb::CONTINUING,
            bc_flag: 0,
            data: vec![1, 2, 3],
        }),
        Err(Error::UnexpectedContinuation)
    );

    // 5. Continuing fragment overflows declared length (declared 6, 3 + 4 = 7)
    assert_eq!(
        r.push(&AclPacket {
            handle: 0x0040,
            pb_flag: pb::FIRST_AUTO_FLUSH,
            bc_flag: 0,
            data: vec![0x06, 0x00, 0x40, 0x00, 1, 2, 3],
        })
        .unwrap(),
        None
    );
    assert_eq!(
        r.push(&AclPacket {
            handle: 0x0040,
            pb_flag: pb::CONTINUING,
            bc_flag: 0,
            data: vec![4, 5, 6, 7],
        }),
        Err(Error::InvalidLength)
    );

    // 6. Clean fragmentation + reassembly round-trip across 3 ACL packets
    let payload: Vec<u8> = (0u8..20).collect();
    let frags = fragment_pdu(0x0040, 0x0041, &payload, 10).unwrap();
    assert_eq!(frags.len(), 3); // 24 bytes total -> 10 + 10 + 4
    assert_eq!(r.push(&frags[0]).unwrap(), None);
    assert_eq!(r.push(&frags[1]).unwrap(), None);
    let done = r.push(&frags[2]).unwrap().expect("complete PDU");
    assert_eq!(done.cid, 0x0041);
    assert_eq!(done.payload, payload);
}

#[test]
fn l2cap_signaling_golden_vectors() {
    // Vol 3, Part A, Sec 4.2: Connection_Request (code 0x02, id=1, len=4, PSM=0x0011 HID Ctrl, SCID=0x0040)
    let conn_req = SignalCommand::ConnectionRequest {
        identifier: 1,
        psm: psm::HID_CONTROL,
        source_cid: 0x0040,
    };
    let bytes = conn_req.encode().unwrap();
    assert_eq!(bytes, vec![0x02, 0x01, 0x04, 0x00, 0x11, 0x00, 0x40, 0x00]);
    assert_eq!(SignalCommand::decode_all(&bytes).unwrap(), vec![conn_req]);

    // Vol 3, Part A, Sec 4.4 & 5.1: Configuration_Request with MTU=672 (0x02A0)
    let cfg_req = SignalCommand::ConfigurationRequest {
        identifier: 2,
        dest_cid: 0x0041,
        flags: 0,
        options: vec![ConfigOption::Mtu(672)],
    };
    let bytes = cfg_req.encode().unwrap();
    assert_eq!(
        bytes,
        vec![0x04, 0x02, 0x08, 0x00, 0x41, 0x00, 0x00, 0x00, 0x01, 0x02, 0xA0, 0x02]
    );
    assert_eq!(SignalCommand::decode_all(&bytes).unwrap(), vec![cfg_req]);

    // Echo & Information automatic replies in L2capManager
    let mut mgr = L2capManager::default();
    let echo = SignalCommand::EchoRequest {
        identifier: 7,
        data: b"ping".to_vec(),
    };
    let echo_pkt = fragment_pdu(0x0040, cid::SIGNALING, &echo.encode().unwrap(), 64).unwrap();
    let (_, tx) = mgr.on_acl_packet(&echo_pkt[0], 64).unwrap();
    assert_eq!(tx.len(), 1);
    let mut r = AclReassembler::default();
    let rsp_pdu = r.push(&tx[0]).unwrap().unwrap();
    assert_eq!(
        SignalCommand::decode_all(&rsp_pdu.payload).unwrap(),
        vec![SignalCommand::EchoResponse {
            identifier: 7,
            data: b"ping".to_vec(),
        }]
    );

    let info = SignalCommand::InformationRequest {
        identifier: 8,
        info_type: info_type::EXTENDED_FEATURES,
    };
    let info_pkt = fragment_pdu(0x0040, cid::SIGNALING, &info.encode().unwrap(), 64).unwrap();
    let (_, tx) = mgr.on_acl_packet(&info_pkt[0], 64).unwrap();
    let rsp_pdu = r.push(&tx[0]).unwrap().unwrap();
    assert_eq!(
        SignalCommand::decode_all(&rsp_pdu.payload).unwrap(),
        vec![SignalCommand::InformationResponse {
            identifier: 8,
            info_type: info_type::EXTENDED_FEATURES,
            result: info_result::SUCCESS,
            data: 0u32.to_le_bytes().to_vec(),
        }]
    );
}

// ================================================================================================
// 6. Pairing (SSP Just Works, Numeric Comparison, LinkKeyStore) & ACL Flow Control
// ================================================================================================

#[test]
fn host_pairing_and_acl_flow_control() {
    let peer = BdAddr::from_be_bytes([0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);
    let mut store = MemoryLinkKeyStore::default();
    let mut host = Host::new(HostConfig {
        pairing_mode: PairingMode::NumericComparison,
        ..HostConfig::default()
    });

    // Bring up controller without PatchRAM (2 ACL buffers of 64 bytes each)
    host.power_on(None, 0).unwrap();
    let drain_tx_cmd = |h: &mut Host| -> Vec<u8> { h.take_tx() };

    assert_eq!(drain_tx_cmd(&mut host), vec![0x01, 0x03, 0x0C, 0x00]); // Reset
    host.feed_rx(&h4_cmd_complete(op::RESET, &[0]), 10, &mut store)
        .unwrap();
    assert_eq!(drain_tx_cmd(&mut host), vec![0x01, 0x01, 0x10, 0x00]); // ReadLocalVersion
    host.feed_rx(
        &h4_cmd_complete(
            op::READ_LOCAL_VERSION,
            &[0, 0x08, 0x01, 0x00, 0x08, 0x0F, 0x00, 0x02, 0x00],
        ),
        20,
        &mut store,
    )
    .unwrap();
    let _ = drain_tx_cmd(&mut host); // ReadBdAddr
    host.feed_rx(
        &h4_cmd_complete(op::READ_BD_ADDR, &[0, 1, 2, 3, 4, 5, 6]),
        30,
        &mut store,
    )
    .unwrap();
    let _ = drain_tx_cmd(&mut host); // ReadBufferSize
    host.feed_rx(
        &h4_cmd_complete(
            op::READ_BUFFER_SIZE,
            &[0, 64, 0, 0, 2, 0, 0, 0], // acl_mtu=64, total_acl=2
        ),
        40,
        &mut store,
    )
    .unwrap();
    let _ = drain_tx_cmd(&mut host); // SetEventMask
    host.feed_rx(&h4_cmd_complete(op::SET_EVENT_MASK, &[0]), 50, &mut store)
        .unwrap();
    let _ = drain_tx_cmd(&mut host); // WriteSimplePairingMode
    host.feed_rx(
        &h4_cmd_complete(op::WRITE_SIMPLE_PAIRING_MODE, &[0]),
        60,
        &mut store,
    )
    .unwrap();

    assert_eq!(host.state(), HostState::Ready);
    assert_eq!(host.acl_mtu(), 64);
    assert_eq!(host.acl_credits(), 2);
    assert!(matches!(host.next_event(), Some(HostEvent::Ready { .. })));

    // Simulate incoming Connection_Complete (handle 0x0040)
    let mut cc_params = vec![0x00, 0x40, 0x00];
    cc_params.extend_from_slice(&peer.to_le_bytes());
    cc_params.extend_from_slice(&[0x01, 0x00]);
    host.feed_rx(&h4_event(evt::CONNECTION_COMPLETE, &cc_params), 70, &mut store)
        .unwrap();
    assert_eq!(host.connections().len(), 1);

    // Numeric Comparison flow: IO_Capability_Request -> auto DisplayYesNo reply
    host.feed_rx(
        &h4_event(evt::IO_CAPABILITY_REQUEST, &peer.to_le_bytes()),
        80,
        &mut store,
    )
    .unwrap();
    let tx = host.take_tx();
    assert_eq!(tx[0], PacketType::Command as u8);
    assert_eq!(u16::from_le_bytes([tx[1], tx[2]]), op::IO_CAPABILITY_REQUEST_REPLY);
    assert_eq!(tx[10], IoCapability::DisplayYesNo as u8);
    host.feed_rx(
        &h4_cmd_complete(op::IO_CAPABILITY_REQUEST_REPLY, &[0]),
        85,
        &mut store,
    )
    .unwrap();

    // User_Confirmation_Request -> emits PairingNotice::ConfirmNumeric
    let mut ucr = peer.to_le_bytes().to_vec();
    ucr.extend_from_slice(&654_321u32.to_le_bytes());
    host.feed_rx(&h4_event(evt::USER_CONFIRMATION_REQUEST, &ucr), 90, &mut store)
        .unwrap();
    let mut saw_confirm = false;
    while let Some(ev) = host.next_event() {
        if ev
            == HostEvent::Pairing(PairingNotice::ConfirmNumeric {
                bd_addr: peer,
                numeric_value: 654_321,
            })
        {
            saw_confirm = true;
        }
    }
    assert!(saw_confirm);

    // Caller confirms -> sends User_Confirmation_Request_Reply
    host.confirm_numeric(peer, true).unwrap();
    let tx = host.take_tx();
    assert_eq!(
        u16::from_le_bytes([tx[1], tx[2]]),
        op::USER_CONFIRMATION_REQUEST_REPLY
    );
    host.feed_rx(
        &h4_cmd_complete(op::USER_CONFIRMATION_REQUEST_REPLY, &[0]),
        95,
        &mut store,
    )
    .unwrap();

    // Link_Key_Notification -> stored in LinkKeyStore
    let key = [0x42u8; 16];
    let mut lkn = peer.to_le_bytes().to_vec();
    lkn.extend_from_slice(&key);
    lkn.push(0x05); // Authenticated P-192
    host.feed_rx(&h4_event(evt::LINK_KEY_NOTIFICATION, &lkn), 100, &mut store)
        .unwrap();
    assert_eq!(
        store.get(&peer),
        Some(LinkKeyRecord {
            key,
            key_type: 0x05
        })
    );

    // Subsequent Link_Key_Request -> answered automatically from LinkKeyStore!
    host.feed_rx(
        &h4_event(evt::LINK_KEY_REQUEST, &peer.to_le_bytes()),
        105,
        &mut store,
    )
    .unwrap();
    let tx = host.take_tx();
    assert_eq!(u16::from_le_bytes([tx[1], tx[2]]), op::LINK_KEY_REQUEST_REPLY);
    assert_eq!(&tx[10..26], &key);

    // ACL flow control: 2 credits available; queue 3 packets -> 2 sent, 1 held
    for i in 0..3u8 {
        host.send_acl(AclPacket {
            handle: 0x0040,
            pb_flag: pb::FIRST_NON_FLUSH,
            bc_flag: 0,
            data: vec![0x01, 0x00, 0x40, 0x00, i],
        })
        .unwrap();
    }
    assert_eq!(host.acl_credits(), 0);
    assert_eq!(host.pending_acl_tx(), 1);
    let sent = host.take_tx();
    let mut dec = H4Decoder::default();
    dec.push(&sent);
    assert_eq!(dec.pending_frames(), 2);

    // Number_Of_Completed_Packets frees 1 credit -> 3rd packet flushes immediately
    host.feed_rx(
        &h4_event(evt::NUMBER_OF_COMPLETED_PACKETS, &[1, 0x40, 0x00, 1, 0]),
        110,
        &mut store,
    )
    .unwrap();
    assert_eq!(host.pending_acl_tx(), 0);
    assert_eq!(host.acl_credits(), 0);
    let sent2 = host.take_tx();
    let mut dec2 = H4Decoder::default();
    dec2.push(&sent2);
    assert_eq!(dec2.pending_frames(), 1);

    // Disconnection_Complete reclaims remaining 2 in-flight credits back to total (2)
    host.feed_rx(
        &h4_event(evt::DISCONNECTION_COMPLETE, &[0x00, 0x40, 0x00, 0x13]),
        120,
        &mut store,
    )
    .unwrap();
    assert!(host.connections().is_empty());
    assert_eq!(host.acl_credits(), 2);
}

// ================================================================================================
// 7. Scripted End-to-End Fake Keyboard & Mouse Session
// ================================================================================================

#[test]
fn scripted_fake_keyboard_and_mouse_session() {
    let kbd_addr = BdAddr::from_be_bytes([0xDC, 0x2C, 0x26, 0x01, 0x02, 0x03]);
    let conn_handle: u16 = 0x0040;
    let hcd_img = synthetic_hcd(2);
    let mut keys = MemoryLinkKeyStore::default();
    let mut host = Host::new(HostConfig {
        event_mask: DEFAULT_EVENT_MASK,
        enable_ssp: true,
        pairing_mode: PairingMode::JustWorks,
        patchram: PatchramConfig {
            minidriver_settle_ms: 10,
            launch_settle_ms: 20,
            cmd_timeout_ms: 1000,
        },
        ..HostConfig::default()
    });
    let mut l2cap = L2capManager::default();
    let mut hid_dec = HidBootDecoder::new();

    // Fake controller helper: decode outgoing H4 command frame and reply appropriately
    let mut now = 0u64;
    host.power_on(Some(&hcd_img), now).unwrap();
    let mut ctrl_rx = H4Decoder::default();

    // Drive power-on + PatchRAM to completion against the fake controller
    for _ in 0..32 {
        let tx = host.take_tx();
        if !tx.is_empty() {
            ctrl_rx.push(&tx);
            while let Some(frame) = ctrl_rx.next_frame() {
                assert_eq!(frame.packet_type, PacketType::Command);
                let cmd_op = u16::from_le_bytes([frame.payload[0], frame.payload[1]]);
                let rsp = match cmd_op {
                    op::READ_LOCAL_VERSION => h4_cmd_complete(
                        cmd_op,
                        &[0, 0x07, 0x0A, 0x00, 0x07, 0x0F, 0x00, 0x0B, 0x00],
                    ),
                    op::READ_BD_ADDR => {
                        h4_cmd_complete(cmd_op, &[0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66])
                    }
                    op::READ_BUFFER_SIZE => h4_cmd_complete(cmd_op, &[0, 0x00, 0x04, 0, 8, 0, 0, 0]),
                    _ => h4_cmd_complete(cmd_op, &[status::SUCCESS]),
                };
                now += 5;
                host.feed_rx(&rsp, now, &mut keys).unwrap();
            }
        } else if let Some(dl) = host.next_deadline() {
            // No outgoing command pending: advance monotonic clock to the settle deadline.
            now = dl;
            host.tick(now).unwrap();
        }
        if host.state() == HostState::Ready {
            break;
        }
    }
    assert_eq!(host.state(), HostState::Ready);
    assert_eq!(
        host.buffer_size(),
        Some(BufferSize {
            status: 0,
            acl_data_packet_len: 1024,
            sco_data_packet_len: 0,
            total_num_acl_packets: 8,
            total_num_sco_packets: 0,
        })
    );

    // Connect to the fake keyboard
    host.create_connection(kbd_addr, 0xCC18, 0x01, 0, true).unwrap();
    let _ = host.take_tx();
    host.feed_rx(
        &h4_event(evt::COMMAND_STATUS, &[0, 1, 0x05, 0x04]),
        now + 1,
        &mut keys,
    )
    .unwrap();
    let mut cc = vec![0x00, 0x40, 0x00];
    cc.extend_from_slice(&kbd_addr.to_le_bytes());
    cc.extend_from_slice(&[0x01, 0x01]);
    host.feed_rx(&h4_event(evt::CONNECTION_COMPLETE, &cc), now + 2, &mut keys)
        .unwrap();
    assert!(host.connection(conn_handle).is_some());

    // Helper: open an L2CAP channel with the fake remote keyboard accepting and configuring MTU
    let acl_mtu = host.acl_mtu() as usize;
    let open_hid_channel = |mgr: &mut L2capManager,
                            host: &mut Host,
                            keys: &mut MemoryLinkKeyStore,
                            target_psm: u16,
                            remote_cid: u16|
     -> u16 {
        let (local_cid, req_pkts) = mgr.open_channel(conn_handle, target_psm, acl_mtu).unwrap();
        for p in req_pkts {
            host.send_acl(p).unwrap();
        }
        // Extract signaling identifier sent by host
        let mut h4d = H4Decoder::default();
        h4d.push(&host.take_tx());
        let f = h4d.next_frame().unwrap();
        let acl = AclPacket::decode(&f.payload).unwrap();
        let mut r = AclReassembler::default();
        let pdu = r.push(&acl).unwrap().unwrap();
        let cmds = SignalCommand::decode_all(&pdu.payload).unwrap();
        let SignalCommand::ConnectionRequest { identifier, psm, .. } = cmds[0] else {
            panic!("expected ConnectionRequest");
        };
        assert_eq!(psm, target_psm);

        // Remote sends Connection_Response(Success) -> host replies with Configuration_Request
        let conn_rsp = SignalCommand::ConnectionResponse {
            identifier,
            dest_cid: remote_cid,
            source_cid: local_cid,
            result: conn_result::SUCCESS,
            status: 0,
        };
        let rsp_acl = fragment_pdu(conn_handle, cid::SIGNALING, &conn_rsp.encode().unwrap(), acl_mtu)
            .unwrap();
        let rsp_h4 = h4::frame_bytes(PacketType::Acl, &rsp_acl[0].encode().unwrap()).unwrap();
        host.feed_rx(&rsp_h4, now + 10, keys).unwrap();

        let mut cfg_req_id = 0u8;
        while let Some(ev) = host.next_event() {
            if let HostEvent::AclData(pkt) = ev {
                let (_, tx) = mgr.on_acl_packet(&pkt, acl_mtu).unwrap();
                assert_eq!(tx.len(), 1);
                let mut r2 = AclReassembler::default();
                let pdu2 = r2.push(&tx[0]).unwrap().unwrap();
                let cmds2 = SignalCommand::decode_all(&pdu2.payload).unwrap();
                if let SignalCommand::ConfigurationRequest { identifier, .. } = cmds2[0] {
                    cfg_req_id = identifier;
                }
            }
        }
        assert_ne!(cfg_req_id, 0);

        // Remote sends Configuration_Response(Success) + Configuration_Request(MTU=256)
        let mut combined = SignalCommand::ConfigurationResponse {
            identifier: cfg_req_id,
            source_cid: local_cid,
            flags: 0,
            result: cfg_result::SUCCESS,
            options: vec![ConfigOption::Mtu(672)],
        }
        .encode()
        .unwrap();
        SignalCommand::ConfigurationRequest {
            identifier: 99,
            dest_cid: local_cid,
            flags: 0,
            options: vec![ConfigOption::Mtu(256)],
        }
        .encode_into(&mut combined)
        .unwrap();

        let cfg_acl = fragment_pdu(conn_handle, cid::SIGNALING, &combined, acl_mtu).unwrap();
        let cfg_h4 = h4::frame_bytes(PacketType::Acl, &cfg_acl[0].encode().unwrap()).unwrap();
        host.feed_rx(&cfg_h4, now + 15, keys).unwrap();

        let mut opened = false;
        while let Some(ev) = host.next_event() {
            if let HostEvent::AclData(pkt) = ev {
                let (evs, _tx) = mgr.on_acl_packet(&pkt, acl_mtu).unwrap();
                for e in evs {
                    if let L2capEvent::ChannelOpened(ch) = e {
                        assert_eq!(ch.local_cid, local_cid);
                        assert_eq!(ch.remote_cid, remote_cid);
                        assert_eq!(ch.remote_mtu, 256);
                        assert_eq!(ch.state, ChannelState::Open);
                        opened = true;
                    }
                }
            }
        }
        assert!(opened);
        local_cid
    };

    // Open HID Control (PSM 17) and HID Interrupt (PSM 19)
    let ctrl_cid = open_hid_channel(&mut l2cap, &mut host, &mut keys, psm::HID_CONTROL, 0x0080);
    let intr_cid = open_hid_channel(&mut l2cap, &mut host, &mut keys, psm::HID_INTERRUPT, 0x0081);

    // Send SET_PROTOCOL(Boot) = [0x70] on HID Control channel (BT HID Profile v1.1.1, Sec 7.4.7)
    let set_boot = encode_set_protocol(HidProtocol::Boot);
    assert_eq!(set_boot, [0x70]);
    let tx_boot = l2cap.send_data(ctrl_cid, &set_boot, acl_mtu).unwrap();
    assert_eq!(tx_boot.len(), 1);
    host.send_acl(tx_boot[0].clone()).unwrap();
    let _ = host.take_tx();

    // Remote acknowledges with HANDSHAKE(Successful) = [0x00] on control channel
    let hs_acl = fragment_pdu(conn_handle, ctrl_cid, &[0x00], acl_mtu).unwrap();
    let (evs, _) = l2cap.on_acl_packet(&hs_acl[0], acl_mtu).unwrap();
    let L2capEvent::Data { payload, psm, .. } = &evs[0] else {
        panic!("expected control channel data");
    };
    assert_eq!(*psm, psm::HID_CONTROL);
    assert_eq!(decode_handshake(payload).unwrap(), HandshakeResult::Successful);

    // Remote sends Boot Keyboard reports over HID Interrupt channel:
    // Report 1: Left Shift (bit 1 = 0x02) + 'h' (HID usage 0x0B -> evdev 35)
    let rpt1 = [0xA1, 0x01, 0x02, 0x00, 0x0B, 0x00, 0x00, 0x00, 0x00, 0x00];
    let acl1 = fragment_pdu(conn_handle, intr_cid, &rpt1, acl_mtu).unwrap();
    let h4_1 = h4::frame_bytes(PacketType::Acl, &acl1[0].encode().unwrap()).unwrap();
    host.feed_rx(&h4_1, now + 20, &mut keys).unwrap();

    let mut typed = Vec::new();
    while let Some(ev) = host.next_event() {
        if let HostEvent::AclData(pkt) = ev {
            let (levs, _) = l2cap.on_acl_packet(&pkt, acl_mtu).unwrap();
            for le in levs {
                if let L2capEvent::Data {
                    psm: psm::HID_INTERRUPT,
                    payload,
                    ..
                } = le
                {
                    typed.extend(hid_dec.on_interrupt_payload(&payload).unwrap());
                }
            }
        }
    }
    assert_eq!(
        typed,
        vec![
            HidEvent::Key {
                code: evdev::KEY_LEFTSHIFT,
                pressed: true
            },
            HidEvent::Key {
                code: hid_usage_to_evdev(0x0B).unwrap(), // 35 ('h')
                pressed: true
            },
        ]
    );
    assert_eq!(hid_usage_to_evdev(0x0B), Some(35));

    // Report 2: ErrorRollOver ([0x01; 6]) must be ignored without releasing Shift or 'h'
    let rollover = [0xA1, 0x01, 0x02, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01];
    assert!(hid_dec.on_interrupt_payload(&rollover).unwrap().is_empty());

    // Report 3: Release Shift + 'h', press Enter (HID 0x28 -> evdev KEY_ENTER = 28)
    let rpt3 = [0xA1, 0x01, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00];
    let evs3 = hid_dec.on_interrupt_payload(&rpt3).unwrap();
    assert_eq!(
        evs3,
        vec![
            HidEvent::Key {
                code: evdev::KEY_LEFTSHIFT,
                pressed: false
            },
            HidEvent::Key {
                code: 35,
                pressed: false
            },
            HidEvent::Key {
                code: evdev::KEY_ENTER,
                pressed: true
            },
        ]
    );

    // Report 4: Boot Mouse report (ID 0x02): Left button down, dx=+12, dy=-5, wheel=+1
    let mouse_rpt = [0xA1, 0x02, 0x01, 12u8, (-5i8) as u8, 1u8];
    let mouse_evs = hid_dec.on_interrupt_payload(&mouse_rpt).unwrap();
    assert_eq!(
        mouse_evs,
        vec![
            HidEvent::Button {
                code: evdev::BTN_LEFT,
                pressed: true
            },
            HidEvent::RelMove { dx: 12, dy: -5 },
            HidEvent::Wheel(1),
        ]
    );
    let evdev_batch = to_evdev_batch(&mouse_evs);
    assert_eq!(
        evdev_batch,
        vec![
            EvdevEvent {
                ev_type: evdev::EV_KEY,
                code: evdev::BTN_LEFT,
                value: 1
            },
            EvdevEvent {
                ev_type: evdev::EV_REL,
                code: evdev::REL_X,
                value: 12
            },
            EvdevEvent {
                ev_type: evdev::EV_REL,
                code: evdev::REL_Y,
                value: -5
            },
            EvdevEvent {
                ev_type: evdev::EV_REL,
                code: evdev::REL_WHEEL,
                value: 1
            },
            EvdevEvent {
                ev_type: evdev::EV_SYN,
                code: evdev::SYN_REPORT,
                value: 0
            },
        ]
    );

    // Verify hid::encode_get_protocol helper
    assert_eq!(hid::encode_get_protocol(), [0x60]);
}

// ================================================================================================
// 8. Real iPhone 6 (n61) BCM4345B0 `.hcd` Patch Files (only when VIBE_BT_FW_DIR is set)
// ================================================================================================

#[test]
fn real_n61_hcd_files_when_env_set() {
    let Ok(fw_dir) = std::env::var("VIBE_BT_FW_DIR") else {
        // Firmware blobs are proprietary and never copied into the repository; skip when unset.
        return;
    };

    for module in ["MUR", "TDK", "USI"] {
        let filename = select_hcd_filename(module).unwrap();
        let path = std::path::Path::new(&fw_dir).join(filename);
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

        let records = parse_hcd(&bytes)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e:?}", path.display()));
        assert!(
            records.len() > 1,
            "{filename} should contain multiple PatchRAM records"
        );

        let (last, rest) = records.split_last().unwrap();
        for (idx, rec) in rest.iter().enumerate() {
            assert_eq!(
                rec.opcode,
                vendor_op::WRITE_RAM,
                "{filename} record {idx} expected Write_RAM (0xFC4C), got {:#06x}",
                rec.opcode
            );
            assert!(
                rec.params.len() >= 4,
                "{filename} record {idx} missing 4-byte address"
            );
        }
        assert_eq!(
            last.opcode,
            vendor_op::LAUNCH_RAM,
            "{filename} final record expected Launch_RAM (0xFC4E), got {:#06x}",
            last.opcode
        );

        // Also run the full PatchramLoader state machine against a fake controller for this file.
        let mut loader = PatchramLoader::with_config(
            &bytes,
            PatchramConfig {
                minidriver_settle_ms: 0,
                launch_settle_ms: 10,
                cmd_timeout_ms: 500,
            },
        )
        .unwrap();
        let mut cmd = loader.start(0).unwrap();
        let mut now = 0u64;
        loop {
            let cc = Event::CommandComplete {
                num_hci_command_packets: 1,
                opcode: cmd.opcode(),
                return_params: vec![status::SUCCESS],
            };
            now += 1;
            match loader.on_event(&cc, now).unwrap() {
                PatchramAction::SendCommand(next) => cmd = next,
                PatchramAction::WaitUntil(t) => {
                    now = t;
                    let PatchramAction::SendCommand(next) = loader.tick(now).unwrap() else {
                        panic!("expected post-launch HCI Reset");
                    };
                    cmd = next;
                }
                PatchramAction::Done => break,
                PatchramAction::None => panic!("unexpected None during PatchRAM download"),
            }
        }
        assert_eq!(loader.state(), PatchramState::Done);
        assert_eq!(loader.records_completed(), records.len());
    }
}
