//! Escan: the scan request and the scan result list (IEEE 802.11 scan → BSS records).
//!
//! Protocol facts from Linux `brcmfmac` (ISC, drivers/net/wireless/broadcom/brcm80211/
//! brcmfmac/): the scan runs through the `escan` iovar ([`ioctl::encode_escan_iovar`]);
//! results arrive as `WLC_E_ESCAN_RESULT` events whose data is a `brcmf_escan_result_le`
//! (buflen, version, sync_id, bss_count, one `brcmf_bss_info_le`). The firmware sends
//! exactly one BSS record per event: cfg80211.c `brcmf_cfg80211_escan_handler` rejects
//! `bss_count != 1` and a record whose `length` is not `buflen - 12`
//! (`WL_ESCAN_RESULTS_FIXED_SIZE`); `status == PARTIAL` carries results, `SUCCESS` ends a
//! complete scan, anything else ends an aborted one. Security classification reads the RSN
//! IE the record already carries ([`ioctl::BssInfo::rsn_ie`]): an AKM suite `00-0F-AC:8`
//! (SAE) means WPA3, `00-0F-AC:2` (PSK) means WPA2-PSK.

use crate::ioctl::{
    self, BssInfo, EscanResult, FwEvent, CAP_PRIVACY, WLC_E_ESCAN_RESULT, WLC_E_STATUS_ABORT,
    WLC_E_STATUS_PARTIAL,
};
use crate::{read_u16_le, read_u32_le, Error};

/// The scan result list is capped (the real escan buffer holds far more; the caller only
/// shows the strongest handful).
pub const SCAN_RESULTS_MAX: usize = 64;

/// `BRCMF_ESCAN_BUF_SIZE`: the largest `buflen` accepted in an escan event.
pub const ESCAN_BUF_MAX: usize = 64 * 1024;

/// `WL_ESCAN_RESULTS_FIXED_SIZE`: the `brcmf_escan_result_le` header before the record.
pub const ESCAN_RESULTS_FIXED_SIZE: usize = 12;

/// The 2.4 GHz chanspec of a 20 MHz channel (`WL_CHANSPEC_BAND_2G` | channel), the encoding
/// used for both the escan channel list and the join chanspec.
pub const fn chanspec_2g(channel: u8) -> u16 {
    0x1000 | channel as u16
}

/// The 2.4 GHz chanspecs scanned when the caller asks for all channels (1..=13: the FCC +
/// ETSI set for the iPhone 6's world radio; a region without channel 13 simply never
/// answers on it).
pub const ALL_2G_CHANSPEC_LIST: [u16; 13] = [
    chanspec_2g(1),
    chanspec_2g(2),
    chanspec_2g(3),
    chanspec_2g(4),
    chanspec_2g(5),
    chanspec_2g(6),
    chanspec_2g(7),
    chanspec_2g(8),
    chanspec_2g(9),
    chanspec_2g(10),
    chanspec_2g(11),
    chanspec_2g(12),
    chanspec_2g(13),
];

/// Builds the `escan` iovar buffer for an active scan of `channels` (chanspecs, e.g.
/// [`ALL_2G_CHANSPEC_LIST`]): ioctl `WLC_SET_VAR` (263) with `buf[..len]`.
pub fn encode_scan_request(sync_id: u16, channels: &[u16], out: &mut [u8]) -> Result<usize, Error> {
    if channels.is_empty() {
        return Err(Error::InvalidLength);
    }
    ioctl::encode_escan_iovar(sync_id, ioctl::WL_SCAN_ACTION_START, None, channels, out)
}

/// The security a scanned network offers, from the RSN IE (802.11) and the WPA vendor IE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// No RSN IE, no WPA IE, no privacy bit.
    Open,
    /// RSN with AKM `00-0F-AC:2` (PSK): joinable with [`crate::join`].
    Wpa2Psk,
    /// RSN with AKM `00-0F-AC:8` (SAE): reported as unsupported, never joined.
    Wpa3Sae,
    /// Anything else the firmware supplicant cannot join: 802.1X AKMs, WEP (privacy bit
    /// without an RSN IE), WPA1 (vendor IE), or an RSN IE too malformed to classify.
    Other,
}

