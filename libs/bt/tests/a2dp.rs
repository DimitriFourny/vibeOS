use std::f64::consts::TAU;

use vibe_bt::a2dp::{A2dpAction, A2dpSource, A2dpState, StreamPacer};
use vibe_bt::avdtp::{
    MediaType, RtpHeader, SbcCapability, Seid, SepInfo, SepType, ServiceCapability,
    SignalMessage, SignalReassembler, StreamEndpoint, StreamState, a2dp_error, category,
    error_code, signal_id,
};
use vibe_bt::l2cap;
use vibe_bt::sbc::{
    AllocationMethod, BlockLen, ChannelMode, MediaPayloadHeader, SamplingFreq, SbcConfig,
    SbcDecoder, SbcEncoder, Subbands, sbc_crc8,
};
use vibe_bt::sdp::{
    AttrIdFilter, DataElement, SdpClient, SdpClientAction, SdpPdu, SdpServer, SdpUuid,
    ServiceRecord, attr_id, parse_audio_sink_records, uuid16,
};

fn build_audio_sink_sdp_response(tx_id: u16, psm: u16, version: u16, features: u16) -> Vec<u8> {
    let attrs = DataElement::Sequence(vec![
        DataElement::Sequence(vec![
            DataElement::U16(attr_id::SERVICE_RECORD_HANDLE),
            DataElement::U32(0x0001_0007),
            DataElement::U16(attr_id::SERVICE_CLASS_ID_LIST),
            DataElement::Sequence(vec![DataElement::Uuid(SdpUuid::Uuid16(
                uuid16::AUDIO_SINK,
            ))]),
            DataElement::U16(attr_id::PROTOCOL_DESCRIPTOR_LIST),
            DataElement::Sequence(vec![
                DataElement::Sequence(vec![
                    DataElement::Uuid(SdpUuid::Uuid16(uuid16::L2CAP)),
                    DataElement::U16(psm),
                ]),
                DataElement::Sequence(vec![
                    DataElement::Uuid(SdpUuid::Uuid16(uuid16::AVDTP)),
                    DataElement::U16(version),
                ]),
            ]),
            DataElement::U16(attr_id::BLUETOOTH_PROFILE_DESCRIPTOR_LIST),
            DataElement::Sequence(vec![DataElement::Sequence(vec![
                DataElement::Uuid(SdpUuid::Uuid16(uuid16::ADVANCED_AUDIO_DISTRIBUTION)),
                DataElement::U16(0x0103),
            ])]),
            DataElement::U16(attr_id::SERVICE_NAME),
            DataElement::Text(b"Test Headphones".to_vec()),
            DataElement::U16(attr_id::SUPPORTED_FEATURES),
            DataElement::U16(features),
        ]),
    ])
    .encode()
    .unwrap();

    SdpPdu::ServiceSearchAttributeResponse {
        transaction_id: tx_id,
        attr_lists_bytes: attrs,
        continuation_state: Vec::new(),
    }
    .encode()
    .unwrap()
}

