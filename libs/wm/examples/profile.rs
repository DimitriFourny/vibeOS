//! Compositor profile: per-scenario frame cost of the engine (`Engine::render` only; client
//! painting and message passing are not timed) at 1280×800@100, 1920×1200@150 and
//! 2560×1600@200, reported as median and spread over repeated rounds.
//!
//! `cargo run -p vibe-wm --example profile --release [-- FILTER] [--rounds N] [--cold]`
//! `cargo run -p vibe-wm --example profile --release -- --loop SCENARIO SCALE SECS` repeats
//! one scenario (for a sampling profiler such as `sample <pid>`).
//!
//! `--cold` evicts the CPU caches (touches 64 MiB) before every timed frame: closer to what an
//! idle desktop sees when the panel ticks every 2 s.

#[path = "../../ui/examples/apps/files.rs"]
mod files;
#[path = "../../ui/examples/common/harness.rs"]
mod harness;
#[path = "../../ui/examples/apps/notes.rs"]
mod notes;
#[path = "../../ui/examples/apps/settings.rs"]
mod settings;
#[path = "common/sim.rs"]
mod sim;

use std::time::Instant;

use sim::*;
use vibe_proto::Button;
use vibe_wm::keymap::evdev::*;
use vibe_wm::{Config, Icon, Size, Status};

struct Opts {
    rounds: usize,
    cold: bool,
    sw: bool,
    /// Sleep this long before every timed frame (what an idle desktop does between ticks).
    idle_ms: u64,
}

/// One timed frame: duration (ns) and damaged area.
#[derive(Clone, Copy)]
struct F {
    ns: u64,
    px: u64,
    /// Instructions retired and cycles (0 where the host cannot count them).
    insn: u64,
    cycles: u64,
}

/// Instructions retired and cycles of this process so far (macOS `proc_pid_rusage`; the
/// same counters `/usr/bin/time -l` prints). Unlike wall time they barely move with host
/// load, and on an AArch64 host they count the same instruction set the guest runs.
#[cfg(target_os = "macos")]
fn counters() -> (u64, u64) {
    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
        fn getpid() -> i32;
    }
    // rusage_info_v4: a 16-byte uuid, then u64 fields; ri_instructions and ri_cycles are
    // fields 29 and 30.
    let mut buf = [0u64; 64];
    // SAFETY: `buf` (512 bytes) is larger than `struct rusage_info_v4` (flavor 4).
    let r = unsafe { proc_pid_rusage(getpid(), 4, buf.as_mut_ptr()) };
    if r != 0 { (0, 0) } else { (buf[2 + 29], buf[2 + 30]) }
}

#[cfg(not(target_os = "macos"))]
fn counters() -> (u64, u64) {
    (0, 0)
}

/// What a `counters()` pair costs by itself (the minimum over a few tries).
fn overhead() -> (u64, u64) {
    use std::sync::OnceLock;
    static O: OnceLock<(u64, u64)> = OnceLock::new();
    *O.get_or_init(|| {
        let mut best = (u64::MAX, u64::MAX);
        for _ in 0..50 {
            let (i0, c0) = counters();
            let t = Instant::now();
            std::hint::black_box(t.elapsed());
            let (i1, c1) = counters();
            best = (best.0.min(i1 - i0), best.1.min(c1 - c0));
        }
        best
    })
}

fn evict() {
    use std::sync::OnceLock;
    static BUF: OnceLock<std::sync::Mutex<Vec<u64>>> = OnceLock::new();
    let m = BUF.get_or_init(|| std::sync::Mutex::new(vec![1; 8 << 20]));
    let mut b = m.lock().unwrap();
    let mut s = 0u64;
    for v in b.iter_mut() {
        *v = v.wrapping_add(1);
        s = s.wrapping_add(*v);
    }
    std::hint::black_box(s);
}

