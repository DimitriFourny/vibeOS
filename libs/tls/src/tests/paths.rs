//! Every path through the client state machine, good and bad. Each forbidden path checks the
//! exact error (and so the alert sent), that the error is latched, and that the client never
//! reached the connected state.

use alloc::vec;
use alloc::vec::Vec;

use super::*;
use crate::error::alert;
use crate::x509::CertError;

const ALL: [CipherSuite; 3] = CipherSuite::ALL;
const CHACHA: CipherSuite = CipherSuite::ChaCha20Poly1305Sha256;

fn proto(a: u8) -> impl Fn(&Error) -> bool {
    move |e| matches!(e, Error::Protocol { alert, .. } if *alert == a)
}

/// The handshake failed with `check`, the error is latched, a fatal alert went out (if
/// any) and nothing else can be done with the client.
fn assert_failed(c: &mut Client, r: Result<()>, check: impl Fn(&Error) -> bool) -> Error {
    let e = r.expect_err("handshake must fail");
    assert!(check(&e), "unexpected error {e:?}");
    assert!(c.is_handshaking(), "connected despite {e:?}");
    assert_eq!(c.error(), Some(e));
    assert_eq!(c.write(b"x"), Err(e));
    assert_eq!(c.read(&mut [0u8; 4]), Err(e));
    assert_eq!(c.input_space().len(), 0);
    if let Some(a) = e.alert_to_send() {
        let out = take(c);
        let last = records(&out).pop().expect("an alert record");
        if last.0 == ALERT {
            assert_eq!(last.2, [2, a]);
        } else {
            // Protected: the alert is the last record, encrypted.
            assert_eq!(last.0, APPLICATION_DATA);
            assert_eq!(last.2.len(), 2 + 1 + 16);
        }
    }
    e
}

#[test]
fn full_handshake_every_suite() {
    for suite in ALL {
        let (mut c, mut s) = connected(suite);
        assert_eq!(c.cipher_suite(), Some(suite));
        assert_eq!(c.server_key(), Some(("Ed25519", 255)));
        // Both directions of application data.
        s.out.push(APPLICATION_DATA, b"hello client").unwrap();
        feed(&mut c, &s.take()).unwrap();
        assert_eq!(read_all(&mut c).unwrap(), b"hello client");
        assert_eq!(c.write(b"hello server").unwrap(), 12);
        let got = s.open_app(&take(&mut c));
        assert_eq!(got, vec![(APPLICATION_DATA, b"hello server".to_vec())]);
        // Orderly close both ways.
        s.alert(1, alert::CLOSE_NOTIFY);
        feed(&mut c, &s.take()).unwrap();
        assert!(c.peer_closed());
        assert_eq!(c.input_eof(), Ok(()));
        c.close();
        let got = s.open_app(&take(&mut c));
        assert_eq!(got, vec![(ALERT, vec![1, 0])]);
        assert_eq!(c.write(b"late"), Err(Error::Closed));
    }
}

#[test]
fn byte_at_a_time_and_fragmented_records() {
    for (frag, coalesce, chunk) in [
        (1, false, 1),
        (7, false, 3),
        (1 << 14, true, 1),
        (100, false, 5000),
    ] {
        let pki = pki(HOST, 1);
        let mut c = client(config(&pki), 9);
        let mut s = Srv::new(&pki, CHACHA);
        let hello = s.read_client_hello(&take(&mut c));
        let sh = s.default_sh(&hello);
        s.send_server_hello(hello, &sh);
        s.frag = frag;
        s.coalesce = coalesce;
        let f = s.good_flight();
        s.send_flight(&f);
        s.start_app_keys();
        s.out.push(APPLICATION_DATA, &[5u8; 40000]).unwrap();
        feed_chunked(&mut c, &s.take(), chunk).unwrap();
        assert!(!c.is_handshaking(), "frag {frag} chunk {chunk}");
        assert_eq!(read_all(&mut c).unwrap(), vec![5u8; 40000]);
    }
}

#[test]
fn middlebox_ccs_is_tolerated_and_sent() {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    let ch = take(&mut c);
    // First ClientHello record uses 0x0301 (5.1), with session id for compatibility mode.
    assert_eq!(&ch[..3], &[22, 3, 1]);
    let mut s = Srv::new(&pki, CHACHA);
    let hello = s.read_client_hello(&ch);
    assert_eq!(hello.session_id.len(), 32);
    let sh = s.default_sh(&hello);
    s.send_server_hello(hello, &sh);
    // A CCS between ServerHello and the encrypted flight (unprotected, as servers send it).
    let mut bytes = s.take();
    bytes.extend_from_slice(&[20, 3, 3, 0, 1, 1]);
    let f = s.good_flight();
    s.send_flight(&f);
    bytes.extend_from_slice(&s.take());
    feed(&mut c, &bytes).unwrap();
    assert!(!c.is_handshaking());
    // The client sent exactly one CCS, before its encrypted Finished.
    let recs = records(&take(&mut c));
    assert_eq!(recs[0].0, CHANGE_CIPHER_SPEC);
    assert_eq!(recs[0].2, [1]);
    assert!(recs[1..].iter().all(|r| r.0 == APPLICATION_DATA));
}

#[test]
fn bad_ccs_is_fatal() {
    for ccs in [
        &[20, 3, 3, 0, 1, 2][..],
        &[20, 3, 3, 0, 2, 1, 1],
        &[20, 3, 3, 0, 0],
    ] {
        let pki = pki(HOST, 1);
        let mut c = client(config(&pki), 9);
        take(&mut c);
        let r = feed(&mut c, ccs);
        assert_failed(&mut c, r, proto(alert::UNEXPECTED_MESSAGE));
    }
    // After the handshake, even a correct one.
    let (mut c, _) = connected(CHACHA);
    let r = feed(&mut c, &[20, 3, 3, 0, 1, 1]);
    let e = r.unwrap_err();
    assert!(proto(alert::UNEXPECTED_MESSAGE)(&e));
}

#[test]
fn protected_ccs_is_fatal() {
    let (mut c, mut s) = connected(CHACHA);
    s.out.push(CHANGE_CIPHER_SPEC, &[1]).unwrap();
    let r = feed(&mut c, &s.take());
    assert!(proto(alert::UNEXPECTED_MESSAGE)(&r.unwrap_err()));
}

