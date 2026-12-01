//! RFC 8448 ("Example Handshake Traces for TLS 1.3"), checked byte for byte against the text
//! (`tests/data/rfc8448.txt`, unmodified). The values are extracted mechanically: a parser
//! reads every `{client}`/`{server}` step and its labelled hex dumps (`label (N octets):`,
//! across page breaks) and checks each length against the RFC's own annotation.
//!
//! Checked, for every section (3 simple 1-RTT, 4 resumed 0-RTT, 5 HelloRetryRequest, 6 client
//! authentication, 7 compatibility mode):
//! * every printed HKDF operation: `HKDF-Extract` (salt, IKM -> secret) and every
//!   `HKDF-Expand-Label` (PRK, info, expanded; key and IV expansions), through this crate's
//!   `extract`/`expand_label` with the label and context parsed out of the printed `info`;
//!   the PSK binder of section 4 (binder hash = SHA-256 of the printed ClientHello prefix,
//!   binder = HMAC with the expanded finished key);
//! * the chained key schedule as the client runs it: X25519 key pairs and shared secret
//!   (not section 5's P-256 second share: no P-256 ECDH here — its printed shared secret is
//!   taken as the IKM), `handshake_salt`, the handshake secret, `derive_secret` for every
//!   traffic, exporter and resumption secret with the transcript hash of the RFC's own
//!   messages (section 5: the `message_hash` construction of 4.4.1 for ClientHello1 + the
//!   HelloRetryRequest), `master_secret`, every Finished (`finished_value`) and the Finished
//!   messages;
//! * every record: plaintext records framed exactly as printed; every protected record sealed
//!   with this crate's record layer (`RecordOut` with a `Sealer` made from the printed traffic
//!   secret, sequence numbers counted per direction and key) and compared byte for byte, then
//!   opened again with `RecordIn`/`Opener` back to the printed payload and content type.
//!
//! Not usable: our `Client` cannot replay a trace end to end (the RFC's ClientHellos carry
//! extensions and randoms our client does not produce, its server certificate is RSA-1024,
//! below our 2048-bit minimum, so the CertificateVerify signatures are not checked either);
//! section 5's P-256 key exchange; section 6's client certificate signature (we send none).

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use vibe_crypto::hash::{Hash, Sha256};

use crate::client::HRR_RANDOM;
use crate::record::{RecordIn, RecordOut};
use crate::suite::{
    CipherSuite, HashAlg, Opener, Sealer, Secret, Transcript, derive_secret, empty_hash,
    expand_label, extract, finished_value, handshake_salt, hmac, master_secret,
};
use crate::x509::scheme;

const TEXT: &str = include_str!("../../tests/data/rfc8448.txt");
const ALG: HashAlg = HashAlg::Sha256;

#[derive(Debug)]
struct Step {
    section: u32,
    actor: String,
    title: String,
    fields: Vec<(String, Vec<u8>)>,
}

impl Step {
    fn get(&self, label: &str) -> Option<&[u8]> {
        self.fields
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, v)| v.as_slice())
    }

    fn at(&self, label: &str) -> &[u8] {
        self.get(label)
            .unwrap_or_else(|| panic!("section {}: {:?} has no {label}", self.section, self.title))
    }

    /// The label in double quotes in the title (`derive secret "tls13 c hs traffic"`).
    fn quoted(&self) -> Option<&str> {
        let a = self.title.find('"')?;
        let b = self.title[a + 1..].find('"')?;
        Some(&self.title[a + 1..a + 1 + b])
    }
}

fn is_page_break(l: &str) -> bool {
    l.trim().is_empty() || l.starts_with("Thomson ") || l.starts_with("RFC 8448 ")
}

fn hex_line(l: &str) -> Option<Vec<u8>> {
    let t = l.trim();
    if t.is_empty() {
        return None;
    }
    let mut v = Vec::new();
    for w in t.split(' ') {
        if w.len() != 2 {
            return None;
        }
        v.push(u8::from_str_radix(w, 16).ok()?);
    }
    Some(v)
}