/// Renders the frame if one is due, timing only `Engine::render`; then lets clients run.
fn frame(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    s.eng.tick(s.now);
    if s.eng.frame_due(s.now) {
        if o.cold {
            evict();
        }
        if o.idle_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(o.idle_ms));
        }
        let (i0, c0) = counters();
        let t = Instant::now();
        let d = s.eng.render(s.now, &mut s.fb.canvas());
        let ns = t.elapsed().as_nanos() as u64;
        let (i1, c1) = counters();
        if std::env::var_os("PROFILE_TRACE").is_some() {
            eprintln!("t={} damage {:?}", s.now, d.rects());
        }
        let (oi, oc) = overhead();
        out.push(F { ns, px: d.area(), insn: i1.saturating_sub(i0 + oi), cycles: c1.saturating_sub(c0 + oc) });
    }
    s.pump();
}

fn step(s: &mut Sim, o: &Opts, out: &mut Vec<F>, ms: u64) {
    s.now += ms;
    s.pump();
    frame(s, o, out);
}

/// Lets `ms` pass in 8 ms steps (animations run, clients repaint), timing every frame.
fn run_for(s: &mut Sim, o: &Opts, out: &mut Vec<F>, ms: u64) {
    let end = s.now + ms;
    while s.now < end {
        step(s, o, out, 8);
    }
}

fn desktop(w: i32, h: i32, scale: u16, sw: bool) -> Sim {
    let mut s = Sim::new(Config {
        screen: Size::new(w, h),
        scale,
        software_cursor: sw,
        apps: demo_apps(),
        ..Config::default()
    });
    let k = |v: i32| v * scale as i32 / 100;
    s.spawn_ui(Icon::Settings, (k(760), k(600)), settings::Settings::new);
    s.spawn_ui(Icon::Folder, (k(900), k(560)), files::Files::new);
    s.spawn_ui(Icon::Note, (k(780), k(520)), notes::Notes::new);
    s.spawn(Box::new(Term::new()), 0);
    s.spawn(Box::new(Painter::new(k(500), k(360), 0x3A6EA5)), 0);
    s.settle();
    s.advance(500);
    s.settle();
    s
}

type Scenario = fn(&mut Sim, &Opts, &mut Vec<F>);

fn sc_status(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let cpu = if s.eng.stats().frames.is_multiple_of(2) {
        37
    } else {
        12
    };
    s.eng.set_status(Status {
        cpu,
        mem_used: 310,
        mem_total: 1024,
    });
    step(s, o, out, 2000);
}

fn sc_clock(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    s.now += 60_000;
    s.eng
        .set_wall_clock(s.now, Some(1_764_000_000_000 + s.now as i64));
    s.pump();
    frame(s, o, out);
}

fn sc_pointer(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    // Over the wallpaper strip above the panel, then across a window and back.
    let sz = s.eng.screen_size();
    let y = sz.h - sz.h / 8;
    for k in 0..30 {
        s.eng
            .pointer_motion(s.now, 20 + k * sz.w / 32, y - k * sz.h / 40);
        step(s, o, out, 16);
    }
}

fn sc_drag(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let wi = s.window(1);
    let (x0, y0) = (
        wi.frame.x + wi.frame.w / 3,
        wi.frame.y + s.eng.scale().px(18),
    );
    s.eng.pointer_motion(s.now, x0, y0);
    step(s, o, out, 16);
    s.eng.pointer_button(s.now, Button::Left, true);
    step(s, o, out, 16);
    out.clear();
    for k in 1..=30 {
        let dx = if k <= 15 { k * 9 } else { (30 - k) * 9 };
        s.eng.pointer_motion(s.now, x0 + dx, y0 + dx / 3);
        step(s, o, out, 16);
    }
    s.eng.pointer_button(s.now, Button::Left, false);
    let mut tail = Vec::new();
    step(s, o, &mut tail, 16);
    run_for(s, o, &mut tail, 300);
}

fn sc_resize(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let wi = s.window(0);
    let (x0, y0) = (wi.frame.right() - 2, wi.frame.bottom() - 2);
    s.eng.pointer_motion(s.now, x0, y0);
    step(s, o, out, 16);
    s.eng.pointer_button(s.now, Button::Left, true);
    step(s, o, out, 16);
    out.clear();
    for k in 1..=20 {
        let d = if k <= 10 { k * 8 } else { (20 - k) * 8 };
        s.eng.pointer_motion(s.now, x0 + d, y0 + d);
        step(s, o, out, 16);
        step(s, o, out, 16);
    }
    s.eng.pointer_button(s.now, Button::Left, false);
    let mut tail = Vec::new();
    run_for(s, o, &mut tail, 400);
}