#[test]
fn messages_out_of_order() {
    let ee = || M::Ee(vec![]);
    let cv = M::Cv {
        scheme: 0x0807,
        corrupt: false,
        context: b"TLS 1.3, server CertificateVerify",
    };
    let fin = M::Fin { corrupt: false };
    let pki = pki(HOST, 1);
    let cert = M::Cert {
        chain: pki.chain.clone(),
        entry_ext: vec![],
    };
    let cases: Vec<Vec<M>> = vec![
        vec![cert.clone(), cv.clone(), fin.clone()], // no EE
        vec![ee(), cv.clone(), fin.clone()],         // no Certificate
        vec![ee(), cert.clone(), fin.clone()],       // no CertificateVerify
        vec![ee(), fin.clone()],                     // PSK-less, cert-less
        vec![ee(), ee(), cert.clone(), cv.clone(), fin.clone()], // EE twice
        vec![ee(), cert.clone(), cert.clone(), cv.clone(), fin.clone()],
        vec![ee(), cert.clone(), cv.clone(), cv.clone(), fin.clone()],
        vec![
            ee(),
            M::CertReq,
            M::CertReq,
            cert.clone(),
            cv.clone(),
            fin.clone(),
        ],
        vec![ee(), cert.clone(), M::CertReq, cv.clone(), fin.clone()],
        vec![M::Raw(2, vec![0; 40]), ee()], // a second ServerHello
        vec![M::Raw(1, vec![0; 40])],       // a ClientHello
        vec![ee(), M::Raw(4, vec![0; 20])], // ticket before Finished
        vec![ee(), M::Raw(24, vec![0])],    // KeyUpdate in handshake
        vec![ee(), M::Raw(5, vec![])],      // EndOfEarlyData
        vec![ee(), M::Raw(0, vec![])],      // HelloRequest
        vec![ee(), M::Raw(254, vec![0; 32])], // message_hash
        vec![ee(), M::Raw(99, vec![])],     // unknown type
    ];
    for (i, case) in cases.into_iter().enumerate() {
        let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| *f = case);
        let e = assert_failed(&mut c, r, |_| true);
        assert!(
            proto(alert::UNEXPECTED_MESSAGE)(&e),
            "case {i}: {e:?} (want unexpected_message)"
        );
    }
}

#[test]
fn bad_finished_and_bad_certificate_verify() {
    let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f[3] = M::Fin { corrupt: true });
    assert_failed(&mut c, r, proto(alert::DECRYPT_ERROR));
    let (mut c, r) = handshake_with(
        CHACHA,
        |_| {},
        |f| {
            f[2] = M::Cv {
                scheme: 0x0807,
                corrupt: true,
                context: b"TLS 1.3, server CertificateVerify",
            }
        },
    );
    let e = assert_failed(&mut c, r, |e| {
        *e == Error::Certificate(CertError::BadSignature)
    });
    assert_eq!(e.alert_to_send(), Some(alert::DECRYPT_ERROR));
    // A signature over the client's context string (a reflection) is refused.
    let (mut c, r) = handshake_with(
        CHACHA,
        |_| {},
        |f| {
            f[2] = M::Cv {
                scheme: 0x0807,
                corrupt: false,
                context: b"TLS 1.3, client CertificateVerify",
            }
        },
    );
    assert_failed(&mut c, r, |e| {
        *e == Error::Certificate(CertError::BadSignature)
    });
    // Schemes that do not match the Ed25519 key, or that TLS 1.3 forbids here.
    for scheme in [
        0x0403, 0x0503, 0x0804, 0x0401, 0x0201, 0x0203, 0x0808, 0xffff,
    ] {
        let (mut c, r) = handshake_with(
            CHACHA,
            |_| {},
            |f| {
                f[2] = M::Cv {
                    scheme,
                    corrupt: false,
                    context: b"TLS 1.3, server CertificateVerify",
                }
            },
        );
        let e = assert_failed(&mut c, r, |e| {
            *e == Error::Certificate(CertError::SchemeMismatch)
        });
        assert_eq!(e.alert_to_send(), Some(alert::ILLEGAL_PARAMETER));
    }
    // Truncated / overlong messages.
    for raw in [vec![8, 7], vec![8, 7, 0, 64], vec![8, 7, 0, 63, 0]] {
        let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f[2] = M::Raw(15, raw));
        assert_failed(&mut c, r, |e| {
            proto(alert::DECODE_ERROR)(e) || *e == Error::Certificate(CertError::BadSignature)
        });
    }
    let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f[3] = M::Raw(20, vec![0; 31]));
    assert_failed(&mut c, r, proto(alert::DECRYPT_ERROR));
    let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f[3] = M::Raw(20, vec![]));
    assert_failed(&mut c, r, proto(alert::DECRYPT_ERROR));
}

#[test]
fn certificate_problems() {
    // Wrong host.
    let other = pki("other.example", 1);
    let (mut c, r) = handshake_with(
        CHACHA,
        |_| {},
        |f| {
            f[1] = M::Cert {
                chain: other.chain.clone(),
                entry_ext: vec![],
            }
        },
    );
    assert_failed(&mut c, r, |e| {
        *e == Error::Certificate(CertError::HostnameMismatch)
    });
    // Issued by a CA we do not trust.
    let stranger = pki(HOST, 77);
    let (mut c, r) = handshake_with(
        CHACHA,
        |_| {},
        |f| {
            f[1] = M::Cert {
                chain: stranger.chain.clone(),
                entry_ext: vec![],
            }
        },
    );
    let e = assert_failed(&mut c, r, |e| {
        *e == Error::Certificate(CertError::UnknownIssuer)
    });
    assert_eq!(e.alert_to_send(), Some(alert::UNKNOWN_CA));
    // Empty certificate list, empty certificate, garbage, an entry extension.
    let pki1 = pki(HOST, 1);
    type Case = (M, fn(&Error) -> bool);
    let cases: Vec<Case> = vec![
        (
            M::Cert {
                chain: vec![],
                entry_ext: vec![],
            },
            |e| matches!(e, Error::Protocol { alert: 50, .. }),
        ),
        (
            M::Cert {
                chain: vec![vec![]],
                entry_ext: vec![],
            },
            |e| matches!(e, Error::Protocol { alert: 50, .. }),
        ),
        (
            M::Cert {
                chain: vec![vec![0x30, 0x03, 1, 2, 3]],
                entry_ext: vec![],
            },
            |e| *e == Error::Certificate(CertError::BadEncoding),
        ),
        (
            M::Cert {
                chain: pki1.chain.clone(),
                entry_ext: vec![0, 5, 0, 0],
            },
            |e| matches!(e, Error::Protocol { alert: 110, .. }),
        ),
        // A non-empty certificate_request_context.
        (M::Raw(11, vec![1, 9, 0, 0, 0]), |e| {
            matches!(e, Error::Protocol { alert: 47, .. })
        }),
        (M::Raw(11, vec![0, 0, 0, 9]), |e| {
            matches!(e, Error::Protocol { alert: 50, .. })
        }),
    ];
    for (i, (m, check)) in cases.into_iter().enumerate() {
        let (c, r) = handshake_with(CHACHA, |_| {}, |f| f[1] = m);
        let e = r.expect_err("must fail");
        assert!(check(&e), "case {i}: {e:?}");
        assert!(c.is_handshaking());
    }
    // Too many certificates.
    let many = vec![pki1.chain[0].clone(); 20];
    let (mut c, r) = handshake_with(
        CHACHA,
        |_| {},
        |f| {
            f[1] = M::Cert {
                chain: many,
                entry_ext: vec![],
            }
        },
    );
    assert_failed(&mut c, r, |e| matches!(e, Error::Certificate(_)));
}

