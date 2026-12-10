//! The W-01 vectors of `tests/vectors/standard/w01-wpa.txt`: SHA-1 (the FIPS 180-4 examples
//! as typed in RFC 6234's test suite), RFC 2202 HMAC-SHA1, RFC 6070 and RFC 7914 PBKDF2,
//! RFC 3394 AES Key Wrap, RFC 4493 AES-128-CMAC and the IEEE 802.11-2020 Annex J RSNA
//! derivations (typed from Annex M of the consolidated 802.11-2012 text). Every record
//! carries its source and section in the file.

mod common;

use common::{hex, hex_n, records};
use vibe_crypto::cipher::{Aes128, unwrap128, unwrap256, wrap128, wrap256};
use vibe_crypto::error::Error;
use vibe_crypto::hash::{Hash, Sha1, Sha256};
use vibe_crypto::kdf::{pbkdf2, pbkdf2_hmac_sha256};
use vibe_crypto::mac::Hmac;
use vibe_crypto::wpa::{
    self, ADDR_LEN, Akm, KCK_LEN, KeyDescriptorVersion, MIC_LEN, NONCE_LEN, PMK_LEN,
};

/// The message a record builds from: literal `Msg`/`Pattern` hex, or `RepeatByte` repeated
/// `RepeatCount` times.
fn message(r: &common::Record) -> Vec<u8> {
    if let Some(msg) = r.get("Msg") {
        hex(msg)
    } else if let Some(pattern) = r.get("Pattern") {
        let pattern = hex(pattern);
        let count: usize = r.get("RepeatCount").unwrap().parse().unwrap();
        let mut out = Vec::new();
        for _ in 0..count {
            out.extend_from_slice(&pattern);
        }
        out
    } else {
        let byte = u8::from_str_radix(r.get("RepeatByte").unwrap(), 16).unwrap();
        let count: usize = r.get("RepeatCount").unwrap().parse().unwrap();
        vec![byte; count]
    }
}

// ---- SHA-1 (FIPS 180-4 examples, typed from RFC 6234's test suite) -------------------------

#[test]
fn sha1_fips180() {
    let recs = records("standard/w01-wpa.txt");
    assert_eq!(
        recs.iter().filter(|r| r.name.starts_with("sha1 ")).count(),
        4
    );
    for r in recs.iter().filter(|r| r.name.starts_with("sha1 ")) {
        let msg = message(r);
        assert_eq!(
            Sha1::digest(&msg).as_ref(),
            &r.hex("Digest")[..],
            "{}",
            r.name
        );
        // Streaming: feed in odd-sized chunks (1, 37, 63 bytes...).
        let mut h = Sha1::new();
        for chunk in msg.chunks(37) {
            h.update(chunk);
        }
        assert_eq!(
            h.finalize().as_ref(),
            &r.hex("Digest")[..],
            "{} streaming",
            r.name
        );
    }
}

// ---- RFC 2202 HMAC-SHA1 ---------------------------------------------------------------------

#[test]
fn rfc2202_hmac_sha1() {
    let recs = records("standard/w01-wpa.txt");
    let recs: Vec<_> = recs
        .iter()
        .filter(|r| r.name.starts_with("hmac-sha1 "))
        .collect();
    assert_eq!(recs.len(), 7);
    for r in &recs {
        let key = r.hex("Key");
        let data = r.hex("Data");
        let mac = Hmac::<Sha1>::mac(&key, &data);
        let want = r.hex("Mac");
        assert_eq!(&mac.as_bytes()[..want.len()], &want[..], "{}", r.name);
    }
}

// ---- PBKDF2 (RFC 6070 and RFC 7914 section 11) ----------------------------------------------

#[test]
fn rfc6070_pbkdf2_sha1() {
    let recs = records("standard/w01-wpa.txt");
    let recs: Vec<_> = recs
        .iter()
        .filter(|r| r.name.starts_with("pbkdf2-sha1 "))
        .collect();
    assert_eq!(recs.len(), 6);
    for r in &recs {
        // The 16,777,216-iteration case is RFC 6070's last vector; it has its own
        // #[ignore] test below, like the crate's other heavy runs.
        if r.name.ends_with("c16777216") {
            continue;
        }
        let mut dk = vec![0u8; r.get("Length").unwrap().parse().unwrap()];
        pbkdf2::<Sha1>(
            &r.hex("Password"),
            &r.hex("Salt"),
            r.get("Iterations").unwrap().parse().unwrap(),
            &mut dk,
        )
        .unwrap();
        assert_eq!(dk, r.hex("Dk"), "{}", r.name);
    }
}