/// One scanned network (owned, so the list outlives the event buffer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanResult {
    pub bssid: [u8; 6],
    /// SSID bytes (up to 32; [`ssid`](Self::ssid) returns the live slice).
    ssid: [u8; 32],
    ssid_len: u8,
    /// Primary 20 MHz channel number.
    pub channel: u8,
    /// Signal strength in dBm (negative).
    pub rssi: i16,
    pub security: Security,
}

impl ScanResult {
    pub fn ssid(&self) -> &[u8] {
        &self.ssid[..usize::from(self.ssid_len)]
    }

    fn from_bss(bss: &BssInfo<'_>) -> Result<Self, Error> {
        let mut ssid = [0u8; 32];
        if bss.ssid.len() > 32 {
            return Err(Error::InvalidLength);
        }
        ssid[..bss.ssid.len()].copy_from_slice(bss.ssid);
        Ok(Self {
            bssid: bss.bssid,
            ssid,
            ssid_len: bss.ssid.len() as u8,
            channel: bss.channel,
            rssi: bss.rssi,
            security: classify(bss),
        })
    }
}

/// Classifies a BSS record's security from its IEs and capability bits. Malformed RSN IEs
/// classify as [`Security::Other`] (never an error: one hostile beacon must not kill a
/// scan), after the walk in [`ioctl::BssInfo::parse`] has already bounded the IE bytes.
pub fn classify(bss: &BssInfo<'_>) -> Security {
    match (bss.rsn_ie, bss.wpa_ie) {
        (Some(rsn), _) => classify_rsn(rsn),
        (None, Some(_)) => Security::Other, // WPA1
        (None, None) => {
            if bss.capability & CAP_PRIVACY != 0 {
                Security::Other // WEP, or privacy without an advertised suite
            } else {
                Security::Open
            }
        }
    }
}

/// Reads the AKM suite list of an RSN IE (whole IE: id, length, then the body
/// `version (2) || group cipher (4) || pairwise count (2) || pairwise suites (4n) ||
/// akm count (2) || akm suites (4n)`). Any shape that does not parse classifies as
/// [`Security::Other`].
fn classify_rsn(rsn: &[u8]) -> Security {
    let other = Security::Other;
    if rsn.len() < 2 {
        return other;
    }
    let body = &rsn[2..];
    if body.len() < 8 {
        return other;
    }
    let pairwise = u16::from(body[6]) | (u16::from(body[7]) << 8);
    let Some(tail) = body.get(8 + 4 * usize::from(pairwise)..) else {
        return other;
    };
    if tail.len() < 2 {
        return other;
    }
    let count = u16::from(tail[0]) | (u16::from(tail[1]) << 8);
    let Some(suites) = tail.get(2..2 + 4 * usize::from(count)) else {
        return other;
    };
    let (mut sae, mut psk) = (false, false);
    for suite in suites.as_chunks::<4>().0 {
        if suite[..3] != [0x00, 0x0F, 0xAC] {
            continue;
        }
        match suite[3] {
            2 => psk = true,
            8 => sae = true,
            _ => {}
        }
    }
    if sae {
        Security::Wpa3Sae
    } else if psk {
        Security::Wpa2Psk
    } else {
        Security::Other
    }
}

/// Whether more `WLC_E_ESCAN_RESULT` events are expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanProgress {
    /// Scan still running (partial results so far).
    More,
    /// Scan finished (`status != PARTIAL`); the list is final.
    Done,
}

/// The accumulating scan result list: one entry per BSSID (the newest record wins),
/// capped at [`SCAN_RESULTS_MAX`] — further new BSSes are dropped, updates to known ones
/// always apply.
#[derive(Debug, Clone, Copy)]
pub struct ScanList {
    sync_id: Option<u16>,
    entries: [Option<ScanResult>; SCAN_RESULTS_MAX],
}

impl ScanList {
    /// An empty list with no scan attached.
    pub const fn new() -> Self {
        Self {
            sync_id: None,
            entries: [None; SCAN_RESULTS_MAX],
        }
    }

    /// Starts a scan: forgets previous results and stamps every following event's
    /// `sync_id` against this one (stale events from an earlier escan are ignored).
    pub fn begin(&mut self, sync_id: u16) {
        self.sync_id = Some(sync_id);
        self.entries = [None; SCAN_RESULTS_MAX];
    }