#[test]
fn server_hello_checks() {
    const ILLEGAL: Option<u8> = Some(alert::ILLEGAL_PARAMETER);
    const UNSUPPORTED: Option<u8> = Some(alert::UNSUPPORTED_EXTENSION);
    // (edit, expected protocol alert, or else this exact error)
    type Case = (fn(&mut Sh), Option<u8>, Error);
    let none = Error::Closed;
    let cases: Vec<Case> = vec![
        // Downgrade sentinels without TLS 1.3, and a plain TLS 1.2 answer.
        (
            |s| {
                s.version = None;
                s.random[24..].copy_from_slice(b"DOWNGRD\x01");
            },
            None,
            Error::Downgrade,
        ),
        (
            |s| {
                s.version = None;
                s.random[24..].copy_from_slice(b"DOWNGRD\x00");
            },
            None,
            Error::Downgrade,
        ),
        (|s| s.version = None, None, Error::ProtocolVersion),
        (
            |s| {
                s.no_extensions = true;
                s.random[24..].copy_from_slice(b"DOWNGRD\x01");
            },
            None,
            Error::Downgrade,
        ),
        (|s| s.no_extensions = true, None, Error::ProtocolVersion),
        // supported_versions says something else; legacy_version must be 0x0303.
        (|s| s.version = Some(0x0303), ILLEGAL, none),
        (|s| s.version = Some(0x7f1c), ILLEGAL, none),
        (|s| s.legacy_version = 0x0304, ILLEGAL, none),
        // Echo, suite, compression.
        (|s| s.session_id = Some(vec![0; 32]), ILLEGAL, none),
        (|s| s.session_id = None, ILLEGAL, none),
        (|s| s.suite = 0x1304, ILLEGAL, none),
        (|s| s.suite = 0xc02f, ILLEGAL, none),
        (|s| s.compression = 1, ILLEGAL, none),
        // Key share: wrong group, wrong length, the zero point, missing.
        (|s| s.group = 0x0017, ILLEGAL, none),
        (|s| s.share = Some(vec![9; 31]), ILLEGAL, none),
        (|s| s.share = Some(vec![9; 33]), ILLEGAL, none),
        (|s| s.share = Some(vec![0; 32]), ILLEGAL, none),
        (|s| s.share = Some(vec![]), ILLEGAL, none),
        (
            |s| s.no_key_share = true,
            Some(alert::MISSING_EXTENSION),
            none,
        ),
        // Extensions that do not belong in a ServerHello.
        (|s| s.extra = vec![(41, vec![0, 0])], UNSUPPORTED, none),
        (|s| s.extra = vec![(16, vec![])], UNSUPPORTED, none),
        (|s| s.extra = vec![(0, vec![])], ILLEGAL, none),
        (|s| s.extra = vec![(13, vec![])], ILLEGAL, none),
        (|s| s.extra = vec![(0x4242, vec![])], UNSUPPORTED, none),
        (|s| s.extra = vec![(43, vec![3, 4])], ILLEGAL, none),
        (|s| s.extra = vec![(51, vec![])], ILLEGAL, none),
    ];
    for (i, (edit, want_alert, want)) in cases.into_iter().enumerate() {
        let (mut c, r) = handshake_with(CHACHA, edit, |_| {});
        let e = assert_failed(&mut c, r, |_| true);
        match want_alert {
            Some(a) => assert!(proto(a)(&e), "case {i}: {e:?}"),
            None => assert_eq!(e, want, "case {i}"),
        }
    }
}

#[test]
fn encrypted_extensions_checks() {
    type Case = (Vec<(u16, Vec<u8>)>, u8);
    let cases: Vec<Case> = vec![
        (vec![(0x4242, vec![])], alert::UNSUPPORTED_EXTENSION),
        (
            vec![(16, vec![0, 3, 2, b'h', b'2'])],
            alert::UNSUPPORTED_EXTENSION,
        ), // ALPN not sent
        (vec![(42, vec![])], alert::UNSUPPORTED_EXTENSION), // early_data
        (vec![(1, vec![1])], alert::UNSUPPORTED_EXTENSION), // max_fragment_length
        (vec![(51, vec![])], alert::ILLEGAL_PARAMETER),     // key_share
        (vec![(43, vec![3, 4])], alert::ILLEGAL_PARAMETER), // supported_versions
        (vec![(13, vec![])], alert::ILLEGAL_PARAMETER),     // signature_algorithms
        (vec![(0, vec![1])], alert::DECODE_ERROR),          // non-empty server_name
        (vec![(10, vec![]), (10, vec![])], alert::ILLEGAL_PARAMETER), // duplicate
    ];
    for (i, (exts, want)) in cases.into_iter().enumerate() {
        let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f[0] = M::Ee(exts));
        let e = assert_failed(&mut c, r, |_| true);
        assert!(proto(want)(&e), "case {i}: {e:?}");
    }
    // Allowed: empty server_name ack and supported_groups.
    let (c, r) = handshake_with(
        CHACHA,
        |_| {},
        |f| f[0] = M::Ee(vec![(0, vec![]), (10, vec![0, 2, 0, 0x1d])]),
    );
    r.unwrap();
    assert!(!c.is_handshaking());
    // Malformed blocks.
    for raw in [vec![], vec![0], vec![0, 4, 0, 0], vec![0, 0, 1]] {
        let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f[0] = M::Raw(8, raw));
        assert_failed(&mut c, r, proto(alert::DECODE_ERROR));
    }
}

