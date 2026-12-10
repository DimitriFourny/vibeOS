//! Dongle ioctl/iovar encoders, `bss_info` / `escan` decoders, and Broadcom `0x886c` event parser.
//!
//! Zero heap allocations: all encoders write into caller-provided `&mut [u8]` buffers and all
//! decoders borrow directly from input slices with full bounds checks.
//!
//! Protocol facts (from Linux `brcmfmac/fwil.h`, `fwil_types.h`, and `fweh.h`, ISC):
//! - Iovars encode as `<name>\0` (for get) or `<name>\0<payload>` (for set) via `WLC_GET_VAR` (262)
//!   and `WLC_SET_VAR` (263).
//! - `wl_bss_info_le` (version 109) carries BSSID, SSID, chanspec, RSSI, and variable-length 802.11
//!   Information Elements at `ie_offset..ie_offset + ie_length`.
//! - Firmware events arrive in Ethernet frames with EtherType `0x886c`, Broadcom OUI `00:10:18`,
//!   and a big-endian `brcmf_event_msg_be` header.

use crate::{
    Error, read_u16_be, read_u16_le, read_u32_be, read_u32_le, write_u16_le, write_u32_le,
};

/// Broadcom dongle ioctl (`WLC_*` / `BRCMF_C_*`) command numbers.
pub const WLC_GET_MAGIC: u32 = 0;
pub const WLC_GET_VERSION: u32 = 1;
pub const WLC_UP: u32 = 2;
pub const WLC_DOWN: u32 = 3;
pub const WLC_SET_INFRA: u32 = 20;
pub const WLC_SET_AUTH: u32 = 22;
pub const WLC_GET_BSSID: u32 = 23;
pub const WLC_SET_SSID: u32 = 26;
pub const WLC_SET_WSEC: u32 = 134;
pub const WLC_GET_BSS_INFO: u32 = 136;
pub const WLC_SET_WPA_AUTH: u32 = 165;
pub const WLC_GET_VAR: u32 = 262;
pub const WLC_SET_VAR: u32 = 263;
pub const WLC_SET_WSEC_PMK: u32 = 268;

/// Security (`wsec`) bitmask values.
pub const WSEC_NONE: u32 = 0x00;
pub const WSEC_WEP: u32 = 0x01;
pub const WSEC_TKIP: u32 = 0x02;
pub const WSEC_AES: u32 = 0x04;

/// `wpa_auth` bitmask values.
pub const WPA_AUTH_DISABLED: u32 = 0x0000;
pub const WPA_AUTH_NONE: u32 = 0x0001;
pub const WPA_AUTH_PSK: u32 = 0x0004;
pub const WPA2_AUTH_PSK: u32 = 0x0080;

/// 802.11 capability bits (`wl_bss_info_le.capability`).
pub const CAP_PRIVACY: u16 = 0x0010;
pub const CAP_IBSS: u16 = 0x0002;

/// Escan action values.
pub const WL_SCAN_ACTION_START: u16 = 1;
pub const WL_SCAN_ACTION_CONTINUE: u16 = 2;
pub const WL_SCAN_ACTION_ABORT: u16 = 3;

/// PMK flags (`brcmf_wsec_pmk_le::flags`).
pub const WSEC_PASSPHRASE: u16 = 1;

/// Broadcom event Ethernet encapsulation constants.
pub const BRCM_ETHERTYPE_EVENT: u16 = 0x886C;
pub const BRCM_OUI: [u8; 3] = [0x00, 0x10, 0x18];
pub const BRCM_ILCP_SUBTYPE_VENDOR_LONG: u16 = 0x8001;
pub const BRCM_ILCP_BCM_SUBTYPE_EVENT: u16 = 0x0001;