/// Every step of the traces, with its fields (lengths checked against the annotations).
fn parse() -> Vec<Step> {
    let lines: Vec<&str> = TEXT
        .lines()
        .map(|l| l.trim_start_matches('\u{c}'))
        .collect();
    let mut steps: Vec<Step> = Vec::new();
    let mut section = 0;
    let mut i = 0;
    let mut fields_seen = 0;
    while i < lines.len() {
        let l = lines[i];
        i += 1;
        if let Some(d) = l.split("  ").next()
            && !l.starts_with(' ')
            && d.ends_with('.')
            && let Ok(n) = d.trim_end_matches('.').parse::<u32>()
        {
            section = n;
            continue;
        }
        if let Some(rest) = l.strip_prefix("   {") {
            let (actor, title) = rest.split_once("}  ").expect("step line");
            steps.push(Step {
                section,
                actor: actor.to_string(),
                title: title.trim_end_matches(':').to_string(),
                fields: Vec::new(),
            });
            continue;
        }
        let Some(f) = l.strip_prefix("      ") else {
            continue;
        };
        if f.starts_with(' ') {
            continue;
        }
        if f.starts_with("salt:  0 (all zero octets)") {
            // HKDF-Extract with a zero salt: same as an empty one (RFC 5869 2.2).
            steps
                .last_mut()
                .expect("step")
                .fields
                .push(("salt".into(), Vec::new()));
            continue;
        }
        let Some(k) = f.find(" octets):") else {
            continue;
        };
        let open = f[..k].rfind('(').expect("annotation");
        let label = f[..open].trim().to_string();
        let n: usize = f[open + 1..k].parse().expect("octet count");
        let first = f[k + " octets):".len()..].trim();
        let mut bytes = Vec::new();
        if first != "(empty)" {
            bytes.extend(hex_line(first).expect("hex"));
        }
        while bytes.len() < n {
            let l = lines[i];
            i += 1;
            if is_page_break(l) {
                continue;
            }
            let more = l
                .strip_prefix("         ")
                .and_then(hex_line)
                .unwrap_or_else(|| panic!("section {section} {label}: bad continuation {l:?}"));
            bytes.extend(more);
        }
        assert_eq!(
            bytes.len(),
            n,
            "section {section} {label}: length annotation"
        );
        steps.last_mut().expect("step").fields.push((label, bytes));
        fields_seen += 1;
    }
    assert_eq!(fields_seen, 538, "every labelled dump of the RFC was read");
    steps
}

/// `HkdfLabel` = u16 length, u8 len + "tls13 " + label, u8 len + context.
fn parse_info(info: &[u8]) -> (usize, &[u8], &[u8]) {
    let len = u16::from_be_bytes([info[0], info[1]]) as usize;
    let ll = info[2] as usize;
    let label = &info[3..3 + ll];
    let cl = info[3 + ll] as usize;
    let ctx = &info[4 + ll..4 + ll + cl];
    assert_eq!(4 + ll + cl, info.len(), "info length");
    let label = label.strip_prefix(b"tls13 ").expect("tls13 prefix");
    (len, label, ctx)
}

fn expand(prk: &[u8], info: &[u8]) -> Vec<u8> {
    let (len, label, ctx) = parse_info(info);
    let mut out = vec![0u8; len];
    expand_label(ALG, &Secret::from_slice(prk), label, ctx, &mut out);
    out
}

#[test]
fn every_hkdf_operation_printed() {
    let steps = parse();
    let (mut extracts, mut expands, mut binders) = (0, 0, 0);
    for s in &steps {
        if let (Some(salt), Some(ikm), Some(secret)) =
            (s.get("salt"), s.get("IKM"), s.get("secret"))
        {
            assert_eq!(extract(ALG, salt, ikm).as_bytes(), secret, "{s:?}");
            extracts += 1;
        }
        if let (Some(prk), Some(info), Some(exp)) = (s.get("PRK"), s.get("info"), s.get("expanded"))
        {
            let (len, _, ctx) = parse_info(info);
            assert_eq!(len, exp.len());
            if let Some(h) = s.get("hash") {
                assert_eq!(ctx, h, "the printed hash is the context");
            }
            assert_eq!(expand(prk, info), exp, "section {} {}", s.section, s.title);
            expands += 1;
        }
        for (i, e) in [("key info", "key expanded"), ("iv info", "iv expanded")] {
            if let (Some(prk), Some(info), Some(exp)) = (s.get("PRK"), s.get(i), s.get(e)) {
                assert_eq!(expand(prk, info), exp, "section {} {}", s.section, s.title);
                expands += 1;
            }
        }
        if let Some(bh) = s.get("binder hash") {
            assert_eq!(&Sha256::digest(s.at("ClientHello prefix"))[..], bh);
            let fk = Secret::from_slice(s.at("expanded"));
            assert_eq!(hmac(ALG, &fk, bh).as_bytes(), s.at("finished"));
            binders += 1;
        }
    }
    std::eprintln!(
        "RFC 8448: {} steps, {extracts} extracts, {expands} expansions, {binders} PSK binder",
        steps.len()
    );
    assert_eq!((extracts, expands, binders), (15, 101, 1));
}

