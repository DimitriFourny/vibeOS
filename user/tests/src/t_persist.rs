//! Phases of the host-driven filesystem tests (`cargo xtask fstest`). Their names start with
//! `manual::`, so they run only when selected explicitly (`utest=manual::<name>`):
//!
//! * `persist_write` / `persist_verify`: a known tree written and synced (plus one file
//!   written just before power off, made durable by the power-off sync), checked on the next
//!   boot.
//! * `powercut`: endless rounds of writes, renames and deletes with a sync every few rounds,
//!   printing `PC-SYNCED <round>` after each completed sync; the host kills QEMU at a random
//!   moment. `pcverify` (next boot) checks that the disk holds a consistent state at least as
//!   new as the last printed sync.
//! * `nodata`: `/data` must not exist (foreign or no disk).
//! * `fsbench`: throughput / latency numbers.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::fs::{self, File};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{Error, println, thread};

use crate::t_data::{fill, hash, pattern};
use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "manual::persist_write",
        f: persist_write,
    },
    Test {
        name: "manual::persist_verify",
        f: persist_verify,
    },
    Test {
        name: "manual::powercut",
        f: powercut,
    },
    Test {
        name: "manual::pcverify",
        f: pcverify,
    },
    Test {
        name: "manual::nodata",
        f: nodata,
    },
    Test {
        name: "manual::klogdump_verify",
        f: klogdump_verify,
    },
    Test {
        name: "manual::fsbench",
        f: fsbench,
    },
];

/// `(path, size, seed)` of the persistence tree's files.
fn tree() -> Vec<(String, usize, u64)> {
    let mut v = Vec::new();
    let sizes = [0usize, 1, 100, 1024, 1025, 4095, 4096, 4097, 65536, 100_000, 3 << 20];
    for (i, &s) in sizes.iter().enumerate() {
        v.push((format!("/data/persist/files/f{i}"), s, i as u64 + 1));
    }
    for d in 0..5 {
        for f in 0..20 {
            v.push((format!("/data/persist/deep/a{d}/b/c/f{f}"), 10 + d * 1000 + f, 100 + (d * 20 + f) as u64));
        }
    }
    v.push((format!("/data/persist/{}", "L".repeat(255)), 255, 7));
    v.push((String::from("/data/persist/renamed-to"), 5000, 8));
    v
}

fn persist_write() {
    check!(fs::exists("/data"), "no /data");
    if fs::exists("/data/persist") {
        fs::remove_dir_all("/data/persist").unwrap();
    }
    for (p, size, seed) in tree() {
        fs::create_dir_all(fs::path::parent(&p).unwrap()).unwrap();
        let tmp = if p.ends_with("renamed-to") {
            String::from("/data/persist/renamed-from")
        } else {
            p.clone()
        };
        fs::write(&tmp, pattern(size, seed)).unwrap();
        if tmp != p {
            fs::rename(&tmp, &p).unwrap();
        }
    }
    fs::write("/data/persist/deleted", "gone").unwrap();
    fs::remove_file("/data/persist/deleted").unwrap();
    fs::create_dir("/data/persist/empty-dir").unwrap();
    let f = File::create("/data/persist/times").unwrap();
    f.set_modified(1_234_567_890_000_000_000).unwrap();
    drop(f);
    fs::sync().unwrap();
    // Not synced explicitly: the power-off after the suite must commit it.
    fs::write("/data/persist/at-poweroff", "committed by the power-off sync").unwrap();
    println!("PERSIST-WRITTEN");
}

fn persist_verify() {
    for (p, size, seed) in tree() {
        let data = fs::read(&p).unwrap_or_else(|e| {
            crate::fail(file!(), line!(), format_args!("{p}: {e:?}"));
        });
        check!(data == pattern(size, seed), "{} differs", p);
    }
    check!(!fs::exists("/data/persist/deleted"));
    check!(!fs::exists("/data/persist/renamed-from"));
    check!(fs::metadata("/data/persist/empty-dir").unwrap().is_dir());
    check_eq!(
        fs::metadata("/data/persist/times").unwrap().mtime,
        1_234_567_890_000_000_000
    );
    check_eq!(
        fs::read_to_string("/data/persist/at-poweroff").unwrap(),
        "committed by the power-off sync"
    );
    let st = fs::statfs("/data").unwrap();
    check!(!st.has_errors() && !st.read_only());
    println!("PERSIST-OK");
}

fn round_size(r: u64) -> usize {
    [700usize, 4096, 30_000, 250_000, 1 << 20, 2 << 20 | 123][(r % 6) as usize]
}