    /// Feeds one firmware event. Events that are not escan results, belong to another
    /// scan, or are aborted are ignored; partial results are added (hostile frames return
    /// `Err` and change nothing); a non-partial status ends the scan
    /// ([`ScanProgress::Done`]).
    pub fn ingest(&mut self, ev: &FwEvent<'_>) -> Result<ScanProgress, Error> {
        if ev.event_type != WLC_E_ESCAN_RESULT {
            return Ok(ScanProgress::More);
        }
        if ev.status == WLC_E_STATUS_ABORT {
            return Ok(ScanProgress::Done);
        }
        if ev.status == WLC_E_STATUS_PARTIAL {
            if let Some(sync_id) = partial_sync_id(ev.data) {
                if Some(sync_id) != self.sync_id {
                    // A result from a scan this list is not tracking (brcmfmac: "result
                    // without cfg80211 request").
                    return Ok(ScanProgress::More);
                }
                self.ingest_partial(ev.data)?;
            }
            Ok(ScanProgress::More)
        } else {
            Ok(ScanProgress::Done)
        }
    }

    /// Adds one partial-result event's record, with brcmfmac's acceptance rules:
    /// `bss_count == 1`, `buflen` within the event data and [`ESCAN_BUF_MAX`], and the
    /// record's own `length` field equal to `buflen - 12`.
    fn ingest_partial(&mut self, data: &[u8]) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(()); // an escan event without payload carries no record
        }
        if read_u32_le(data, 0)? as usize > ESCAN_BUF_MAX {
            return Err(Error::InvalidLength);
        }
        let es = EscanResult::parse(data)?;
        if es.bss_count != 1 {
            return Err(Error::InvalidLength);
        }
        let record = BssInfo::parse(&data[ESCAN_RESULTS_FIXED_SIZE..es.buflen])?;
        // The record's own `length` (offset 4) must exactly fill the declared buffer.
        let record_len = read_u32_le(data, 12 + 4)? as usize;
        if record_len + ESCAN_RESULTS_FIXED_SIZE != es.buflen {
            return Err(Error::InvalidLength);
        }
        let entry = ScanResult::from_bss(&record)?;
        if let Some(known) = self
            .entries
            .iter_mut()
            .flatten()
            .find(|e| e.bssid == entry.bssid)
        {
            // Same BSSID: refresh in place (the newest beacon wins).
            *known = entry;
            return Ok(());
        }
        if let Some(slot) = self.entries.iter_mut().find(|s| s.is_none()) {
            *slot = Some(entry);
        }
        Ok(())
    }

    /// The results collected so far.
    pub fn iter(&self) -> impl Iterator<Item = &ScanResult> {
        self.entries.iter().flatten()
    }

    pub fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for ScanList {
    fn default() -> Self {
        Self::new()
    }
}

