//! High-level Bluetooth A2DP Source glue state machine (SDP -> AVDTP -> SBC media pacing).
//!
//! Reference:
//! - Bluetooth A2DP Specification v1.3/v1.4 (Source role `0x110A`, SBC codec negotiation)
//! - Bluetooth AVDTP Specification v1.3 (signalling & stream transport over L2CAP PSM `0x0019`)

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::Error;
use crate::avdtp::{
    DEFAULT_RTP_PAYLOAD_TYPE, MediaType, RtpMediaWriter, Seid, SepInfo, SepType,
    ServiceCapability, SignalMessage, SignalReassembler, StreamEndpoint, StreamState,
};
use crate::sbc::{DEFAULT_BITPOOL, MediaPayloadHeader, SbcConfig, SbcEncoder};
use crate::sdp::{AudioSinkRecord, SdpClient, SdpClientAction};

/// Default AVDTP local Stream Endpoint Identifier used by [`A2dpSource`].
pub const DEFAULT_LOCAL_SEID: u8 = 1;

/// Maximum queued PCM samples (per channel * 2) buffered awaiting SBC frame encoding.
pub const MAX_PCM_BUFFER_SAMPLES: usize = 32 * 1024;

/// Maximum queued RTP media packets awaiting pacing deadline.
pub const MAX_QUEUED_MEDIA_PACKETS: usize = 256;

/// Minimum L2CAP MTU acceptable for A2DP signalling and SBC media transport.
pub const MIN_A2DP_MTU: u16 = 128;

/// High-level A2DP Source connection and streaming state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum A2dpState {
    Idle,
    SdpSearch,
    ConnectingSignalling,
    AvdtpDiscover,
    AvdtpGetCapabilities,
    AvdtpSetConfiguration,
    AvdtpOpen,
    ConnectingMedia,
    Open,
    AvdtpStart,
    Streaming,
    AvdtpSuspend,
    Closing,
    Aborting,
    Closed,
    Failed(u8),
}

/// Action returned by [`A2dpSource`] for the caller's L2CAP layer to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum A2dpAction {
    /// Send an SDP PDU on L2CAP PSM `0x0001` (`psm::SDP`).
    SendSdp(Vec<u8>),
    /// Open the L2CAP AVDTP signalling channel to `psm` (typically `0x0019`), then call
    /// [`A2dpSource::on_signalling_connected`].
    OpenSignalling { psm: u16 },
    /// Send one or more L2CAP SDUs on the AVDTP signalling channel.
    SendSignal(Vec<Vec<u8>>),
    /// Open the second L2CAP channel on `psm` (`0x0019`) for AVDTP media transport, then call
    /// [`A2dpSource::on_media_connected`].
    OpenMedia { psm: u16 },
    /// Send an RTP-encapsulated A2DP SBC packet on the AVDTP media channel.
    SendMedia(Vec<u8>),
    /// Close the AVDTP media L2CAP channel.
    CloseMedia,
    /// Close the AVDTP signalling L2CAP channel.
    CloseSignalling,
}

/// Sample-clock pacer keeping A2DP packet emission locked to the PCM stream sample rate.
///
/// Uses 128-bit integer rational division (`samples * 1_000_000 / sample_rate_hz`) so
/// 44.1 kHz and 48 kHz streams remain within one SBC frame over arbitrarily long runs
/// without floating-point accumulation drift.
#[derive(Debug, Clone, Copy)]
pub struct StreamPacer {
    sample_rate_hz: u32,
    anchor_us: Option<u64>,
    samples_emitted: u64,
}

impl StreamPacer {
    pub const fn new(sample_rate_hz: u32) -> Self {
        Self {
            sample_rate_hz,
            anchor_us: None,
            samples_emitted: 0,
        }
    }

    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    pub const fn samples_emitted(&self) -> u64 {
        self.samples_emitted
    }

    /// Resets pacing anchor cleanly (e.g. on `START` / resume).
    pub fn reset(&mut self, sample_rate_hz: u32) {
        self.sample_rate_hz = sample_rate_hz;
        self.anchor_us = None;
        self.samples_emitted = 0;
    }

    /// Returns the timestamp (in microseconds) when the next packet should be transmitted,
    /// or `None` if no stream anchor has started yet.
    pub fn next_due_us(&self) -> Option<u64> {
        let anchor = self.anchor_us?;
        if self.sample_rate_hz == 0 {
            return Some(anchor);
        }
        let elapsed_us =
            ((self.samples_emitted as u128) * 1_000_000) / (self.sample_rate_hz as u128);
        Some(anchor.saturating_add(elapsed_us as u64))
    }