/// Double-click the title of the focused window: maximize animation, then restore.
fn sc_maximize(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let n = s.clients.len() - 1;
    let wi = s.window(n);
    let (x, y) = (
        wi.frame.x + wi.frame.w / 3,
        wi.frame.y + s.eng.scale().px(18),
    );
    for _ in 0..2 {
        s.eng.pointer_motion(s.now, x, y);
        for _ in 0..2 {
            s.eng.pointer_button(s.now, Button::Left, true);
            s.now += 30;
            s.eng.pointer_button(s.now, Button::Left, false);
            s.now += 30;
        }
        s.pump();
        run_for(s, o, out, 500);
        let wi = s.window(n);
        s.eng.pointer_motion(
            s.now,
            wi.frame.x + wi.frame.w / 3,
            wi.frame.y + s.eng.scale().px(18),
        );
    }
}

/// Opens a new window (map animation), then closes it (close animation).
fn sc_open_close(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let k = s.eng.scale().percent() as i32;
    let i = s.spawn(
        Box::new(Painter::new(640 * k / 100, 420 * k / 100, 0x5A8E35)),
        0,
    );
    run_for(s, o, out, 500);
    let id = s.clients[i].id;
    s.clients[i].alive = false;
    s.clients[i].outbox.clear();
    s.eng.client_disconnected(s.now, id);
    s.pump();
    run_for(s, o, out, 500);
    s.clients.remove(i);
}

fn sc_launcher(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    for _ in 0..2 {
        s.eng.key(s.now, KEY_LEFTMETA, true);
        s.now += 20;
        s.eng.key(s.now, KEY_LEFTMETA, false);
        s.pump();
        run_for(s, o, out, 300);
    }
}

fn sc_switcher(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    s.eng.key(s.now, KEY_LEFTALT, true);
    s.eng.key(s.now, KEY_TAB, true);
    s.eng.key(s.now, KEY_TAB, false);
    run_for(s, o, out, 200);
    s.eng.key(s.now, KEY_TAB, true);
    s.eng.key(s.now, KEY_TAB, false);
    run_for(s, o, out, 100);
    s.eng.key(s.now, KEY_LEFTALT, false);
    run_for(s, o, out, 300);
}

/// Typing in the terminal (focus it first): one text row per key.
fn sc_type(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let t = 3;
    if s.eng.focused().map(|f| f.0) != Some(s.clients[t].id) {
        s.activate(t);
        s.settle();
    }
    for ch in "hello".chars() {
        let (code, _) = us_code(ch).unwrap();
        s.eng.key(s.now, code, true);
        s.now += 10;
        s.eng.key(s.now, code, false);
        s.pump();
        step(s, o, out, 16);
        step(s, o, out, 16);
    }
    s.eng.key(s.now, 14, true); // backspace ×5
    for _ in 0..5 {
        s.now += 33;
        s.eng.tick(s.now);
        s.pump();
        frame(s, o, out);
    }
    s.eng.key(s.now, 14, false);
    run_for(s, o, out, 100);
}

/// Scrolling the file manager's list with the wheel.
fn sc_scroll(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let f = 1;
    if s.eng.focused().map(|x| x.0) != Some(s.clients[f].id) {
        s.activate(f);
        s.settle();
    }
    let wi = s.window(f);
    let (x, y) = (
        wi.content.x + wi.content.w / 2,
        wi.content.y + wi.content.h / 2,
    );
    s.eng.pointer_motion(s.now, x, y);
    step(s, o, out, 16);
    out.clear();
    for k in 0..12 {
        s.eng.pointer_scroll(s.now, 0, if k < 6 { -48 } else { 48 });
        s.pump();
        step(s, o, out, 16);
        step(s, o, out, 16);
    }
}