/// Firmware event types (`WLC_E_*` / `BRCMF_E_*`, fweh.h `BRCMF_FWEH_EVENT_ENUM_DEFLIST`).
pub const WLC_E_SET_SSID: u32 = 0;
pub const WLC_E_JOIN: u32 = 1;
pub const WLC_E_START: u32 = 2;
pub const WLC_E_AUTH: u32 = 3;
pub const WLC_E_AUTH_IND: u32 = 4;
pub const WLC_E_DEAUTH: u32 = 5;
pub const WLC_E_DEAUTH_IND: u32 = 6;
pub const WLC_E_ASSOC: u32 = 7;
pub const WLC_E_ASSOC_IND: u32 = 8;
pub const WLC_E_REASSOC: u32 = 9;
pub const WLC_E_REASSOC_IND: u32 = 10;
pub const WLC_E_DISASSOC: u32 = 11;
pub const WLC_E_DISASSOC_IND: u32 = 12;
pub const WLC_E_LINK: u32 = 16;
pub const WLC_E_PSK_SUP: u32 = 46;
pub const WLC_E_ESCAN_RESULT: u32 = 69;

/// Event frame flags (`brcmf_event_msg_be.flags`).
pub const EVENT_MSG_LINK: u16 = 0x0001;

/// Escan event status codes (fweh.h, general statuses).
pub const WLC_E_STATUS_SUCCESS: u32 = 0;
pub const WLC_E_STATUS_FAIL: u32 = 1;
pub const WLC_E_STATUS_TIMEOUT: u32 = 2;
pub const WLC_E_STATUS_NO_NETWORKS: u32 = 3;
pub const WLC_E_STATUS_ABORT: u32 = 4;
pub const WLC_E_STATUS_PARTIAL: u32 = 8;

/// PSK_SUP event statuses (fweh.h, firmware-supplicant 4-way handshake progress).
pub const WLC_E_STATUS_FWSUP_WAIT_M1: u32 = 4;
pub const WLC_E_STATUS_FWSUP_PREP_M2: u32 = 5;
pub const WLC_E_STATUS_FWSUP_COMPLETED: u32 = 6;
pub const WLC_E_STATUS_FWSUP_TIMEOUT: u32 = 7;

/// Supported `wl_bss_info_le` version.
pub const BSS_INFO_VERSION: u32 = 109;
pub const BSS_INFO_FIXED_MIN_LEN: usize = 126;

/// Encodes an iovar GET buffer (`name\0`), returning the written byte length.
pub fn encode_iovar_get(name: &str, out: &mut [u8]) -> Result<usize, Error> {
    encode_iovar_set(name, &[], out)
}

/// Encodes an iovar SET buffer (`name\0` + `payload`), returning the total byte length.
pub fn encode_iovar_set(name: &str, payload: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if name.is_empty() || name.bytes().any(|b| b == 0) {
        return Err(Error::InvalidFormat);
    }
    let total = name
        .len()
        .checked_add(1)
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or(Error::InvalidLength)?;
    if out.len() < total {
        return Err(Error::BufferTooShort);
    }
    out[..name.len()].copy_from_slice(name.as_bytes());
    out[name.len()] = 0;
    if !payload.is_empty() {
        out[name.len() + 1..total].copy_from_slice(payload);
    }
    Ok(total)
}

/// Encodes a `country` iovar (`"country\0"` + `brcmf_fil_country_le`, 20 bytes total).
pub fn encode_country_iovar(ccode: [u8; 2], rev: i32, out: &mut [u8]) -> Result<usize, Error> {
    let mut payload = [0u8; 12];
    payload[0] = ccode[0];
    payload[1] = ccode[1];
    write_u32_le(&mut payload, 4, rev as u32)?;
    payload[8] = ccode[0];
    payload[9] = ccode[1];
    encode_iovar_set("country", &payload, out)
}

/// Encodes a `bss` iovar (`"bss\0"` + `[bsscfg_idx: u32, enable: u32]`).
pub fn encode_bss_iovar(bsscfg_idx: u32, enable: bool, out: &mut [u8]) -> Result<usize, Error> {
    let mut payload = [0u8; 8];
    write_u32_le(&mut payload, 0, bsscfg_idx)?;
    write_u32_le(&mut payload, 4, if enable { 1 } else { 0 })?;
    encode_iovar_set("bss", &payload, out)
}

