//! `cargo xtask fstest`: host-driven tests of the persistent filesystem, on scratch images
//! under `target/vibeos/` (never the user's `disk.img`). The guest side is the `manual::*`
//! phases of `/bin/tests` (`user/tests/src/t_persist.rs`), started with `utest=<phase>`.
//!
//! * **persist**: boot 1 writes a known tree, syncs, writes one more file and powers off
//!   cleanly (the power-off sync must commit it); host `fsck` + a host-side read of the
//!   image; boot 2 (default disk selection, no `data=`) verifies everything.
//! * **foreign**: a disk with foreign bytes, a vibe-fs volume with both superblocks damaged,
//!   and no disk at all: the system boots without `/data` and the images are untouched.
//! * **powercut**: `--iterations` times: boot a write-heavy workload, `SIGKILL` QEMU after a
//!   random delay, host `fsck` (must be clean), boot a verifier that checks the disk holds a
//!   consistent state at least as new as the last sync the guest reported before the kill.
//!   The image carries over between iterations (it ages; orphans get reclaimed).
//! * **bench** (`--bench`, not in the default set): throughput and latency numbers.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::qemu::{Accel, Display, Drive};

const USAGE: &str = "\
usage: cargo xtask fstest [--iterations N] [--only persist|foreign|powercut|klogdump|bench] [--bench]
                          [--verbose] [common options: --release --tcg --smp N ...]
";

struct Run {
    lines: Vec<String>,
    verdict: Option<bool>,
    exited: bool,
    killed_after: Option<Duration>,
}

impl Run {
    fn has(&self, s: &str) -> bool {
        self.lines.iter().any(|l| l.contains(s))
    }
    fn dump(&self) {
        for l in &self.lines {
            eprintln!("  | {l}");
        }
    }
}

/// What the line callback wants.
enum Act {
    Go,
    /// Kill QEMU (SIGKILL) after this delay.
    KillIn(Duration),
}

struct Ctx {
    o: crate::Opts,
    kernel: PathBuf,
    verbose: bool,
    dir: PathBuf,
}

impl Ctx {
    fn img(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Boots with `append` and `drives`, feeding serial lines to `on_line`.
    fn boot(
        &self,
        append: &str,
        drives: Vec<Drive>,
        timeout: Duration,
        mut on_line: impl FnMut(&str) -> Act,
    ) -> Result<Run, String> {
        let mut cfg = crate::qemu_config(&self.o, self.kernel.clone(), Display::Headless, append);
        cfg.drives = drives;
        let mut child = cfg
            .command()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
        let out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).split(b'\n').map_while(Result::ok) {
                let s = String::from_utf8_lossy(&l).trim_end_matches('\r').to_string();
                if tx.send(s).is_err() {
                    break;
                }
            }
        });
        let start = Instant::now();
        let deadline = start + timeout;
        let mut kill_at: Option<Instant> = None;
        let mut run = Run {
            lines: Vec::new(),
            verdict: None,
            exited: false,
            killed_after: None,
        };
        loop {
            let now = Instant::now();
            let until = kill_at.map_or(deadline, |k| k.min(deadline));
            if now >= until {
                break;
            }
            match rx.recv_timeout(until - now) {
                Ok(line) => {
                    if self.verbose {
                        eprintln!("  | {line}");
                    }
                    if line.contains("VIBEOS-TEST: PASS") {
                        run.verdict.get_or_insert(true);
                    } else if line.contains("VIBEOS-TEST: FAIL") || line.contains("VIBEOS-PANIC") {
                        run.verdict = Some(false);
                    }
                    if let Act::KillIn(d) = on_line(&line) {
                        kill_at.get_or_insert(Instant::now() + d);
                    }
                    run.lines.push(line);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    run.exited = true;
                    break;
                }
            }
        }
        if run.exited {
            let _ = child.wait();
        } else if kill_at.is_some_and(|k| Instant::now() >= k) {
            let _ = child.kill(); // SIGKILL: no flush, no shutdown
            let _ = child.wait();
            run.killed_after = Some(start.elapsed());
        } else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("timeout after {}s", timeout.as_secs()));
        }
        Ok(run)
    }

    /// A boot that must end with a PASS verdict and a clean power off.
    fn boot_pass(&self, what: &str, append: &str, drives: Vec<Drive>) -> Result<Run, String> {
        let r = self.boot(append, drives, self.timeout(120), |_| Act::Go)?;
        if r.verdict != Some(true) || !r.exited {
            r.dump();
            return Err(format!("{what}: failed (verdict {:?}, exited {})", r.verdict, r.exited));
        }
        Ok(r)
    }

    fn timeout(&self, secs: u64) -> Duration {
        let scale = if self.o.tcg { 4 } else { 1 };
        Duration::from_secs(self.o.timeout.unwrap_or(secs) * scale)
    }

    fn tcg(&self) -> bool {
        self.o.tcg || Accel::detect() == Accel::Tcg
    }
}

