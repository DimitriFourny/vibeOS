//! `vibe_http::netconf`: the field checks and the all-or-nothing file parser.

use vibe_http::netconf::*;

#[test]
fn fields() {
    assert_eq!(parse_addr(" 10.0.2.20 "), Ok([10, 0, 2, 20]));
    for bad in [
        "",
        "10.0.2",
        "10.0.2.256",
        "10.0.2.2.1",
        "a.b.c.d",
        "10.0.2.-1",
        "1e1.0.0.1",
        "10..2.1",
        "0.1.2.3",
        "127.0.0.1",
        "224.0.0.1",
        "255.255.255.255",
        "010.0.2.0000",
    ] {
        assert!(parse_addr(bad).is_err(), "{bad:?}");
    }
    assert_eq!(parse_prefix("24"), Ok(24));
    assert_eq!(parse_prefix("1"), Ok(1));
    assert_eq!(parse_prefix("32"), Ok(32));
    for bad in [
        "",
        "0",
        "33",
        "+24",
        "-1",
        "2 4",
        "024",
        "24.0",
        "255.255.255.0",
    ] {
        assert!(parse_prefix(bad).is_err(), "{bad:?}");
    }
    assert_eq!(netmask(24), [255, 255, 255, 0]);
    assert_eq!(netmask(1), [128, 0, 0, 0]);
    assert_eq!(netmask(32), [255; 4]);
    assert_eq!(netmask(20), [255, 255, 240, 0]);
    assert_eq!(network([10, 0, 2, 20], 24), [10, 0, 2, 0]);
    // Network and broadcast addresses are not hosts (up to /30).
    assert!(check_host([10, 0, 2, 0], 24).is_err());
    assert!(check_host([10, 0, 2, 255], 24).is_err());
    assert!(check_host([10, 0, 2, 20], 24).is_ok());
    assert!(check_host([10, 0, 2, 0], 31).is_ok());
    assert!(check_host([10, 0, 2, 7], 32).is_ok());
    // Gateway: optional, same network, a host, not ourselves.
    let a = [10, 0, 2, 20];
    assert_eq!(check_gateway("", a, 24), Ok(None));
    assert_eq!(check_gateway("10.0.2.2", a, 24), Ok(Some([10, 0, 2, 2])));
    for bad in [
        "10.0.3.2",
        "10.0.2.20",
        "10.0.2.255",
        "10.0.2.0",
        "x",
        "127.0.0.1",
    ] {
        assert!(check_gateway(bad, a, 24).is_err(), "{bad:?}");
    }
    assert!(check_gateway("10.0.3.2", a, 16).is_ok());
    assert!(check_gateway("10.0.2.2", a, 32).is_err());
    assert_eq!(parse_dns(""), Ok(None));
    assert_eq!(parse_dns("10.0.2.3"), Ok(Some([10, 0, 2, 3])));
    assert!(parse_dns("0.0.0.0").is_err());
    assert!(parse_dns("10.0.2").is_err());
}

#[test]
fn round_trip() {
    let st = NetConf::Static(Static {
        addr: [10, 0, 2, 20],
        prefix: 24,
        gateway: Some([10, 0, 2, 2]),
        dns: vec![[10, 0, 2, 3]],
    });
    for c in [NetConf::Dhcp, st] {
        let text = to_text(&c);
        assert!(text.len() < 300);
        assert_eq!(parse(text.as_bytes()), Ok(c));
    }
    let minimal = NetConf::Static(Static {
        addr: [192, 168, 1, 9],
        prefix: 16,
        gateway: None,
        dns: Vec::new(),
    });
    assert_eq!(parse(to_text(&minimal).as_bytes()), Ok(minimal));
}

#[test]
fn file_conventions() {
    // Comments, blank lines, CRLF, inline notes, unknown keys, last value wins.
    let f = b"# hi\r\n\r\nmode = dhcp\nfuture_key = whatever\n  mode=static # changed my mind\n\
              address=10.1.2.3/8\ngateway = 10.9.9.9\ndns = 1.1.1.1, 8.8.8.8 ,9.9.9.9\n";
    let c = parse(f).unwrap();
    assert_eq!(
        c,
        NetConf::Static(Static {
            addr: [10, 1, 2, 3],
            prefix: 8,
            gateway: Some([10, 9, 9, 9]),
            dns: vec![[1, 1, 1, 1], [8, 8, 8, 8], [9, 9, 9, 9]],
        })
    );
    assert_eq!(
        parse(b"mode = dhcp\naddress = 10.0.2.20/24\n"),
        Ok(NetConf::Dhcp)
    );
}

#[test]
fn hostile_files_are_rejected_whole() {
    let big = vec![b'#'; MAX_FILE + 1];
    let cases: Vec<&[u8]> = vec![
        b"",
        b"\n\n# nothing\n",
        b"mode = static\n",
        b"mode = manual\n",
        b"mode\n",
        b"mode = static\naddress = 10.0.2.20\n",
        b"mode = static\naddress = 10.0.2.20/33\n",
        b"mode = static\naddress = 10.0.2.0/24\n",
        b"mode = static\naddress = 127.0.0.2/8\n",
        b"mode = static\naddress = 10.0.2.20/24\ngateway = 10.0.3.1\n",
        b"mode = static\naddress = 10.0.2.20/24\ngateway = 10.0.2.20\n",
        b"mode = static\naddress = 10.0.2.20/24\ndns = 1.1.1.1,2.2.2.2,3.3.3.3,4.4.4.4\n",
        b"mode = static\naddress = 10.0.2.20/24\ndns = 1.1.1\n",
        b"mode = static\naddress = 10.0.2.20/24\n\x00\x01garbage\n",
        b"mode = dhcp\n\xff\xfe\n",
        b"mode = dhcp\x1b[2J\n",
        &big,
    ];
    for c in cases {
        assert!(parse(c).is_err(), "{:?}", String::from_utf8_lossy(c));
    }
    // Every prefix of a valid file either parses to something valid or is rejected.
    let full = to_text(&NetConf::Static(Static {
        addr: [10, 0, 2, 20],
        prefix: 24,
        gateway: Some([10, 0, 2, 2]),
        dns: vec![[10, 0, 2, 3]],
    }));
    for n in 0..full.len() {
        if let Ok(NetConf::Static(s)) = parse(&full.as_bytes()[..n]) {
            assert!(s.validate().is_ok());
        }
    }
}

#[test]
fn errors_say_where() {
    let e = parse(b"# ok\nmode = static\naddress = 10.0.2/24\n").unwrap_err();
    assert_eq!(e.line, 3);
    assert_eq!(e.to_string(), "line 3: bad address");
    assert_eq!(parse(b"\xff").unwrap_err().to_string(), "not UTF-8");
}
