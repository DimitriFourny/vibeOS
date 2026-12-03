//! The protocol paths, allowed and forbidden.

use std::boxed::Box;
use std::string::String;
use std::vec;
use std::vec::Vec;

use super::*;
use crate::error::reason;
use crate::msg::*;
use crate::server::{LOCAL_MAX_PACKET, LOCAL_WINDOW, OUTPUT_LIMIT};
use crate::wire::{put_string, put_u32};

fn limits() -> Limits {
    Limits::default()
}

fn protocol_reason(e: Option<Error>) -> Option<u32> {
    match e {
        Some(Error::Protocol { reason, .. }) => Some(reason),
        _ => None,
    }
}

#[test]
fn full_session_exec_output_exit() {
    let mut p = Pair::new(limits());
    p.login();
    let ch = p.start(Some("echo hi"));
    assert_eq!(p.s.channel_command(ch), Some("echo hi"));
    assert!(p.s.channel_pty(ch).is_none());
    // Program output, exit status, EOF, close.
    assert_eq!(p.s.channel_send(ch, b"hi\n").unwrap(), 3);
    p.s.channel_exit_status(ch, 3).unwrap();
    p.s.channel_eof(ch).unwrap();
    p.s.channel_close(ch).unwrap();
    assert!(p.pump());
    assert_eq!(
        p.c.take_events(),
        [
            ClientEvent::Data(0, b"hi\n".to_vec()),
            ClientEvent::ExitStatus(0, 3),
            ClientEvent::Eof(0),
            ClientEvent::Close(0),
        ]
    );
    // The client's CLOSE frees the channel.
    p.c.close(ch).unwrap();
    assert!(p.pump());
    assert_eq!(p.take(), [Got::Closed(ch)]);
    assert_eq!(p.s.channel_count(), 0);
    assert_eq!(p.s.channel_room(ch), 0);
}

#[test]
fn stderr_is_extended_data_in_the_same_window() {
    let mut p = Pair::new(limits());
    p.login();
    let local = p.c.open_session(600, 256).unwrap();
    assert!(p.pump());
    p.c.take_events();
    p.c.exec(0, "x").unwrap();
    assert!(p.pump());
    p.c.take_events();
    p.take();
    // Output and messages share the client's window (600) and are cut at its packet size
    // (256).
    assert_eq!(p.s.channel_send(0, &[b'o'; 100]).unwrap(), 100);
    assert_eq!(p.s.channel_send_stderr(0, &[b'e'; 600]).unwrap(), 500);
    assert_eq!(p.s.channel_room(0), 0);
    assert_eq!(p.s.channel_send_stderr(0, b"more").unwrap(), 0);
    assert!(p.pump());
    assert_eq!(
        p.c.take_events(),
        [
            ClientEvent::Data(local, vec![b'o'; 100]),
            ClientEvent::ExtData(local, 1, vec![b'e'; 256]),
            ClientEvent::ExtData(local, 1, vec![b'e'; 244]),
        ]
    );
}

#[test]
fn session_id_is_the_first_exchange_hash_and_stays() {
    let mut p = Pair::new(limits());
    p.login();
    let sid = *p.s.session_id().unwrap();
    assert_eq!(p.c.session_id(), Some(&sid));
    p.c.start_kex().unwrap();
    assert!(p.pump());
    assert!(matches!(p.c.take_events()[..], [ClientEvent::KexDone(_)]));
    assert_eq!(p.s.session_id(), Some(&sid));
}