#[test]
fn alpn_negotiation() {
    let pki = pki(HOST, 1);
    let run = |offer: &[&[u8]], answer: Option<Vec<u8>>| {
        let mut cfg = config(&pki);
        cfg.alpn = offer.iter().map(|p| p.to_vec()).collect();
        let mut c = client(cfg, 9);
        let mut s = Srv::new(&pki, CHACHA);
        let hello = s.read_client_hello(&take(&mut c));
        let sent = hello.exts.iter().find(|e| e.0 == 16).map(|e| e.1.clone());
        let sh = s.default_sh(&hello);
        s.send_server_hello(hello, &sh);
        let mut f = s.good_flight();
        if let Some(a) = answer {
            f[0] = M::Ee(vec![(16, a)]);
        }
        s.send_flight(&f);
        let r = feed(&mut c, &s.take());
        (c, r, sent)
    };
    let (c, r, sent) = run(
        &[b"h2", b"http/1.1"],
        Some(vec![
            0, 9, 8, b'h', b't', b't', b'p', b'/', b'1', b'.', b'1',
        ]),
    );
    r.unwrap();
    assert_eq!(sent.unwrap(), b"\x00\x0c\x02h2\x08http/1.1");
    assert_eq!(c.alpn_protocol(), Some(&b"http/1.1"[..]));
    let (c, r, _) = run(&[b"http/1.1"], None);
    r.unwrap();
    assert_eq!(c.alpn_protocol(), None);
    for bad in [
        vec![0, 3, 2, b'h', b'2'],                               // not offered
        vec![0, 0],                                              // empty list
        vec![0, 6, 2, b'h', b'2', 2, b'h', b'2'],                // two protocols
        [&[0u8, 12, 8][..], b"http/1.1", &[2], b"h2"].concat(),  // two, the first offered
        vec![0, 9, 8, b'h', b't', b't', b'p', b'/', b'1', b'.'], // short
    ] {
        let (mut c, r, _) = run(&[b"http/1.1"], Some(bad));
        assert_failed(&mut c, r, |e| matches!(e, Error::Protocol { .. }));
    }
}

#[test]
fn hello_retry_request_paths() {
    let pki = pki(HOST, 1);
    let cookie = (44u16, vec![0, 4, 1, 2, 3, 4]);
    // Cookie only: the client retries with the cookie and the same key share; then works.
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CipherSuite::Aes256GcmSha384);
    let h1 = s.read_client_hello(&take(&mut c));
    s.send_hrr(&h1, core::slice::from_ref(&cookie));
    feed(&mut c, &s.take()).unwrap();
    let out = take(&mut c);
    let recs = records(&out);
    assert_eq!(
        recs[0].0, CHANGE_CIPHER_SPEC,
        "CCS before the second ClientHello"
    );
    assert_eq!(recs[1].1, 0x0303);
    let h2 = s.read_client_hello(&out);
    assert_eq!(h2.key_share, h1.key_share);
    assert_eq!(h2.session_id, h1.session_id);
    assert!(
        h2.exts
            .iter()
            .any(|e| e.0 == 44 && e.1 == [0, 4, 1, 2, 3, 4])
    );
    let sh = s.default_sh(&h2);
    s.send_server_hello(h2, &sh);
    let f = s.good_flight();
    s.send_flight(&f);
    feed(&mut c, &s.take()).unwrap();
    assert!(!c.is_handshaking());
    // The client sent no second CCS.
    let recs = records(&take(&mut c));
    assert!(recs.iter().all(|r| r.0 == APPLICATION_DATA));

    // Forbidden HelloRetryRequests.
    let x25519 = (51u16, vec![0x00, 0x1d]);
    let p256 = (51u16, vec![0x00, 0x17]);
    type Case = (Vec<(u16, Vec<u8>)>, fn(&Error) -> bool);
    let cases: Vec<Case> = vec![
        (vec![p256.clone()], |e| *e == Error::UnsupportedGroup(0x17)),
        (vec![p256, cookie.clone()], |e| {
            *e == Error::UnsupportedGroup(0x17)
        }),
        (vec![x25519], |e| {
            matches!(e, Error::Protocol { alert: 47, .. })
        }),
        (vec![], |e| matches!(e, Error::Protocol { alert: 47, .. })),
        (vec![(44, vec![0, 0])], |e| {
            matches!(e, Error::Protocol { alert: 50, .. })
        }),
        (vec![cookie.clone(), (16, vec![])], |e| {
            matches!(e, Error::Protocol { alert: 110, .. })
        }),
        (vec![cookie.clone(), (0x5555, vec![])], |e| {
            matches!(e, Error::Protocol { alert: 110, .. })
        }),
    ];
    for (i, (exts, check)) in cases.into_iter().enumerate() {
        let mut c = client(config(&pki), 9);
        let mut s = Srv::new(&pki, CHACHA);
        let h1 = s.read_client_hello(&take(&mut c));
        s.send_hrr(&h1, &exts);
        let r = feed(&mut c, &s.take());
        let e = assert_failed(&mut c, r, |_| true);
        assert!(check(&e), "case {i}: {e:?}");
    }
    let e = Error::UnsupportedGroup(0x17);
    assert_eq!(e.alert_to_send(), Some(alert::ILLEGAL_PARAMETER));

    // A second HelloRetryRequest.
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let h1 = s.read_client_hello(&take(&mut c));
    s.send_hrr(&h1, core::slice::from_ref(&cookie));
    feed(&mut c, &s.take()).unwrap();
    let h2 = s.read_client_hello(&take(&mut c));
    s.send_hrr(&h2, core::slice::from_ref(&cookie));
    let r = feed(&mut c, &s.take());
    assert_failed(&mut c, r, proto(alert::UNEXPECTED_MESSAGE));

    // A ServerHello whose suite differs from the HelloRetryRequest's.
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let h1 = s.read_client_hello(&take(&mut c));
    s.send_hrr(&h1, core::slice::from_ref(&cookie));
    feed(&mut c, &s.take()).unwrap();
    let h2 = s.read_client_hello(&take(&mut c));
    let mut sh = s.default_sh(&h2);
    sh.suite = CipherSuite::Aes128GcmSha256.code();
    s.send_server_hello(h2, &sh);
    let r = feed(&mut c, &s.take());
    assert_failed(&mut c, r, proto(alert::ILLEGAL_PARAMETER));

    // A HelloRetryRequest with a suite we did not offer.
    let mut cfg = config(&pki);
    cfg.suites = vec![CHACHA];
    let mut c = client(cfg, 9);
    let mut s = Srv::new(&pki, CipherSuite::Aes128GcmSha256);
    let h1 = s.read_client_hello(&take(&mut c));
    assert_eq!(h1.suites, vec![0x1303]);
    s.send_hrr(&h1, core::slice::from_ref(&cookie));
    let r = feed(&mut c, &s.take());
    assert_failed(&mut c, r, proto(alert::ILLEGAL_PARAMETER));
}

