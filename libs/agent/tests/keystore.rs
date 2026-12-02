//! The stored key's record format, origins, selection of the route, and the helpers that keep
//! the key out of text.

use vibe_agent::ProviderId;
use vibe_agent::config::{Config, Route, StoredKeys, choose_route};
use vibe_agent::keystore::{self, Origin, Record};

const KEY: &[u8] = b"sk-ant-api03-FAKE_fake-0123456789abcdefABCDEF";

fn rec(p: &str, origin: &str, key: &str) -> Vec<u8> {
    format!("vibe-agent-key 1\nprovider {p}\norigin {origin}\nkey {key}\n").into_bytes()
}

#[test]
fn origins() {
    let o = Origin::parse("https://api.anthropic.com").unwrap();
    assert_eq!(o, Origin::default_for(ProviderId::Anthropic));
    assert!(o.is_default_for(ProviderId::Anthropic));
    assert!(!o.is_default_for(ProviderId::DeepSeek));
    assert_eq!(o.to_string(), "https://api.anthropic.com");
    let o = Origin::parse("https://tls.test:8443").unwrap();
    assert_eq!((o.host.as_str(), o.port), ("tls.test", 8443));
    assert_eq!(o.to_string(), "https://tls.test:8443");
    let o = Origin::parse("https://10.0.2.2:1").unwrap();
    assert_eq!(o.port, 1);
    assert_eq!(Origin::parse("https://h:65535").unwrap().port, 65535);
    for bad in [
        "http://api.anthropic.com",
        "HTTPS://api.anthropic.com",
        "https://",
        "https://API.anthropic.com",
        "https://api.anthropic.com/",
        "https://api.anthropic.com/v1",
        "https://api.anthropic.com?x",
        "https://api.anthropic.com#x",
        "https://user@api.anthropic.com",
        "https://user:pw@api.anthropic.com",
        "https://api.anthropic.com:",
        "https://api.anthropic.com:0",
        "https://api.anthropic.com:443",
        "https://api.anthropic.com:65536",
        "https://api.anthropic.com:0443",
        "https://api.anthropic.com:8a",
        "https://api.anthropic.com:+1",
        "https://api..anthropic.com",
        "https://api.anthropic.com.",
        "https://-api.anthropic.com",
        "https://api_x.anthropic.com",
        "https://api anthropic.com",
        "https://[::1]",
        "https://ap\ti.com",
        " https://api.anthropic.com",
        "https://api.anthropic.com ",
    ] {
        assert!(Origin::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn records_round_trip() {
    for (p, o) in [
        (
            ProviderId::Anthropic,
            Origin::default_for(ProviderId::Anthropic),
        ),
        (
            ProviderId::DeepSeek,
            Origin::default_for(ProviderId::DeepSeek),
        ),
        (
            ProviderId::Anthropic,
            Origin::parse("https://tls.test:8443").unwrap(),
        ),
    ] {
        let n = keystore::record_len(p, &o, KEY);
        let mut out = Vec::with_capacity(n);
        keystore::encode(p, &o, KEY, &mut out).unwrap();
        assert_eq!(out.len(), n);
        assert_eq!(out.capacity(), n, "no reallocation");
        let r = keystore::parse(&out, p.name()).unwrap();
        assert_eq!(
            r,
            Record {
                provider: p,
                origin: o.clone(),
                key: KEY
            }
        );
        // The wrong name: refused (a record cannot pose as another provider's).
        let other = match p {
            ProviderId::Anthropic => "deepseek",
            ProviderId::DeepSeek => "anthropic",
        };
        assert!(keystore::parse(&out, other).is_err());
    }
    // A buffer without room is refused, untouched.
    let o = Origin::default_for(ProviderId::Anthropic);
    let mut small = Vec::with_capacity(10);
    assert!(keystore::encode(ProviderId::Anthropic, &o, KEY, &mut small).is_err());
    assert!(small.is_empty());
    // Bad keys are refused by encode as by parse.
    let mut big = Vec::with_capacity(4096);
    for k in [
        &b"short"[..],
        b"has space inside!",
        b"tab\tinside_key",
        &[b'k'; 513],
        b"\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9",
    ] {
        assert!(keystore::encode(ProviderId::Anthropic, &o, k, &mut big).is_err());
        assert!(big.is_empty());
    }
}

#[test]
fn records_are_strict() {
    let good = rec(
        "anthropic",
        "https://api.anthropic.com",
        "sk-ant-good-key-0123",
    );
    assert!(keystore::parse(&good, "anthropic").is_ok());
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("no final LF", good[..good.len() - 1].to_vec()),
        ("CRLF", String::from_utf8(good.clone()).unwrap().replace('\n', "\r\n").into_bytes()),
        ("version 2", [&b"vibe-agent-key 2"[..], &good[16..]].concat()),
        ("extra line", [&good[..], b"extra x\n"].concat()),
        ("blank line", [&good[..], b"\n"].concat()),
        ("missing key", b"vibe-agent-key 1\nprovider anthropic\norigin https://api.anthropic.com\n".to_vec()),
        ("order", b"vibe-agent-key 1\norigin https://api.anthropic.com\nprovider anthropic\nkey sk-ant-good-key-0123\n".to_vec()),
        ("repeated", b"vibe-agent-key 1\nprovider anthropic\nprovider anthropic\nkey sk-ant-good-key-0123\n".to_vec()),
        ("http origin", rec("anthropic", "http://api.anthropic.com", "sk-ant-good-key-0123")),
        ("path origin", rec("anthropic", "https://api.anthropic.com/v1", "sk-ant-good-key-0123")),
        ("unknown provider", rec("openai", "https://api.anthropic.com", "sk-ant-good-key-0123")),
        ("alias provider", rec("claude", "https://api.anthropic.com", "sk-ant-good-key-0123")),
        ("short key", rec("anthropic", "https://api.anthropic.com", "short")),
        ("two spaces", b"vibe-agent-key 1\nprovider  anthropic\norigin https://api.anthropic.com\nkey sk-ant-good-key-0123\n".to_vec()),
        ("trailing space", b"vibe-agent-key 1\nprovider anthropic \norigin https://api.anthropic.com\nkey sk-ant-good-key-0123\n".to_vec()),
        ("space in key", rec("anthropic", "https://api.anthropic.com", "sk-ant good-key-0123")),
        ("tab", rec("anthropic", "https://api.anthropic.com", "sk-ant\tgood-key-0123")),
        ("NUL", rec("anthropic", "https://api.anthropic.com", "sk-ant\0good-key-0123")),
        ("DEL", rec("anthropic", "https://api.anthropic.com", "sk-ant\x7fgood-key-0123")),
        ("non-ASCII", rec("anthropic", "https://api.anthropic.com", "sk-ant-é-good-key-0123")),
        ("leading space", [b" ", &good[..]].concat()),
        ("upper field", b"vibe-agent-key 1\nProvider anthropic\norigin https://api.anthropic.com\nkey sk-ant-good-key-0123\n".to_vec()),
        ("too large", rec("anthropic", "https://api.anthropic.com", &"k".repeat(1100))),
    ];
    for (what, bytes) in cases {
        assert!(keystore::parse(&bytes, "anthropic").is_err(), "{what}");
    }
    // Errors never carry record bytes.
    let e = keystore::parse(
        &rec("anthropic", "https://x", "sk-SECRET-VALUE-9"),
        "deepseek",
    )
    .unwrap_err();
    assert!(!e.contains("SECRET"));
}

#[test]
fn record_debug_hides_the_key() {
    let b = rec(
        "deepseek",
        "https://api.deepseek.com",
        "sk-ds-SECRET-0123456",
    );
    let r = keystore::parse(&b, "deepseek").unwrap();
    let d = format!("{r:?}");
    assert!(!d.contains("SECRET") && d.contains("redacted") && d.contains("api.deepseek.com"));
}

#[test]
fn fingerprint_and_redaction() {
    let f = keystore::fingerprint(b"abc");
    // SHA-256("abc") = ba7816bf...
    assert_eq!(f, "ba7816bf");
    assert_eq!(keystore::fingerprint(KEY).len(), 8);
    let k = b"sk-SECRET-1234";
    assert_eq!(
        keystore::redact("bad key sk-SECRET-1234 (sk-SECRET-1234)", k),
        "bad key [key] ([key])"
    );
    assert_eq!(keystore::redact("nothing here", k), "nothing here");
    assert_eq!(keystore::redact("é sk-SECRET-1234 é", k), "é [key] é");
    assert!(keystore::contains(b"xxsk-SECRET-1234", k));
    assert!(!keystore::contains(b"sk-SECRET-123", k));
    assert!(!keystore::contains(b"anything", b""));
}

fn stored(a: Option<&str>, d: Option<&str>) -> StoredKeys {
    StoredKeys {
        anthropic: a.map(|o| Origin::parse(o).unwrap()),
        deepseek: d.map(|o| Origin::parse(o).unwrap()),
    }
}

#[test]
fn route_selection() {
    let none = Config::default();
    let a = "https://api.anthropic.com";
    let d = "https://api.deepseek.com";
    // No access to the store: the relay, provider decided as before (None = ask the relay).
    assert_eq!(
        choose_route(&none, None),
        Route::Relay {
            provider: None,
            key_unused: None
        }
    );
    // Access but nothing stored: the relay.
    assert_eq!(
        choose_route(&none, Some(&stored(None, None))),
        Route::Relay {
            provider: None,
            key_unused: None
        }
    );
    // One key: that provider, direct.
    assert_eq!(
        choose_route(&none, Some(&stored(None, Some(d)))),
        Route::Direct {
            provider: ProviderId::DeepSeek,
            origin: Origin::parse(d).unwrap()
        }
    );
    // Both: Anthropic.
    assert_eq!(
        choose_route(&none, Some(&stored(Some(a), Some(d)))),
        Route::Direct {
            provider: ProviderId::Anthropic,
            origin: Origin::parse(a).unwrap()
        }
    );
    // A provider named (or implied by the model) without a key: the relay, for it.
    let mut c = Config {
        provider: Some(ProviderId::DeepSeek),
        ..Config::default()
    };
    assert_eq!(
        choose_route(&c, Some(&stored(Some(a), None))),
        Route::Relay {
            provider: Some(ProviderId::DeepSeek),
            key_unused: None
        }
    );
    c.provider = None;
    c.model = Some("claude-fake".into());
    assert_eq!(
        choose_route(&c, Some(&stored(Some("https://tls.test:9"), Some(d)))),
        Route::Direct {
            provider: ProviderId::Anthropic,
            origin: Origin::parse("https://tls.test:9").unwrap()
        }
    );
    // An explicit endpoint means the relay, even with a key, and says the key is unused.
    let c = Config {
        endpoint: Some("http://10.0.2.2:8787".into()),
        ..Config::default()
    };
    assert_eq!(
        choose_route(&c, Some(&stored(Some(a), None))),
        Route::Relay {
            provider: None,
            key_unused: Some(ProviderId::Anthropic)
        }
    );
    assert_eq!(
        choose_route(&c, Some(&stored(None, None))),
        Route::Relay {
            provider: None,
            key_unused: None
        }
    );
    let c = Config {
        endpoint: Some("http://10.0.2.2:8787".into()),
        provider: Some(ProviderId::DeepSeek),
        ..Config::default()
    };
    assert_eq!(
        choose_route(&c, Some(&stored(Some(a), Some(d)))),
        Route::Relay {
            provider: Some(ProviderId::DeepSeek),
            key_unused: Some(ProviderId::DeepSeek)
        }
    );
}

#[test]
fn https_endpoints_are_never_configuration() {
    // agent.conf cannot name an https endpoint (a key could otherwise be pointed at it).
    let (c, errs) = Config::parse("endpoint = https://evil.example\n");
    assert_eq!(c.endpoint, None);
    assert_eq!(errs.len(), 1);
}