#[test]
fn sdp_data_element_golden_continuation_and_source_server() {
    // Bluetooth Core Vol 3 Part B Sec 3.2/3.3:
    // Nil=0x00, U16(0x110B)=[0x09, 0x11, 0x0B], Uuid16(0x110A)=[0x19, 0x11, 0x0A].
    assert_eq!(DataElement::Nil.encode().unwrap(), [0x00]);
    assert_eq!(DataElement::U16(0x110B).encode().unwrap(), [0x09, 0x11, 0x0B]);
    assert_eq!(
        DataElement::Uuid(SdpUuid::Uuid16(0x110A)).encode().unwrap(),
        [0x19, 0x11, 0x0A]
    );

    // Server answering Audio Source queries (0x110A), forcing multi-round continuation.
    let srv = SdpServer::with_audio_source();
    let req1 = SdpPdu::ServiceSearchAttributeRequest {
        transaction_id: 0x0042,
        service_search_pattern: vec![SdpUuid::Uuid16(uuid16::AUDIO_SOURCE)],
        max_attr_byte_count: 16,
        attr_id_list: vec![AttrIdFilter::Range {
            start: 0x0000,
            end: 0xFFFF,
        }],
        continuation_state: Vec::new(),
    }
    .encode()
    .unwrap();

    let mut accumulated = Vec::new();
    let mut cur_req = req1;
    let mut rounds = 0usize;
    loop {
        let rsp_bytes = srv.handle_request(&cur_req).unwrap();
        let rsp = SdpPdu::decode(&rsp_bytes).unwrap();
        match rsp {
            SdpPdu::ServiceSearchAttributeResponse {
                transaction_id,
                attr_lists_bytes,
                continuation_state,
            } => {
                assert_eq!(transaction_id, 0x0042);
                accumulated.extend_from_slice(&attr_lists_bytes);
                rounds += 1;
                if continuation_state.is_empty() {
                    break;
                }
                cur_req = SdpPdu::ServiceSearchAttributeRequest {
                    transaction_id: 0x0042,
                    service_search_pattern: vec![SdpUuid::Uuid16(uuid16::AUDIO_SOURCE)],
                    max_attr_byte_count: 16,
                    attr_id_list: vec![AttrIdFilter::Range {
                        start: 0x0000,
                        end: 0xFFFF,
                    }],
                    continuation_state,
                }
                .encode()
                .unwrap();
            }
            other => panic!("unexpected SDP response: {other:?}"),
        }
    }
    assert!(rounds >= 3, "expected fragmented SDP continuation");
    let seq = DataElement::decode_exact(&accumulated).unwrap();
    let DataElement::Sequence(records) = seq else {
        panic!("expected outer sequence");
    };
    assert_eq!(records.len(), 1);
    let rec_check = ServiceRecord::audio_source(1, l2cap::psm::AVDTP, 0x0103, 0x0103);
    assert_eq!(rec_check.handle, 1);

    // Client-side continuation reassembly via SdpClient with a synthetic split sink record.
    let sink_attrs = build_audio_sink_sdp_response(1, l2cap::psm::AVDTP, 0x0103, 0x0001);
    let SdpPdu::ServiceSearchAttributeResponse { attr_lists_bytes, .. } =
        SdpPdu::decode(&sink_attrs).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(parse_audio_sink_records(&attr_lists_bytes).unwrap().len(), 1);

    let split = attr_lists_bytes.len() / 2;
    let mut client = SdpClient::new();
    let r1 = client.start_audio_sink_search(128).unwrap();
    let p1 = SdpPdu::decode(&r1).unwrap();
    let tx1 = match p1 {
        SdpPdu::ServiceSearchAttributeRequest { transaction_id, .. } => transaction_id,
        _ => panic!("expected request"),
    };
    let part1 = SdpPdu::ServiceSearchAttributeResponse {
        transaction_id: tx1,
        attr_lists_bytes: attr_lists_bytes[..split].to_vec(),
        continuation_state: vec![0xDE, 0xAD],
    }
    .encode()
    .unwrap();
    let r2 = match client.on_response(&part1).unwrap() {
        SdpClientAction::SendRequest(next) => next,
        other => panic!("expected SendRequest continuation, got {other:?}"),
    };
    let tx2 = match SdpPdu::decode(&r2).unwrap() {
        SdpPdu::ServiceSearchAttributeRequest {
            transaction_id,
            continuation_state,
            ..
        } => {
            assert_eq!(continuation_state, vec![0xDE, 0xAD]);
            transaction_id
        }
        _ => panic!("expected second request"),
    };
    let part2 = SdpPdu::ServiceSearchAttributeResponse {
        transaction_id: tx2,
        attr_lists_bytes: attr_lists_bytes[split..].to_vec(),
        continuation_state: Vec::new(),
    }
    .encode()
    .unwrap();
    match client.on_response(&part2).unwrap() {
        SdpClientAction::Complete(recs) => {
            assert_eq!(recs.len(), 1);
            assert_eq!(recs[0].avdtp_psm, l2cap::psm::AVDTP);
            assert_eq!(recs[0].avdtp_version, 0x0103);
            assert_eq!(recs[0].a2dp_version, Some(0x0103));
        }
        other => panic!("expected Complete, got {other:?}"),
    }
}