    /// Checks whether a packet is due at `now_us` and advances the sample clock by
    /// `packet_samples` (per channel) if so.
    pub fn take_if_due(&mut self, now_us: u64, packet_samples: u32) -> bool {
        let anchor = *self.anchor_us.get_or_insert(now_us);
        let due_us = if self.sample_rate_hz == 0 {
            anchor
        } else {
            let elapsed_us =
                ((self.samples_emitted as u128) * 1_000_000) / (self.sample_rate_hz as u128);
            anchor.saturating_add(elapsed_us as u64)
        };
        if now_us >= due_us {
            self.samples_emitted = self.samples_emitted.saturating_add(u64::from(packet_samples));
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone)]
struct QueuedMediaPacket {
    bytes: Vec<u8>,
    samples_per_ch: u32,
}

/// Complete A2DP Source session controller driving SDP, AVDTP 1.3, SBC encoding, and
/// timed media packet output without global state or syscalls.
#[derive(Debug, Clone)]
pub struct A2dpSource {
    state: A2dpState,
    sdp: SdpClient,
    sink_record: Option<AudioSinkRecord>,
    signalling_mtu: u16,
    media_mtu: u16,
    next_tx_label: u8,
    endpoint: StreamEndpoint,
    reassembler: SignalReassembler,
    candidate_seps: Vec<SepInfo>,
    candidate_idx: usize,
    use_get_all_caps: bool,
    target_bitpool: u8,
    negotiated: Option<SbcConfig>,
    encoder: Option<SbcEncoder>,
    rtp: RtpMediaWriter,
    pacer: StreamPacer,
    pcm_queue: Vec<i16>,
    encoded_frames: VecDeque<Vec<u8>>,
    media_queue: VecDeque<QueuedMediaPacket>,
}

impl Default for A2dpSource {
    fn default() -> Self {
        Self::new()
    }
}

impl A2dpSource {
    /// Creates an idle [`A2dpSource`] targeting the default high-quality SBC bitpool (53).
    pub fn new() -> Self {
        let local_seid = Seid::new(DEFAULT_LOCAL_SEID).expect("SEID 1 is valid");
        Self {
            state: A2dpState::Idle,
            sdp: SdpClient::new(),
            sink_record: None,
            signalling_mtu: 672,
            media_mtu: 672,
            next_tx_label: 0,
            endpoint: StreamEndpoint::new(local_seid),
            reassembler: SignalReassembler::new(),
            candidate_seps: Vec::new(),
            candidate_idx: 0,
            use_get_all_caps: true,
            target_bitpool: DEFAULT_BITPOOL,
            negotiated: None,
            encoder: None,
            rtp: RtpMediaWriter::new(DEFAULT_RTP_PAYLOAD_TYPE, 0xA2D9_0001),
            pacer: StreamPacer::new(44_100),
            pcm_queue: Vec::new(),
            encoded_frames: VecDeque::new(),
            media_queue: VecDeque::new(),
        }
    }

    pub const fn state(&self) -> A2dpState {
        self.state
    }

    pub const fn negotiated_config(&self) -> Option<SbcConfig> {
        self.negotiated
    }

    pub const fn sink_record(&self) -> Option<&AudioSinkRecord> {
        self.sink_record.as_ref()
    }

    pub const fn remote_seid(&self) -> Option<Seid> {
        self.endpoint.remote_seid
    }

    pub const fn stream_state(&self) -> StreamState {
        self.endpoint.state
    }

    /// Last AVDTP `DELAY_REPORT` received from the sink in 0.1 ms units.
    pub const fn last_delay_tenth_ms(&self) -> Option<u16> {
        self.endpoint.delay_tenth_ms
    }

    /// Timestamp in milliseconds when the next queued media packet is due (if streaming).
    pub fn next_packet_due_ms(&self) -> Option<u64> {
        if self.state != A2dpState::Streaming || self.media_queue.is_empty() {
            return None;
        }
        self.pacer.next_due_us().map(|us| us.div_ceil(1000))
    }

    pub fn queued_media_packets(&self) -> usize {
        self.media_queue.len()
    }