/// The running transcript of the messages constructed so far (4.4.1, with the
/// `message_hash` rewrite when the second message is a HelloRetryRequest).
fn transcript(msgs: &[Vec<u8>]) -> Vec<u8> {
    let hrr = msgs.len() > 1 && msgs[1][0] == 2 && msgs[1][6..38] == HRR_RANDOM;
    let mut t = if hrr {
        Transcript::restart_with_message_hash(ALG, &msgs[0])
    } else {
        let mut t = Transcript::new(ALG);
        t.update(&msgs[0]);
        t
    };
    for m in &msgs[1..] {
        t.update(m);
    }
    t.current().as_bytes().to_vec()
}

/// The key schedule as the client runs it, along the RFC's own messages. Returns the number
/// of values checked.
fn chained(steps: &[&Step]) -> usize {
    let mut checked = 0;
    let mut msgs: Vec<Vec<u8>> = Vec::new();
    let mut x25519_privs = Vec::new();
    let mut early: Option<Secret> = None;
    let mut hs: Option<Secret> = None;
    let mut master: Option<Secret> = None;
    let mut traffic: Vec<(String, Secret)> = Vec::new();
    let mut next_finished: Option<Vec<u8>> = None;
    let mut eq = |a: &[u8], b: &[u8], what: &str| {
        assert_eq!(a, b, "{what}");
        checked += 1;
    };
    for s in steps {
        let t = s.title.as_str();
        if t == "create an ephemeral x25519 key pair" {
            let p: [u8; 32] = s.at("private key").try_into().unwrap();
            let k = vibe_crypto::x25519::SecretKey::from_bytes(&p);
            eq(
                k.public_key().as_bytes(),
                s.at("public key"),
                "x25519 public key",
            );
            x25519_privs.push((s.actor.clone(), k, s.at("public key").to_vec()));
            continue;
        }
        if let Some(name) = t
            .strip_prefix("construct an ")
            .or_else(|| t.strip_prefix("construct a "))
        {
            let name = name.trim().trim_end_matches(" handshake message");
            let m = s.at(name).to_vec();
            if name == "Finished" {
                let f = next_finished.take().expect("Finished computed first");
                let mut want = vec![20, 0, 0, 32];
                want.extend(f);
                eq(&m, &want, "Finished message");
            }
            msgs.push(m);
            continue;
        }
        if t == "send handshake record"
            && let Some(p) = s.get("payload")
            && s.at("complete record")[0] == 22
            && let Some(last) = msgs.last_mut()
            && p.len() > last.len()
            && p.starts_with(last)
        {
            // Section 4 prints the ClientHello without its PSK binders ("prefix"); the
            // transcript has the whole message as sent.
            *last = p.to_vec();
            continue;
        }
        let Some(q) = s.quoted() else { continue };
        if s.fields.is_empty() {
            continue; // "(same as server)"
        }
        match (t.split(' ').next(), q) {
            (Some("extract"), "tls13 early") | (Some("extract"), "early") => {
                let e = extract(ALG, s.at("salt"), s.at("IKM"));
                eq(e.as_bytes(), s.at("secret"), "early secret");
                early = Some(e);
            }
            (Some("extract"), "handshake") => {
                // The (EC)DHE shared secret: recomputed for X25519 (both sides agree).
                let ikm = s.at("IKM");
                if let [(_, c, _), (_, _, spub), ..] = x25519_privs.as_slice()
                    && x25519_privs.len() == 2
                {
                    let peer = vibe_crypto::x25519::PublicKey(spub.as_slice().try_into().unwrap());
                    let shared = c.agree(&peer, |k| k.to_vec()).unwrap();
                    eq(&shared, ikm, "X25519 shared secret");
                }
                let salt = derive_secret(
                    ALG,
                    early.as_ref().expect("early"),
                    b"derived",
                    empty_hash(ALG).as_bytes(),
                );
                eq(salt.as_bytes(), s.at("salt"), "handshake salt");
                let h = extract(ALG, salt.as_bytes(), ikm);
                eq(h.as_bytes(), s.at("secret"), "handshake secret");
                hs = Some(h);
            }
            (Some("extract"), "master") => {
                let m = master_secret(ALG, hs.as_ref().expect("hs"));
                eq(m.as_bytes(), s.at("secret"), "master secret");
                master = Some(m);
            }
            (Some("derive"), "tls13 derived") => {
                let base = if t.contains("for handshake") {
                    early.as_ref()
                } else {
                    hs.as_ref()
                };
                let d = derive_secret(
                    ALG,
                    base.expect("base"),
                    b"derived",
                    empty_hash(ALG).as_bytes(),
                );
                eq(d.as_bytes(), s.at("expanded"), "derived");
            }
            (Some("derive"), label) if label.starts_with("tls13 ") => {
                let label = &label["tls13 ".len()..];
                let base = match label {
                    "c e traffic" | "e exp master" => early.as_ref(),
                    "c hs traffic" | "s hs traffic" => hs.as_ref(),
                    _ => master.as_ref(),
                }
                .expect("base secret");
                let th = transcript(&msgs);
                eq(
                    &th,
                    s.at("hash"),
                    &alloc::format!("transcript hash for {label}"),
                );
                let d = derive_secret(ALG, base, label.as_bytes(), &th);
                eq(d.as_bytes(), s.at("expanded"), label);
                traffic.push((label.to_string(), d));
            }
            (Some("calculate"), "tls13 finished") => {
                // The server's Finished uses its handshake traffic secret, the client's its own.
                let own = if s.actor == "server" {
                    "s hs traffic"
                } else {
                    "c hs traffic"
                };
                let base = &traffic
                    .iter()
                    .find(|(l, _)| l == own)
                    .expect("traffic secret")
                    .1;
                eq(base.as_bytes(), s.at("PRK"), "finished base key");
                let th = transcript(&msgs);
                let f = finished_value(ALG, base, &th);
                eq(f.as_bytes(), s.at("finished"), "verify_data");
                next_finished = Some(f.as_bytes().to_vec());
            }
            (Some("generate"), "tls13 resumption") => {
                let base = &traffic
                    .iter()
                    .find(|(l, _)| l == "res master")
                    .expect("res")
                    .1;
                eq(base.as_bytes(), s.at("PRK"), "resumption master");
            }
            _ => {}
        }
    }
    checked
}