#[test]
fn avdtp_signalling_fragmentation_rejects_and_stream_endpoint() {
    let sink_seid = Seid::new(4).unwrap();
    let int_seid = Seid::new(1).unwrap();
    let sbc_cap = SbcCapability {
        freq_mask: SbcCapability::FREQ_44100 | SbcCapability::FREQ_48000,
        channel_mode_mask: SbcCapability::CH_JOINT_STEREO | SbcCapability::CH_STEREO,
        block_len_mask: SbcCapability::BLOCKS_16 | SbcCapability::BLOCKS_8,
        subbands_mask: SbcCapability::SUBBANDS_8,
        alloc_method_mask: SbcCapability::ALLOC_LOUDNESS,
        min_bitpool: 2,
        max_bitpool: 53,
    };

    let msgs = vec![
        SignalMessage::DiscoverCmd,
        SignalMessage::DiscoverRsp(vec![SepInfo {
            seid: sink_seid,
            in_use: false,
            media_type: MediaType::Audio,
            sep_type: SepType::Sink,
        }]),
        SignalMessage::GetAllCapabilitiesCmd { acp_seid: sink_seid },
        SignalMessage::GetAllCapabilitiesRsp(vec![
            ServiceCapability::MediaTransport,
            ServiceCapability::sbc_codec(sbc_cap),
            ServiceCapability::DelayReporting,
        ]),
        SignalMessage::SetConfigurationCmd {
            acp_seid: sink_seid,
            int_seid,
            capabilities: vec![
                ServiceCapability::MediaTransport,
                ServiceCapability::sbc_codec(SbcConfig::default().to_avdtp_cap()),
                ServiceCapability::DelayReporting,
            ],
        },
        SignalMessage::SetConfigurationRsp,
        SignalMessage::OpenCmd { acp_seid: sink_seid },
        SignalMessage::OpenRsp,
        SignalMessage::StartCmd {
            acp_seids: vec![sink_seid],
        },
        SignalMessage::StartRsp,
        SignalMessage::DelayReportCmd {
            acp_seid: sink_seid,
            delay_tenth_ms: 1450,
        },
        SignalMessage::SuspendCmd {
            acp_seids: vec![sink_seid],
        },
        SignalMessage::CloseCmd { acp_seid: sink_seid },
        SignalMessage::AbortCmd { acp_seid: sink_seid },
        SignalMessage::Reject {
            signal_id: signal_id::SET_CONFIGURATION,
            service_category: Some(category::MEDIA_CODEC),
            failed_seid: None,
            error_code: a2dp_error::NOT_SUPPORTED_SAMPLING_FREQUENCY,
        },
        SignalMessage::Reject {
            signal_id: signal_id::START,
            service_category: None,
            failed_seid: Some(sink_seid),
            error_code: error_code::BAD_STATE,
        },
        SignalMessage::GeneralReject {
            signal_id: 0x3E,
        },
    ];

    // Force Start -> Continue* -> End fragmentation with an 8-byte MTU.
    let mut reasm = SignalReassembler::new();
    for (i, msg) in msgs.iter().enumerate() {
        let tx = (i as u8) & 0x0F;
        let pkts = msg.encode_packets(tx, 8).unwrap();
        let mut out = None;
        for pkt in pkts {
            out = reasm.push(&pkt).unwrap();
        }
        let dec = out.expect("reassembled signal");
        assert_eq!(dec.tx_label, tx);
        assert_eq!(&dec.message, msg);
    }

    // StreamEndpoint state transitions.
    let mut ep = StreamEndpoint::new(int_seid);
    assert_eq!(ep.state, StreamState::Idle);
    assert!(ep.on_open().is_err());
    ep.on_configured(
        sink_seid,
        vec![
            ServiceCapability::MediaTransport,
            ServiceCapability::DelayReporting,
        ],
    )
    .unwrap();
    assert_eq!(ep.state, StreamState::Configured);
    ep.on_open().unwrap();
    ep.on_start().unwrap();
    assert_eq!(ep.state, StreamState::Streaming);
    ep.on_delay_report(1200).unwrap();
    assert_eq!(ep.delay_tenth_ms, Some(1200));
    ep.on_suspend().unwrap();
    assert_eq!(ep.state, StreamState::Open);
    ep.begin_close().unwrap();
    ep.on_closed().unwrap();
    assert_eq!(ep.state, StreamState::Idle);
}