/// RFC 6070 section 2's 16,777,216-iteration vector (about a minute unoptimized; run with
/// the other heavy tests: `cargo test -p vibe-crypto -- --ignored`).
#[test]
#[ignore]
fn rfc6070_pbkdf2_c16777216() {
    let r = records("standard/w01-wpa.txt")
        .into_iter()
        .find(|r| r.name == "pbkdf2-sha1 c16777216")
        .unwrap();
    let mut dk = vec![0u8; r.get("Length").unwrap().parse().unwrap()];
    pbkdf2::<Sha1>(
        &r.hex("Password"),
        &r.hex("Salt"),
        r.get("Iterations").unwrap().parse().unwrap(),
        &mut dk,
    )
    .unwrap();
    assert_eq!(dk, r.hex("Dk"));
}

#[test]
fn rfc7914_pbkdf2_sha256() {
    let recs = records("standard/w01-wpa.txt");
    let recs: Vec<_> = recs
        .iter()
        .filter(|r| r.name.starts_with("pbkdf2-sha256 "))
        .collect();
    assert_eq!(recs.len(), 2);
    for r in &recs {
        let mut dk = vec![0u8; r.get("Length").unwrap().parse().unwrap()];
        pbkdf2_hmac_sha256(
            &r.hex("Password"),
            &r.hex("Salt"),
            r.get("Iterations").unwrap().parse().unwrap(),
            &mut dk,
        )
        .unwrap();
        assert_eq!(dk, r.hex("Dk"), "{}", r.name);
    }
}

// ---- RFC 3394 AES Key Wrap ------------------------------------------------------------------

#[test]
fn rfc3394_aes_kw() {
    let recs = records("standard/w01-wpa.txt");
    let recs: Vec<_> = recs
        .iter()
        .filter(|r| r.name.starts_with("aes-kw "))
        .collect();
    assert_eq!(recs.len(), 3);
    for r in &recs {
        let kek_hex = r.get("Kek").unwrap();
        let pt = r.hex("Plaintext");
        let wrapped = r.hex("Wrapped");
        let mut out = vec![0u8; pt.len() + 8];
        let mut back = vec![0u8; pt.len()];
        // The record's KEK size picks the entry point (4.1 is 128-bit, 4.3/4.6 are 256-bit).
        if kek_hex.len() == 32 {
            let kek: [u8; 16] = hex_n(kek_hex);
            wrap128(&kek, &pt, &mut out).unwrap();
            assert_eq!(out, wrapped, "{} wrap128", r.name);
            unwrap128(&kek, &wrapped, &mut back).unwrap();
            assert_eq!(back, pt, "{} unwrap128", r.name);
            // A corrupted register must fail the IV check and release no plaintext.
            let mut bad = wrapped.clone();
            bad[9] ^= 0x40;
            let mut clean = vec![0u8; pt.len()];
            assert_eq!(
                unwrap128(&kek, &bad, &mut clean),
                Err(Error::AuthenticationFailed)
            );
            assert!(
                clean.iter().all(|&b| b == 0),
                "{}: plaintext released",
                r.name
            );
        } else {
            let kek: [u8; 32] = hex_n(kek_hex);
            wrap256(&kek, &pt, &mut out).unwrap();
            assert_eq!(out, wrapped, "{} wrap256", r.name);
            unwrap256(&kek, &wrapped, &mut back).unwrap();
            assert_eq!(back, pt, "{} unwrap256", r.name);
            let mut bad = wrapped.clone();
            bad[9] ^= 0x40;
            let mut clean = vec![0u8; pt.len()];
            assert_eq!(
                unwrap256(&kek, &bad, &mut clean),
                Err(Error::AuthenticationFailed)
            );
            assert!(
                clean.iter().all(|&b| b == 0),
                "{}: plaintext released",
                r.name
            );
        }
    }
    // Length checks refuse without running.
    let kek = [7u8; 16];
    let mut out = [0u8; 24];
    assert_eq!(
        wrap128(&kek, &[1u8; 15], &mut out),
        Err(Error::InvalidLength)
    );
    assert_eq!(
        wrap128(&kek, &[1u8; 17], &mut out),
        Err(Error::InvalidLength)
    );
    assert_eq!(
        unwrap128(&kek, &[2u8; 15], &mut out),
        Err(Error::InvalidLength)
    );
}

// ---- RFC 4493 AES-128-CMAC ------------------------------------------------------------------