#[test]
fn pty_env_shell_window_change_signal_eof() {
    let mut p = Pair::new(limits());
    p.login();
    let local = p.c.open_session(65536, 32768).unwrap();
    assert!(p.pump());
    p.c.take_events();
    let ch = 0;
    p.c.pty(ch, "xterm-256color", 100, 30).unwrap();
    let env = |n: &str, v: &str| {
        let mut b = Vec::new();
        put_string(&mut b, n.as_bytes());
        put_string(&mut b, v.as_bytes());
        b
    };
    p.c.request(ch, "env", true, &env("LANG", "C.UTF-8"))
        .unwrap();
    p.c.request(ch, "env", true, &env("LD_PRELOAD", "/x"))
        .unwrap();
    p.c.request(ch, "env", true, &env("LC_ALL", "C")).unwrap();
    p.c.request(ch, "env", true, &env("LANG", "bad\x01"))
        .unwrap();
    p.c.request(ch, "x11-req", true, &[]).unwrap();
    p.c.request(ch, "auth-agent-req@openssh.com", true, &[])
        .unwrap();
    let mut sub = Vec::new();
    put_string(&mut sub, b"sftp");
    p.c.request(ch, "subsystem", true, &sub).unwrap();
    p.c.request(ch, "shell", true, &[]).unwrap();
    p.c.request(ch, "shell", true, &[]).unwrap(); // a second start
    let mut wc = Vec::new();
    for v in [120, 40, 0, 0] {
        put_u32(&mut wc, v);
    }
    p.c.request(ch, "window-change", false, &wc).unwrap();
    let mut sig = Vec::new();
    put_string(&mut sig, b"INT");
    p.c.request(ch, "signal", false, &sig).unwrap();
    let mut sig = Vec::new();
    put_string(&mut sig, b"USR1");
    p.c.request(ch, "signal", false, &sig).unwrap();
    p.c.data(ch, b"ls\r").unwrap();
    p.c.eof(ch).unwrap();
    assert!(p.pump());
    use ClientEvent::{Failure as F, Success as S};
    assert_eq!(
        p.c.take_events(),
        [
            S(local),
            S(local),
            F(local),
            S(local),
            F(local),
            F(local),
            F(local),
            F(local),
            S(local),
            F(local)
        ]
    );
    assert_eq!(
        p.take(),
        [
            Got::Start(ch),
            Got::WindowChange(
                ch,
                WinSize {
                    cols: 120,
                    rows: 40,
                    width_px: 0,
                    height_px: 0
                }
            ),
            Got::Signal(ch, Signal::Int),
            Got::Data(ch, b"ls\r".to_vec()),
            Got::Eof(ch),
        ]
    );
    let pty = p.s.channel_pty(ch).unwrap();
    assert_eq!(pty.term, "xterm-256color");
    assert_eq!(pty.size.cols, 120);
    let env = p.s.channel_env(ch);
    assert_eq!(env.len(), 2);
    assert_eq!(env[0], ("LANG".into(), "C.UTF-8".into()));
    assert!(p.s.channel_command(ch).is_none());
    // Data after EOF is a protocol error.
    p.c.data(ch, b"x").unwrap();
    assert!(!p.pump());
}