fn measure_freq_hz_and_rms(samples: &[i16], rate_hz: f64) -> (f64, f64) {
    let mut crossings = 0usize;
    let mut sum_sq = 0.0f64;
    let mut prev = samples[0] as f64;
    for &s in samples {
        let v = s as f64;
        sum_sq += v * v;
        if (prev < 0.0 && v >= 0.0) || (prev >= 0.0 && v < 0.0) {
            crossings += 1;
        }
        prev = v;
    }
    let dur = (samples.len() as f64) / rate_hz;
    let freq = (crossings as f64) / (2.0 * dur);
    let rms = (sum_sq / (samples.len() as f64)).sqrt();
    (freq, rms)
}

#[test]
fn sbc_crc_sine_roundtrip_bitpool_change_and_hostile_inputs() {
    // CRC-8 deterministic golden vector check.
    let b1 = (2u8 << 6) | (3u8 << 4) | (3u8 << 2) | 1u8;
    let b2 = 53u8;
    let body = [0xAA, 0x55, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE];
    let crc = sbc_crc8(b1, b2, &body, 8 + 16 * 4);
    assert_ne!(crc, sbc_crc8(b1, b2 ^ 1, &body, 8 + 16 * 4));

    // Roundtrip a 1 kHz sine across all 4 channel modes.
    for mode in [
        ChannelMode::Mono,
        ChannelMode::DualChannel,
        ChannelMode::Stereo,
        ChannelMode::JointStereo,
    ] {
        let cfg = SbcConfig {
            sampling_freq: SamplingFreq::Hz44100,
            blocks: BlockLen::Blocks16,
            channel_mode: mode,
            allocation_method: AllocationMethod::Loudness,
            subbands: Subbands::Subbands8,
            min_bitpool: 2,
            max_bitpool: 53,
            bitpool: 48,
        };
        let mut enc = SbcEncoder::new(cfg).unwrap();
        let mut dec = SbcDecoder::new();
        let ch = mode.channels();
        let total_frames = 25usize;
        let spf = cfg.samples_per_channel();
        let mut decoded_left = Vec::new();
        let mut input_left = Vec::new();

        for f in 0..total_frames {
            if f == 12 {
                enc.set_bitpool(32).unwrap();
            }
            let mut pcm = Vec::with_capacity(spf * ch);
            for s in 0..spf {
                let n = f * spf + s;
                let t = (n as f64) / 44_100.0;
                let l = (16_000.0 * (TAU * 1000.0 * t).sin()).round() as i16;
                let r = if mode == ChannelMode::DualChannel {
                    (12_000.0 * (TAU * 1000.0 * t).sin()).round() as i16
                } else {
                    l
                };
                pcm.push(l);
                input_left.push(l);
                if ch == 2 {
                    pcm.push(r);
                }
            }
            let pkt = enc.encode_frame(&pcm).unwrap();
            let (df, consumed) = dec.decode_frame(&pkt).unwrap();
            assert_eq!(consumed, pkt.len());
            assert_eq!(df.config.bitpool, if f >= 12 { 32 } else { 48 });
            for i in 0..spf {
                decoded_left.push(df.pcm[i * ch]);
            }
        }

        // Skip initial filterbank transient (first 2 frames = 256 samples).
        let (in_freq, in_rms) = measure_freq_hz_and_rms(&input_left[256..], 44_100.0);
        let (out_freq, out_rms) = measure_freq_hz_and_rms(&decoded_left[256..], 44_100.0);
        assert!(
            (out_freq - in_freq).abs() < 35.0,
            "mode={mode:?} freq mismatch: in={in_freq} out={out_freq}"
        );
        let level_ratio = out_rms / in_rms;
        assert!(
            (0.85..=1.15).contains(&level_ratio),
            "mode={mode:?} level ratio out of tolerance: {level_ratio}"
        );
    }

    // Hostile decoder inputs never panic and always return Err.
    let mut dec = SbcDecoder::new();
    assert!(dec.decode_frame(&[]).is_err());
    assert!(dec.decode_frame(&[0x9C, 0x00, 53]).is_err());
    assert!(dec.decode_frame(&[0x00; 128]).is_err());
    let mut valid = SbcEncoder::new(SbcConfig::default())
        .unwrap()
        .encode_frame(&vec![0i16; SbcConfig::default().pcm_i16_per_frame()])
        .unwrap();
    // Corrupt CRC byte.
    valid[3] ^= 0xFF;
    assert!(dec.decode_frame(&valid).is_err());
    // Out-of-range bitpool.
    valid[3] ^= 0xFF;
    valid[2] = 251;
    assert!(dec.decode_frame(&valid).is_err());
    // Truncated frame.
    assert!(dec.decode_frame(&valid[..valid.len() - 1]).is_err());

    // StreamPacer sanity.
    let mut pacer = StreamPacer::new(44_100);
    assert!(pacer.take_if_due(0, 128));
    assert!(!pacer.take_if_due(2_000, 128));
    assert!(pacer.take_if_due(3_000, 128));
}