/// The `sync_id` of a partial escan event's payload (offset 8 in
/// `brcmf_escan_result_le`), when the payload is long enough to hold one.
fn partial_sync_id(data: &[u8]) -> Option<u16> {
    if data.len() < 10 {
        return None;
    }
    read_u16_le(data, 8).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};
    use crate::ioctl::{
        BRCM_ETHERTYPE_EVENT, BRCM_ILCP_BCM_SUBTYPE_EVENT, BRCM_ILCP_SUBTYPE_VENDOR_LONG,
        BRCM_OUI, WLC_E_STATUS_SUCCESS,
    };

    const AP: [u8; 6] = [0x18, 0xE8, 0x29, 0xAA, 0xBB, 0xCC];

    /// One `brcmf_bss_info_le` record, hand-built per fwil_types.h (version 109):
    /// version (0), length (4), BSSID (8), beacon_period (14), capability (16),
    /// SSID_len (18), SSID (19), chanspec (72), dtim (76), RSSI (78), ie_offset (116),
    /// ie_length (120), SNR (124); the IEs follow the 126-byte fixed part.
    fn bss_record(
        bssid: [u8; 6],
        ssid: &[u8],
        chanspec: u16,
        rssi: i16,
        capability: u16,
        ies: &[u8],
    ) -> Vec<u8> {
        let mut rec = vec![0u8; 126 + ies.len()];
        rec[..4].copy_from_slice(&109u32.to_le_bytes());
        let rec_len = rec.len() as u32;
        rec[4..8].copy_from_slice(&rec_len.to_le_bytes());
        rec[8..14].copy_from_slice(&bssid);
        rec[14..16].copy_from_slice(&100u16.to_le_bytes());
        rec[16..18].copy_from_slice(&capability.to_le_bytes());
        rec[18] = ssid.len() as u8;
        rec[19..19 + ssid.len()].copy_from_slice(ssid);
        rec[72..74].copy_from_slice(&chanspec.to_le_bytes());
        rec[74] = 1; // dtim_period
        rec[76] = 2; // nss? (unused; kept non-zero to spot offset slips)
        rec[78..80].copy_from_slice(&(rssi as u16).to_le_bytes());
        rec[116..118].copy_from_slice(&126u16.to_le_bytes());
        rec[120..124].copy_from_slice(&(ies.len() as u32).to_le_bytes());
        rec[124..126].copy_from_slice(&35u16.to_le_bytes());
        rec[126..].copy_from_slice(ies);
        rec
    }

    /// A full `WLC_E_ESCAN_RESULT` event frame: Ethernet (14) + `bcmeth_hdr` (10) +
    /// big-endian `brcmf_event_msg_be` (48) with `datalen`, then the
    /// `brcmf_escan_result_le` payload (buflen, version 2, sync_id, bss_count, record).
    fn escan_event(status: u32, sync_id: u16, bss_count: u16, record: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&((12 + record.len()) as u32).to_le_bytes());
        payload.extend_from_slice(&2u32.to_le_bytes()); // escan version
        payload.extend_from_slice(&sync_id.to_le_bytes());
        payload.extend_from_slice(&bss_count.to_le_bytes());
        payload.extend_from_slice(record);

        let mut f = vec![0u8; 72 + payload.len()];
        f[12..14].copy_from_slice(&BRCM_ETHERTYPE_EVENT.to_be_bytes());
        f[14..16].copy_from_slice(&BRCM_ILCP_SUBTYPE_VENDOR_LONG.to_be_bytes());
        f[16..18].copy_from_slice(&(58u16).to_be_bytes());
        f[18] = 0;
        f[19..22].copy_from_slice(&BRCM_OUI);
        f[22..24].copy_from_slice(&BRCM_ILCP_BCM_SUBTYPE_EVENT.to_be_bytes());
        f[24..26].copy_from_slice(&2u16.to_be_bytes());
        f[28..32].copy_from_slice(&WLC_E_ESCAN_RESULT.to_be_bytes());
        f[32..36].copy_from_slice(&status.to_be_bytes());
        f[44..48].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        f[48..54].copy_from_slice(&AP);
        f[54..59].copy_from_slice(b"wlan0");
        f[72..].copy_from_slice(&payload);
        f
    }

    /// RSN IE (id 48): version 1, group CCMP, one pairwise CCMP, the given AKM suites.
    fn rsn_ie(akms: &[[u8; 4]]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&1u16.to_le_bytes()); // version
        body.extend_from_slice(&[0x00, 0x0F, 0xAC, 0x04]); // group CCMP
        body.extend_from_slice(&1u16.to_le_bytes()); // pairwise count
        body.extend_from_slice(&[0x00, 0x0F, 0xAC, 0x04]); // pairwise CCMP
        body.extend_from_slice(&(akms.len() as u16).to_le_bytes());
        for akm in akms {
            body.extend_from_slice(akm);
        }
        let mut ie = vec![48u8, body.len() as u8];
        ie.extend_from_slice(&body);
        ie
    }

    const PSK_AKM: [u8; 4] = [0x00, 0x0F, 0xAC, 0x02];
    const SAE_AKM: [u8; 4] = [0x00, 0x0F, 0xAC, 0x08];
    const DOT1X_AKM: [u8; 4] = [0x00, 0x0F, 0xAC, 0x01];

    fn home_record(rssi: i16, ies: &[u8]) -> Vec<u8> {
        bss_record(AP, b"Home", chanspec_2g(6), rssi, 0x0411, ies)
    }

    /// Security classification from the RSN/WPA IEs and the privacy bit.
    #[test]
    fn security_classification() {
        let parse = |ies: &[u8], capability: u16| {
            let rec = bss_record(AP, b"Home", chanspec_2g(6), -50, capability, ies);
            classify(&BssInfo::parse(&rec).unwrap())
        };
        assert_eq!(parse(&rsn_ie(&[PSK_AKM]), 0x0411), Security::Wpa2Psk);
        assert_eq!(parse(&rsn_ie(&[SAE_AKM]), 0x0411), Security::Wpa3Sae);
        // WPA2/WPA3 transition: both AKMs; SAE wins so the caller reports unsupported.
        assert_eq!(
            parse(&rsn_ie(&[PSK_AKM, SAE_AKM]), 0x0411),
            Security::Wpa3Sae
        );
        assert_eq!(parse(&rsn_ie(&[DOT1X_AKM]), 0x0411), Security::Other);
        // A hostile RSN IE (truncated AKM list) classifies Other, never an error.
        assert_eq!(parse(&[48, 8, 1, 0, 0, 15, 172, 4, 1, 0], 0x0411), Security::Other);
        assert_eq!(parse(&[], 0x0411), Security::Other); // privacy bit, WEP era
        assert_eq!(parse(&[], 0x0401), Security::Open);
        // WPA1 vendor IE (id 221, OUI 00:50:F2:01).
        let wpa = [221u8, 6, 0x00, 0x50, 0xF2, 0x01, 0x01, 0x00];
        assert_eq!(parse(&wpa, 0x0411), Security::Other);
    }

    /// Ingest: partial results accumulate, deduplicate by BSSID (newest wins), a stale
    /// sync_id is ignored, DONE closes the scan.
    #[test]
    fn ingest_dedup_and_completion() {
        let mut list = ScanList::new();
        let mut buf = [0u8; 256];
        // Scan setup: the request the driver sends (and its golden bytes).
        let sync_id = 0xBEEF;
        let n = encode_scan_request(sync_id, &ALL_2G_CHANSPEC_LIST, &mut buf).unwrap();
        assert_eq!(&buf[..6], b"escan\0");
        assert_eq!(read_u32_le(&buf, 6).unwrap(), 1); // version
        assert_eq!(read_u16_le(&buf, 10).unwrap(), ioctl::WL_SCAN_ACTION_START);
        assert_eq!(read_u16_le(&buf, 12).unwrap(), sync_id);
        assert_eq!(read_u32_le(&buf, 6 + 68).unwrap(), 13); // channel_num
        assert_eq!(read_u16_le(&buf, 6 + 72).unwrap(), chanspec_2g(1));
        assert_eq!(n, 6 + 8 + 64 + 13 * 2);
        list.begin(sync_id);

        // A non-escan event does nothing.
        let mut other = escan_event(WLC_E_STATUS_PARTIAL, sync_id, 1, &home_record(-50, &rsn_ie(&[PSK_AKM])));
        other[28..32].copy_from_slice(&16u32.to_be_bytes()); // LINK
        assert_eq!(list.ingest(&FwEvent::parse(&other).unwrap()), Ok(ScanProgress::More));
        assert_eq!(list.len(), 0);

        // Two partials for the same BSSID: one entry, refreshed RSSI.
        let ev = escan_event(
            WLC_E_STATUS_PARTIAL,
            sync_id,
            1,
            &home_record(-60, &rsn_ie(&[PSK_AKM])),
        );
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Ok(ScanProgress::More));
        let ev = escan_event(
            WLC_E_STATUS_PARTIAL,
            sync_id,
            1,
            &home_record(-48, &rsn_ie(&[PSK_AKM])),
        );
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Ok(ScanProgress::More));
        assert_eq!(list.len(), 1);
        let home = list.iter().next().unwrap();
        assert_eq!(home.bssid, AP);
        assert_eq!(home.ssid(), b"Home");
        assert_eq!(home.channel, 6);
        assert_eq!(home.rssi, -48);
        assert_eq!(home.security, Security::Wpa2Psk);

        // A second AP lands as its own entry.
        let cafe = bss_record([1, 2, 3, 4, 5, 6], b"Cafe", chanspec_2g(11), -70, 0x0401, &rsn_ie(&[SAE_AKM]));
        let ev = escan_event(WLC_E_STATUS_PARTIAL, sync_id, 1, &cafe);
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Ok(ScanProgress::More));
        assert_eq!(list.len(), 2);

        // A stale sync_id (last scan's event replayed) is ignored.
        let ev = escan_event(WLC_E_STATUS_PARTIAL, 0xAAAA, 1, &home_record(-99, &rsn_ie(&[PSK_AKM])));
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Ok(ScanProgress::More));
        assert_eq!(list.len(), 2);
        assert_eq!(list.iter().find(|e| e.bssid == AP).unwrap().rssi, -48);

        // SUCCESS closes the scan; ABORT closes it too.
        let ev = escan_event(WLC_E_STATUS_SUCCESS, sync_id, 0, &[]);
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Ok(ScanProgress::Done));
        let ev = escan_event(WLC_E_STATUS_ABORT, sync_id, 1, &home_record(-50, &rsn_ie(&[PSK_AKM])));
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Ok(ScanProgress::Done));
    }

    /// Hostile frames: every field that brcmfmac validates is enforced, and a rejected
    /// event leaves the list untouched.
    #[test]
    fn hostile_events() {
        let mut list = ScanList::new();
        list.begin(7);
        let good = escan_event(
            WLC_E_STATUS_PARTIAL,
            7,
            1,
            &home_record(-50, &rsn_ie(&[PSK_AKM])),
        );
        list.ingest(&FwEvent::parse(&good).unwrap()).unwrap();
        assert_eq!(list.len(), 1);

        // bss_count != 1 (brcmfmac: "Invalid bss_count: ignoring").
        let ev = escan_event(WLC_E_STATUS_PARTIAL, 7, 2, &home_record(-50, &rsn_ie(&[PSK_AKM])));
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Err(Error::InvalidLength));

        // Record length that does not fill the declared buffer.
        let mut rec = home_record(-50, &rsn_ie(&[PSK_AKM]));
        let cut = rec.len() - 4;
        rec.truncate(cut);
        let ev = escan_event(WLC_E_STATUS_PARTIAL, 7, 1, &rec);
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Err(Error::InvalidLength));

        // buflen beyond the event data.
        let mut ev = escan_event(
            WLC_E_STATUS_PARTIAL,
            7,
            1,
            &home_record(-50, &rsn_ie(&[PSK_AKM])),
        );
        let payload_end = ev.len() - 12;
        ev[72..76].copy_from_slice(&((payload_end + 8) as u32).to_le_bytes());
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Err(Error::InvalidLength));

        // buflen beyond BRCMF_ESCAN_BUF_SIZE.
        let mut ev = escan_event(WLC_E_STATUS_PARTIAL, 7, 1, &home_record(-50, &rsn_ie(&[PSK_AKM])));
        ev[72..76].copy_from_slice(&((ESCAN_BUF_MAX + 12) as u32).to_le_bytes());
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Err(Error::InvalidLength));

        // A record whose own length field disagrees with the buffer.
        let mut rec = home_record(-50, &rsn_ie(&[PSK_AKM]));
        rec[4..8].copy_from_slice(&999u32.to_le_bytes());
        let ev = escan_event(WLC_E_STATUS_PARTIAL, 7, 1, &rec);
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Err(Error::InvalidLength));

        // An event too short to even hold a header: ignored (brcmfmac: "invalid event
        // data length"), the list keeps its entry. datalen is forced to 0 so the frame
        // itself still parses.
        let mut ev = escan_event(WLC_E_STATUS_PARTIAL, 7, 1, &[]);
        ev[44..48].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(list.ingest(&FwEvent::parse(&ev).unwrap()), Ok(ScanProgress::More));
        assert_eq!(list.len(), 1);
    }

    /// The result list is capped; new BSSes beyond the cap are dropped, updates still
    /// apply.
    #[test]
    fn capped_at_64() {
        let mut list = ScanList::new();
        list.begin(1);
        for i in 0u8..(SCAN_RESULTS_MAX as u8) + 4 {
            let rec = bss_record(
                [i, 0, 0, 0, 0, i],
                b"n",
                chanspec_2g(1 + i % 13),
                -40 - i16::from(i),
                0x0401,
                &rsn_ie(&[PSK_AKM]),
            );
            let ev = escan_event(WLC_E_STATUS_PARTIAL, 1, 1, &rec);
            list.ingest(&FwEvent::parse(&ev).unwrap()).unwrap();
        }
        assert_eq!(list.len(), SCAN_RESULTS_MAX);
        // A refresh of a stored BSSID still lands after the cap.
        let rec = bss_record([0, 0, 0, 0, 0, 0], b"n", chanspec_2g(1), -41, 0x0401, &rsn_ie(&[PSK_AKM]));
        let ev = escan_event(WLC_E_STATUS_PARTIAL, 1, 1, &rec);
        list.ingest(&FwEvent::parse(&ev).unwrap()).unwrap();
        assert_eq!(list.len(), SCAN_RESULTS_MAX);
        assert_eq!(list.iter().next().unwrap().rssi, -41);
    }
}