/// A complete record: round number + hash of a body that depends on it.
fn record(r: u64) -> Vec<u8> {
    let body = pattern(64 + (r as usize * 131) % 3000, r ^ 0x5555);
    let mut v = Vec::new();
    v.extend_from_slice(&r.to_le_bytes());
    v.extend_from_slice(&hash(&body).to_le_bytes());
    v.extend_from_slice(&body);
    v
}

fn parse_record(d: &[u8]) -> Option<u64> {
    let r = u64::from_le_bytes(d.get(..8)?.try_into().ok()?);
    (d == record(r)).then_some(r)
}

fn write_chunked(p: &str, data: &[u8]) -> vibe_rt::Result<()> {
    let f = File::create(p)?;
    for c in data.chunks(64 * 1024) {
        f.write_all(c)?;
    }
    Ok(())
}

fn powercut() {
    let start = match fs::read("/data/pc/state") {
        Ok(d) => parse_record(&d).expect("state record"),
        Err(Error::NOT_FOUND) => {
            fs::create_dir_all("/data/pc/churn").unwrap();
            0
        }
        Err(e) => panic!("state: {e:?}"),
    };
    // Metadata churn in a second thread: small files created and deleted continuously.
    thread::spawn(|| {
        let mut i = 0u64;
        loop {
            let _ = fs::write(&format!("/data/pc/churn/c{}", i % 64), pattern(100 + (i % 2000) as usize, i));
            if i.is_multiple_of(3) {
                let _ = fs::remove_file(&format!("/data/pc/churn/c{}", (i + 32) % 64));
            }
            i += 1;
        }
    })
    .unwrap();
    println!("PC-START {}", start);
    let mut r = start;
    loop {
        r += 1;
        let size = round_size(r);
        let mut data = vec![0u8; size];
        fill(&mut data, r, 0);
        write_chunked(&format!("/data/pc/r{r}"), &data).unwrap();
        write_chunked("/data/pc/cur.tmp", &record(r)).unwrap();
        fs::rename("/data/pc/cur.tmp", "/data/pc/cur").unwrap();
        if r > 8 {
            let _ = fs::remove_file(&format!("/data/pc/r{}", r - 8));
        }
        write_chunked("/data/pc/state.tmp", &record(r)).unwrap();
        fs::rename("/data/pc/state.tmp", "/data/pc/state").unwrap();
        if r % 3 == 0 {
            fs::sync().unwrap();
            println!("PC-SYNCED {}", r);
        }
    }
}

fn pcverify() {
    let st = fs::read("/data/pc/state").expect("state");
    let r = parse_record(&st);
    check!(r.is_some(), "torn state record");
    let r = r.unwrap();
    println!("PC-STATE {}", r);
    // Rounds up to `r` are complete; round r+1 may be partly there.
    let next = format!("/data/pc/r{}", r + 1);
    let next_complete = match fs::read(&next) {
        Ok(d) => {
            let want = pattern(round_size(r + 1), r + 1);
            check!(d.len() <= want.len() && d[..] == want[..d.len()], "{} inconsistent", next);
            d.len() == want.len()
        }
        Err(Error::NOT_FOUND) => false,
        Err(e) => panic!("{next}: {e:?}"),
    };
    let low = r.saturating_sub(7).max(1);
    for k in low..=r {
        let p = format!("/data/pc/r{k}");
        match fs::read(&p) {
            Ok(d) => check!(d == pattern(round_size(k), k), "{} differs", p),
            // Round r+1 deletes r-7 after writing its own file completely.
            Err(Error::NOT_FOUND) if k + 8 == r + 1 && next_complete => {}
            Err(e) => crate::fail(file!(), line!(), format_args!("{p}: {e:?}")),
        }
    }
    let cur = parse_record(&fs::read("/data/pc/cur").expect("cur"));
    check!(cur == Some(r) || cur == Some(r + 1), "cur {:?} at state {}", cur, r);
    for e in fs::read_dir("/data/pc").unwrap() {
        let e = e.unwrap();
        let ok = match e.name.as_str() {
            "state" | "state.tmp" | "cur" | "cur.tmp" | "churn" => true,
            n => n
                .strip_prefix('r')
                .and_then(|k| k.parse::<u64>().ok())
                .is_some_and(|k| k + 8 > r && k <= r + 1),
        };
        check!(ok, "unexpected /data/pc/{}", e.name);
    }
    check!(!fs::statfs("/data").unwrap().has_errors());
    println!("PC-VERIFIED {}", r);
}