fn blank(path: &Path, mib: u64) -> Result<Drive, String> {
    let f = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    f.set_len(mib << 20).map_err(|e| e.to_string())?;
    Ok(drive(path))
}

fn drive(path: &Path) -> Drive {
    Drive {
        path: path.to_path_buf(),
        read_only: false,
    }
}

/// Host-side full check of an image (read-only).
fn fsck(path: &Path) -> Result<String, String> {
    let mut fs = vibe_fs::host::open_image(path, true)?;
    let r = fs.fsck().map_err(|e| format!("fsck: {e}"))?;
    if !r.is_clean() {
        for e in &r.errors {
            eprintln!("  fsck: {e}");
        }
        return Err(format!("{}: fsck found {} errors", path.display(), r.errors.len()));
    }
    Ok(format!(
        "{} files, {} dirs, {} orphans, {}/{} blocks used",
        r.files, r.dirs, r.orphans, r.used_blocks, r.total_blocks
    ))
}

fn file_hash(path: &Path) -> Result<u64, String> {
    let d = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(d.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3)))
}

fn persist(c: &Ctx) -> Result<(), String> {
    eprintln!("fstest: persist");
    let img = c.img("fstest-persist.img");
    blank(&img, 128)?;
    let r = c.boot_pass("persist write", "utest=manual::persist_write data=vda", vec![drive(&img)])?;
    if !r.has("PERSIST-WRITTEN") || !r.has("(formatted)") {
        r.dump();
        return Err("persist write: missing markers".into());
    }
    eprintln!("  boot 1 wrote the tree and powered off; host fsck: {}", fsck(&img)?);
    // The host library reads what the guest wrote (including the file only the power-off
    // sync committed).
    let mut fs = vibe_fs::host::open_image(&img, true)?;
    let d = fs.read_file("/persist/at-poweroff").map_err(|e| format!("host read: {e}"))?;
    if d != b"committed by the power-off sync" {
        return Err("host read: wrong contents".into());
    }
    let big = fs.resolve("/persist/files/f10").and_then(|i| fs.stat(i));
    if big.map(|s| s.size) != Ok(3 << 20) {
        return Err(format!("host stat: {big:?}"));
    }
    drop(fs);
    let r = c.boot_pass("persist verify", "utest=manual::persist_verify", vec![drive(&img)])?;
    if !r.has("PERSIST-OK") || r.has("(formatted)") {
        r.dump();
        return Err("persist verify: missing marker or reformatted".into());
    }
    eprintln!("  boot 2 (default disk selection) verified everything; fsck: {}", fsck(&img)?);
    Ok(())
}