    pub fn set_target_bitpool(&mut self, bitpool: u8) {
        self.target_bitpool = bitpool;
        if let Some(enc) = self.encoder.as_mut()
            && enc.set_bitpool(bitpool).is_ok()
        {
            self.negotiated = Some(enc.config());
        }
    }

    /// Begins the A2DP connection sequence by issuing an SDP Audio Sink search.
    pub fn start_connect(&mut self) -> Result<Vec<A2dpAction>, Error> {
        if !matches!(
            self.state,
            A2dpState::Idle | A2dpState::Closed | A2dpState::Failed(_)
        ) {
            return Err(Error::InvalidState);
        }
        self.reset_session();
        let req = self.sdp.start_audio_sink_search(512)?;
        self.state = A2dpState::SdpSearch;
        Ok(alloc::vec![A2dpAction::SendSdp(req)])
    }

    /// Feeds an incoming SDP PDU from L2CAP PSM `0x0001`.
    pub fn on_sdp_response(&mut self, pdu: &[u8]) -> Result<Vec<A2dpAction>, Error> {
        if self.state != A2dpState::SdpSearch {
            return Err(Error::InvalidState);
        }
        match self.sdp.on_response(pdu)? {
            SdpClientAction::SendRequest(next) => Ok(alloc::vec![A2dpAction::SendSdp(next)]),
            SdpClientAction::Complete(records) => {
                let Some(first) = records.into_iter().next() else {
                    self.state = A2dpState::Closed;
                    return Err(Error::NotFound);
                };
                let psm = first.avdtp_psm;
                self.use_get_all_caps = first.avdtp_version >= 0x0103;
                self.sink_record = Some(first);
                self.state = A2dpState::ConnectingSignalling;
                Ok(alloc::vec![A2dpAction::OpenSignalling { psm }])
            }
        }
    }

    /// Called once the L2CAP AVDTP signalling channel is open and configured.
    pub fn on_signalling_connected(&mut self, mtu: u16) -> Result<Vec<A2dpAction>, Error> {
        if self.state != A2dpState::ConnectingSignalling {
            return Err(Error::InvalidState);
        }
        if mtu < MIN_A2DP_MTU {
            return Err(Error::OutOfRange);
        }
        self.signalling_mtu = mtu;
        self.state = A2dpState::AvdtpDiscover;
        Ok(alloc::vec![self.send_signal(&SignalMessage::DiscoverCmd)?])
    }

    /// Called once the second L2CAP AVDTP media transport channel is open and configured.
    pub fn on_media_connected(&mut self, mtu: u16) -> Result<Vec<A2dpAction>, Error> {
        if self.state != A2dpState::ConnectingMedia {
            return Err(Error::InvalidState);
        }
        if mtu < MIN_A2DP_MTU {
            return Err(Error::OutOfRange);
        }
        self.media_mtu = mtu;
        let remote_seid = self.endpoint.remote_seid.ok_or(Error::InvalidState)?;
        self.state = A2dpState::AvdtpStart;
        Ok(alloc::vec![self.send_signal(&SignalMessage::StartCmd {
            acp_seids: alloc::vec![remote_seid],
        })?])
    }

