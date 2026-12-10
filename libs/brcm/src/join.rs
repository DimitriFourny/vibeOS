//! The WPA2-PSK / open join state machine, driven by the firmware supplicant.
//!
//! The BCM4345's FullMAC firmware runs the 4-way handshake itself: the host sets the
//! security knobs, hands over the PMK, and lets `join` do the rest. The sequence and the
//! event interpretation follow Linux `brcmfmac` cfg80211.c (ISC): `brcmf_cfg80211_connect`
//! sets `wsec` (AES), `wpa_auth` (WPA2_AUTH_PSK), `sup_wpa` = 1 and the PMK — sent as the
//! 64-character hex form with the `WSEC_PASSPHRASE` flag (v4.15..v5.4 `brcmf_set_pmk`) —
//! then joins with the `join` iovar (`brcmf_ext_join_params_le`), falling back to
//! `WLC_SET_SSID` when it is refused. Link-up/link-down is `brcmf_is_linkup` /
//! `brcmf_is_linkdown` / `brcmf_is_nonetwork`: for WPA2 the join is complete when both
//! `PSK_SUP` with `FWSUP_COMPLETED` and `SET_SSID` with `SUCCESS` arrived (either order);
//! for open networks `SET_SSID SUCCESS` alone. DEAUTH / DISASSOC / DISASSOC_IND / a LINK
//! event without the LINK flag, a failing `SET_SSID` status, a `PSK_SUP` that is not
//! `FWSUP_COMPLETED`, or the caller-driven timeout all fail the join.
//!
//! WPA3/SAE is never attempted: [`scan::Security::Wpa3Sae`] networks are reported as
//! unsupported by the caller and there is no SAE constructor here.

use crate::ioctl::{
    self, FwEvent, WLC_E_DEAUTH, WLC_E_DEAUTH_IND, WLC_E_DISASSOC, WLC_E_DISASSOC_IND,
    WLC_E_LINK, WLC_E_PSK_SUP, WLC_E_SET_SSID, WLC_E_STATUS_FWSUP_COMPLETED,
    WLC_E_STATUS_FWSUP_PREP_M2, WLC_E_STATUS_FWSUP_WAIT_M1, WLC_E_STATUS_NO_NETWORKS,
    WLC_E_STATUS_SUCCESS, EVENT_MSG_LINK,
};
use crate::Error;

/// The security of the network being joined. The PMK lives in the caller's request (the
/// state machine only borrows it) and is the caller's to erase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinSecurity {
    /// No encryption: `wsec` 0, no PMK.
    Open,
    /// WPA2-PSK: `wsec` AES, `wpa_auth` WPA2_AUTH_PSK, PMK handed to the firmware.
    Wpa2Psk { pmk: [u8; 32] },
}

/// What to join. `bssid` joins one specific AP (the usual path: a picked scan result);
/// `None` broadcasts. `chanspec` (e.g. [`crate::scan::chanspec_2g`]) narrows the join scan
/// to one channel; 0 joins on all channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinRequest<'a> {
    pub ssid: &'a [u8],
    pub bssid: Option<[u8; 6]>,
    pub chanspec: u16,
    pub security: JoinSecurity,
}

impl<'a> JoinRequest<'a> {
    /// Bounds-checks the request: SSID 1..=32 bytes, the PMK required for WPA2.
    pub fn new(
        ssid: &'a [u8],
        bssid: Option<[u8; 6]>,
        chanspec: u16,
        security: JoinSecurity,
    ) -> Result<Self, Error> {
        if ssid.is_empty() || ssid.len() > 32 {
            return Err(Error::InvalidLength);
        }
        Ok(Self {
            ssid,
            bssid,
            chanspec,
            security,
        })
    }
}