#[test]
fn record_layer_limits() {
    // Plaintext record over 2^14 before keys.
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    take(&mut c);
    let mut rec = vec![22, 3, 3, 0x40, 0x01];
    rec.extend(vec![0u8; 0x4001]);
    let r = feed(&mut c, &rec);
    assert_failed(&mut c, r, proto(alert::RECORD_OVERFLOW));

    // Protected: ciphertext over 2^14 + 256, and a valid record whose plaintext is 2^14 + 1.
    let (mut c, _) = connected(CHACHA);
    let r = feed(&mut c, &[23, 3, 3, 0x41, 0x01]);
    assert!(proto(alert::RECORD_OVERFLOW)(&r.unwrap_err()));
    let (mut c, mut s) = connected(CHACHA);
    let mut inner = vec![b'a'; (1 << 14) + 1];
    inner.push(APPLICATION_DATA);
    let key = s.out.key.as_mut().unwrap();
    let len = inner.len() + 16;
    let hdr = [23, 3, 3, (len >> 8) as u8, len as u8];
    let tag = key.seal(&hdr, &mut inner).unwrap();
    let mut rec = hdr.to_vec();
    rec.extend_from_slice(&inner);
    rec.extend_from_slice(tag.as_bytes());
    let r = feed(&mut c, &rec);
    assert!(proto(alert::RECORD_OVERFLOW)(&r.unwrap_err()));

    // Padding is accepted (up to the limit) and stripped.
    let (mut c, mut s) = connected(CHACHA);
    let mut inner = b"padded".to_vec();
    inner.push(APPLICATION_DATA);
    inner.extend(vec![0u8; 1000]);
    let key = s.out.key.as_mut().unwrap();
    let len = inner.len() + 16;
    let hdr = [23, 3, 3, (len >> 8) as u8, len as u8];
    let tag = key.seal(&hdr, &mut inner).unwrap();
    let mut rec = hdr.to_vec();
    rec.extend_from_slice(&inner);
    rec.extend_from_slice(tag.as_bytes());
    feed(&mut c, &rec).unwrap();
    assert_eq!(read_all(&mut c).unwrap(), b"padded");

    // All padding, no content type.
    let (mut c, mut s) = connected(CHACHA);
    let mut inner = vec![0u8; 10];
    let key = s.out.key.as_mut().unwrap();
    let hdr = [23, 3, 3, 0, 26];
    let tag = key.seal(&hdr, &mut inner).unwrap();
    let mut rec = hdr.to_vec();
    rec.extend_from_slice(&inner);
    rec.extend_from_slice(tag.as_bytes());
    assert!(proto(alert::UNEXPECTED_MESSAGE)(
        &feed(&mut c, &rec).unwrap_err()
    ));

    // Too short to hold a tag; unknown record types.
    let (mut c, _) = connected(CHACHA);
    let short = [&[23u8, 3, 3, 0, 16][..], &[0; 16]].concat();
    assert!(proto(alert::DECODE_ERROR)(
        &feed(&mut c, &short).unwrap_err()
    ));
    let (mut c, _) = connected(CHACHA);
    assert!(proto(alert::UNEXPECTED_MESSAGE)(
        &feed(&mut c, &[24, 3, 3, 0, 1, 0]).unwrap_err()
    ));

    // A handshake message larger than the limit.
    let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f[1] = M::Raw(11, vec![0; 70_000]));
    assert_failed(&mut c, r, proto(alert::DECODE_ERROR));
    // ... refused as soon as its header announces it, before buffering anything.
    let mut c = client(config(&pki), 9);
    take(&mut c);
    let r = feed(&mut c, &[22, 3, 3, 0, 4, 2, 0x01, 0x11, 0x70]);
    assert_failed(&mut c, r, proto(alert::DECODE_ERROR));
}

#[test]
fn forged_and_reordered_records() {
    for suite in ALL {
        let (mut c, mut s) = connected(suite);
        s.out.push(APPLICATION_DATA, b"one").unwrap();
        let mut b = s.take();
        let n = b.len();
        b[n - 1] ^= 1;
        let r = feed(&mut c, &b);
        assert_eq!(r, Err(Error::BadRecordMac));
        assert_eq!(c.error(), Some(Error::BadRecordMac));
        assert_eq!(records(&take(&mut c)).len(), 1, "the bad_record_mac alert");
        // Replayed / reordered records fail too.
        let (mut c, mut s) = connected(suite);
        s.out.push(APPLICATION_DATA, b"one").unwrap();
        let first = s.take();
        s.out.push(APPLICATION_DATA, b"two").unwrap();
        let second = s.take();
        feed(&mut c, &first).unwrap();
        assert_eq!(read_all(&mut c).unwrap(), b"one");
        assert_eq!(feed(&mut c, &first), Err(Error::BadRecordMac));
        let (mut c, _) = connected(suite);
        assert_eq!(feed(&mut c, &second), Err(Error::BadRecordMac));
    }
}

#[test]
fn interleaving_and_key_change_boundaries() {
    let pki = pki(HOST, 1);
    // ServerHello and EncryptedExtensions in one plaintext record: EE would be read under the
    // wrong key; it must be refused, not just fail later.
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let hello = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&hello);
    let shm = s.server_hello_msg(&sh);
    let mut rec = vec![22, 3, 3];
    let body = [&shm[..], &[8, 0, 0, 2, 0, 0]].concat();
    rec.extend_from_slice(&(body.len() as u16).to_be_bytes());
    rec.extend_from_slice(&body);
    let r = feed(&mut c, &rec);
    assert_failed(&mut c, r, proto(alert::UNEXPECTED_MESSAGE));

    // The server Finished and a ticket in one record: the ticket would be read under the
    // handshake key; the application key change must happen at a record boundary.
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let hello = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&hello);
    s.send_server_hello(hello, &sh);
    s.coalesce = true;
    let mut f = s.good_flight();
    f.push(M::Raw(4, vec![0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 1, 7, 0, 0]));
    s.send_flight(&f);
    let r = feed(&mut c, &s.take());
    assert_failed(&mut c, r, proto(alert::UNEXPECTED_MESSAGE));

    // An alert or application data in the middle of a fragmented handshake message.
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let hello = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&hello);
    s.send_server_hello(hello, &sh);
    s.frag = 50;
    let f = s.good_flight();
    s.send_flight(&f);
    let mut b = s.take();
    // After the ServerHello record and two flight fragments, an unprotected CCS.
    let recs = records(&b);
    let cut: usize = recs[..3].iter().map(|r| 5 + r.2.len()).sum();
    let tail = b.split_off(cut);
    b.extend_from_slice(&[20, 3, 3, 0, 1, 1]);
    b.extend_from_slice(&tail);
    let r = feed(&mut c, &b);
    assert_failed(&mut c, r, proto(alert::UNEXPECTED_MESSAGE));
}