    /// Feeds one AVDTP signalling L2CAP packet received from the remote sink.
    pub fn on_signal_packet(&mut self, pkt: &[u8]) -> Result<Vec<A2dpAction>, Error> {
        let Some(reassembled) = self.reassembler.push(pkt)? else {
            return Ok(Vec::new());
        };
        let mut actions = Vec::new();
        match reassembled.message {
            SignalMessage::DelayReportCmd {
                acp_seid,
                delay_tenth_ms,
            } => {
                if self.endpoint.local_seid == acp_seid
                    || self.endpoint.remote_seid == Some(acp_seid)
                {
                    let _ = self.endpoint.on_delay_report(delay_tenth_ms);
                    actions.push(self.send_signal(&SignalMessage::DelayReportRsp)?);
                }
                return Ok(actions);
            }
            SignalMessage::CloseCmd { acp_seid }
                if self.endpoint.local_seid == acp_seid
                    || self.endpoint.remote_seid == Some(acp_seid) =>
            {
                let _ = self.endpoint.on_closed();
                self.state = A2dpState::Closed;
                actions.push(self.send_signal(&SignalMessage::CloseRsp)?);
                actions.push(A2dpAction::CloseMedia);
                actions.push(A2dpAction::CloseSignalling);
                return Ok(actions);
            }
            SignalMessage::AbortCmd { acp_seid }
                if self.endpoint.local_seid == acp_seid
                    || self.endpoint.remote_seid == Some(acp_seid) =>
            {
                self.endpoint.on_aborted();
                self.state = A2dpState::Closed;
                actions.push(self.send_signal(&SignalMessage::AbortRsp)?);
                actions.push(A2dpAction::CloseMedia);
                actions.push(A2dpAction::CloseSignalling);
                return Ok(actions);
            }
            SignalMessage::SuspendCmd { .. } => {
                let _ = self.endpoint.on_suspend();
                if self.state == A2dpState::Streaming {
                    self.state = A2dpState::Open;
                }
                actions.push(self.send_signal(&SignalMessage::SuspendRsp)?);
                return Ok(actions);
            }
            SignalMessage::Reject { error_code, .. } => {
                self.state = A2dpState::Failed(error_code);
                return Err(Error::InvalidState);
            }
            SignalMessage::GeneralReject { .. } => {
                self.state = A2dpState::Failed(0);
                return Err(Error::InvalidState);
            }
            _ => {}
        }

        match (self.state, reassembled.message) {
            (A2dpState::AvdtpDiscover, SignalMessage::DiscoverRsp(seps)) => {
                self.candidate_seps = seps
                    .into_iter()
                    .filter(|s| {
                        !s.in_use
                            && s.media_type == MediaType::Audio
                            && s.sep_type == SepType::Sink
                    })
                    .collect();
                self.candidate_idx = 0;
                self.query_next_candidate(&mut actions)?;
            }
            (
                A2dpState::AvdtpGetCapabilities,
                SignalMessage::GetCapabilitiesRsp(caps)
                | SignalMessage::GetAllCapabilitiesRsp(caps),
            ) => {
                if let Some(cfg) = self.pick_sbc_config(&caps) {
                    let remote_seid = self.candidate_seps[self.candidate_idx].seid;
                    let delay_reporting = caps
                        .iter()
                        .any(|c| matches!(c, ServiceCapability::DelayReporting));
                    let mut chosen_caps = alloc::vec![
                        ServiceCapability::MediaTransport,
                        ServiceCapability::sbc_codec(cfg.to_avdtp_cap()),
                    ];
                    if delay_reporting {
                        chosen_caps.push(ServiceCapability::DelayReporting);
                    }
                    self.negotiated = Some(cfg);
                    self.encoder = Some(SbcEncoder::new(cfg)?);
                    self.endpoint.on_configured(remote_seid, chosen_caps.clone())?;
                    self.state = A2dpState::AvdtpSetConfiguration;
                    actions.push(self.send_signal(&SignalMessage::SetConfigurationCmd {
                        acp_seid: remote_seid,
                        int_seid: self.endpoint.local_seid,
                        capabilities: chosen_caps,
                    })?);
                } else {
                    self.candidate_idx += 1;
                    self.query_next_candidate(&mut actions)?;
                }
            }
            (A2dpState::AvdtpSetConfiguration, SignalMessage::SetConfigurationRsp) => {
                let remote_seid = self.endpoint.remote_seid.ok_or(Error::InvalidState)?;
                self.state = A2dpState::AvdtpOpen;
                actions.push(self.send_signal(&SignalMessage::OpenCmd {
                    acp_seid: remote_seid,
                })?);
            }
            (A2dpState::AvdtpOpen, SignalMessage::OpenRsp) => {
                self.endpoint.on_open()?;
                let psm = self
                    .sink_record
                    .as_ref()
                    .map_or(crate::l2cap::psm::AVDTP, |r| r.avdtp_psm);
                self.state = A2dpState::ConnectingMedia;
                actions.push(A2dpAction::OpenMedia { psm });
            }
            (A2dpState::AvdtpStart, SignalMessage::StartRsp) => {
                self.endpoint.on_start()?;
                if let Some(cfg) = self.negotiated {
                    self.pacer.reset(cfg.sampling_freq.hz());
                }
                self.state = A2dpState::Streaming;
            }
            (A2dpState::AvdtpSuspend, SignalMessage::SuspendRsp) => {
                self.endpoint.on_suspend()?;
                self.state = A2dpState::Open;
            }
            (A2dpState::Closing, SignalMessage::CloseRsp) => {
                self.endpoint.on_closed()?;
                self.state = A2dpState::Closed;
                actions.push(A2dpAction::CloseMedia);
                actions.push(A2dpAction::CloseSignalling);
            }
            (A2dpState::Aborting, SignalMessage::AbortRsp) => {
                self.endpoint.on_aborted();
                self.state = A2dpState::Closed;
                actions.push(A2dpAction::CloseMedia);
                actions.push(A2dpAction::CloseSignalling);
            }
            _ => return Err(Error::InvalidFormat),
        }

        Ok(actions)
    }