/// Why a join failed. Statuses are the firmware's own (fweh.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinFailure {
    /// The firmware found no network to join (`SET_SSID`/`LINK` with `NO_NETWORKS`).
    NoNetworks,
    /// The firmware refused or timed the association attempt itself (`SET_SSID` with any
    /// other non-success status).
    SetSsid(u32),
    /// The 4-way handshake failed or timed out in the firmware (`PSK_SUP` with a status
    /// that is not `FWSUP_COMPLETED`).
    PskSup { status: u32, reason: u32 },
    /// The AP deauthenticated or disassociated us (reason = 802.11 reason code).
    Disconnected { reason: u32 },
    /// The caller's timeout elapsed without a verdict.
    Timeout,
    /// The firmware refused a join command outright, fallback included.
    Firmware,
}

/// The verdict: [`join::JoinOutcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOutcome {
    /// Associated and (for WPA2) 4-way handshake complete; `channel` is the primary
    /// channel of the joined chanspec (0 when the request had none).
    Connected { bssid: [u8; 6], channel: u8 },
    Failed(JoinFailure),
}

/// The next command the driver must issue (the encoded bytes are in the caller's buffer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinStep {
    /// An iovar set: ioctl `WLC_SET_VAR` (263) with `buf[..len]` (`name\0` + payload).
    IovarSet(usize),
    /// The PMK record: ioctl `WLC_SET_WSEC_PMK` (268) with `buf[132]` (hex form).
    SetWsecPmk,
    /// The fallback join: ioctl `WLC_SET_SSID` (26) with `buf[36]` (`wl_ssid_le`).
    SetSsid,
    /// All commands are issued; feed events ([`Join::on_event`]) and the clock
    /// ([`Join::poll`]) until a verdict arrives.
    WaitEvents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Commands left to issue, indexed into the fixed sequence.
    Command(usize),
    /// Commands issued; waiting for events. `ssid_ok`/`psk_ok` track the two link-up
    /// conditions (`SET_SSID SUCCESS` / `PSK_SUP FWSUP_COMPLETED`).
    AwaitEvents { ssid_ok: bool, psk_ok: bool },
    /// The `join` iovar was refused; the next step is the `WLC_SET_SSID` fallback.
    FallbackSsid,
    /// `WLC_SET_SSID` was emitted; awaiting `on_command_error` or next `step` to enter `AwaitEvents`.
    FallbackSent,
    Done,
    Failed,
}

/// The fixed command sequences: WPA2 sets the security knobs and hands over the PMK
/// before `join`; open only clears the security state.
const WPA2_SEQUENCE: [&str; 5] = ["wsec", "wpa_auth", "sup_wpa", "wsec_pmk", "join"];
const OPEN_SEQUENCE: [&str; 4] = ["wsec", "wpa_auth", "sup_wpa", "join"];

/// The join state machine. Time is fed in ([`poll`](Self::poll)); commands are handed out
/// one per [`step`](Self::step) call into a caller buffer.
pub struct Join<'a> {
    req: JoinRequest<'a>,
    timeout_ms: u32,
    started_ms: u32,
    state: State,
}

impl<'a> Join<'a> {
    /// Starts a join at time `now_ms`; the verdict must arrive within `timeout_ms`.
    /// WPA3/SAE cannot be expressed here (see the module header) — attempts are refused
    /// with [`Error::UnsupportedSecurity`] by the caller mapping a scanned
    /// [`crate::scan::Security::Wpa3Sae`].
    pub fn new(req: JoinRequest<'a>, now_ms: u32, timeout_ms: u32) -> Self {
        Self {
            req,
            timeout_ms,
            started_ms: now_ms,
            state: State::Command(0),
        }
    }

    fn wpa2(&self) -> bool {
        matches!(self.req.security, JoinSecurity::Wpa2Psk { .. })
    }

    /// The PMK of a WPA2 request (None for open).
    fn pmk(&self) -> Option<&[u8; 32]> {
        match &self.req.security {
            JoinSecurity::Wpa2Psk { pmk } => Some(pmk),
            JoinSecurity::Open => None,
        }
    }