fn nodata() {
    check!(!fs::exists("/data"), "/data exists");
    check!(fs::exists("/bin/init"));
    println!("NODATA-OK");
}

fn check_dmesg_file(path: &str) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    !text.is_empty()
        && text.len() <= vibe_rt::abi::info::KLOG_MAX
        && text.contains("vibeOS:")
        && text.contains("init: boot complete")
        && text.contains("[klog] overwritten_lines=")
}

fn klogdump_verify() {
    check!(fs::exists("/data"), "no /data");
    check!(
        check_dmesg_file("/data/dmesg.log"),
        "initial /data/dmesg.log missing or incomplete"
    );

    // Delete it and confirm the periodic 10 s klog-dump thread recreates it.
    fs::remove_file("/data/dmesg.log").unwrap();
    fs::sync().unwrap();

    let deadline = Instant::after(Duration::from_secs(20));
    while Instant::now() < deadline {
        if check_dmesg_file("/data/dmesg.log") {
            println!("KLOGDUMP-OK");
            return;
        }
        thread::sleep(Duration::from_millis(500));
    }
    panic!("periodic klogdump did not recreate /data/dmesg.log within 20s");
}

fn fsbench() {
    check!(fs::exists("/data"));
    let d = "/data/bench";
    if fs::exists(d) {
        fs::remove_dir_all(d).unwrap();
    }
    fs::create_dir(d).unwrap();
    fs::sync().unwrap();
    // Sequential 64 MiB through the syscall path, 1 MiB per call.
    let size = 64usize << 20;
    let chunk = 1 << 20;
    let mut buf = vec![0u8; chunk];
    fill(&mut buf, 3, 0);
    let f = File::create("/data/bench/seq").unwrap();
    let t = Instant::now();
    for _ in 0..size / chunk {
        f.write_all(&buf).unwrap();
    }
    let w_buffered = t.elapsed();
    f.sync_all().unwrap();
    let w = t.elapsed();
    drop(f);
    let f = File::open("/data/bench/seq").unwrap();
    let t = Instant::now();
    let mut total = 0;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        total += n;
    }
    let r = t.elapsed();
    check_eq!(total, size);
    drop(f);
    // 4 KiB calls.
    let f = File::open("/data/bench/seq").unwrap();
    let mut small = [0u8; 4096];
    let t = Instant::now();
    for _ in 0..4096 {
        f.read_exact(&mut small).unwrap();
    }
    let r4k = t.elapsed();
    drop(f);
    fs::remove_file("/data/bench/seq").unwrap();
    fs::sync().unwrap();
    // 1000 small files: create + write + close.
    let t = Instant::now();
    for i in 0..1000 {
        let f = File::create_new(&format!("{d}/s{i}")).unwrap();
        f.write_all(&buf[..100 + i % 3000]).unwrap();
    }
    let small_files = t.elapsed();
    let t = Instant::now();
    fs::sync().unwrap();
    let sync_many = t.elapsed();
    // Sync latency after a small change (median of 21).
    let mut lat = Vec::new();
    for i in 0..21 {
        fs::write(&format!("{d}/s{i}"), b"x").unwrap();
        let t = Instant::now();
        fs::sync().unwrap();
        lat.push(t.elapsed().as_micros());
    }
    lat.sort();
    let t = Instant::now();
    for i in 0..1000 {
        fs::remove_file(&format!("{d}/s{i}")).unwrap();
    }
    let del = t.elapsed();
    fs::remove_dir(d).unwrap();
    fs::sync().unwrap();
    let mibs = |d: Duration| (size as u128 * 1_000_000 / d.as_micros().max(1)) >> 20;
    println!(
        "FSBENCH seq-write-64MiB {} MiB/s ({} MiB/s before the final sync), seq-read {} MiB/s, \
         4KiB-reads {} MiB/s",
        mibs(w),
        mibs(w_buffered),
        mibs(r),
        ((16u128 << 20) * 1_000_000 / r4k.as_micros().max(1)) >> 20
    );
    println!(
        "FSBENCH 1000-small-files create+write+close {} ms ({} us/file), then sync {} ms, \
         delete-all {} ms",
        small_files.as_millis(),
        small_files.as_micros() / 1000,
        sync_many.as_millis(),
        del.as_millis()
    );
    println!(
        "FSBENCH sync-after-small-change median {} us (min {} us, max {} us)",
        lat[10], lat[0], lat[20]
    );
}