/// Encodes a `sup_wpa` iovar (`"sup_wpa\0"` + `u32`).
pub fn encode_sup_wpa_iovar(enable: bool, out: &mut [u8]) -> Result<usize, Error> {
    let payload = (if enable { 1u32 } else { 0u32 }).to_le_bytes();
    encode_iovar_set("sup_wpa", &payload, out)
}

/// Encodes a `cur_etheraddr` GET iovar (`"cur_etheraddr\0"` + 6-byte placeholder).
pub fn encode_get_mac_iovar(out: &mut [u8]) -> Result<usize, Error> {
    encode_iovar_set("cur_etheraddr", &[0u8; 6], out)
}

/// Encodes `brcmf_wsec_pmk_le` payload for `WLC_SET_WSEC_PMK` (`key_len`, `flags`, `key[64]`).
pub fn encode_wsec_pmk(pmk: &[u8], flags: u16, out: &mut [u8]) -> Result<usize, Error> {
    if pmk.is_empty() || pmk.len() > 64 {
        return Err(Error::InvalidLength);
    }
    const TOTAL: usize = 68;
    let dst = out.get_mut(..TOTAL).ok_or(Error::BufferTooShort)?;
    dst.fill(0);
    write_u16_le(dst, 0, pmk.len() as u16)?;
    write_u16_le(dst, 2, flags)?;
    dst[4..4 + pmk.len()].copy_from_slice(pmk);
    Ok(TOTAL)
}

/// The firmware supplicant's PMK record, `brcmf_wsec_pmk_le` (fwil_types.h: `key_len`,
/// `flags`, `key[128]`; the older layouts cap the array at `2 * BRCMF_WSEC_MAX_PSK_LEN`).
pub const WSEC_PMK_LE_LEN: usize = 4 + 128;

/// Encodes a 32-byte PMK the way brcmfmac's firmware supplicant does (cfg80211.c
/// `brcmf_set_pmk`, kernels v4.15..v5.4): the key goes out as the 64-character lowercase hex
/// form with `flags = WSEC_PASSPHRASE`, `key_len = 2 * pmk_len`, and the whole 132-byte
/// struct is sent with ioctl `WLC_SET_WSEC_PMK` (268).
pub fn encode_wsec_pmk_hex(pmk: &[u8; 32], out: &mut [u8]) -> Result<usize, Error> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let dst = out
        .get_mut(..WSEC_PMK_LE_LEN)
        .ok_or(Error::BufferTooShort)?;
    dst.fill(0);
    write_u16_le(dst, 0, 64)?;
    write_u16_le(dst, 2, WSEC_PASSPHRASE)?;
    for (i, &b) in pmk.iter().enumerate() {
        dst[4 + 2 * i] = HEX[usize::from(b >> 4)];
        dst[5 + 2 * i] = HEX[usize::from(b & 0x0F)];
    }
    Ok(WSEC_PMK_LE_LEN)
}

/// Encodes `wl_ssid_le` (`SSID_len` + `SSID[32]`), the `WLC_SET_SSID` (26) payload used as
/// the join fallback on firmware that refuses the `join` iovar.
pub fn encode_set_ssid(ssid: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if ssid.len() > 32 {
        return Err(Error::InvalidLength);
    }
    let dst = out.get_mut(..36).ok_or(Error::BufferTooShort)?;
    dst.fill(0);
    write_u32_le(dst, 0, ssid.len() as u32)?;
    dst[4..4 + ssid.len()].copy_from_slice(ssid);
    Ok(36)
}