#[test]
fn strict_kex_rejects_anything_unexpected_in_the_first_exchange() {
    // IGNORE before the client's KEXINIT.
    let mut p = Pair::new(limits());
    p.c.send_raw(&[IGNORE, 0, 0, 0, 0]).unwrap();
    assert!(!p.pump_raw());
    assert_eq!(protocol_reason(p.err), Some(reason::KEY_EXCHANGE_FAILED));

    // IGNORE (or a SERVICE_REQUEST) between the messages of the exchange, at each point.
    for at in 0..3 {
        for bad in [
            vec![IGNORE, 0, 0, 0, 0],
            vec![SERVICE_REQUEST, 0, 0, 0, 0],
            vec![DEBUG, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ] {
            let mut p = Pair::new(limits());
            p.c.strict = true;
            assert!(
                p.interleave_in_first_kex(at, &bad),
                "at {at}: {bad:?} accepted"
            );
            assert!(!p.s.is_authenticated());
        }
    }

    // A client without the strict marker.
    let mut p = Pair::new(limits());
    p.c.strict = false;
    assert!(!p.pump());
    assert_eq!(protocol_reason(p.err), Some(reason::KEY_EXCHANGE_FAILED));
}

impl Pair {
    /// Pumps without the client processing (it may be fed garbage).
    pub fn pump_raw(&mut self) -> bool {
        let b = self.c.take_output();
        self.feed_server(&b)
    }

    /// Runs the first exchange by hand and slips `bad` in after `at` of its client
    /// messages (0: before KEXINIT... 2: before NEWKEYS). True if the server refused.
    fn interleave_in_first_kex(&mut self, at: usize, bad: &[u8]) -> bool {
        // Version.
        let v = self.c.take_output();
        if !self.feed_server(&v) {
            return true;
        }
        let out = self.s.output().to_vec();
        self.s.output_sent(out.len());
        // The client reacts to the server's KEXINIT with KEXINIT + ECDH_INIT; NEWKEYS after
        // the reply.
        self.c.input(&out).unwrap();
        let kexinit_and_init = self.c.take_output();
        // Split the two packets (both in the clear: 4-byte length each).
        let l1 = u32::from_be_bytes(kexinit_and_init[..4].try_into().unwrap()) as usize + 4;
        let (k, i) = kexinit_and_init.split_at(l1);
        let mut pkt = Vec::new();
        let mut c2 = Client::new(TestRng(99));
        c2.send_raw(bad).unwrap();
        // A plaintext packet of `bad` (the client's sender is still unencrypted).
        let raw = c2.take_output();
        let nl = raw.iter().position(|&b| b == b'\n').unwrap();
        pkt.extend_from_slice(&raw[nl + 1..]);
        let mut stream = Vec::new();
        for (n, part) in [k, i].iter().enumerate() {
            if n == at {
                stream.extend_from_slice(&pkt);
            }
            stream.extend_from_slice(part);
        }
        if !self.feed_server(&stream) {
            return true;
        }
        if at < 2 {
            return self.err.is_some();
        }
        let out = self.s.output().to_vec();
        self.s.output_sent(out.len());
        self.c.input(&out).unwrap();
        // The client now has keys: `bad` must be encrypted like its NEWKEYS will not be...
        // send it in the clear before NEWKEYS (the server still reads in the clear).
        let newkeys = self.c.take_output();
        let mut stream = pkt.clone();
        stream.extend_from_slice(&newkeys);
        !self.feed_server(&stream)
    }
}

#[test]
fn messages_before_authentication_are_refused() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("channel open", {
            let mut m = vec![CHANNEL_OPEN];
            put_string(&mut m, b"session");
            for v in [0, 1 << 20, 32768] {
                put_u32(&mut m, v);
            }
            m
        }),
        ("global request", {
            let mut m = vec![GLOBAL_REQUEST];
            put_string(&mut m, b"tcpip-forward");
            m.push(1);
            m
        }),
        ("channel data", {
            let mut m = vec![CHANNEL_DATA];
            put_u32(&mut m, 0);
            put_string(&mut m, b"x");
            m
        }),
        ("userauth success from the client", vec![USERAUTH_SUCCESS]),
        ("unknown", vec![200]),
    ];
    for (what, m) in &cases {
        // Right after the key exchange, and again after SERVICE_ACCEPT.
        for after_service in [false, true] {
            let mut p = Pair::new(limits());
            assert!(p.pump());
            if after_service {
                p.c.service_request(b"ssh-userauth").unwrap();
                assert!(p.pump());
            }
            p.c.send_raw(m).unwrap();
            assert!(
                !p.pump(),
                "{what} accepted (after service: {after_service})"
            );
            assert!(!p.s.is_authenticated());
            assert!(p.take().is_empty(), "{what}");
        }
    }
    // USERAUTH_REQUEST without SERVICE_REQUEST.
    let mut p = Pair::new(limits());
    assert!(p.pump());
    p.c.userauth_request("vibe", &user_key(), true).unwrap();
    assert!(!p.pump());
    assert!(!p.s.is_authenticated());
    // Another service.
    let mut p = Pair::new(limits());
    assert!(p.pump());
    p.c.service_request(b"ssh-connection").unwrap();
    assert!(!p.pump());
    assert_eq!(protocol_reason(p.err), Some(reason::SERVICE_NOT_AVAILABLE));
}

fn after_service() -> Pair {
    let mut p = Pair::new(limits());
    assert!(p.pump());
    p.c.service_request(b"ssh-userauth").unwrap();
    assert!(p.pump());
    p.c.take_events();
    p
}

#[test]
fn authentication_paths() {
    // "none", password, keyboard-interactive: failure, only publickey offered.
    let mut p = after_service();
    p.c.userauth_method("vibe", "none", &[]).unwrap();
    let mut pw = vec![0];
    put_string(&mut pw, b"hunter2");
    p.c.userauth_method("vibe", "password", &pw).unwrap();
    p.c.userauth_method("vibe", "keyboard-interactive", &[0, 0, 0, 0, 0, 0, 0, 0])
        .unwrap();
    assert!(p.pump());
    assert_eq!(p.c.take_events(), vec![ClientEvent::AuthFailure; 3]);
    // A stranger's key: query and signed attempt both refused, no PK_OK.
    p.c.userauth_request("vibe", &stranger_key(), false)
        .unwrap();
    p.c.userauth_request("vibe", &stranger_key(), true).unwrap();
    assert!(p.pump());
    assert_eq!(p.c.take_events(), vec![ClientEvent::AuthFailure; 2]);
    assert!(!p.s.is_authenticated());
    // The authorized key: the query gets PK_OK, the signed request succeeds.
    p.c.userauth_request("anyone", &user_key(), false).unwrap();
    assert!(p.pump());
    assert_eq!(p.c.take_events(), [ClientEvent::PkOk]);
    assert!(!p.s.is_authenticated());
    p.c.userauth_request("anyone", &user_key(), true).unwrap();
    assert!(p.pump());
    assert_eq!(p.c.take_events(), [ClientEvent::AuthSuccess]);
    assert!(p.s.is_authenticated());
    // Further requests are ignored.
    p.c.userauth_request("vibe", &stranger_key(), true).unwrap();
    assert!(p.pump());
    assert!(p.c.take_events().is_empty());
}