/// The painter repaints its whole window each frame.
fn sc_full_commit(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    let p = 4;
    if s.eng.focused().map(|x| x.0) != Some(s.clients[p].id) {
        s.activate(p);
        s.settle();
    }
    for _ in 0..10 {
        let (w, h) = s.clients[p].configured.unwrap();
        s.clients[p].app.resize(w, h, s.now); // forces a full repaint at the same size
        s.pump();
        step(s, o, out, 16);
    }
}

fn sc_full_frame(s: &mut Sim, o: &Opts, out: &mut Vec<F>) {
    s.eng.damage_all();
    step(s, o, out, 16);
}

const SCENARIOS: &[(&str, Scenario)] = &[
    ("panel-status", sc_status),
    ("panel-clock", sc_clock),
    ("pointer", sc_pointer),
    ("drag", sc_drag),
    ("resize", sc_resize),
    ("maximize", sc_maximize),
    ("open-close", sc_open_close),
    ("launcher", sc_launcher),
    ("switcher", sc_switcher),
    ("type", sc_type),
    ("scroll", sc_scroll),
    ("full-commit", sc_full_commit),
    ("full-frame", sc_full_frame),
];

const CONFIGS: &[(i32, i32, u16)] = &[(1280, 800, 100), (1920, 1200, 150), (2560, 1600, 200)];

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if v.is_empty() { 0.0 } else { v[v.len() / 2] }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut o = Opts {
        rounds: 9,
        cold: false,
        sw: false,
        idle_ms: 0,
    };
    let mut filter = Vec::new();
    let mut lp: Option<(String, u16, f64)> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--rounds" => o.rounds = it.next().and_then(|v| v.parse().ok()).unwrap_or(9),
            "--cold" => o.cold = true,
            "--sw" => o.sw = true,
            "--idle" => o.idle_ms = it.next().and_then(|v| v.parse().ok()).unwrap_or(2000),
            "--loop" => {
                let n = it.next().cloned().unwrap_or_default();
                let sc = it.next().and_then(|v| v.parse().ok()).unwrap_or(100);
                let secs = it.next().and_then(|v| v.parse().ok()).unwrap_or(5.0);
                lp = Some((n, sc, secs));
            }
            f => filter.push(f.to_string()),
        }
    }
    if let Some((name, scale, secs)) = lp {
        let &(w, h, _) = CONFIGS.iter().find(|c| c.2 == scale).unwrap_or(&CONFIGS[0]);
        if name == "engine-new" {
            let t = Instant::now();
            let mut n = 0;
            while t.elapsed().as_secs_f64() < secs {
                let cfg = Config { screen: Size::new(w, h), scale, ..Config::default() };
                std::hint::black_box(vibe_wm::Engine::new(cfg, fonts()));
                n += 1;
            }
            println!("{name}: {n} rounds");
            return;
        }
        let f = SCENARIOS.iter().find(|s| s.0 == name).expect("scenario").1;
        let mut s = desktop(w, h, scale, o.sw);
        let t = Instant::now();
        let mut out = Vec::new();
        let mut n = 0;
        while t.elapsed().as_secs_f64() < secs {
            out.clear();
            f(&mut s, &o, &mut out);
            n += 1;
        }
        println!("{name}: {n} rounds");
        return;
    }
    println!(
        "{:<12} {:>9} {:>6} {:>10} {:>9} {:>9} {:>8} {:>9} {:>6} {:>5}   (engine render per frame; median over {} rounds{}{})",
        "scenario",
        "screen",
        "frames",
        "px/frame",
        "med µs",
        "spread",
        "ns/px",
        "Kinsn",
        "insn/px",
        "IPC",
        o.rounds,
        if o.cold { ", cold caches" } else { "" },
        if o.sw { ", software cursor" } else { "" }
    );
    for &(w, h, scale) in CONFIGS {
        if !filter.is_empty()
            && !filter.iter().any(|f| f.parse::<u16>().ok() == Some(scale))
            && filter.iter().any(|f| f.parse::<u16>().is_ok())
        {
            continue;
        }
        // Boot path: engine setup and the first (full) frame.
        let mut setup = Vec::new();
        let mut first = Vec::new();
        let (mut setup_i, mut first_i) = (Vec::new(), Vec::new());
        for _ in 0..o.rounds.min(5) {
            let (i0, _) = counters();
            let t = Instant::now();
            let mut e = vibe_wm::Engine::new(
                Config {
                    screen: Size::new(w, h),
                    scale,
                    apps: demo_apps(),
                    ..Config::default()
                },
                fonts(),
            );
            setup.push(t.elapsed().as_secs_f64() * 1e6);
            let (i1, _) = counters();
            setup_i.push(i1.saturating_sub(i0) as f64);
            let mut fb = vibe_gfx::Surface::new(w, h);
            let (i0, _) = counters();
            let t = Instant::now();
            e.render(0, &mut fb.canvas());
            first.push(t.elapsed().as_secs_f64() * 1e6);
            let (i1, _) = counters();
            first_i.push(i1.saturating_sub(i0) as f64);
        }
        let (smin, smax) = (
            setup.iter().cloned().fold(f64::MAX, f64::min),
            setup.iter().cloned().fold(0.0, f64::max),
        );
        let (fmin, fmax) = (
            first.iter().cloned().fold(f64::MAX, f64::min),
            first.iter().cloned().fold(0.0, f64::max),
        );
        let sc = format!("{w}x{h}@{scale}");
        println!(
            "{:<12} {:>9} {:>6} {:>10} {:>9.0} {:>4.0}-{:<4.0} {:>8} {:>9.1}",
            "engine-new",
            sc,
            1,
            "-",
            median(&mut setup),
            smin,
            smax,
            "",
            median(&mut setup_i) / 1e3
        );
        println!(
            "{:<12} {:>9} {:>6} {:>10} {:>9.0} {:>4.0}-{:<4.0} {:>8.2} {:>9.1}",
            "first-frame",
            sc,
            1,
            w * h,
            median(&mut first),
            fmin,
            fmax,
            median(&mut first) * 1e3 / (w * h) as f64,
            median(&mut first_i) / 1e3
        );
        for &(name, f) in SCENARIOS {
            let names: Vec<&String> = filter
                .iter()
                .filter(|f| f.parse::<u16>().is_err())
                .collect();
            if !names.is_empty() && !names.iter().any(|n| name.starts_with(n.as_str())) {
                continue;
            }
            let mut s = desktop(w, h, scale, o.sw);
            let mut out = Vec::new();
            f(&mut s, &o, &mut out); // warm-up
            let mut per_round = Vec::new();
            let (mut insn, mut cyc) = (Vec::new(), Vec::new());
            let (mut frames, mut px) = (0usize, 0u64);
            for _ in 0..o.rounds {
                out.clear();
                f(&mut s, &o, &mut out);
                let busy: Vec<&F> = out.iter().filter(|x| x.px > 0).collect();
                if busy.is_empty() {
                    per_round.push(0.0);
                    continue;
                }
                frames = busy.len();
                insn.push(busy.iter().map(|x| x.insn).sum::<u64>() as f64 / busy.len() as f64);
                cyc.push(busy.iter().map(|x| x.cycles).sum::<u64>() as f64 / busy.len() as f64);
                px = busy.iter().map(|x| x.px).sum::<u64>() / busy.len() as u64;
                per_round
                    .push(busy.iter().map(|x| x.ns).sum::<u64>() as f64 / busy.len() as f64 / 1e3);
            }
            let (mn, mx) = (
                per_round.iter().cloned().fold(f64::MAX, f64::min),
                per_round.iter().cloned().fold(0.0, f64::max),
            );
            let med = median(&mut per_round);
            let nspx = if px > 0 { med * 1e3 / px as f64 } else { 0.0 };
            let (ki, kc) = (median(&mut insn), median(&mut cyc));
            let ipx = if px > 0 { ki / px as f64 } else { 0.0 };
            let ipc = if kc > 0.0 { ki / kc } else { 0.0 };
            println!(
                "{name:<12} {sc:>9} {frames:>6} {px:>10} {med:>9.1} {mn:>4.0}-{mx:<4.0} {nspx:>8.2} {:>9.1} {ipx:>6.2} {ipc:>5.2}",
                ki / 1e3
            );
        }
    }
}