/// Encodes a `"join\0"` iovar payload (`brcmf_ext_join_params_le`, natural alignment — the
/// structs are not `__packed` in fwil_types.h): `ssid_le` (36 bytes) + `scan_le` (20 bytes:
/// `scan_type` u8, 3 pad, `nprobes`, `active_time`, `passive_time`, `home_time`) +
/// `assoc_le` (`bssid` + `chanspec_num` + one `chanspec_list` entry). The buffer length is
/// brcmfmac's `join_params_size`: `offsetof(assoc_le) + offsetof(chanspec_list)` (+ 2 with a
/// chanspec); `scan_type` and `home_time` are -1 as in cfg80211.c, everything else 0.
pub fn encode_join_iovar(
    ssid: &[u8],
    bssid: [u8; 6],
    chanspec: u16,
    out: &mut [u8],
) -> Result<usize, Error> {
    if ssid.len() > 32 {
        return Err(Error::InvalidLength);
    }
    let payload_len = if chanspec != 0 { 70 } else { 68 };
    let total = "join\0".len() + payload_len;
    let dst = out.get_mut(..total).ok_or(Error::BufferTooShort)?;
    dst.fill(0);
    dst[..5].copy_from_slice(b"join\0");
    let p = &mut dst[5..];
    // ssid_le @0: u32 len + SSID[32]
    write_u32_le(p, 0, ssid.len() as u32)?;
    p[4..4 + ssid.len()].copy_from_slice(ssid);
    // scan_le @36: scan_type u8 = -1, home_time @52 = -1 (nprobes/active/passive stay 0)
    p[36] = 0xFF;
    write_u32_le(p, 52, (-1i32) as u32)?;
    // assoc_le @56: bssid[6], chanspec_num @62, chanspec_list[0] @66
    p[56..62].copy_from_slice(&bssid);
    if chanspec != 0 {
        write_u32_le(p, 62, 1)?;
        write_u16_le(p, 66, chanspec)?;
    }
    Ok(total)
}

/// Encodes an `"escan\0"` iovar payload (`brcmf_escan_params_le` v1).
pub fn encode_escan_iovar(
    sync_id: u16,
    action: u16,
    ssid: Option<&[u8]>,
    channels: &[u16],
    out: &mut [u8],
) -> Result<usize, Error> {
    if let Some(s) = ssid
        && s.len() > 32
    {
        return Err(Error::InvalidLength);
    }
    if channels.len() > 64 {
        return Err(Error::TooManyEntries);
    }
    // brcmf_escan_params_le: version(4) + action(2) + sync_id(2) + brcmf_scan_params_le(64 + channels*2)
    // brcmf_scan_params_le:
    //   ssid_le (36B) + bssid (6B) + bss_type (1B) + scan_type (1B) + nprobes (4B)
    //   + active_time (4B) + passive_time (4B) + home_time (4B) + channel_num (4B) + channel_list[]  = 64 bytes
    let base_len = 8 + 64 + channels.len() * 2;
    let total_prefix = "escan\0".len();
    if out.len() < total_prefix + base_len {
        return Err(Error::BufferTooShort);
    }
    out[..total_prefix].copy_from_slice(b"escan\0");
    let p = &mut out[total_prefix..total_prefix + base_len];
    p.fill(0);

    // version = 1, action, sync_id
    write_u32_le(p, 0, 1)?;
    write_u16_le(p, 4, action)?;
    write_u16_le(p, 6, sync_id)?;

    // scan_params starts at offset 8
    if let Some(s) = ssid {
        write_u32_le(p, 8, s.len() as u32)?;
        p[12..12 + s.len()].copy_from_slice(s);
    }
    // broadcast bssid FF:FF:FF:FF:FF:FF
    p[44..50].fill(0xFF);
    p[50] = 2; // DOT11_BSSTYPE_ANY
    p[51] = 0; // active scan
    write_u32_le(p, 52, (-1i32) as u32)?; // nprobes
    write_u32_le(p, 56, (-1i32) as u32)?; // active_time
    write_u32_le(p, 60, (-1i32) as u32)?; // passive_time
    write_u32_le(p, 64, (-1i32) as u32)?; // home_time
    write_u32_le(p, 68, channels.len() as u32)?;
    for (i, &ch) in channels.iter().enumerate() {
        write_u16_le(p, 72 + i * 2, ch)?;
    }

    Ok(total_prefix + base_len)
}

/// Decodes a Broadcom `chanspec` into its primary 802.11 channel number (D11rev >= 40 encoding).
pub const fn chanspec_channel(chanspec: u16) -> u8 {
    (chanspec & 0x00FF) as u8
}