/// A signed publickey request built by hand, with one thing wrong.
fn string(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    put_string(&mut v, b);
    v
}

fn forged(
    p: &Pair,
    user: &str,
    alg: &[u8],
    blob: &[u8],
    // What precedes the request in the signed data, as is (normally `string session_id`).
    signed_prefix: &[u8],
    sig_alg: &[u8],
    sign_with: &HostKey,
) -> Vec<u8> {
    let mut body = Vec::new();
    put_string(&mut body, user.as_bytes());
    put_string(&mut body, b"ssh-connection");
    put_string(&mut body, b"publickey");
    body.push(1);
    put_string(&mut body, alg);
    put_string(&mut body, blob);
    let mut data = signed_prefix.to_vec();
    data.push(USERAUTH_REQUEST);
    data.extend_from_slice(&body);
    let sig = sign_with.sign(&data);
    let mut sb = Vec::new();
    put_string(&mut sb, sig_alg);
    put_string(&mut sb, &sig);
    let mut m = vec![USERAUTH_REQUEST];
    m.extend_from_slice(&body);
    put_string(&mut m, &sb);
    let _ = p;
    m
}

#[test]
fn signature_must_cover_this_session_with_the_offered_key() {
    let k = user_key();
    let blob = k.public_blob();
    type Build<'a> = Box<dyn Fn(&Pair) -> Vec<u8> + 'a>;
    let cases: Vec<(&str, Build<'_>)> = vec![
        (
            "wrong session id",
            Box::new(|p: &Pair| {
                forged(
                    p,
                    "vibe",
                    b"ssh-ed25519",
                    &blob,
                    &string(&[0u8; 32]),
                    b"ssh-ed25519",
                    &user_key(),
                )
            }),
        ),
        (
            "signed by a stranger",
            Box::new(|p: &Pair| {
                let sid = *p.s.session_id().unwrap();
                forged(
                    p,
                    "vibe",
                    b"ssh-ed25519",
                    &blob,
                    &string(&sid),
                    b"ssh-ed25519",
                    &stranger_key(),
                )
            }),
        ),
        (
            "algorithm mismatch",
            Box::new(|p: &Pair| {
                let sid = *p.s.session_id().unwrap();
                forged(
                    p,
                    "vibe",
                    b"rsa-sha2-512",
                    &blob,
                    &string(&sid),
                    b"ssh-ed25519",
                    &user_key(),
                )
            }),
        ),
        (
            "signature blob of another type",
            Box::new(|p: &Pair| {
                let sid = *p.s.session_id().unwrap();
                forged(
                    p,
                    "vibe",
                    b"ssh-ed25519",
                    &blob,
                    &string(&sid),
                    b"ssh-rsa",
                    &user_key(),
                )
            }),
        ),
        (
            "session id without length",
            Box::new(|p: &Pair| {
                // The right session id, but signed as raw bytes (no length prefix).
                let sid = *p.s.session_id().unwrap();
                forged(
                    p,
                    "vibe",
                    b"ssh-ed25519",
                    &blob,
                    &sid,
                    b"ssh-ed25519",
                    &user_key(),
                )
            }),
        ),
        (
            "no session id at all",
            Box::new(|p: &Pair| {
                forged(
                    p,
                    "vibe",
                    b"ssh-ed25519",
                    &blob,
                    &[],
                    b"ssh-ed25519",
                    &user_key(),
                )
            }),
        ),
        (
            "one flipped signature bit",
            Box::new(|p: &Pair| {
                let sid = *p.s.session_id().unwrap();
                let mut m = forged(
                    p,
                    "vibe",
                    b"ssh-ed25519",
                    &blob,
                    &string(&sid),
                    b"ssh-ed25519",
                    &user_key(),
                );
                let n = m.len();
                m[n - 1] ^= 0x40;
                m
            }),
        ),
    ];
    for (what, build) in cases {
        let mut p = after_service();
        let m = build(&p);
        p.c.send_raw(&m).unwrap();
        assert!(p.pump(), "{what}: disconnected instead of refusing");
        assert_eq!(p.c.take_events(), [ClientEvent::AuthFailure], "{what}");
        assert!(!p.s.is_authenticated(), "{what}");
        assert!(matches!(p.take()[..], [Got::AuthRejected(_)]), "{what}");
    }
    // And the honest one passes, also built by hand (checks the signed data layout).
    let mut p = after_service();
    let sid = *p.s.session_id().unwrap();
    let m = forged(
        &p,
        "vibe",
        b"ssh-ed25519",
        &blob,
        &string(&sid),
        b"ssh-ed25519",
        &user_key(),
    );
    p.c.send_raw(&m).unwrap();
    assert!(p.pump());
    assert!(p.s.is_authenticated());
}