#[test]
fn key_schedule_along_each_trace() {
    let steps = parse();
    // The zero-PSK salt our client uses is the RFC's.
    let sec3: Vec<&Step> = steps.iter().filter(|s| s.section == 3).collect();
    let d = sec3
        .iter()
        .find(|s| s.title.starts_with("derive secret for handshake"))
        .unwrap();
    assert_eq!(handshake_salt(ALG).as_bytes(), d.at("expanded"));
    // Exact counts: a value that silently stopped being checked shows up here.
    for (sec, want) in [(3, 29), (4, 32), (5, 26), (6, 28), (7, 28)] {
        let ss: Vec<&Step> = steps.iter().filter(|s| s.section == sec).collect();
        let n = chained(&ss);
        std::eprintln!("RFC 8448 section {sec}: {n} chained values");
        assert_eq!(n, want, "section {sec}");
    }
}

/// Section 5 in particular: the transcript after a HelloRetryRequest is
/// `message_hash(Hash(ClientHello1))` + HRR + ClientHello2 + ..., checked against the hash the
/// RFC prints for the handshake traffic secrets.
#[test]
fn hello_retry_request_transcript() {
    let steps = parse();
    let s5: Vec<&Step> = steps.iter().filter(|s| s.section == 5).collect();
    let msg = |name: &str, nth: usize| -> Vec<u8> {
        s5.iter()
            .filter_map(|s| s.get(name))
            .nth(nth)
            .unwrap()
            .to_vec()
    };
    let (ch1, hrr, ch2, sh) = (
        msg("ClientHello", 0),
        msg("ServerHello", 0),
        msg("ClientHello", 1),
        msg("ServerHello", 1),
    );
    assert_eq!(
        hrr[6..38],
        HRR_RANDOM,
        "the first ServerHello is a HelloRetryRequest"
    );
    let mut t = Transcript::restart_with_message_hash(ALG, &ch1);
    for m in [&hrr, &ch2, &sh] {
        t.update(m);
    }
    let printed = s5
        .iter()
        .find(|s| s.title == "derive secret \"tls13 c hs traffic\"")
        .unwrap()
        .at("hash")
        .to_vec();
    assert_eq!(t.current().as_bytes(), printed);
    // The construction spelled out independently (4.4.1).
    let mut h = Sha256::new();
    h.update(&[254, 0, 0, 32]);
    h.update(&Sha256::digest(&ch1));
    for m in [&hrr, &ch2, &sh] {
        h.update(m);
    }
    assert_eq!(h.finalize()[..], printed[..]);
    // Without the rewrite, it would not match.
    let mut plain = Transcript::new(ALG);
    for m in [&ch1, &hrr, &ch2, &sh] {
        plain.update(m);
    }
    assert_ne!(plain.current().as_bytes(), printed);
}