/// Parsed BSS record from `WLC_GET_BSS_INFO` or `WLC_E_ESCAN_RESULT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BssInfo<'a> {
    pub bssid: [u8; 6],
    pub beacon_period: u16,
    pub capability: u16,
    pub ssid: &'a [u8],
    pub chanspec: u16,
    pub channel: u8,
    pub dtim_period: u8,
    pub rssi: i16,
    pub snr: u16,
    pub ies: &'a [u8],
    pub rsn_ie: Option<&'a [u8]>,
    pub wpa_ie: Option<&'a [u8]>,
}

impl<'a> BssInfo<'a> {
    /// Parses a single `brcmf_bss_info_le` record from `bytes` with full bounds checking.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() < BSS_INFO_FIXED_MIN_LEN {
            return Err(Error::BufferTooShort);
        }
        let version = read_u32_le(bytes, 0)?;
        if version != BSS_INFO_VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let length = read_u32_le(bytes, 4)? as usize;
        if length < BSS_INFO_FIXED_MIN_LEN || length > bytes.len() {
            return Err(Error::InvalidLength);
        }

        let mut bssid = [0u8; 6];
        bssid.copy_from_slice(&bytes[8..14]);
        let beacon_period = read_u16_le(bytes, 14)?;
        let capability = read_u16_le(bytes, 16)?;
        let ssid_len = usize::from(bytes[18]);
        if ssid_len > 32 {
            return Err(Error::InvalidLength);
        }
        let ssid = &bytes[19..19 + ssid_len];

        let chanspec = read_u16_le(bytes, 72)?;
        let dtim_period = bytes[76];
        let rssi = read_u16_le(bytes, 78)? as i16;
        let ie_offset = usize::from(read_u16_le(bytes, 116)?);
        let ie_length = read_u32_le(bytes, 120)? as usize;
        let snr = read_u16_le(bytes, 124)?;

        if ie_offset < BSS_INFO_FIXED_MIN_LEN {
            return Err(Error::OutOfBounds);
        }
        let ie_end = ie_offset.checked_add(ie_length).ok_or(Error::OutOfBounds)?;
        if ie_end > length {
            return Err(Error::OutOfBounds);
        }
        let ies = &bytes[ie_offset..ie_end];
        let sec = scan_security_ies(ies)?;

        Ok(Self {
            bssid,
            beacon_period,
            capability,
            ssid,
            chanspec,
            channel: chanspec_channel(chanspec),
            dtim_period,
            rssi,
            snr,
            ies,
            rsn_ie: sec.rsn,
            wpa_ie: sec.wpa,
        })
    }
}

struct SecurityIes<'a> {
    rsn: Option<&'a [u8]>,
    wpa: Option<&'a [u8]>,
}

/// Scans 802.11 Information Elements for RSN (ID 48) and WPA vendor IE (ID 221, OUI `00:50:f2:01`).
fn scan_security_ies(ies: &[u8]) -> Result<SecurityIes<'_>, Error> {
    let mut rsn = None;
    let mut wpa = None;
    let mut pos = 0usize;
    while pos < ies.len() {
        if pos + 2 > ies.len() {
            return Err(Error::BufferTooShort);
        }
        let id = ies[pos];
        let len = usize::from(ies[pos + 1]);
        let end = pos + 2 + len;
        if end > ies.len() {
            return Err(Error::InvalidLength);
        }
        let body = &ies[pos + 2..end];
        if id == 48 && rsn.is_none() {
            rsn = Some(&ies[pos..end]);
        } else if id == 221
            && wpa.is_none()
            && body.len() >= 4
            && body[..4] == [0x00, 0x50, 0xF2, 0x01]
        {
            wpa = Some(&ies[pos..end]);
        }
        pos = end;
    }
    Ok(SecurityIes { rsn, wpa })
}

/// Parsed `brcmf_escan_result_le` header from a `WLC_E_ESCAN_RESULT` event payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscanResult<'a> {
    /// The event's declared buffer length (`buflen`), bounds-checked against the payload.
    pub buflen: usize,
    pub sync_id: u16,
    pub bss_count: u16,
    pub bss: Option<BssInfo<'a>>,
}