    /// Suspends an active audio stream (`STREAMING` -> `OPEN`).
    pub fn suspend(&mut self) -> Result<Vec<A2dpAction>, Error> {
        if self.state != A2dpState::Streaming {
            return Err(Error::InvalidState);
        }
        let remote_seid = self.endpoint.remote_seid.ok_or(Error::InvalidState)?;
        self.state = A2dpState::AvdtpSuspend;
        Ok(alloc::vec![self.send_signal(&SignalMessage::SuspendCmd {
            acp_seids: alloc::vec![remote_seid],
        })?])
    }

    /// Resumes a suspended stream (`OPEN` -> `STREAMING`).
    pub fn resume(&mut self) -> Result<Vec<A2dpAction>, Error> {
        if self.state != A2dpState::Open {
            return Err(Error::InvalidState);
        }
        let remote_seid = self.endpoint.remote_seid.ok_or(Error::InvalidState)?;
        self.state = A2dpState::AvdtpStart;
        Ok(alloc::vec![self.send_signal(&SignalMessage::StartCmd {
            acp_seids: alloc::vec![remote_seid],
        })?])
    }

    /// Gracefully closes the active A2DP stream.
    pub fn close(&mut self) -> Result<Vec<A2dpAction>, Error> {
        if !matches!(self.state, A2dpState::Open | A2dpState::Streaming) {
            return Err(Error::InvalidState);
        }
        let remote_seid = self.endpoint.remote_seid.ok_or(Error::InvalidState)?;
        self.endpoint.begin_close()?;
        self.state = A2dpState::Closing;
        Ok(alloc::vec![self.send_signal(&SignalMessage::CloseCmd {
            acp_seid: remote_seid,
        })?])
    }

    /// Aborts the stream unconditionally from any non-idle AVDTP state.
    pub fn abort(&mut self) -> Result<Vec<A2dpAction>, Error> {
        let Some(remote_seid) = self.endpoint.remote_seid else {
            self.endpoint.on_aborted();
            self.state = A2dpState::Closed;
            return Ok(alloc::vec![
                A2dpAction::CloseMedia,
                A2dpAction::CloseSignalling,
            ]);
        };
        let _ = self.endpoint.begin_abort();
        self.state = A2dpState::Aborting;
        Ok(alloc::vec![self.send_signal(&SignalMessage::AbortCmd {
            acp_seid: remote_seid,
        })?])
    }

    /// Encodes interleaved `i16` PCM samples into SBC/RTP media packets and returns all
    /// packets due for transmission at `now_ms`.
    pub fn push_pcm(
        &mut self,
        interleaved_i16: &[i16],
        now_ms: u64,
    ) -> Result<Vec<A2dpAction>, Error> {
        if self.state != A2dpState::Streaming {
            return Err(Error::InvalidState);
        }
        if self.pcm_queue.len() + interleaved_i16.len() > MAX_PCM_BUFFER_SAMPLES {
            return Err(Error::CapacityExceeded);
        }
        self.pcm_queue.extend_from_slice(interleaved_i16);
        self.encode_pending_frames()?;
        self.pack_media_packets()?;
        self.poll_media_us(now_ms.saturating_mul(1000))
    }

    /// Emits queued media packets that are due at `now_ms`.
    pub fn poll_media(&mut self, now_ms: u64) -> Result<Vec<A2dpAction>, Error> {
        self.poll_media_us(now_ms.saturating_mul(1000))
    }

    /// Emits queued media packets that are due at `now_us` (microseconds).
    pub fn poll_media_us(&mut self, now_us: u64) -> Result<Vec<A2dpAction>, Error> {
        if self.state != A2dpState::Streaming {
            return Ok(Vec::new());
        }
        let mut actions = Vec::new();
        while let Some(front) = self.media_queue.front() {
            if self.pacer.take_if_due(now_us, front.samples_per_ch) {
                let pkt = self.media_queue.pop_front().expect("checked front");
                actions.push(A2dpAction::SendMedia(pkt.bytes));
            } else {
                break;
            }
        }
        Ok(actions)
    }