#[test]
fn every_record_sealed_and_opened() {
    let steps = parse();
    let mut total = (0, 0);
    for sec in [3, 4, 5, 6, 7] {
        let ss: Vec<&Step> = steps.iter().filter(|s| s.section == sec).collect();
        let sh = ss
            .iter()
            .filter_map(|s| s.get("ServerHello"))
            .find(|m| m[6..38] != HRR_RANDOM)
            .unwrap();
        let sid = sh[38] as usize;
        let code = u16::from_be_bytes([sh[39 + sid], sh[40 + sid]]);
        let suite = CipherSuite::from_code(code).expect("suite");
        // Per direction: the sealer of the sender and the receiving record layer.
        let mut out: [Option<Sealer>; 2] = [None, None];
        let mut inp = [RecordIn::new(), RecordIn::new()];
        let (mut plain, mut protected) = (0, 0);
        for s in &ss {
            let dir = usize::from(s.actor == "server");
            if s.fields.is_empty() {
                continue; // "(same as client/server)"
            }
            // Keys are printed once, by whichever side the RFC shows ("write" keys of the
            // actor, or "read" keys: the peer's write keys).
            let keys_dir = if s.title.starts_with("derive write traffic keys") {
                Some(dir)
            } else if s.title.starts_with("derive read traffic keys") {
                Some(1 - dir)
            } else {
                None
            };
            if let Some(d) = keys_dir {
                let secret = Secret::from_slice(s.at("PRK"));
                out[d] = Some(Sealer::new(suite, &secret));
                inp[d].key = Some(Opener::new(suite, &secret));
                continue;
            }
            let Some(kind) = s
                .title
                .strip_prefix("send ")
                .and_then(|t| t.strip_suffix(" record"))
            else {
                continue;
            };
            let typ = match kind {
                "handshake" => 22,
                "application_data" => 23,
                "alert" => 21,
                "change_cipher_spec" => 20,
                k => panic!("record kind {k}"),
            };
            let payload = s.at("payload");
            let complete = s.at("complete record");
            if complete[0] == 23 {
                let mut o = RecordOut::new();
                o.key = out[dir].take();
                o.push(typ, payload).unwrap();
                out[dir] = o.key.take();
                assert_eq!(o.out, complete, "section {sec}: {} {kind} record", s.actor);
                protected += 1;
            } else {
                let mut o = RecordOut::new();
                o.plain_version = u16::from_be_bytes([complete[1], complete[2]]);
                o.push(typ, payload).unwrap();
                assert_eq!(o.out, complete, "section {sec}: {} {kind} record", s.actor);
                assert!(o.plain_version == 0x0303 || (typ == 22 && payload[0] == 1));
                plain += 1;
            }
            // And back through the receiving record layer.
            let r = &mut inp[dir];
            r.space()[..complete.len()].copy_from_slice(complete);
            r.filled(complete.len());
            let (rec, _) = r.next().unwrap().expect("a whole record");
            assert_eq!(rec.typ, typ);
            assert_eq!(r.buffer_range(rec.start, rec.end), payload);
        }
        std::eprintln!(
            "RFC 8448 section {sec}: {plain} plaintext and {protected} protected records"
        );
        total.0 += plain;
        total.1 += protected;
    }
    assert_eq!(total, (14, 27));
}

/// The signature algorithms the RFC's server chose are ones this client offers, and its
/// CertificateVerify scheme (rsa_pss_rsae_sha256) is accepted by our scheme table; the
/// signature itself is over an RSA-1024 key we refuse (minimum 2048), so it is not checked.
#[test]
fn certificate_verify_scheme_is_ours() {
    let steps = parse();
    let cv = steps
        .iter()
        .find(|s| s.section == 3 && s.get("CertificateVerify").is_some())
        .unwrap()
        .at("CertificateVerify");
    let sch = u16::from_be_bytes([cv[4], cv[5]]);
    assert_eq!(sch, scheme::RSA_PSS_RSAE_SHA256);
    assert!(scheme::CERTIFICATE_VERIFY.contains(&sch));
}