impl<'a> EscanResult<'a> {
    pub fn parse(payload: &'a [u8]) -> Result<Self, Error> {
        if payload.len() < 12 {
            return Err(Error::BufferTooShort);
        }
        let buflen = read_u32_le(payload, 0)? as usize;
        if buflen < 12 || buflen > payload.len() {
            return Err(Error::InvalidLength);
        }
        let _version = read_u32_le(payload, 4)?;
        let sync_id = read_u16_le(payload, 8)?;
        let bss_count = read_u16_le(payload, 10)?;
        let bss = if bss_count > 0 {
            Some(BssInfo::parse(&payload[12..buflen])?)
        } else {
            None
        };
        Ok(Self {
            buflen,
            sync_id,
            bss_count,
            bss,
        })
    }
}

/// Parsed Broadcom firmware event frame (`0x886c` Ethernet frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FwEvent<'a> {
    pub version: u16,
    pub flags: u16,
    pub event_type: u32,
    pub status: u32,
    pub reason: u32,
    pub auth_type: u32,
    pub addr: [u8; 6],
    pub ifname: &'a [u8],
    pub ifidx: u8,
    pub bsscfgidx: u8,
    pub data: &'a [u8],
}

impl<'a> FwEvent<'a> {
    /// Minimum size: Ethernet (14) + bcmeth_hdr (10) + brcmf_event_msg_be (48) = 72 bytes.
    pub const MIN_FRAME_LEN: usize = 72;