    /// Issues the next command into `out`, or reports [`JoinStep::WaitEvents`] (again) once
    /// everything is issued.
    pub fn step(&mut self, out: &mut [u8]) -> Result<JoinStep, Error> {
        match self.state {
            State::Command(i) => {
                let seq: &[&str] = if self.wpa2() {
                    &WPA2_SEQUENCE
                } else {
                    &OPEN_SEQUENCE
                };
                let Some(&name) = seq.get(i) else {
                    self.state = State::AwaitEvents {
                        ssid_ok: false,
                        psk_ok: !self.wpa2(),
                    };
                    return Ok(JoinStep::WaitEvents);
                };
                self.state = State::Command(i + 1);
                match name {
                    "wsec" => {
                        let wsec = if self.wpa2() {
                            ioctl::WSEC_AES
                        } else {
                            ioctl::WSEC_NONE
                        };
                        Ok(JoinStep::IovarSet(ioctl::encode_iovar_set(
                            name,
                            &wsec.to_le_bytes(),
                            out,
                        )?))
                    }
                    "wpa_auth" => {
                        let auth = if self.wpa2() {
                            ioctl::WPA2_AUTH_PSK
                        } else {
                            ioctl::WPA_AUTH_DISABLED
                        };
                        Ok(JoinStep::IovarSet(ioctl::encode_iovar_set(
                            name,
                            &auth.to_le_bytes(),
                            out,
                        )?))
                    }
                    "sup_wpa" => Ok(JoinStep::IovarSet(ioctl::encode_sup_wpa_iovar(
                        self.wpa2(),
                        out,
                    )?)),
                    "wsec_pmk" => {
                        // The PMK step is the ioctl (268), not an iovar.
                        let Some(pmk) = self.pmk() else {
                            self.state = State::Failed;
                            return Err(Error::InvalidState);
                        };
                        ioctl::encode_wsec_pmk_hex(pmk, out)?;
                        Ok(JoinStep::SetWsecPmk)
                    }
                    "join" => {
                        let bssid = self.req.bssid.unwrap_or([0xFF; 6]);
                        let len =
                            ioctl::encode_join_iovar(self.req.ssid, bssid, self.req.chanspec, out)?;
                        Ok(JoinStep::IovarSet(len))
                    }
                    _ => {
                        self.state = State::Failed;
                        Err(Error::InvalidFormat)
                    }
                }
            }
            State::FallbackSsid => {
                ioctl::encode_set_ssid(self.req.ssid, out)?;
                self.state = State::FallbackSent;
                Ok(JoinStep::SetSsid)
            }
            State::FallbackSent => {
                self.state = State::AwaitEvents {
                    ssid_ok: false,
                    psk_ok: !self.wpa2(),
                };
                Ok(JoinStep::WaitEvents)
            }
            State::AwaitEvents { .. } => Ok(JoinStep::WaitEvents),
            State::Done | State::Failed => Err(Error::InvalidState),
        }
    }

    /// Marks the just-issued command as refused by the dongle. Only the `join` iovar has a
    /// fallback (`WLC_SET_SSID`, as brcmfmac does) — the next [`step`](Self::step) yields
    /// [`JoinStep::SetSsid`] — any other refused command fails the join, as does a refused
    /// fallback. Returns the verdict when the join reached one.
    pub fn on_command_error(&mut self) -> Option<JoinOutcome> {
        let seq_len = if self.wpa2() {
            WPA2_SEQUENCE.len()
        } else {
            OPEN_SEQUENCE.len()
        };
        match self.state {
            // The join iovar is the sequence's last command.
            State::Command(i) if i == seq_len => {
                self.state = State::FallbackSsid;
                None
            }
            State::Command(_) | State::FallbackSsid | State::FallbackSent => {
                self.state = State::Failed;
                Some(JoinOutcome::Failed(JoinFailure::Firmware))
            }
            _ => None,
        }
    }