fn foreign(c: &Ctx) -> Result<(), String> {
    eprintln!("fstest: foreign / damaged / no disk");
    // Foreign bytes.
    let img = c.img("fstest-foreign.img");
    let data: Vec<u8> = (0..8u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 | 1).collect();
    std::fs::write(&img, &data).map_err(|e| e.to_string())?;
    let before = file_hash(&img)?;
    let r = c.boot_pass("foreign disk", "utest=manual::nodata", vec![drive(&img)])?;
    if !r.has("NODATA-OK") || !r.has("not a vibe-fs volume, left untouched") {
        r.dump();
        return Err("foreign disk: missing markers".into());
    }
    if file_hash(&img)? != before {
        return Err("foreign disk was modified".into());
    }
    eprintln!("  foreign disk: not mounted, untouched");
    // A vibe-fs volume whose superblocks are both damaged (magic intact).
    let img = c.img("fstest-damaged.img");
    let fs = vibe_fs::host::create_image(&img, 16 << 20)?;
    fs.unmount().map_err(|e| e.to_string())?;
    let mut d = std::fs::read(&img).map_err(|e| e.to_string())?;
    d[64] ^= 0x55;
    d[4096 + 64] ^= 0x55;
    std::fs::write(&img, &d).map_err(|e| e.to_string())?;
    let before = file_hash(&img)?;
    let r = c.boot_pass("damaged volume", "utest=manual::nodata", vec![drive(&img)])?;
    if !r.has("NODATA-OK") || !r.has("does not mount") {
        r.dump();
        return Err("damaged volume: missing markers".into());
    }
    if file_hash(&img)? != before {
        return Err("damaged volume was modified".into());
    }
    eprintln!("  damaged volume: refused, untouched");
    let r = c.boot_pass("no disk", "utest=manual::nodata", Vec::new())?;
    if !r.has("NODATA-OK") {
        return Err("no disk: missing marker".into());
    }
    eprintln!("  no disk: boots without /data");
    Ok(())
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn powercut(c: &Ctx, iterations: u32) -> Result<(), String> {
    eprintln!("fstest: powercut x{iterations}");
    let img = c.img("fstest-powercut.img");
    blank(&img, 128)?;
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as u64)
        | 1;
    eprintln!("  seed {seed:#x}");
    let mut rng = Rng(seed);
    let (lo, hi) = if c.tcg() { (300, 6000) } else { (100, 3000) };
    let mut total_rounds = 0u64;
    let mut prev_state = 0u64;
    for i in 0..iterations {
        let delay = Duration::from_millis(lo + rng.next() % (hi - lo));
        let mut last_sync: Option<u64> = None;
        let r = c.boot("utest=manual::powercut data=vda", vec![drive(&img)], c.timeout(60), |l| {
            if let Some(n) = l.strip_prefix("PC-SYNCED ") {
                last_sync = n.trim().parse().ok();
            }
            if l.starts_with("PC-START") {
                Act::KillIn(delay)
            } else {
                Act::Go
            }
        })?;
        if r.verdict.is_some() || r.killed_after.is_none() {
            r.dump();
            return Err(format!("iteration {i}: workload ended by itself ({:?})", r.verdict));
        }
        let report = fsck(&img).map_err(|e| format!("iteration {i}: {e}"))?;
        let mut state: Option<u64> = None;
        let v = c.boot("utest=manual::pcverify data=vda", vec![drive(&img)], c.timeout(60), |l| {
            if let Some(n) = l.strip_prefix("PC-STATE ") {
                state = n.trim().parse().ok();
            }
            Act::Go
        })?;
        if v.verdict != Some(true) || !v.exited {
            v.dump();
            return Err(format!("iteration {i}: verification failed"));
        }
        let state = state.ok_or("no PC-STATE")?;
        if last_sync.is_some_and(|s| state < s) || state < prev_state {
            return Err(format!(
                "iteration {i}: disk state {state} older than the last sync {last_sync:?} / \
                 previous state {prev_state}"
            ));
        }
        total_rounds += state - prev_state;
        prev_state = state;
        eprintln!(
            "  {:>3}: killed after {:>5} ms, last reported sync {:>5}, disk state {:>5}, fsck clean ({})",
            i,
            r.killed_after.unwrap().as_millis(),
            last_sync.map_or("-".into(), |s| s.to_string()),
            state,
            report
        );
    }
    eprintln!("  {iterations} power cuts, {total_rounds} rounds committed in total: all consistent");
    Ok(())
}