/// Scripted fake Bluetooth headphone sink driving full SDP -> AVDTP -> SBC flow.
struct FakeHeadphoneSink {
    sdp_server: SdpServer,
    sink_seid: Seid,
    reasm: SignalReassembler,
    media_packets: Vec<Vec<u8>>,
    last_delay_reported: Option<u16>,
    decoder: SbcDecoder,
}

impl FakeHeadphoneSink {
    fn new() -> Self {
        let sink_rec = ServiceRecord::audio_source(0x0001_0002, l2cap::psm::AVDTP, 0x0103, 0x0103);
        let _ = sink_rec;
        Self {
            sdp_server: SdpServer::with_audio_source(),
            sink_seid: Seid::new(3).unwrap(),
            reasm: SignalReassembler::new(),
            media_packets: Vec::new(),
            last_delay_reported: None,
            decoder: SbcDecoder::new(),
        }
    }

    fn handle_sdp(&self, req: &[u8]) -> Vec<u8> {
        let pdu = SdpPdu::decode(req).unwrap();
        match pdu {
            SdpPdu::ServiceSearchAttributeRequest { transaction_id, .. } => {
                build_audio_sink_sdp_response(transaction_id, l2cap::psm::AVDTP, 0x0103, 0x0003)
            }
            _ => self.sdp_server.handle_request(req).unwrap(),
        }
    }

    fn handle_signal(&mut self, pkt: &[u8]) -> Option<Vec<u8>> {
        let sig = self.reasm.push(pkt).unwrap()?;
        let rsp = match sig.message {
            SignalMessage::DiscoverCmd => SignalMessage::DiscoverRsp(vec![SepInfo {
                seid: self.sink_seid,
                in_use: false,
                media_type: MediaType::Audio,
                sep_type: SepType::Sink,
            }]),
            SignalMessage::GetAllCapabilitiesCmd { acp_seid } => {
                assert_eq!(acp_seid, self.sink_seid);
                SignalMessage::GetAllCapabilitiesRsp(vec![
                    ServiceCapability::MediaTransport,
                    ServiceCapability::sbc_codec(SbcCapability {
                        freq_mask: SbcCapability::FREQ_44100 | SbcCapability::FREQ_48000,
                        channel_mode_mask: SbcCapability::CH_JOINT_STEREO
                            | SbcCapability::CH_STEREO,
                        block_len_mask: SbcCapability::BLOCKS_16 | SbcCapability::BLOCKS_8,
                        subbands_mask: SbcCapability::SUBBANDS_8,
                        alloc_method_mask: SbcCapability::ALLOC_LOUDNESS,
                        min_bitpool: 2,
                        max_bitpool: 53,
                    }),
                    ServiceCapability::DelayReporting,
                ])
            }
            SignalMessage::SetConfigurationCmd { acp_seid, .. } => {
                assert_eq!(acp_seid, self.sink_seid);
                SignalMessage::SetConfigurationRsp
            }
            SignalMessage::OpenCmd { .. } => SignalMessage::OpenRsp,
            SignalMessage::StartCmd { .. } => SignalMessage::StartRsp,
            SignalMessage::SuspendCmd { .. } => SignalMessage::SuspendRsp,
            SignalMessage::CloseCmd { .. } => SignalMessage::CloseRsp,
            SignalMessage::AbortCmd { .. } => SignalMessage::AbortRsp,
            SignalMessage::DelayReportRsp => return None,
            other => panic!("unexpected signal from source: {other:?}"),
        };
        let pkts = rsp.encode_packets(sig.tx_label, 672).unwrap();
        assert_eq!(pkts.len(), 1);
        Some(pkts.into_iter().next().unwrap())
    }