    /// Feeds one firmware event; returns the verdict when the join reached one.
    pub fn on_event(&mut self, ev: &FwEvent<'_>) -> Option<JoinOutcome> {
        let State::AwaitEvents { ssid_ok, psk_ok } = self.state else {
            return None; // events before the commands are issued are not ours
        };
        match ev.event_type {
            WLC_E_SET_SSID => {
                if ev.status == WLC_E_STATUS_SUCCESS {
                    if psk_ok {
                        Some(self.complete(ev.addr))
                    } else {
                        // brcmfmac sets ASSOC_SUCCESS and waits for PSK_SUP.
                        self.state = State::AwaitEvents {
                            ssid_ok: true,
                            psk_ok,
                        };
                        None
                    }
                } else if ev.status == WLC_E_STATUS_NO_NETWORKS {
                    Some(self.fail(JoinFailure::NoNetworks))
                } else {
                    Some(self.fail(JoinFailure::SetSsid(ev.status)))
                }
            }
            WLC_E_PSK_SUP => match ev.status {
                WLC_E_STATUS_FWSUP_COMPLETED => {
                    if ssid_ok {
                        Some(self.complete(ev.addr))
                    } else {
                        self.state = State::AwaitEvents {
                            ssid_ok,
                            psk_ok: true,
                        };
                        None
                    }
                }
                WLC_E_STATUS_FWSUP_WAIT_M1 | WLC_E_STATUS_FWSUP_PREP_M2 => None,
                _ => {
                    // Any other PSK_SUP during the join is a failed handshake state
                    // (brcmf_is_nonetwork), the firmware's own timeout included.
                    Some(self.fail(JoinFailure::PskSup {
                        status: ev.status,
                        reason: ev.reason,
                    }))
                }
            },
            WLC_E_DEAUTH | WLC_E_DEAUTH_IND | WLC_E_DISASSOC | WLC_E_DISASSOC_IND => {
                Some(self.fail(JoinFailure::Disconnected { reason: ev.reason }))
            }
            WLC_E_LINK => {
                if ev.status == WLC_E_STATUS_NO_NETWORKS {
                    Some(self.fail(JoinFailure::NoNetworks))
                } else if ev.flags & EVENT_MSG_LINK == 0 {
                    // Link down during the join.
                    Some(self.fail(JoinFailure::Disconnected { reason: ev.reason }))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// The caller's clock: a verdict must have arrived by `started_ms + timeout_ms`.
    pub fn poll(&mut self, now_ms: u32) -> Option<JoinOutcome> {
        if let State::AwaitEvents { .. } = self.state {
            let waited = now_ms.wrapping_sub(self.started_ms);
            if waited >= self.timeout_ms {
                return Some(self.fail(JoinFailure::Timeout));
            }
        }
        None
    }

    fn complete(&mut self, bssid: [u8; 6]) -> JoinOutcome {
        self.state = State::Done;
        JoinOutcome::Connected {
            bssid,
            channel: ioctl::chanspec_channel(self.req.chanspec),
        }
    }

    fn fail(&mut self, why: JoinFailure) -> JoinOutcome {
        self.state = State::Failed;
        JoinOutcome::Failed(why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ioctl::{
        BRCM_ETHERTYPE_EVENT, BRCM_ILCP_BCM_SUBTYPE_EVENT, BRCM_ILCP_SUBTYPE_VENDOR_LONG,
        BRCM_OUI, WLC_E_STATUS_FWSUP_WAIT_M1,
    };
    use crate::read_u32_le;
    use crate::read_u16_le;
    use crate::scan::chanspec_2g;

    /// A hand-built `0x886c` event frame, exactly as `FwEvent::parse` expects it:
    /// Ethernet (14) + `bcmeth_hdr` (10) + big-endian `brcmf_event_msg_be` (48 bytes,
    /// fweh.h), datalen 0. The caller owns the frame buffer.
    fn frame<'a>(
        f: &'a mut [u8; 72],
        event: u32,
        status: u32,
        reason: u32,
        flags: u16,
        addr: [u8; 6],
    ) -> FwEvent<'a> {
        *f = [0u8; 72];
        f[12..14].copy_from_slice(&BRCM_ETHERTYPE_EVENT.to_be_bytes());
        f[14..16].copy_from_slice(&BRCM_ILCP_SUBTYPE_VENDOR_LONG.to_be_bytes());
        f[16..18].copy_from_slice(&58u16.to_be_bytes());
        f[18] = 0;
        f[19..22].copy_from_slice(&BRCM_OUI);
        f[22..24].copy_from_slice(&BRCM_ILCP_BCM_SUBTYPE_EVENT.to_be_bytes());
        f[24..26].copy_from_slice(&2u16.to_be_bytes());
        f[26..28].copy_from_slice(&flags.to_be_bytes());
        f[28..32].copy_from_slice(&event.to_be_bytes());
        f[32..36].copy_from_slice(&status.to_be_bytes());
        f[36..40].copy_from_slice(&reason.to_be_bytes());
        f[48..54].copy_from_slice(&addr);
        FwEvent::parse(f).unwrap()
    }

    const AP: [u8; 6] = [0x18, 0xE8, 0x29, 0x11, 0x22, 0x33];
    const PMK: [u8; 32] = {
        let mut p = [0u8; 32];
        let mut i = 0;
        while i < 32 {
            p[i] = i as u8;
            i += 1;
        }
        p
    };

    fn wpa2_join() -> Join<'static> {
        Join::new(
            JoinRequest::new(
                b"MyHome",
                Some(AP),
                chanspec_2g(6),
                JoinSecurity::Wpa2Psk { pmk: PMK },
            )
            .unwrap(),
            100,
            20_000,
        )
    }

    fn open_join() -> Join<'static> {
        Join::new(
            JoinRequest::new(b"Cafe", Some(AP), chanspec_2g(11), JoinSecurity::Open).unwrap(),
            0,
            30_000,
        )
    }

    fn read_step(j: &mut Join<'_>, buf: &mut [u8]) -> JoinStep {
        j.step(buf).unwrap()
    }

    /// The WPA2 sequence byte for byte: `wsec` AES, `wpa_auth` WPA2_AUTH_PSK, `sup_wpa` 1,
    /// the hex-form PMK ioctl record, then the `join` iovar.
    #[test]
    fn wpa2_join_sequence_bytes() {
        let mut j = wpa2_join();
        let mut buf = [0u8; 256];
        let mut ef = [0u8; 72];
        let mut n;

        n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(9));
        assert_eq!(&buf[..9], b"wsec\0\x04\0\0\0");

        n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(13));
        assert_eq!(&buf[..13], b"wpa_auth\0\x80\0\0\0");

        n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(12));
        assert_eq!(&buf[..12], b"sup_wpa\0\x01\0\0\0");