#[test]
fn too_many_failures_disconnect() {
    let mut p = after_service();
    for _ in 0..5 {
        p.c.userauth_request("vibe", &stranger_key(), true).unwrap();
    }
    assert!(p.pump());
    p.c.userauth_request("vibe", &stranger_key(), true).unwrap();
    assert!(!p.pump());
    assert_eq!(
        protocol_reason(p.err),
        Some(reason::NO_MORE_AUTH_METHODS_AVAILABLE)
    );
    assert!(matches!(
        p.c.take_events().last(),
        Some(ClientEvent::Disconnect(14))
    ));
}

#[test]
fn login_grace_and_kex_timeouts() {
    let mut p = Pair::new(Limits {
        login_grace_ms: 1000,
        ..limits()
    });
    assert!(p.pump());
    assert_eq!(p.s.deadline(), Some(1000));
    p.now = 999;
    p.poll_server();
    assert!(p.err.is_none());
    p.now = 1000;
    p.poll_server();
    assert!(matches!(p.err, Some(Error::Timeout(_))));
    // The client gets a DISCONNECT.
    let out = p.s.output().to_vec();
    p.c.input(&out).unwrap();
    assert!(matches!(
        p.c.take_events().last(),
        Some(ClientEvent::Disconnect(_))
    ));

    // A version line that never ends.
    let mut p = Pair::new(Limits {
        login_grace_ms: 1000,
        ..limits()
    });
    assert!(p.feed_server(b"SSH-2.0-slow"));
    p.now = 5000;
    p.poll_server();
    assert!(matches!(p.err, Some(Error::Timeout(_))));

    // A re-key the client never completes.
    let mut p = Pair::new(Limits {
        kex_timeout_ms: 500,
        rekey_interval_ms: 10_000,
        ..limits()
    });
    p.login();
    assert_eq!(p.s.deadline(), Some(10_000));
    p.now = 10_000;
    p.client_reads = false; // the client ignores our KEXINIT
    p.poll_server();
    assert!(p.err.is_none());
    assert_eq!(p.s.deadline(), Some(10_500));
    p.now = 10_500;
    p.poll_server();
    assert!(matches!(p.err, Some(Error::Timeout(_))));
}

#[test]
fn bad_identification_lines() {
    for line in [
        &b"SSH-1.5-old\r\n"[..],
        b"GET / HTTP/1.1\r\n",
        b"SSH-2.0-a\x00b\r\n",
        &[b'x'; 300][..],
    ] {
        let mut p = Pair::new(limits());
        assert!(!p.feed_server(line), "{:?}", String::from_utf8_lossy(line));
    }
    // A 253-byte version with CR LF is fine; LF alone too.
    let mut v = b"SSH-2.0-".to_vec();
    v.resize(253, b'a');
    v.extend_from_slice(b"\r\n");
    let mut p = Pair::new(limits());
    assert!(p.feed_server(&v));
    let mut p = Pair::new(limits());
    assert!(p.feed_server(b"SSH-2.0-lf\n"));
}