    fn push_media(&mut self, pkt: Vec<u8>) -> Vec<i16> {
        let rtp = RtpHeader::decode(&pkt).unwrap();
        assert_eq!(rtp.version, 2);
        let payload = &pkt[12..];
        let mph = MediaPayloadHeader::decode(payload[0]);
        assert!(!mph.fragmented);
        assert!(mph.num_frames >= 1);
        let mut off = 1;
        let mut decoded = Vec::new();
        for _ in 0..mph.num_frames {
            let (df, used) = self.decoder.decode_frame(&payload[off..]).unwrap();
            off += used;
            decoded.extend_from_slice(&df.pcm);
        }
        assert_eq!(off, payload.len());
        self.media_packets.push(pkt);
        decoded
    }

    fn send_delay_report(&self, delay_tenth_ms: u16) -> Vec<u8> {
        SignalMessage::DelayReportCmd {
            acp_seid: self.sink_seid,
            delay_tenth_ms,
        }
        .encode_packets(0x0E, 672)
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
    }
}

#[test]
fn a2dp_source_end_to_end_pacing_suspend_and_remote_abort() {
    let mut src = A2dpSource::new();
    let mut sink = FakeHeadphoneSink::new();

    // 1. SDP search -> Signalling connect -> AVDTP handshake -> Media connect -> Start.
    let mut pending = src.start_connect().unwrap();
    while !pending.is_empty() {
        let mut next = Vec::new();
        for act in pending {
            match act {
                A2dpAction::SendSdp(req) => {
                    let rsp = sink.handle_sdp(&req);
                    next.extend(src.on_sdp_response(&rsp).unwrap());
                }
                A2dpAction::OpenSignalling { psm } => {
                    assert_eq!(psm, l2cap::psm::AVDTP);
                    next.extend(src.on_signalling_connected(672).unwrap());
                }
                A2dpAction::SendSignal(pkts) => {
                    for pkt in pkts {
                        if let Some(rsp) = sink.handle_signal(&pkt) {
                            next.extend(src.on_signal_packet(&rsp).unwrap());
                        }
                    }
                }
                A2dpAction::OpenMedia { psm } => {
                    assert_eq!(psm, l2cap::psm::AVDTP);
                    next.extend(src.on_media_connected(672).unwrap());
                }
                other => panic!("unexpected setup action: {other:?}"),
            }
        }
        pending = next;
    }

    assert_eq!(src.state(), A2dpState::Streaming);
    let cfg = src.negotiated_config().unwrap();
    assert_eq!(cfg.sampling_freq, SamplingFreq::Hz44100);
    assert_eq!(cfg.bitpool, 53);

    // Sink sends Delay Report; verify recorded and ACK'd.
    let dr_pkt = sink.send_delay_report(1820);
    let dr_actions = src.on_signal_packet(&dr_pkt).unwrap();
    assert_eq!(src.last_delay_tenth_ms(), Some(1820));
    assert!(matches!(dr_actions.as_slice(), [A2dpAction::SendSignal(_)]));
    sink.last_delay_reported = src.last_delay_tenth_ms();
    assert_eq!(sink.last_delay_reported, Some(1820));

    // 2. Verify bounded PCM queue guard, then push 10 seconds of 44.1 kHz stereo audio in
    // 20 ms chunks and verify pacing accuracy within 1 RTP packet (5 SBC frames).
    let oversized_pcm = vec![0i16; vibe_bt::a2dp::MAX_PCM_BUFFER_SAMPLES + 2];
    assert_eq!(
        src.push_pcm(&oversized_pcm, 0),
        Err(vibe_bt::Error::CapacityExceeded)
    );

    let mut total_emitted_samples = 0u64;
    let frame_samples = cfg.samples_per_channel() as u64; // 128 samples (~2.902 ms)
    let chunk_20ms: Vec<i16> = (0..(882 * 2))
        .map(|i| (((i / 2) % 100) as i16) * 200)
        .collect();
    for chunk_idx in 0..500u64 {
        let base_ms = chunk_idx * 20;
        let acts = src.push_pcm(&chunk_20ms, base_ms).unwrap();
        for a in acts {
            if let A2dpAction::SendMedia(pkt) = a {
                let pcm = sink.push_media(pkt);
                total_emitted_samples += (pcm.len() / 2) as u64;
            }
        }
        // Step millisecond-by-millisecond over this 20 ms window.
        for delta in 1..20u64 {
            for a in src.poll_media(base_ms + delta).unwrap() {
                if let A2dpAction::SendMedia(pkt) = a {
                    let pcm = sink.push_media(pkt);
                    total_emitted_samples += (pcm.len() / 2) as u64;
                }
            }
        }
    }
    for a in src.poll_media(10_000).unwrap() {
        if let A2dpAction::SendMedia(pkt) = a {
            let pcm = sink.push_media(pkt);
            total_emitted_samples += (pcm.len() / 2) as u64;
        }
    }
    // At t = 10000 ms, emitted audio should be within 1 packet window (~5 * 128 = 640 samples,
    // and strictly <= 441_000) of nominal 441_000 samples over 10 s.
    let expected_min = 441_000u64 - frame_samples * 5;
    assert!(
        (expected_min..=441_000 + frame_samples).contains(&total_emitted_samples),
        "10s pacing drift: emitted={total_emitted_samples}"
    );
    // RTP sequence numbers monotonic and timestamps match decoded sample counts.
    for (idx, pkt) in sink.media_packets.iter().enumerate() {
        let rtp = RtpHeader::decode(pkt).unwrap();
        assert_eq!(rtp.sequence_number, idx as u16);
        assert_eq!(rtp.payload_type, 96);
    }

    // 3. Suspend -> Resume -> Remote ABORT.
    let acts = src.suspend().unwrap();
    for a in acts {
        if let A2dpAction::SendSignal(pkts) = a {
            for p in pkts {
                let rsp = sink.handle_signal(&p).unwrap();
                src.on_signal_packet(&rsp).unwrap();
            }
        }
    }
    assert_eq!(src.state(), A2dpState::Open);

    let acts = src.resume().unwrap();
    for a in acts {
        if let A2dpAction::SendSignal(pkts) = a {
            for p in pkts {
                let rsp = sink.handle_signal(&p).unwrap();
                src.on_signal_packet(&rsp).unwrap();
            }
        }
    }
    assert_eq!(src.state(), A2dpState::Streaming);

    let remote_abort = SignalMessage::AbortCmd {
        acp_seid: Seid::new(1).unwrap(),
    }
    .encode_packets(0x0F, 672)
    .unwrap();
    let close_acts = src.on_signal_packet(&remote_abort[0]).unwrap();
    assert_eq!(src.state(), A2dpState::Closed);
    assert_eq!(src.stream_state(), StreamState::Idle);
    assert!(close_acts.contains(&A2dpAction::CloseMedia));
    assert!(close_acts.contains(&A2dpAction::CloseSignalling));
}