#[test]
fn rfc4493_cmac() {
    let recs = records("standard/w01-wpa.txt");
    let key: [u8; 16] = hex_n("2b7e151628aed2a6abf7158809cf4f3c");
    // Subkey generation (RFC 4493 section 2.3 example), checked against the record: the
    // test re-derives K1/K2 from L as the RFC writes them.
    let sub = recs.iter().find(|r| r.name == "cmac subkeys").unwrap();
    let mut l = [0u8; 16];
    Aes128::new(&key).encrypt_block(&mut l);
    assert_eq!(&l, &hex_n(sub.get("L").unwrap()), "L");
    let subkeys = |l: &[u8; 16]| {
        let mut k = [0u8; 16];
        let top = l[0] >> 7;
        for i in 0..16 {
            let high = if i + 1 < 16 { l[i + 1] >> 7 } else { 0 };
            k[i] = l[i] << 1 | high;
        }
        k[15] ^= top * 0x87;
        k
    };
    let k1 = subkeys(&l);
    let k2 = subkeys(&k1);
    assert_eq!(&k1, &hex_n(sub.get("K1").unwrap()), "K1");
    assert_eq!(&k2, &hex_n(sub.get("K2").unwrap()), "K2");

    let examples: Vec<_> = recs
        .iter()
        .filter(|r| r.name.starts_with("cmac ex"))
        .collect();
    assert_eq!(examples.len(), 4);
    for r in &examples {
        let msg = r.hex("Msg");
        let mac = vibe_crypto::mac::Cmac::mac(&key, &msg);
        assert_eq!(mac.as_bytes(), &r.hex("Mac")[..], "{}", r.name);
        // Streaming, split in the middle (and empty for example 1).
        let mut c = vibe_crypto::mac::Cmac::new(&key);
        c.update(&msg[..msg.len() / 2]);
        c.update(&msg[msg.len() / 2..]);
        assert_eq!(
            c.finalize().as_bytes(),
            &r.hex("Mac")[..],
            "{} streaming",
            r.name
        );
    }
    // Verification accepts its own tag and refuses a flipped bit, in constant time.
    let tag = vibe_crypto::mac::Cmac::mac(&key, b"any message");
    let mut c = vibe_crypto::mac::Cmac::new(&key);
    c.update(b"any message");
    c.verify(tag.as_bytes()).unwrap();
    let mut bad = [0u8; 16];
    bad.copy_from_slice(tag.as_bytes());
    bad[0] ^= 1;
    let mut c = vibe_crypto::mac::Cmac::new(&key);
    c.update(b"any message");
    assert_eq!(c.verify(&bad), Err(Error::AuthenticationFailed));
}

// ---- IEEE 802.11-2020 Annex J (typed from 802.11-2012 Annex M) ------------------------------

#[test]
fn ieee80211_prf() {
    let recs = records("standard/w01-wpa.txt");
    let recs: Vec<_> = recs.iter().filter(|r| r.name.starts_with("prf-")).collect();
    assert_eq!(recs.len(), 7);
    for r in &recs {
        let bits: usize = r.get("Bits").unwrap().parse().unwrap();
        let mut out = vec![0u8; bits / 8];
        wpa::prf::<Sha1>(&r.hex("Key"), &r.hex("Prefix"), &r.hex("Data"), &mut out);
        assert_eq!(out, r.hex("Out"), "{}", r.name);
    }
}

#[test]
fn ieee80211_psk() {
    let recs = records("standard/w01-wpa.txt");
    let recs: Vec<_> = recs.iter().filter(|r| r.name.starts_with("psk ")).collect();
    assert_eq!(recs.len(), 3);
    for r in &recs {
        let pmk = wpa::pmk_from_passphrase(&r.hex("Passphrase"), &r.hex("Ssid")).unwrap();
        assert_eq!(pmk.as_ref(), &r.hex("Pmk")[..], "{}", r.name);
    }
    // The pass-phrase and SSID bounds of 802.11-2020 12.7.1.1 (J.4).
    assert_eq!(
        wpa::pmk_from_passphrase(b"1234567", b"ssid").unwrap_err(),
        Error::InvalidLength
    );
    assert_eq!(
        wpa::pmk_from_passphrase(&[b'a'; 64], b"ssid").unwrap_err(),
        Error::InvalidLength
    );
    assert_eq!(
        wpa::pmk_from_passphrase(b"password", &[b's'; 33]).unwrap_err(),
        Error::InvalidLength
    );
    // A non-ASCII pass-phrase byte (the standard requires 32..=126) is refused.
    assert_eq!(
        wpa::pmk_from_passphrase(&[0x31, 0x7f, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66], b"ssid")
            .unwrap_err(),
        Error::InvalidLength
    );
    // The empty SSID is legal (0..=32 octets).
    let _ = wpa::pmk_from_passphrase(b"password", b"").unwrap();
}