#[test]
fn application_data_before_finished_is_refused() {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let hello = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&hello);
    s.send_server_hello(hello, &sh);
    let f = s.good_flight();
    s.send_flight(&f[..2]);
    s.out.push(APPLICATION_DATA, b"early").unwrap();
    let r = feed(&mut c, &s.take());
    assert_failed(&mut c, r, proto(alert::UNEXPECTED_MESSAGE));
    // Unprotected application data before any key.
    let mut c = client(config(&pki), 9);
    take(&mut c);
    let r = feed(&mut c, &[22, 3, 3, 0, 0]);
    assert_failed(&mut c, r, proto(alert::UNEXPECTED_MESSAGE));
}

#[test]
fn alerts_and_closure() {
    let pki = pki(HOST, 1);
    // A fatal alert during the handshake: reported, nothing sent back.
    for (desc, want) in [
        (alert::HANDSHAKE_FAILURE, Error::AlertReceived(40)),
        (alert::PROTOCOL_VERSION, Error::AlertReceived(70)),
        (200, Error::AlertReceived(200)),
    ] {
        for level in [1, 2] {
            let mut c = client(config(&pki), 9);
            take(&mut c);
            let r = feed(&mut c, &[21, 3, 3, 0, 2, level, desc]);
            assert_eq!(r, Err(want));
            assert_eq!(c.output().len(), 0, "no alert answers an alert");
        }
    }
    // Malformed alerts.
    for rec in [&[21, 3, 3, 0, 1, 2][..], &[21, 3, 3, 0, 3, 2, 40, 0]] {
        let mut c = client(config(&pki), 9);
        take(&mut c);
        let r = feed(&mut c, rec);
        assert_failed(&mut c, r, proto(alert::DECODE_ERROR));
    }
    // An unprotected alert once keys are in place is refused as such.
    let (mut c, _) = connected(CHACHA);
    assert!(proto(alert::UNEXPECTED_MESSAGE)(
        &feed(&mut c, &[21, 3, 3, 0, 2, 2, 40]).unwrap_err()
    ));
    // close_notify during the handshake: it will never complete.
    let mut c = client(config(&pki), 9);
    take(&mut c);
    let r = feed(&mut c, &[21, 3, 3, 0, 2, 1, 0]);
    assert_eq!(r, Err(Error::Truncated { in_handshake: true }));
    assert!(c.is_handshaking());
    assert_eq!(c.input_eof(), Err(Error::Truncated { in_handshake: true }));
    // EOF during the handshake.
    let mut c = client(config(&pki), 9);
    take(&mut c);
    assert_eq!(c.input_eof(), Err(Error::Truncated { in_handshake: true }));
    // EOF without close_notify after data: truncation, not a clean end.
    let (mut c, mut s) = connected(CHACHA);
    s.out.push(APPLICATION_DATA, b"partial").unwrap();
    feed(&mut c, &s.take()).unwrap();
    assert_eq!(read_all(&mut c).unwrap(), b"partial");
    assert_eq!(
        c.input_eof(),
        Err(Error::Truncated {
            in_handshake: false
        })
    );
    assert_eq!(
        c.read(&mut [0; 8]),
        Err(Error::Truncated {
            in_handshake: false
        })
    );
    // user_canceled is not an error; close_notify ends the stream and later bytes are ignored.
    let (mut c, mut s) = connected(CHACHA);
    s.alert(1, alert::USER_CANCELED);
    s.out.push(APPLICATION_DATA, b"data").unwrap();
    s.alert(1, alert::CLOSE_NOTIFY);
    s.out.push(APPLICATION_DATA, b"ignored").unwrap();
    let mut b = s.take();
    b.extend_from_slice(b"garbage after the close");
    feed(&mut c, &b).unwrap_or(());
    assert_eq!(read_all(&mut c).unwrap(), b"data");
    assert!(c.peer_closed());
    assert_eq!(c.input_eof(), Ok(()));
    // A fatal alert after the handshake.
    let (mut c, mut s) = connected(CHACHA);
    s.alert(2, alert::INTERNAL_ERROR);
    assert_eq!(feed(&mut c, &s.take()), Err(Error::AlertReceived(80)));
}

#[test]
fn not_tls_at_all() {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    take(&mut c);
    assert_eq!(
        feed(&mut c, b"HTTP/1.1 400 Bad Request\r\n\r\n"),
        Err(Error::NotTls)
    );
    assert_eq!(c.output().len(), 0);
}

#[test]
fn key_updates_both_ways() {
    for suite in ALL {
        let (mut c, mut s) = connected(suite);
        // Server updates without asking: the client follows, sends nothing.
        s.key_update(false);
        s.out.push(APPLICATION_DATA, b"after update").unwrap();
        feed(&mut c, &s.take()).unwrap();
        assert_eq!(read_all(&mut c).unwrap(), b"after update");
        assert_eq!(c.output().len(), 0);
        // Server asks: the client answers with its own update before any data.
        s.key_update(true);
        feed(&mut c, &s.take()).unwrap();
        c.write(b"next").unwrap();
        let got = s.open_app(&take(&mut c));
        assert_eq!(got[0], (HANDSHAKE, vec![24, 0, 0, 1, 0]));
        assert_eq!(got[1], (APPLICATION_DATA, b"next".to_vec()));
        // Client-initiated, with a request.
        c.key_update(true).unwrap();
        c.write(b"more").unwrap();
        let got = s.open_app(&take(&mut c));
        assert_eq!(got[0], (HANDSHAKE, vec![24, 0, 0, 1, 1]));
        assert_eq!(got[1], (APPLICATION_DATA, b"more".to_vec()));
        assert_eq!((c.key_updates_received, c.key_updates_sent), (2, 2));
        // The old server key is dead after an update.
        let (mut c, mut s) = connected(suite);
        let old = Sealer::new(suite, s.s_ap.as_ref().unwrap());
        s.key_update(false);
        feed(&mut c, &s.take()).unwrap();
        s.out.key = Some(old);
        s.out.push(APPLICATION_DATA, b"stale").unwrap();
        assert_eq!(feed(&mut c, &s.take()), Err(Error::BadRecordMac));
    }
    // Malformed KeyUpdates.
    for body in [&[24, 0, 0, 1, 2][..], &[24, 0, 0, 2, 0, 0], &[24, 0, 0, 0]] {
        let (mut c, mut s) = connected(CHACHA);
        s.out.push(HANDSHAKE, body).unwrap();
        let e = feed(&mut c, &s.take()).unwrap_err();
        assert!(matches!(e, Error::Protocol { alert: 47 | 50, .. }), "{e:?}");
    }
    // A KeyUpdate followed by more handshake data in the same record.
    let (mut c, mut s) = connected(CHACHA);
    s.out
        .push(HANDSHAKE, &[24, 0, 0, 1, 0, 24, 0, 0, 1, 0])
        .unwrap();
    assert!(proto(alert::UNEXPECTED_MESSAGE)(
        &feed(&mut c, &s.take()).unwrap_err()
    ));
}