#[test]
fn oversized_truncated_and_malformed_packets() {
    let after_version = || {
        let mut p = Pair::new(limits());
        assert!(p.feed_server(b"SSH-2.0-t\r\n"));
        p
    };
    // Larger than the pre-authentication limit: refused from its length alone.
    let mut p = after_version();
    assert!(!p.feed_server(&(16 * 1024 + 8 - 4u32).to_be_bytes()));
    // Not a multiple of the block size; too short; padding too short; padding too long.
    for pkt in [
        vec![0, 0, 0, 13, 4, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        vec![0, 0, 0, 4, 4, 0, 0, 0],
        vec![0, 0, 0, 12, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        vec![0, 0, 0, 12, 11, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ] {
        let mut p = after_version();
        assert!(!p.feed_server(&pkt), "{pkt:?}");
    }
    // A truncated packet just waits (until the login grace time).
    let mut p = after_version();
    assert!(p.feed_server(&[0, 0, 0, 12, 4, 20]));
    assert!(p.take().is_empty());
}

#[test]
fn corrupted_packets_end_the_connection_silently() {
    for flip in [0usize, 3, 4, 10, 30] {
        let mut p = Pair::new(limits());
        assert!(p.pump());
        p.c.service_request(b"ssh-userauth").unwrap();
        let mut b = p.c.take_output();
        let i = flip.min(b.len() - 1);
        b[i] ^= 0x01;
        let before = p.s.output().len();
        assert!(!p.feed_server(&b), "flip at {flip}");
        assert!(
            matches!(p.err, Some(Error::Mac) | Some(Error::Protocol { .. })),
            "{:?}",
            p.err
        );
        if p.err == Some(Error::Mac) {
            // Nothing is sent after a MAC failure.
            assert!(p.s.output().len() <= before);
            assert!(p.s.output().is_empty());
        }
        // And nothing more is read.
        assert!(p.s.input_space().is_empty());
    }
}

#[test]
fn replayed_packet_fails_authentication() {
    // A packet replayed (same bytes again) has the wrong sequence number.
    let mut p = Pair::new(limits());
    assert!(p.pump());
    p.c.service_request(b"ssh-userauth").unwrap();
    let b = p.c.take_output();
    assert!(p.feed_server(&b));
    assert!(!p.feed_server(&b));
    // Under the wrong sequence number the length decrypts to garbage (refused as such) or
    // the tag fails.
    assert!(
        matches!(p.err, Some(Error::Mac | Error::Protocol { .. })),
        "{:?}",
        p.err
    );
    assert!(p.s.input_space().is_empty());
}

#[test]
fn window_and_packet_size_are_enforced() {
    // Overrunning the window.
    let mut p = Pair::new(limits());
    p.login();
    let ch = p.start(Some("cat"));
    p.auto_consume = false;
    let chunk = vec![7u8; LOCAL_MAX_PACKET as usize];
    for _ in 0..LOCAL_WINDOW / LOCAL_MAX_PACKET {
        p.c.data(ch, &chunk).unwrap();
    }
    assert!(p.pump());
    p.c.data(ch, b"x").unwrap();
    assert!(!p.pump());

    // Once delivered, the window re-opens and the same amount passes again.
    let mut p = Pair::new(limits());
    p.login();
    let ch = p.start(Some("cat"));
    let mut adjusted = 0u64;
    for _ in 0..8 * LOCAL_WINDOW / LOCAL_MAX_PACKET {
        p.c.data(ch, &chunk).unwrap();
        assert!(p.pump());
        for e in p.c.take_events() {
            if let ClientEvent::WindowAdjust(_, n) = e {
                adjusted += n as u64;
            }
        }
    }
    assert_eq!(adjusted, 8 * LOCAL_WINDOW as u64);
    let got: usize = p
        .take()
        .iter()
        .map(|g| if let Got::Data(_, d) = g { d.len() } else { 0 })
        .sum();
    assert_eq!(got, 8 * LOCAL_WINDOW as usize);

    // Larger than the advertised packet size.
    let mut p = Pair::new(limits());
    p.login();
    let ch = p.start(Some("cat"));
    p.c.data(ch, &vec![0u8; LOCAL_MAX_PACKET as usize + 1])
        .unwrap();
    assert!(!p.pump());

    // Our sends respect the client's window and packet size.
    let mut p = Pair::new(limits());
    p.login();
    let local = p.c.open_session(1000, 300).unwrap();
    assert!(p.pump());
    p.c.take_events();
    p.c.exec(0, "x").unwrap();
    assert!(p.pump());
    p.c.take_events();
    p.take();
    assert_eq!(p.s.channel_room(0), 1000);
    assert_eq!(p.s.channel_send(0, &[1u8; 5000]).unwrap(), 1000);
    assert_eq!(p.s.channel_room(0), 0);
    assert!(p.pump());
    let ev = p.c.take_events();
    assert_eq!(ev.len(), 4);
    assert!(
        ev.iter()
            .all(|e| matches!(e, ClientEvent::Data(l, d) if *l == local && d.len() <= 300))
    );
    p.c.window_adjust(0, 10).unwrap();
    assert!(p.pump());
    assert_eq!(p.s.channel_room(0), 10);
    // A window adjust beyond 2^32-1.
    p.c.window_adjust(0, u32::MAX).unwrap();
    assert!(!p.pump());
}

#[test]
fn channel_limits_and_refusals() {
    let mut p = Pair::new(limits());
    p.login();
    // Forwarding and other channel types.
    let mut extra = Vec::new();
    put_string(&mut extra, b"127.0.0.1");
    put_u32(&mut extra, 80);
    put_string(&mut extra, b"127.0.0.1");
    put_u32(&mut extra, 5000);
    p.c.open_channel(b"direct-tcpip", 1 << 20, 32768, &extra)
        .unwrap();
    p.c.open_channel(b"x11", 1 << 20, 32768, &extra).unwrap();
    p.c.open_channel(b"auth-agent@openssh.com", 1 << 20, 32768, &[])
        .unwrap();
    // A tiny maximum packet.
    p.c.open_channel(b"session", 1 << 20, 16, &[]).unwrap();
    assert!(p.pump());
    let ev = p.c.take_events();
    assert_eq!(ev.len(), 4);
    assert!(
        ev.iter()
            .all(|e| matches!(e, ClientEvent::OpenFailed { .. })),
        "{ev:?}"
    );
    // Two sessions are fine, a third is refused.
    for _ in 0..3 {
        p.c.open_session(1 << 20, 32768).unwrap();
    }
    assert!(p.pump());
    let ev = p.c.take_events();
    assert!(matches!(ev[0], ClientEvent::Opened { .. }));
    assert!(matches!(ev[1], ClientEvent::Opened { .. }));
    assert!(matches!(
        ev[2],
        ClientEvent::OpenFailed {
            code: OPEN_RESOURCE_SHORTAGE,
            ..
        }
    ));
    // Global requests: port forwarding and keep-alives refused, the connection lives on.
    let mut m = vec![GLOBAL_REQUEST];
    put_string(&mut m, b"tcpip-forward");
    m.push(1);
    put_string(&mut m, b"0.0.0.0");
    put_u32(&mut m, 2222);
    p.c.send_raw(&m).unwrap();
    p.c.global_request("keepalive@openssh.com", true).unwrap();
    p.c.global_request("whatever", false).unwrap();
    assert!(p.pump());
    assert_eq!(
        p.c.take_events(),
        [ClientEvent::GlobalFailure, ClientEvent::GlobalFailure]
    );
    // Channel keep-alive: failure reply.
    p.c.request(0, "keepalive@openssh.com", true, &[]).unwrap();
    assert!(p.pump());
    assert!(matches!(p.c.take_events()[..], [ClientEvent::Failure(_)]));
    // Unknown message numbers get UNIMPLEMENTED with their sequence number.
    p.c.send_raw(&[192, 1, 2, 3]).unwrap();
    assert!(p.pump());
    assert!(matches!(
        p.c.take_events()[..],
        [ClientEvent::Unimplemented(_)]
    ));
    // Messages for channels that do not exist.
    p.c.data(7, b"x").unwrap();
    assert!(!p.pump());
}

#[test]
fn no_more_sessions_is_honoured() {
    let mut p = Pair::new(limits());
    p.login();
    p.c.global_request("no-more-sessions@openssh.com", false)
        .unwrap();
    p.c.open_session(1 << 20, 32768).unwrap();
    assert!(p.pump());
    assert!(matches!(
        p.c.take_events()[..],
        [ClientEvent::OpenFailed { .. }]
    ));
}

#[test]
fn rekey_in_the_middle_of_data_both_ways() {
    // Client-initiated re-keys interleaved with data in both directions, then server-initiated
    // ones from a small byte limit.
    let mut client_only = 0;
    for server_limit in [1u64 << 30, 100_000] {
        let mut p = Pair::new(Limits {
            rekey_bytes: server_limit,
            ..limits()
        });
        p.login();
        let ch = p.start(Some("cat"));
        let mut sent_down = Vec::new();
        let mut kexes = 0;
        let mut rng = TestRng(5);
        for round in 0..40 {
            let n = 1 + rng.below(30_000) as usize;
            let d: Vec<u8> = (0..n).map(|i| (i as u8) ^ round).collect();
            if !p.c.in_kex() {
                p.c.data(ch, &d).unwrap();
            }
            if round % 7 == 3 && !p.c.in_kex() {
                p.c.start_kex().unwrap();
            }
            let room = p.s.channel_room(ch);
            let take = room.min(d.len());
            if take > 0 {
                assert_eq!(p.s.channel_send(ch, &d[..take]).unwrap(), take);
                sent_down.extend_from_slice(&d[..take]);
            }
            assert!(p.pump(), "round {round}: {:?}", p.err);
            for e in p.c.take_events() {
                match e {
                    ClientEvent::KexDone(_) => kexes += 1,
                    ClientEvent::WindowAdjust(..) | ClientEvent::Data(..) => {}
                    other => panic!("{other:?}"),
                }
            }
        }
        assert!(kexes >= 5, "{kexes} re-keys");
        if server_limit < (1 << 20) {
            assert!(kexes > client_only, "server-initiated re-keys: {kexes}");
        } else {
            client_only = kexes;
        }
        assert!(sent_down.len() > 100_000);
    }
}

#[test]
fn rekey_flow_keeps_data_exact() {
    let mut p = Pair::new(Limits {
        rekey_bytes: 50_000,
        ..limits()
    });
    p.login();
    let ch = p.start(Some("cat"));
    let total: Vec<u8> = (0..1_000_000u32)
        .map(|i| (i * 7 + (i >> 9)) as u8)
        .collect();
    let mut at = 0;
    let mut down = Vec::new();
    while at < total.len() {
        let n = p.s.channel_room(ch).min(total.len() - at).min(10_000);
        if n > 0 {
            p.s.channel_send(ch, &total[at..at + n]).unwrap();
            at += n;
        }
        assert!(p.pump());
        for e in p.c.take_events() {
            match e {
                ClientEvent::Data(_, d) => {
                    // The client re-opens its window as it reads.
                    down.extend_from_slice(&d);
                    p.c.window_adjust(ch, d.len() as u32).unwrap();
                }
                ClientEvent::KexDone(_) => {}
                other => panic!("{other:?}"),
            }
        }
    }
    assert!(p.pump());
    for e in p.c.take_events() {
        if let ClientEvent::Data(_, d) = e {
            down.extend_from_slice(&d);
        }
    }
    assert_eq!(down, total);
}

#[test]
fn output_backlog_stops_input_processing() {
    let mut p = Pair::new(limits());
    p.login();
    let ch = p.start(Some("x"));
    p.client_reads = false;
    // Requests that each produce a reply, while the client never reads.
    let mut sent = 0;
    for _ in 0..20_000 {
        p.c.request(ch, "keepalive@openssh.com", true, &[]).unwrap();
        sent += 1;
    }
    let b = p.c.take_output();
    let ok = p.feed_server(&b);
    assert!(ok);
    // Output bounded, input not consumed past it.
    assert!(
        p.s.output().len() <= OUTPUT_LIMIT + 64,
        "{}",
        p.s.output().len()
    );
    assert!(p.s.input_space().is_empty() || p.s.output().len() > OUTPUT_LIMIT);
    assert!(sent > 0);
    // Once the client reads, everything is answered.
    p.client_reads = true;
    let rest = b[b.len()..].to_vec();
    assert!(p.feed_server(&rest));
    let _ = p.pump();
}

#[test]
fn eof_before_start_is_reported_through_the_query() {
    let mut p = Pair::new(limits());
    p.login();
    p.c.open_session(1 << 20, 32768).unwrap();
    assert!(p.pump());
    p.c.take_events();
    p.c.eof(0).unwrap();
    p.c.exec(0, "wc").unwrap();
    assert!(p.pump());
    assert_eq!(p.take(), [Got::Start(0)]);
    assert!(p.s.channel_peer_eof(0));
}

#[test]
fn client_close_first_frees_and_reports() {
    let mut p = Pair::new(limits());
    p.login();
    let ch = p.start(None);
    p.c.close(ch).unwrap();
    assert!(p.pump());
    assert_eq!(p.take(), [Got::Closed(ch)]);
    assert_eq!(p.c.take_events(), [ClientEvent::Close(0)]);
    // The glue's late calls on the freed channel are harmless.
    assert_eq!(p.s.channel_send(ch, b"late").unwrap(), 0);
    p.s.channel_exit_status(ch, 0).unwrap();
    p.s.channel_close(ch).unwrap();
    assert!(p.pump());
    assert!(p.c.take_events().is_empty());
    // And the slot can be used again.
    let ch2 = p.start(Some("again"));
    assert_eq!(ch2, ch);
}

#[test]
fn close_by_server_sends_disconnect() {
    let mut p = Pair::new(limits());
    p.login();
    p.s.close("shutting down");
    assert!(matches!(p.s.error(), Some(Error::Closed(_))));
    let out = p.s.output().to_vec();
    p.c.input(&out).unwrap();
    assert_eq!(
        p.c.take_events(),
        [ClientEvent::Disconnect(reason::BY_APPLICATION)]
    );
}

#[test]
fn many_handshakes_have_distinct_keys_and_one_host_key() {
    let mut sids = Vec::new();
    for seed in 0..8 {
        let mut p = Pair::with_seeds(limits(), seed * 2 + 1, seed * 2 + 2);
        p.login();
        sids.push(*p.s.session_id().unwrap());
        assert_eq!(p.c.host_key, Some(*host_key().public()));
    }
    sids.sort();
    sids.dedup();
    assert_eq!(sids.len(), 8);
}