        n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::SetWsecPmk);
        assert_eq!(&buf[..2], &64u16.to_le_bytes());
        assert_eq!(&buf[2..4], &1u16.to_le_bytes());
        assert_eq!(&buf[4..6], b"00");
        assert_eq!(&buf[6..8], b"01");
        assert_eq!(&buf[4 + 60..4 + 62], b"1e");
        assert_eq!(&buf[4 + 62..4 + 64], b"1f");

        n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(5 + 70));
        assert_eq!(&buf[..5], b"join\0");
        assert_eq!(read_u32_le(&buf, 5).unwrap(), 6);
        assert_eq!(&buf[9..15], b"MyHome");
        assert_eq!(buf[5 + 36], 0xFF); // scan_type = -1
        assert_eq!(&buf[5 + 52..5 + 56], &(-1i32).to_le_bytes()); // home_time = -1
        assert_eq!(&buf[5 + 56..5 + 62], &AP);
        assert_eq!(read_u32_le(&buf, 5 + 62).unwrap(), 1);
        assert_eq!(read_u16_le(&buf, 5 + 66).unwrap(), chanspec_2g(6));

        // Everything issued: wait for events (idempotently).
        assert_eq!(read_step(&mut j, &mut buf), JoinStep::WaitEvents);
        assert_eq!(read_step(&mut j, &mut buf), JoinStep::WaitEvents);

        // The two link-up conditions, in PSK_SUP-first order: interim handshake progress
        // does not resolve the join, COMPLETED arms it, SET_SSID completes it.
        assert_eq!(j.on_event(&frame(&mut ef, WLC_E_PSK_SUP, WLC_E_STATUS_FWSUP_WAIT_M1, 0, 0, AP)), None);
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_PSK_SUP, WLC_E_STATUS_FWSUP_COMPLETED, 0, 0, AP)),
            None
        );
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_SET_SSID, WLC_E_STATUS_SUCCESS, 0, 0, AP)),
            Some(JoinOutcome::Connected {
                bssid: AP,
                channel: 6,
            })
        );
        // Terminal: the machine refuses more steps.
        assert_eq!(j.step(&mut buf), Err(Error::InvalidState));
    }

    /// The same verdict with the events in SET_SSID-first order.
    #[test]
    fn wpa2_ssid_before_psk() {
        let mut j = wpa2_join();
        let mut buf = [0u8; 256];
        let mut ef = [0u8; 72];
        while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_SET_SSID, WLC_E_STATUS_SUCCESS, 0, 0, AP)),
            None
        );
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_PSK_SUP, WLC_E_STATUS_FWSUP_COMPLETED, 0, 0, AP)),
            Some(JoinOutcome::Connected {
                bssid: AP,
                channel: 6,
            })
        );
    }

    /// An open network skips the PMK ioctl and connects on `SET_SSID SUCCESS` alone.
    #[test]
    fn open_join_sequence_and_success() {
        let mut j = open_join();
        let mut buf = [0u8; 256];
        let mut ef = [0u8; 72];
        let n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(9));
        assert_eq!(&buf[..9], b"wsec\0\0\0\0\0");
        let n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(13));
        assert_eq!(&buf[..13], b"wpa_auth\0\0\0\0\0");
        let n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(12));
        assert_eq!(&buf[..12], b"sup_wpa\0\0\0\0\0");
        let n = read_step(&mut j, &mut buf);
        assert_eq!(n, JoinStep::IovarSet(5 + 70));
        assert_eq!(read_u32_le(&buf, 5 + 62).unwrap(), 1);
        assert_eq!(read_u16_le(&buf, 5 + 66).unwrap(), chanspec_2g(11));
        assert_eq!(read_step(&mut j, &mut buf), JoinStep::WaitEvents);
        // Events before the commands are issued are not ours.
        let mut early = open_join();
        assert_eq!(early.on_event(&frame(&mut ef, WLC_E_SET_SSID, WLC_E_STATUS_SUCCESS, 0, 0, AP)), None);
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_SET_SSID, WLC_E_STATUS_SUCCESS, 0, 0, AP)),
            Some(JoinOutcome::Connected {
                bssid: AP,
                channel: 11,
            })
        );
    }

    /// Every failure path, with the firmware's own status/reason carried out.
    #[test]
    fn failure_paths() {
        let mut buf = [0u8; 256];
        let mut ef = [0u8; 72];

        // SET_SSID without networks.
        let mut j = wpa2_join();
        while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_SET_SSID, WLC_E_STATUS_NO_NETWORKS, 0, 0, AP)),
            Some(JoinOutcome::Failed(JoinFailure::NoNetworks))
        );

        // SET_SSID with another error status.
        let mut j = wpa2_join();
        while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_SET_SSID, 16, 0, 0, AP)),
            Some(JoinOutcome::Failed(JoinFailure::SetSsid(16)))
        );

        // PSK_SUP handshake timeout.
        let mut j = wpa2_join();
        while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_PSK_SUP, 7, 15, 0, AP)),
            Some(JoinOutcome::Failed(JoinFailure::PskSup {
                status: 7,
                reason: 15
            }))
        );

        // Deauth and disassociation (reason = 802.11 code 3, class 2 frame from non-AP).
        for event in [WLC_E_DEAUTH, WLC_E_DEAUTH_IND, WLC_E_DISASSOC, WLC_E_DISASSOC_IND] {
            let mut j = wpa2_join();
            while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
            assert_eq!(
                j.on_event(&frame(&mut ef, event, 0, 3, 0, AP)),
                Some(JoinOutcome::Failed(JoinFailure::Disconnected { reason: 3 }))
            );
        }

        // LINK down (no LINK flag) fails; LINK up is not a verdict.
        let mut j = wpa2_join();
        while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_LINK, 0, 0, 0, AP)),
            Some(JoinOutcome::Failed(JoinFailure::Disconnected { reason: 0 }))
        );
        let mut j = wpa2_join();
        while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
        assert_eq!(j.on_event(&frame(&mut ef, WLC_E_LINK, 0, 0, EVENT_MSG_LINK, AP)), None);
    }

    /// The caller's timeout and the `WLC_SET_SSID` fallback for a refused join iovar.
    #[test]
    fn timeout_and_ssid_fallback() {
        let mut buf = [0u8; 256];
        let mut ef = [0u8; 72];
        let mut j = wpa2_join();
        while let JoinStep::IovarSet(_) | JoinStep::SetWsecPmk = j.step(&mut buf).unwrap() {}
        assert_eq!(j.poll(100 + 19_999), None);
        assert_eq!(
            j.poll(100 + 20_000),
            Some(JoinOutcome::Failed(JoinFailure::Timeout))
        );

        // The join iovar refused: the fallback sequence is the WLC_SET_SSID payload.
        let mut j = wpa2_join();
        for _ in 0..5 {
            j.step(&mut buf).unwrap();
        }
        assert_eq!(j.on_command_error(), None);
        let n = j.step(&mut buf).unwrap();
        assert_eq!(n, JoinStep::SetSsid);
        assert_eq!(read_u32_le(&buf, 0).unwrap(), 6);
        assert_eq!(&buf[4..10], b"MyHome");
        assert_eq!(&buf[10..36], &[0u8; 26]);
        assert_eq!(j.step(&mut buf).unwrap(), JoinStep::WaitEvents);
        // Success arrives through the fallback path too.
        assert_eq!(
            j.on_event(&frame(&mut ef, WLC_E_SET_SSID, WLC_E_STATUS_SUCCESS, 0, 0, AP)),
            None
        );
        assert_eq!(
            j.on_event(&frame(
                &mut ef,
                WLC_E_PSK_SUP,
                WLC_E_STATUS_FWSUP_COMPLETED,
                0,
                0,
                AP
            )),
            Some(JoinOutcome::Connected {
                bssid: AP,
                channel: 6,
            })
        );

        // Refusing the fallback WLC_SET_SSID fails the join as Firmware.
        let mut j = wpa2_join();
        for _ in 0..5 {
            j.step(&mut buf).unwrap();
        }
        assert_eq!(j.on_command_error(), None);
        assert_eq!(j.step(&mut buf).unwrap(), JoinStep::SetSsid);
        assert_eq!(
            j.on_command_error(),
            Some(JoinOutcome::Failed(JoinFailure::Firmware))
        );

        // A refused fallback fails the join outright; so does any refused setup command.
        let mut j = wpa2_join();
        assert_eq!(j.step(&mut buf).unwrap(), JoinStep::IovarSet(9));
        assert_eq!(
            j.on_command_error(),
            Some(JoinOutcome::Failed(JoinFailure::Firmware))
        );
    }

    /// SSID bounds and the broadcast-BSSID form (join by SSID alone).
    #[test]
    fn request_bounds_and_broadcast() {
        assert_eq!(
            JoinRequest::new(b"", None, 0, JoinSecurity::Open).unwrap_err(),
            Error::InvalidLength
        );
        assert_eq!(
            JoinRequest::new(&[b'a'; 33], None, 0, JoinSecurity::Open).unwrap_err(),
            Error::InvalidLength
        );
        let mut buf = [0u8; 256];
        let mut j = Join::new(
            JoinRequest::new(b"Solo", None, 0, JoinSecurity::Open).unwrap(),
            0,
            1000,
        );
        for _ in 0..3 {
            let _ = j.step(&mut buf).unwrap();
        }
        let n = j.step(&mut buf).unwrap();
        assert_eq!(n, JoinStep::IovarSet(5 + 68));
        assert_eq!(&buf[5 + 56..5 + 62], &[0xFF; 6]);
    }
}