    fn encode_pending_frames(&mut self) -> Result<(), Error> {
        let Some(enc) = self.encoder.as_mut() else {
            return Err(Error::InvalidState);
        };
        let need = enc.config().pcm_i16_per_frame();
        if need == 0 {
            return Err(Error::InvalidFormat);
        }
        let mut offset = 0usize;
        while offset + need <= self.pcm_queue.len() {
            let frame = enc.encode_frame(&self.pcm_queue[offset..offset + need])?;
            self.encoded_frames.push_back(frame);
            offset += need;
        }
        if offset > 0 {
            self.pcm_queue.drain(..offset);
        }
        Ok(())
    }

    fn pack_media_packets(&mut self) -> Result<(), Error> {
        let cfg = self.negotiated.ok_or(Error::InvalidState)?;
        let samples_per_frame = cfg.samples_per_channel() as u32;
        // RTP (12 B) + A2DP SBC media payload header (1 B) overhead per L2CAP SDU.
        let max_payload = usize::from(self.media_mtu).saturating_sub(13);
        let frame_len = cfg.frame_len();
        if frame_len == 0 || max_payload < frame_len {
            return Err(Error::OutOfRange);
        }
        let max_frames = (max_payload / frame_len).clamp(1, 15);

        while self.encoded_frames.len() >= max_frames {
            if self.media_queue.len() >= MAX_QUEUED_MEDIA_PACKETS {
                return Err(Error::CapacityExceeded);
            }
            let count = max_frames;
            let hdr = MediaPayloadHeader::unfragmented(count as u8)?;
            let mut media_payload = Vec::with_capacity(1 + count * frame_len);
            media_payload.push(hdr.encode());
            for _ in 0..count {
                let frame = self.encoded_frames.pop_front().expect("checked len");
                media_payload.extend_from_slice(&frame);
            }
            let sample_count = samples_per_frame * (count as u32);
            let rtp_pkt = self.rtp.wrap_packet(&media_payload, sample_count)?;
            self.media_queue.push_back(QueuedMediaPacket {
                bytes: rtp_pkt,
                samples_per_ch: sample_count,
            });
        }
        Ok(())
    }

    fn query_next_candidate(&mut self, actions: &mut Vec<A2dpAction>) -> Result<(), Error> {
        let Some(sep) = self.candidate_seps.get(self.candidate_idx).copied() else {
            self.state = A2dpState::Failed(0);
            return Err(Error::NotFound);
        };
        self.state = A2dpState::AvdtpGetCapabilities;
        let cmd = if self.use_get_all_caps {
            SignalMessage::GetAllCapabilitiesCmd { acp_seid: sep.seid }
        } else {
            SignalMessage::GetCapabilitiesCmd { acp_seid: sep.seid }
        };
        actions.push(self.send_signal(&cmd)?);
        Ok(())
    }

    fn pick_sbc_config(&self, caps: &[ServiceCapability]) -> Option<SbcConfig> {
        for cap in caps {
            if let Ok(Some(sbc_cap)) = cap.as_sbc()
                && let Ok(cfg) = SbcConfig::select_from_sink_cap(&sbc_cap, self.target_bitpool)
            {
                return Some(cfg);
            }
        }
        None
    }

    fn send_signal(&mut self, msg: &SignalMessage) -> Result<A2dpAction, Error> {
        let tx = self.next_tx_label;
        self.next_tx_label = (self.next_tx_label + 1) & 0x0F;
        let pkts = msg.encode_packets(tx, usize::from(self.signalling_mtu))?;
        Ok(A2dpAction::SendSignal(pkts))
    }

    fn reset_session(&mut self) {
        self.sink_record = None;
        self.next_tx_label = 0;
        self.endpoint =
            StreamEndpoint::new(Seid::new(DEFAULT_LOCAL_SEID).expect("SEID 1 is valid"));
        self.reassembler = SignalReassembler::new();
        self.candidate_seps.clear();
        self.candidate_idx = 0;
        self.negotiated = None;
        self.encoder = None;
        self.pacer.reset(44_100);
        self.pcm_queue.clear();
        self.encoded_frames.clear();
        self.media_queue.clear();
    }
}