fn klogdump(c: &Ctx) -> Result<(), String> {
    eprintln!("fstest: klogdump");
    let img = c.img("fstest-klogdump.img");
    blank(&img, 32)?;
    let r = c.boot_pass(
        "klogdump",
        "utest=manual::klogdump_verify klogdump=1 data=vda",
        vec![drive(&img)],
    )?;
    if !r.has("KLOGDUMP-OK") || !r.has("klogdump: writing kernel log") {
        r.dump();
        return Err("klogdump: missing markers".into());
    }
    let fsck_report = fsck(&img)?;
    let mut fs = vibe_fs::host::open_image(&img, true)?;
    let raw = fs
        .read_file("/dmesg.log")
        .map_err(|e| format!("host read /dmesg.log: {e}"))?;
    let max = 64 * 1024 + 256;
    if raw.is_empty() || raw.len() > max {
        return Err(format!("host /dmesg.log unexpected length: {}", raw.len()));
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|e| format!("host /dmesg.log invalid utf-8: {e}"))?;
    for needle in [
        "vibeOS:",
        "init: boot complete",
        "[klog] overwritten_lines=",
    ] {
        if !text.contains(needle) {
            return Err(format!("host /dmesg.log missing {needle:?}"));
        }
    }
    eprintln!(
        "  klogdump verified ({} bytes on disk, host fsck: {fsck_report})",
        raw.len()
    );
    Ok(())
}

fn bench(c: &Ctx) -> Result<(), String> {
    eprintln!("fstest: bench");
    let img = c.img("fstest-bench.img");
    blank(&img, 256)?;
    let r = c.boot_pass("bench", "utest=manual::fsbench data=vda", vec![drive(&img)])?;
    for l in &r.lines {
        if l.contains("FSBENCH") || l.contains("fs: /data:") || l.contains("boot complete") {
            eprintln!("  {l}");
        }
    }
    // Boot cost of mounting an existing (non-blank) volume.
    let r = c.boot_pass("bench remount", "utest=manual::boot-only data=vda", vec![drive(&img)]);
    if let Ok(r) = r {
        for l in &r.lines {
            if l.contains("fs: /data:") || l.contains("boot complete") {
                eprintln!("  remount: {l}");
            }
        }
    }
    Ok(())
}

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let mut iterations = 20u32;
    let mut only: Option<String> = None;
    let mut want_bench = false;
    let mut verbose = false;
    let mut common = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--iterations" => {
                iterations = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("bad --iterations")?
            }
            "--only" => only = Some(it.next().ok_or("--only needs a value")?.clone()),
            "--bench" => want_bench = true,
            "--verbose" | "-v" => verbose = true,
            "-h" | "--help" => {
                eprint!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            _ => common.push(a.clone()),
        }
    }
    let o = crate::parse(&common)?;
    let kernel = crate::build(&o)?;
    let dir = crate::root().join("target").join("vibeos");
    let c = Ctx {
        o,
        kernel,
        verbose,
        dir,
    };
    let t = Instant::now();
    let run = |name: &str| only.as_deref().is_none_or(|x| x == name);
    if run("persist") {
        persist(&c)?;
    }
    if run("foreign") {
        foreign(&c)?;
    }
    if run("powercut") && iterations > 0 {
        powercut(&c, iterations)?;
    }
    if run("klogdump") {
        klogdump(&c)?;
    }
    if want_bench || only.as_deref() == Some("bench") {
        bench(&c)?;
    }
    eprintln!("xtask: fstest PASSED in {:.1}s", t.elapsed().as_secs_f64());
    Ok(ExitCode::SUCCESS)
}