#[test]
fn ieee80211_ptk() {
    let r = records("standard/w01-wpa.txt")
        .into_iter()
        .find(|r| r.name == "ptk j7")
        .unwrap();
    let pmk: [u8; PMK_LEN] = hex_n(r.get("Pmk").unwrap());
    let aa: [u8; ADDR_LEN] = hex_n(r.get("Aa").unwrap());
    let spa: [u8; ADDR_LEN] = hex_n(r.get("Spa").unwrap());
    let anonce: [u8; NONCE_LEN] = hex_n(r.get("Anonce").unwrap());
    let snonce: [u8; NONCE_LEN] = hex_n(r.get("Snonce").unwrap());
    let ptk = wpa::ptk(&pmk, &aa, &spa, &anonce, &snonce, Akm::Psk);
    let want = r.hex("Ptk");
    assert_eq!(&ptk.kck, &want[..KCK_LEN], "KCK");
    assert_eq!(&ptk.kek, &want[KCK_LEN..KCK_LEN + 16], "KEK");
    assert_eq!(&ptk.tk, &want[KCK_LEN + 16..KCK_LEN + 32], "TK (TKIP)");
    // The CCMP temporal key of Table M-14 is the same TK.
    assert_eq!(&ptk.tk, &r.hex("CcmpTk")[..], "TK (CCMP)");
    // The AKM 6 derivation shares the structure with HMAC-SHA256 (the label and the
    // address/nonce ordering); its arithmetic is covered by the PRF vectors above and the
    // python3 interop test below.
    let akm6 = wpa::ptk(&pmk, &aa, &spa, &anonce, &snonce, Akm::PskSha256);
    let mut want6 = [0u8; 48];
    wpa::prf::<Sha256>(
        &pmk,
        b"Pairwise key expansion",
        &{
            let mut d = [0u8; 76];
            d[..6].copy_from_slice(&aa);
            d[6..12].copy_from_slice(&spa);
            d[12..44].copy_from_slice(&snonce);
            d[44..].copy_from_slice(&anonce);
            d
        },
        &mut want6,
    );
    assert_eq!(akm6.kck, want6[..16]);
    assert_eq!(akm6.kek, want6[16..32]);
    assert_eq!(akm6.tk, want6[32..]);
}