    /// Parses a Broadcom `0x886c` event frame with strict header and length validation.
    pub fn parse(frame: &'a [u8]) -> Result<Self, Error> {
        if frame.len() < Self::MIN_FRAME_LEN {
            return Err(Error::BufferTooShort);
        }

        let ethertype = read_u16_be(frame, 12)?;
        if ethertype != BRCM_ETHERTYPE_EVENT {
            return Err(Error::InvalidHeader);
        }

        // bcmeth_hdr at offset 14..24
        let subtype = read_u16_be(frame, 14)?;
        let _bcm_len = read_u16_be(frame, 16)?;
        let bcm_ver = frame[18];
        let usr_subtype = read_u16_be(frame, 22)?;
        if subtype != BRCM_ILCP_SUBTYPE_VENDOR_LONG
            || bcm_ver != 0
            || frame[19..22] != BRCM_OUI
            || usr_subtype != BRCM_ILCP_BCM_SUBTYPE_EVENT
        {
            return Err(Error::InvalidHeader);
        }

        // brcmf_event_msg_be at offset 24..72
        let version = read_u16_be(frame, 24)?;
        let flags = read_u16_be(frame, 26)?;
        let event_type = read_u32_be(frame, 28)?;
        let status = read_u32_be(frame, 32)?;
        let reason = read_u32_be(frame, 36)?;
        let auth_type = read_u32_be(frame, 40)?;
        let datalen = read_u32_be(frame, 44)? as usize;

        let data_end = Self::MIN_FRAME_LEN
            .checked_add(datalen)
            .ok_or(Error::InvalidLength)?;
        if data_end > frame.len() {
            return Err(Error::InvalidLength);
        }

        let mut addr = [0u8; 6];
        addr.copy_from_slice(&frame[48..54]);
        let ifname_raw = &frame[54..70];
        let ifname_len = ifname_raw
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(ifname_raw.len());
        let ifname = &ifname_raw[..ifname_len];
        let ifidx = frame[70];
        let bsscfgidx = frame[71];
        let data = &frame[Self::MIN_FRAME_LEN..data_end];

        Ok(Self {
            version,
            flags,
            event_type,
            status,
            reason,
            auth_type,
            addr,
            ifname,
            ifidx,
            bsscfgidx,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iovar_and_command_payload_encoding() {
        let mut buf = [0u8; 256];

        let n = encode_iovar_get("cur_etheraddr", &mut buf).unwrap();
        assert_eq!(&buf[..n], b"cur_etheraddr\0");

        let n = encode_country_iovar(*b"US", 0, &mut buf).unwrap();
        assert_eq!(&buf[..8], b"country\0");
        assert_eq!(&buf[8..12], b"US\0\0");
        assert_eq!(&buf[12..16], &0u32.to_le_bytes());
        assert_eq!(&buf[16..20], b"US\0\0");
        assert_eq!(n, 20);

        let n = encode_bss_iovar(0, true, &mut buf).unwrap();
        assert_eq!(&buf[..4], b"bss\0");
        assert_eq!(&buf[4..8], &0u32.to_le_bytes());
        assert_eq!(&buf[8..12], &1u32.to_le_bytes());
        assert_eq!(n, 12);

        let n = encode_wsec_pmk(&[0xAB; 32], 0, &mut buf).unwrap();
        assert_eq!(n, 68);
        assert_eq!(&buf[0..2], &32u16.to_le_bytes());
        assert_eq!(&buf[2..4], &0u16.to_le_bytes());
        assert_eq!(&buf[4..36], &[0xAB; 32]);

        let n = encode_join_iovar(b"MyWifi", [1, 2, 3, 4, 5, 6], 0x1006, &mut buf).unwrap();
        assert_eq!(&buf[..5], b"join\0");
        assert_eq!(read_u32_le(&buf, 5).unwrap(), 6);
        assert_eq!(&buf[9..15], b"MyWifi");
        assert_eq!(buf[5 + 36], 0xFF); // scan_type = -1
        assert_eq!(&buf[5 + 52..5 + 56], &(-1i32).to_le_bytes()); // home_time = -1
        assert_eq!(&buf[5 + 56..5 + 62], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(read_u32_le(&buf, 5 + 62).unwrap(), 1);
        assert_eq!(read_u16_le(&buf, 5 + 66).unwrap(), 0x1006);
        assert_eq!(n, 5 + 70);

        // Without a chanspec the chanspec_list is omitted (68-byte payload).
        let n = encode_join_iovar(b"MyWifi", [1, 2, 3, 4, 5, 6], 0, &mut buf).unwrap();
        assert_eq!(n, 5 + 68);
        assert_eq!(read_u32_le(&buf, 5 + 62).unwrap(), 0);

        // The firmware-supplicant PMK record: 64 hex characters with the passphrase flag.
        let pmk = [0xA3_u8, 0x0B]; // 2 bytes only here for the shape check
        let mut pmk32 = [0u8; 32];
        pmk32[..2].copy_from_slice(&pmk);
        let n = encode_wsec_pmk_hex(&pmk32, &mut buf).unwrap();
        assert_eq!(n, 132);
        assert_eq!(&buf[..2], &64u16.to_le_bytes());
        assert_eq!(&buf[2..4], &1u16.to_le_bytes());
        assert_eq!(&buf[4..8], b"a30b");
        assert_eq!(&buf[66..68], b"00");
        assert_eq!(&buf[68..132], &[0u8; 64]);

        let n = encode_escan_iovar(
            42,
            WL_SCAN_ACTION_START,
            Some(b"Net"),
            &[1, 6, 11],
            &mut buf,
        )
        .unwrap();
        assert_eq!(&buf[..6], b"escan\0");
        assert_eq!(read_u32_le(&buf, 6).unwrap(), 1); // version
        assert_eq!(read_u16_le(&buf, 10).unwrap(), WL_SCAN_ACTION_START);
        assert_eq!(read_u16_le(&buf, 12).unwrap(), 42);
        assert_eq!(read_u32_le(&buf, 6 + 68).unwrap(), 3); // channel_num
        assert_eq!(read_u16_le(&buf, 6 + 72).unwrap(), 1);
        assert_eq!(read_u16_le(&buf, 6 + 74).unwrap(), 6);
        assert_eq!(read_u16_le(&buf, 6 + 76).unwrap(), 11);
        assert_eq!(n, 6 + 8 + 64 + 6);
    }

    #[test]
    fn bss_info_and_security_ies() {
        let rsn = [48u8, 4, 0x01, 0x00, 0x00, 0x0F];
        let wpa = [221u8, 6, 0x00, 0x50, 0xF2, 0x01, 0x01, 0x00];
        let total_len = 128 + rsn.len() + wpa.len();
        let mut rec = [0u8; 160];

        write_u32_le(&mut rec, 0, BSS_INFO_VERSION).unwrap();
        write_u32_le(&mut rec, 4, total_len as u32).unwrap();
        rec[8..14].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        write_u16_le(&mut rec, 14, 100).unwrap();
        write_u16_le(&mut rec, 16, 0x0411).unwrap();
        rec[18] = 4;
        rec[19..23].copy_from_slice(b"Home");
        write_u16_le(&mut rec, 72, 0x100B).unwrap(); // ch 11
        rec[76] = 2; // dtim_period
        write_u16_le(&mut rec, 78, (-52i16) as u16).unwrap();
        write_u16_le(&mut rec, 116, 128).unwrap(); // ie_offset
        write_u32_le(&mut rec, 120, (rsn.len() + wpa.len()) as u32).unwrap();
        write_u16_le(&mut rec, 124, 30).unwrap();

        rec[128..128 + rsn.len()].copy_from_slice(&rsn);
        rec[128 + rsn.len()..total_len].copy_from_slice(&wpa);

        let bss = BssInfo::parse(&rec[..total_len]).unwrap();
        assert_eq!(bss.bssid, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(bss.ssid, b"Home");
        assert_eq!(bss.channel, 11);
        assert_eq!(bss.rssi, -52);
        assert_eq!(bss.snr, 30);
        assert_eq!(bss.rsn_ie, Some(&rsn[..]));
        assert_eq!(bss.wpa_ie, Some(&wpa[..]));

        // Truncated IE length fails bounds check.
        write_u32_le(&mut rec, 120, 1000).unwrap();
        assert_eq!(
            BssInfo::parse(&rec[..total_len]).unwrap_err(),
            Error::OutOfBounds
        );
    }

    #[test]
    fn fw_event_0x886c_parse() {
        let mut frame = [0u8; 80];
        // Ethertype 0x886c
        frame[12..14].copy_from_slice(&BRCM_ETHERTYPE_EVENT.to_be_bytes());
        // bcmeth_hdr
        frame[14..16].copy_from_slice(&BRCM_ILCP_SUBTYPE_VENDOR_LONG.to_be_bytes());
        frame[16..18].copy_from_slice(&58u16.to_be_bytes());
        frame[18] = 0;
        frame[19..22].copy_from_slice(&BRCM_OUI);
        frame[22..24].copy_from_slice(&BRCM_ILCP_BCM_SUBTYPE_EVENT.to_be_bytes());
        // brcmf_event_msg_be
        frame[24..26].copy_from_slice(&2u16.to_be_bytes()); // version
        frame[26..28].copy_from_slice(&1u16.to_be_bytes()); // flags (link up)
        frame[28..32].copy_from_slice(&WLC_E_LINK.to_be_bytes());
        frame[32..36].copy_from_slice(&WLC_E_STATUS_SUCCESS.to_be_bytes());
        frame[36..40].copy_from_slice(&0u32.to_be_bytes());
        frame[40..44].copy_from_slice(&0u32.to_be_bytes());
        frame[44..48].copy_from_slice(&4u32.to_be_bytes()); // datalen = 4
        frame[48..54].copy_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
        frame[54..59].copy_from_slice(b"wlan0");
        frame[70] = 0;
        frame[71] = 0;
        frame[72..76].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

        let ev = FwEvent::parse(&frame).unwrap();
        assert_eq!(ev.version, 2);
        assert_eq!(ev.flags, 1);
        assert_eq!(ev.event_type, WLC_E_LINK);
        assert_eq!(ev.status, WLC_E_STATUS_SUCCESS);
        assert_eq!(ev.ifname, b"wlan0");
        assert_eq!(ev.data, &[0xDE, 0xAD, 0xBE, 0xEF]);

        // Wrong ethertype rejected
        frame[12] = 0x08;
        assert_eq!(FwEvent::parse(&frame).unwrap_err(), Error::InvalidHeader);
    }
}