#[test]
fn automatic_key_updates_before_the_limit() {
    let pki = pki(HOST, 1);
    let mut cfg = config(&pki);
    cfg.limits.key_update_after = Some(3);
    let mut c = client(cfg, 9);
    let mut s = Srv::new(&pki, CipherSuite::Aes128GcmSha256);
    let hello = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&hello);
    s.send_server_hello(hello, &sh);
    let f = s.good_flight();
    s.send_flight(&f);
    s.start_app_keys();
    feed(&mut c, &s.take()).unwrap();
    s.read_client_finished(&take(&mut c));
    // Sending: a KeyUpdate before the 4th record under one key.
    for i in 0..10u8 {
        c.write(&[i]).unwrap();
    }
    let got = s.open_app(&take(&mut c));
    let kinds: Vec<u8> = got.iter().map(|g| g.0).collect();
    assert_eq!(
        kinds,
        [23, 23, 23, 22, 23, 23, 23, 22, 23, 23, 23, 22, 23].to_vec()
    );
    let data: Vec<u8> = got
        .iter()
        .filter(|g| g.0 == 23)
        .flat_map(|g| g.1.clone())
        .collect();
    assert_eq!(data, (0..10).collect::<Vec<u8>>());
    // Receiving: after 3 records from the server, the client asks for an update (once).
    for i in 0..5u8 {
        s.out.push(APPLICATION_DATA, &[i]).unwrap();
    }
    feed(&mut c, &s.take()).unwrap();
    assert_eq!(read_all(&mut c).unwrap(), [0, 1, 2, 3, 4]);
    let got = s.open_app(&take(&mut c));
    assert_eq!(got, vec![(HANDSHAKE, vec![24, 0, 0, 1, 1])]);
}

#[test]
fn new_session_tickets_are_ignored() {
    let (mut c, mut s) = connected(CHACHA);
    let mut good = vec![4, 0, 0, 0];
    let body = [0, 0, 0, 60, 1, 2, 3, 4, 1, 0, 0, 2, 9, 9, 0, 0];
    good[3] = body.len() as u8;
    good.extend_from_slice(&body);
    s.out.push(HANDSHAKE, &good).unwrap();
    s.out.push(APPLICATION_DATA, b"after ticket").unwrap();
    feed(&mut c, &s.take()).unwrap();
    assert_eq!(read_all(&mut c).unwrap(), b"after ticket");
    // Malformed tickets.
    for body in [
        vec![0, 0, 0, 60, 1, 2, 3, 4, 1, 0, 0, 0, 0, 0], // empty ticket
        vec![0, 0, 0, 60, 1, 2, 3, 4, 1, 0, 0, 2, 9, 9], // no extensions block
        vec![0, 0, 0, 60, 1, 2, 3, 4, 1, 0, 0, 2, 9, 9, 0, 0, 7], // trailing
    ] {
        let (mut c, mut s) = connected(CHACHA);
        let mut m = vec![4, 0, 0, body.len() as u8];
        m.extend_from_slice(&body);
        s.out.push(HANDSHAKE, &m).unwrap();
        assert!(proto(alert::DECODE_ERROR)(
            &feed(&mut c, &s.take()).unwrap_err()
        ));
    }
}

#[test]
fn certificate_request_gets_an_empty_certificate() {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let hello = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&hello);
    s.send_server_hello(hello, &sh);
    let mut f = s.good_flight();
    f.insert(1, M::CertReq);
    s.send_flight(&f);
    feed(&mut c, &s.take()).unwrap();
    assert!(!c.is_handshaking());
    // read_client_finished checks the Finished over a transcript with our empty Certificate.
    let msgs = s.read_client_finished(&take(&mut c));
    assert_eq!(msgs[0], [11, 0, 0, 4, 0, 0, 0, 0]);
    assert_eq!(msgs[1][0], 20);
    // A CertificateRequest with a context, or without signature_algorithms.
    for raw in [
        vec![1, 7, 0, 8, 0, 13, 0, 4, 0, 2, 8, 7],
        vec![0, 0, 4, 0, 5, 0, 0],
        vec![0, 0, 0],
    ] {
        let (mut c, r) = handshake_with(CHACHA, |_| {}, |f| f.insert(1, M::Raw(13, raw)));
        assert_failed(&mut c, r, |e| {
            matches!(
                e,
                Error::Protocol {
                    alert: 47 | 50 | 109,
                    ..
                }
            )
        });
    }
}

#[test]
fn writes_wait_for_the_handshake_and_respect_the_output_limit() {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    assert_eq!(c.write(b"too early"), Ok(0));
    let (mut c, mut s) = connected(CHACHA);
    let big = vec![1u8; 200_000];
    let mut sent = 0;
    while sent < big.len() {
        let n = c.write(&big[sent..]).unwrap();
        if n == 0 {
            assert!(c.output().len() >= 64 * 1024);
            let out = take(&mut c);
            let got = s.open_app(&out);
            assert!(got.iter().all(|g| g.0 == 23 && g.1.len() <= 1 << 14));
        }
        sent += n;
    }
    let got = s.open_app(&take(&mut c));
    assert!(!got.is_empty());
}

#[test]
fn bad_names_and_configuration() {
    let pki = pki(HOST, 1);
    for name in [
        "",
        "a..b",
        "*.example",
        "1.2.3.256",
        "host name",
        "é.example",
    ] {
        let r = Client::new(Arc::new(config(&pki)), name, NOW, &mut NoRng);
        assert_eq!(
            r.unwrap_err(),
            Error::Certificate(CertError::BadServerName),
            "{name:?}"
        );
    }
    let mut cfg = config(&pki);
    cfg.alpn = vec![vec![]];
    assert!(matches!(
        Client::new(Arc::new(cfg), HOST, NOW, &mut rng(1)),
        Err(Error::Internal(_))
    ));
    let mut cfg = config(&pki);
    cfg.suites.clear();
    assert!(matches!(
        Client::new(Arc::new(cfg), HOST, NOW, &mut rng(1)),
        Err(Error::Internal(_))
    ));
    // An IP address: no SNI.
    let mut c = Client::new(Arc::new(config(&pki)), "10.0.2.2", NOW, &mut rng(1)).unwrap();
    let mut s = Srv::new(&pki, CHACHA);
    let hello = s.read_client_hello(&take(&mut c));
    assert!(hello.exts.iter().all(|e| e.0 != 0));
}