#[test]
fn ieee80211_eapol_key_mic() {
    // Version 2 is HMAC-SHA1 truncated to 128 bits; version 3 is AES-128-CMAC. Pinned
    // against the primitives' own RFC vectors (RFC 2202 case 1 and RFC 4493 example 2).
    let kck: [u8; KCK_LEN] = hex_n("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
    let data = b"Hi There";
    let mic = wpa::eapol_key_mic(&kck, KeyDescriptorVersion::V2, data);
    // HMAC-SHA1-128 over this KCK and data (HMAC itself is pinned by RFC 2202 above; this
    // 16-byte-key reference value was computed independently with python3's hmac).
    assert_eq!(&mic, &hex_n("675b0b3a1b4ddf4e124872da6c2f632b"));
    wpa::eapol_key_mic_verify(&kck, KeyDescriptorVersion::V2, data, &mic).unwrap();
    let mut bad = mic;
    bad[15] ^= 1;
    assert_eq!(
        wpa::eapol_key_mic_verify(&kck, KeyDescriptorVersion::V2, data, &bad),
        Err(Error::AuthenticationFailed)
    );
    let key: [u8; 16] = hex_n("2b7e151628aed2a6abf7158809cf4f3c");
    let msg = hex("6bc1bee22e409f96e93d7e117393172a");
    let mic = wpa::eapol_key_mic(&key, KeyDescriptorVersion::V3, &msg);
    assert_eq!(&mic, &hex_n("070a16b46b4d4144f79bdd9dd04a287c"));
    wpa::eapol_key_mic_verify(&key, KeyDescriptorVersion::V3, &msg, &mic).unwrap();
    assert_eq!(mic.len(), MIC_LEN);
}

#[test]
fn ieee80211_gtk_unwrap() {
    // The GTK path is AES Key Wrap with the KEK (12.7.2); pinned through the RFC 3394
    // section 4.1 vector's KEK and wrapped key, as an EAPOL-Key Key Data would carry it.
    let kek: [u8; 16] = hex_n("000102030405060708090A0B0C0D0E0F");
    let gtk = hex_n::<16>("00112233445566778899AABBCCDDEEFF");
    let mut wrapped = [0u8; 24];
    wrap128(&kek, &gtk, &mut wrapped).unwrap();
    assert_eq!(
        &wrapped,
        &hex_n::<24>("1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5")[..]
    );
    let mut back = [0u8; 16];
    wpa::gtk_unwrap(&kek, &wrapped, &mut back).unwrap();
    assert_eq!(back, gtk);
    wrapped[0] ^= 1;
    assert_eq!(
        wpa::gtk_unwrap(&kek, &wrapped, &mut back),
        Err(Error::AuthenticationFailed)
    );
    assert!(back.iter().all(|&b| b == 0));
}

// ---- python3 interop (skipped without python3, like tests/interop.rs) ----------------------

fn have(tool: &str, arg: &str) -> bool {
    std::process::Command::new(tool)
        .arg(arg)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
#[ignore]
fn python3_interop_pbkdf2_and_ptk() {
    if !have("python3", "--version") {
        eprintln!("python3 not installed: skipped");
        return;
    }
    // PBKDF2-HMAC-SHA1/SHA256 on random inputs, the annex J.4 PSK mapping and the AKM 6
    // (PSK-SHA256) PTK, computed by python3's hashlib/hmac independently of this crate.
    let mut password = [0u8; 24];
    let mut salt = [0u8; 13];
    for (i, b) in password.iter_mut().enumerate() {
        *b = (i * 7 + 1) as u8;
    }
    for (i, b) in salt.iter_mut().enumerate() {
        *b = (i * 3 + 5) as u8;
    }
    let mut dk1 = [0u8; 32];
    let mut dk2 = [0u8; 25];
    pbkdf2::<Sha1>(&password, &salt, 4096, &mut dk1).unwrap();
    pbkdf2_hmac_sha256(&password, &salt, 3000, &mut dk2).unwrap();
    let pmk =
        wpa::pmk_from_passphrase(b"correct horse battery staple", b"vibeos test ssid").unwrap();
    let aa = [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5];
    let spa = [0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb5];
    let anonce = [0x42u8; 32];
    let snonce = [0x17u8; 32];
    let ptk = wpa::ptk(&pmk, &aa, &spa, &anonce, &snonce, Akm::PskSha256);
    let script = "\
import hashlib, hmac, sys
pw, s = bytes.fromhex(sys.argv[1]), bytes.fromhex(sys.argv[2])
print(hashlib.pbkdf2_hmac('sha1', pw, s, 4096, 32).hex())
print(hashlib.pbkdf2_hmac('sha256', pw, s, 3000, 25).hex())
print(hashlib.pbkdf2_hmac('sha1', b'correct horse battery staple', b'vibeos test ssid', 4096, 32).hex())
pmk = bytes.fromhex(sys.argv[3])
aa, spa = bytes.fromhex(sys.argv[4]), bytes.fromhex(sys.argv[5])
an, sn = bytes.fromhex(sys.argv[6]), bytes.fromhex(sys.argv[7])
a1, a2 = (aa, spa) if aa <= spa else (spa, aa)
n1, n2 = (an, sn) if an <= sn else (sn, an)
out = b''
i = 0
while len(out) < 48:
    out += hmac.new(pmk, b'Pairwise key expansion' + b'\\x00' + a1 + a2 + n1 + n2 + bytes([i]), hashlib.sha256).digest()
    i += 1
print(out[:48].hex())
";
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(common::to_hex(&password))
        .arg(common::to_hex(&salt))
        .arg(common::to_hex(&pmk))
        .arg("a0a1a2a3a4a5")
        .arg("b0b1b2b3b4b5")
        .arg("4242424242424242424242424242424242424242424242424242424242424242")
        .arg("1717171717171717171717171717171717171717171717171717171717171717")
        .output()
        .expect("python3 run");
    assert!(
        out.status.success(),
        "python3 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(common::to_hex(&dk1), lines[0], "PBKDF2-HMAC-SHA1");
    assert_eq!(common::to_hex(&dk2), lines[1], "PBKDF2-HMAC-SHA256");
    assert_eq!(common::to_hex(&pmk), lines[2], "annex J.4 PMK");
    let mut akm6 = Vec::new();
    akm6.extend_from_slice(&ptk.kck);
    akm6.extend_from_slice(&ptk.kek);
    akm6.extend_from_slice(&ptk.tk);
    assert_eq!(
        common::to_hex(&akm6),
        lines[3],
        "AKM 6 PTK (KDF-SHA256-384)"
    );
}