#[test]
fn client_hello_contents() {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let h = s.read_client_hello(&take(&mut c));
    assert_eq!(h.suites, vec![0x1303, 0x1301, 0x1302]);
    let ext = |t: u16| h.exts.iter().find(|e| e.0 == t).map(|e| e.1.clone());
    assert_eq!(ext(0).unwrap(), b"\x00\x0f\x00\x00\x0ctest.example");
    assert_eq!(ext(43).unwrap(), [2, 3, 4]);
    assert_eq!(ext(10).unwrap(), [0, 2, 0, 0x1d]);
    assert!(ext(16).is_none());
    let sigs = ext(13).unwrap();
    assert_eq!(
        sigs.len(),
        2 + 2 * crate::x509::scheme::SIGNATURE_ALGORITHMS.len()
    );
    // No PSK, early data, or psk_key_exchange_modes: no resumption, no 0-RTT.
    for t in [41, 42, 45] {
        assert!(ext(t).is_none());
    }
    // Two clients with different randomness differ in random, session id and key share.
    let mut c2 = client(config(&pki), 10);
    let h2 = s.read_client_hello(&take(&mut c2));
    assert_ne!(h.key_share, h2.key_share);
    assert_ne!(h.session_id, h2.session_id);
    assert_ne!(h.msg[6..38], h2.msg[6..38]);
}

#[test]
fn key_update_flood_queues_nothing() {
    // The reviewer's proof of concept: 4000 KeyUpdate requests used to queue 4000 KeyUpdates.
    let (mut c, mut s) = connected(CHACHA);
    for _ in 0..4000 {
        s.key_update(true);
    }
    feed(&mut c, &s.take()).unwrap();
    assert_eq!(c.output().len(), 0);
    assert_eq!(c.key_updates_received, 4000);
    assert!(c.key_update_owed());
    // One KeyUpdate answers them all, before the next application data.
    c.write(b"x").unwrap();
    let got = s.open_app(&take(&mut c));
    assert_eq!(got[0], (HANDSHAKE, vec![24, 0, 0, 1, 0]));
    assert_eq!(got[1], (APPLICATION_DATA, b"x".to_vec()));
    assert_eq!(got.len(), 2);
    assert_eq!(c.key_updates_sent, 1);
    assert!(!c.key_update_owed());
    // An update of our own answers a pending request too.
    s.key_update(true);
    feed(&mut c, &s.take()).unwrap();
    c.key_update(false).unwrap();
    c.write(b"y").unwrap();
    let got = s.open_app(&take(&mut c));
    assert_eq!(got.len(), 2, "{got:?}");
}

#[test]
fn inner_plaintext_limit() {
    // Content 2^14 + type byte: the largest TLSInnerPlaintext, accepted.
    let seal = |s: &mut Srv, inner: &mut Vec<u8>| {
        let key = s.out.key.as_mut().unwrap();
        let len = inner.len() + 16;
        let hdr = [23, 3, 3, (len >> 8) as u8, len as u8];
        let tag = key.seal(&hdr, inner).unwrap();
        let mut rec = hdr.to_vec();
        rec.extend_from_slice(inner);
        rec.extend_from_slice(tag.as_bytes());
        rec
    };
    let (mut c, mut s) = connected(CHACHA);
    let mut inner = vec![b'a'; 1 << 14];
    inner.push(APPLICATION_DATA);
    let rec = seal(&mut s, &mut inner);
    feed(&mut c, &rec).unwrap();
    assert_eq!(read_all(&mut c).unwrap().len(), 1 << 14);
    // One padding byte more: 2^14 + 2, record_overflow (RFC 8446 5.4).
    let (mut c, mut s) = connected(CHACHA);
    let mut inner = vec![b'a'; 1 << 14];
    inner.push(APPLICATION_DATA);
    inner.push(0);
    let rec = seal(&mut s, &mut inner);
    assert!(proto(alert::RECORD_OVERFLOW)(
        &feed(&mut c, &rec).unwrap_err()
    ));
    // Short content with padding up to the ciphertext limit.
    let (mut c, mut s) = connected(CHACHA);
    let mut inner = b"x".to_vec();
    inner.push(APPLICATION_DATA);
    inner.extend(vec![0u8; (1 << 14) + 200]);
    let rec = seal(&mut s, &mut inner);
    assert!(proto(alert::RECORD_OVERFLOW)(
        &feed(&mut c, &rec).unwrap_err()
    ));
}

#[test]
fn hello_retry_probe() {
    let pki = pki(HOST, 1);
    let probe = || {
        let mut cfg = config(&pki);
        cfg.probe_hello_retry = true;
        cfg
    };
    // The probe sends no share; the server's HelloRetryRequest selects x25519.
    let mut c = client(probe(), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let h1 = s.read_client_hello(&take(&mut c));
    let ks = h1.exts.iter().find(|e| e.0 == 51).unwrap();
    assert_eq!(ks.1, [0, 0]);
    s.send_hrr(&h1, &[(51, vec![0x00, 0x1d])]);
    feed(&mut c, &s.take()).unwrap();
    let h2 = s.read_client_hello(&take(&mut c));
    assert_ne!(h2.key_share, [0; 32]);
    let sh = s.default_sh(&h2);
    s.send_server_hello(h2, &sh);
    let f = s.good_flight();
    s.send_flight(&f);
    feed(&mut c, &s.take()).unwrap();
    assert!(!c.is_handshaking());
    assert!(c.saw_hello_retry_request());
    s.read_client_finished(&take(&mut c));
    // A ServerHello answering a share we never sent; an HRR without a group.
    let mut c = client(probe(), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let h1 = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&h1);
    s.send_server_hello(h1, &sh);
    let r = feed(&mut c, &s.take());
    assert_failed(&mut c, r, proto(alert::ILLEGAL_PARAMETER));
    let mut c = client(probe(), 9);
    let mut s = Srv::new(&pki, CHACHA);
    let h1 = s.read_client_hello(&take(&mut c));
    s.send_hrr(&h1, &[(44, vec![0, 2, 1, 2])]);
    let r = feed(&mut c, &s.take());
    assert_failed(&mut c, r, proto(alert::ILLEGAL_PARAMETER));
    // Without the probe, nothing changes.
    let (c, r) = handshake_with(CHACHA, |_| {}, |_| {});
    r.unwrap();
    assert!(!c.saw_hello_retry_request());
}
