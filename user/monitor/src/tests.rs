//! Host tests: `cargo test -p monitor`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::cpu::{CpuSampler, History, MAX_CPUS};
use crate::fmt;
use crate::table::{Col, ProcSample, Table, ThreadSample, Threads, share, state};

const S: u64 = 1_000_000_000;

fn idle(v: &[u64]) -> [u64; MAX_CPUS] {
    let mut a = [0; MAX_CPUS];
    a[..v.len()].copy_from_slice(v);
    a
}

#[test]
fn cpu_load_from_idle_deltas() {
    let mut s = CpuSampler::new(2);
    assert!(s.sample(10 * S, &idle(&[5 * S, 9 * S])).is_none());
    // 1 s later: CPU 0 idle 0.25 s (75 % busy), CPU 1 idle the whole second.
    let l = s.sample(11 * S, &idle(&[5 * S + S / 4, 10 * S])).unwrap();
    assert!((l.per_cpu[0] - 0.75).abs() < 1e-6);
    assert!(l.per_cpu[1].abs() < 1e-6);
    assert!((l.total - 0.375).abs() < 1e-6);
    // Idle time can't exceed the interval (accounting granularity); clamped to 0 % busy.
    let l = s.sample(12 * S, &idle(&[7 * S, 11 * S])).unwrap();
    assert_eq!(l.per_cpu[0], 0.0);
    // No time passed: no load.
    assert!(s.sample(12 * S, &idle(&[7 * S, 11 * S])).is_none());
    s.reset();
    assert!(s.sample(20 * S, &idle(&[0, 0])).is_none());
    assert_eq!(CpuSampler::new(64).cpus(), MAX_CPUS);
}

#[test]
fn history_ring_keeps_the_newest() {
    let mut h = History::new();
    assert!(h.is_empty() && h.last().is_none());
    for i in 0..(History::CAPACITY as u64 + 10) {
        h.push(i * 1000, i as f32);
    }
    assert_eq!(h.len(), History::CAPACITY);
    assert_eq!(h.get(0), Some((10_000, 10.0)));
    assert_eq!(h.last().unwrap().0, (History::CAPACITY as u64 + 9) * 1000);
    assert!(h.iter().zip(h.iter().skip(1)).all(|(a, b)| a.0 < b.0));
    h.clear();
    assert_eq!(h.len(), 0);
}

#[test]
fn formatting() {
    let mut s = String::new();
    fmt::bytes(&mut s, 0);
    assert_eq!(s, "0 B");
    fmt::bytes(&mut s, 1023);
    assert_eq!(s, "1023 B");
    fmt::bytes(&mut s, 1536);
    assert_eq!(s, "1.5 KiB");
    fmt::bytes(&mut s, 512 << 20);
    assert_eq!(s, "512 MiB");
    fmt::bytes(&mut s, 3 * (1 << 30) / 2);
    assert_eq!(s, "1.5 GiB");
    fmt::bytes(&mut s, 99_950 * 1024);
    assert_eq!(s, "97.6 MiB");
    fmt::percent(&mut s, 0.123);
    assert_eq!(s, "12.3 %");
    fmt::percent(&mut s, 0.0);
    assert_eq!(s, "0.0 %");
    fmt::percent(&mut s, 0.0001);
    assert_eq!(s, "<0.1 %");
    fmt::percent(&mut s, 1.0);
    assert_eq!(s, "100.0 %");
    fmt::percent0(&mut s, 0.456);
    assert_eq!(s, "46 %");
    fmt::duration(&mut s, 45 * S);
    assert_eq!(s, "45 s");
    fmt::duration(&mut s, 187 * S);
    assert_eq!(s, "3 min 07 s");
    fmt::duration(&mut s, 7500 * S);
    assert_eq!(s, "2 h 05 min");
    fmt::duration(&mut s, 2 * 86_400 * S + 3 * 3600 * S);
    assert_eq!(s, "2 d 3 h");
    fmt::cpu_time(&mut s, 420_000_000);
    assert_eq!(s, "0.42 s");
    fmt::cpu_time(&mut s, 12_345_000_000);
    assert_eq!(s, "12.3 s");
    fmt::cpu_time(&mut s, 245 * S);
    assert_eq!(s, "4 min 05 s");
    let (mut cell, mut scratch) = (String::from("x"), String::new());
    assert!(!fmt::set_if_changed(&mut cell, &mut scratch, |s| s.push('x')));
    assert!(fmt::set_if_changed(&mut cell, &mut scratch, |s| s.push('y')));
    assert_eq!(cell, "y");
}

fn p(pid: u64, name: &'static str, cpu_ms: u64, mem: u64) -> ProcSample<'static> {
    ProcSample {
        pid,
        parent: 1,
        name,
        state: state::BLOCKED,
        threads: 1,
        cpu_ns: cpu_ms * 1_000_000,
        mem,
        handles: 3,
        start_ns: pid * 1000,
    }
}

fn names(t: &Table) -> Vec<&str> {
    t.lines().iter().map(|l| l.cells[0].as_str()).collect()
}

#[test]
fn cpu_share_is_of_the_whole_machine() {
    assert_eq!(share(S, S, 1), 1.0);
    assert_eq!(share(S, S, 4), 0.25);
    assert_eq!(share(2 * S, S, 4), 0.5); // two threads on two of four CPUs
    assert_eq!(share(5 * S, S, 1), 1.0); // clamped
    assert_eq!(share(1, 0, 1), 0.0);
}

#[test]
fn table_cpu_sort_filter_and_minimal_changes() {
    let mut t = Table::new();
    let mut ch = Vec::new();
    t.update(
        [
            p(1, "init", 10, 100),
            p(2, "compositor", 50, 4000),
            p(3, "sh", 0, 50),
        ]
        .into_iter(),
        10 * S,
        2,
    );
    t.refresh(&mut ch);
    assert_eq!(ch, [0, 1, 2]); // everything is new
    // First sample: no shares yet, so CPU ties -> pid order.
    assert_eq!(names(&t), ["init", "compositor", "sh"]);
    // 1 s later on 2 CPUs: compositor used 500 ms (25 %), init 10 ms (0.5 %).
    t.update(
        [
            p(1, "init", 20, 100),
            p(2, "compositor", 550, 4000),
            p(3, "sh", 0, 50),
        ]
        .into_iter(),
        11 * S,
        2,
    );
    ch.clear();
    t.refresh(&mut ch);
    assert_eq!(names(&t), ["compositor", "init", "sh"]);
    assert_eq!(t.lines()[0].cells[3], "25.0 %");
    assert_eq!(t.lines()[1].cells[3], "0.5 %");
    assert_eq!(ch, [0, 1]); // sh's row is unchanged
    assert!((t.find(2).unwrap().cpu - 0.25).abs() < 1e-6);
    // Same values again: compositor idle now -> only rows whose text changed.
    t.update(
        [
            p(1, "init", 20, 100),
            p(2, "compositor", 550, 4000),
            p(3, "sh", 0, 50),
        ]
        .into_iter(),
        12 * S,
        2,
    );
    ch.clear();
    t.refresh(&mut ch);
    assert_eq!(names(&t), ["init", "compositor", "sh"]);
    assert_eq!(ch, [0, 1]);
    ch.clear();
    t.refresh(&mut ch);
    assert!(ch.is_empty(), "a refresh without new data changes nothing");
    // Header clicks: name ascending, then descending.
    t.click_column(Col::Name);
    t.refresh(&mut ch);
    assert_eq!(names(&t), ["compositor", "init", "sh"]);
    t.click_column(Col::Name);
    t.refresh(&mut ch);
    assert_eq!(names(&t), ["sh", "init", "compositor"]);
    t.click_column(Col::Memory);
    assert_eq!(t.sort(), (Col::Memory, true));
    t.refresh(&mut ch);
    assert_eq!(names(&t), ["compositor", "init", "sh"]);
    t.click_column(Col::Pid);
    t.refresh(&mut ch);
    assert_eq!(
        t.lines().iter().map(|l| l.key).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    // Filter by name (case-insensitive) or pid prefix; selection follows the pid.
    t.set_filter("COMP");
    ch.clear();
    t.refresh(&mut ch);
    assert_eq!(names(&t), ["compositor"]);
    assert_eq!(t.row_of(2), Some(0));
    assert_eq!(t.row_of(1), None);
    t.set_filter("3");
    t.refresh(&mut ch);
    assert_eq!(names(&t), ["sh"]);
    t.set_filter("  ");
    t.refresh(&mut ch);
    assert_eq!(t.lines().len(), 3);
    assert_eq!(t.pid_at(2), Some(3));
}

#[test]
fn new_and_exited_processes() {
    let mut t = Table::new();
    let mut ch = Vec::new();
    t.update([p(1, "init", 10, 1)].into_iter(), 10 * S, 1);
    t.refresh(&mut ch);
    // pid 7 started during the interval (start_ns 7000 < 10 s? no: started before) -> 0.
    let mut late = p(7, "calc", 300, 1);
    late.start_ns = 10 * S + 1;
    let early = p(8, "old", 300, 1);
    t.update([p(1, "init", 10, 1), late, early].into_iter(), 11 * S, 1);
    t.refresh(&mut ch);
    assert!(
        (t.find(7).unwrap().cpu - 0.3).abs() < 1e-6,
        "new process charged its CPU time"
    );
    assert_eq!(t.find(8).unwrap().cpu, 0.0, "unknown history: no guess");
    // pid 7 exits: the table shrinks.
    t.update(
        [p(1, "init", 10, 1), p(8, "old", 300, 1)].into_iter(),
        12 * S,
        1,
    );
    t.refresh(&mut ch);
    assert_eq!(t.lines().len(), 2);
    assert!(t.find(7).is_none());
}

#[test]
fn threads_of_one_process() {
    let mut th = Threads::default();
    let mut ch = Vec::new();
    let a = |ms: u64| ThreadSample {
        tid: 10,
        name: "main",
        state: state::RUNNING,
        cpu: 0,
        cpu_ns: ms * 1_000_000,
    };
    let b = |ms: u64| ThreadSample {
        tid: 11,
        name: "",
        state: state::BLOCKED,
        cpu: 1,
        cpu_ns: ms * 1_000_000,
    };
    th.update(5, [a(100), b(0)].into_iter(), 10 * S, 1, &mut ch);
    assert_eq!(ch, [0, 1]);
    assert_eq!(th.lines()[1].cells[0], "thread");
    ch.clear();
    th.update(5, [a(600), b(0)].into_iter(), 11 * S, 1, &mut ch);
    assert_eq!(ch, [0]);
    assert_eq!(th.lines()[0].cells[2], "50.0 %");
    assert_eq!(th.lines()[0].cells[3], "0.60 s");
    // Another process: history restarts.
    ch.clear();
    th.update(6, [b(5)].into_iter(), 12 * S, 1, &mut ch);
    assert_eq!(th.lines().len(), 1);
    assert_eq!(th.lines()[0].cells[2], "0.0 %");
}

#[test]
fn graph_paints_line_fill_and_gaps() {
    use crate::graph::{Painter, Style};
    use vibe_gfx::{GlyphCache, Rect, Surface};
    let f = |b: &'static [u8]| vibe_ui::leak_font(b).unwrap();
    let fonts = vibe_ui::Fonts {
        ui: f(include_bytes!("../../../assets/fonts/Lato-Regular.ttf")),
        light: f(include_bytes!("../../../assets/fonts/Lato-Light.ttf")),
        mono: f(include_bytes!(
            "../../../assets/fonts/SourceCodePro-Regular.ttf"
        )),
    };
    for theme in [vibe_ui::Theme::light(fonts), vibe_ui::Theme::dark(fonts)] {
        let mut h = History::new();
        // 0..60 s at 50 %, a pause, then 90..120 s at 100 %.
        for s in 0..=60 {
            h.push(s * 1000, 0.5);
        }
        for s in 90..=120 {
            h.push(s * 1000, 1.0);
        }
        let mut surf = Surface::new(240, 100);
        let mut glyphs = GlyphCache::new(64 * 1024);
        let style = Style {
            color: theme.colors.accent,
            line: 2.0,
            grid: false,
            grid_ms: 0,
            top_label: Some("100 %"),
            span_ms: 120_000,
            max_gap_ms: 2500,
            max: 1.0,
        };
        let mut p = Painter::new();
        let r = Rect::new(0, 0, 240, 100);
        p.paint(
            &mut surf.canvas(),
            &mut glyphs,
            &theme,
            r,
            &h,
            120_000,
            &style,
        );
        let bg = theme.colors.surface.0;
        let px = |surf: &Surface, x: i32, y: i32| surf.pixel(x, y).unwrap();
        // The 50 % line crosses x=60 (30 s) near y=50; above is background, below is fill.
        let line_y = (0..100).find(|&y| px(&surf, 60, y) != bg).unwrap();
        assert!((47..=52).contains(&line_y), "line at {line_y}");
        assert_eq!(px(&surf, 60, 30), bg);
        assert_ne!(px(&surf, 60, 80), bg, "gradient under the curve");
        // The gap (60..90 s -> x 120..180) is empty.
        assert!((10..100).all(|y| px(&surf, 150, y) == bg));
        // The second segment reaches the top.
        assert_ne!(px(&surf, 220, 2), bg);
        // Nothing drawn left of the first sample when history is short.
        let mut short = History::new();
        short.push(119_000, 0.3);
        short.push(120_000, 0.3);
        p.paint(
            &mut surf.canvas(),
            &mut glyphs,
            &theme,
            r,
            &short,
            120_000,
            &Style {
                top_label: None,
                ..style
            },
        );
        assert!((0..100).all(|y| px(&surf, 100, y) == bg));
    }
}

#[test]
fn network_rates_and_scale() {
    use crate::net::{Rates, peak, scale_for};
    let mut r = Rates::new();
    assert_eq!(r.sample(10 * S, 1000, 500), None);
    // Half a second later: 512 KiB in, 1 KiB out -> per second.
    let (rx, tx) = r
        .sample(10 * S + S / 2, 1000 + 512 * 1024, 500 + 1024)
        .unwrap();
    assert_eq!((rx, tx), (1024.0 * 1024.0, 2048.0));
    // Counters going back (a new interface): no rate, that reading starts afresh.
    assert_eq!(r.sample(11 * S, 0, 0), None);
    assert_eq!(r.sample(12 * S, 10, 0), Some((10.0, 0.0)));
    // No time passed: no rate.
    assert_eq!(r.sample(12 * S, 20, 0), None);
    r.reset();
    assert_eq!(r.sample(13 * S, 99, 99), None);
    // Scale: 1-2-5 steps of KiB/s, MiB/s, GiB/s, never below 1 KiB/s.
    for (p, want) in [
        (0.0, 1024),
        (10.0, 1024),
        (1024.0, 1024),
        (1025.0, 2048),
        (3000.0, 5 * 1024),
        (600.0 * 1024.0, 1 << 20),
        (1.5 * 1048576.0, 2 << 20),
        (300.0 * 1048576.0, 500 << 20),
        (700.0 * 1048576.0, 1 << 30),
    ] {
        assert_eq!(scale_for(p), want, "peak {p}");
    }
    let mut s = String::new();
    for (v, t) in [
        (1024, "1 KiB/s"),
        (500 * 1024, "500 KiB/s"),
        (2 << 20, "2 MiB/s"),
        (1 << 30, "1 GiB/s"),
        (100, "100 B/s"),
    ] {
        fmt::scale(&mut s, v);
        assert_eq!(s, t);
    }
    fmt::rate(&mut s, 1.5 * 1048576.0);
    assert_eq!(s, "1.5 MiB/s");
    fmt::rate(&mut s, -3.0);
    assert_eq!(s, "0 B/s");
    // Peak over the visible window only.
    let mut h = History::new();
    h.push(1_000, 9e9);
    h.push(200_000, 5.0);
    h.push(210_000, 7.0);
    assert_eq!(peak(&h, 220_000, 120_000), 7.0);
    assert_eq!(peak(&History::new(), 0, 1000), 0.0);
}

#[test]
fn network_graph_two_series() {
    use crate::graph::{Painter, Style, network_colors};
    use vibe_gfx::{GlyphCache, Rect, Surface};
    let f = |b: &'static [u8]| vibe_ui::leak_font(b).unwrap();
    let fonts = vibe_ui::Fonts {
        ui: f(include_bytes!("../../../assets/fonts/Lato-Regular.ttf")),
        light: f(include_bytes!("../../../assets/fonts/Lato-Light.ttf")),
        mono: f(include_bytes!(
            "../../../assets/fonts/SourceCodePro-Regular.ttf"
        )),
    };
    let theme = vibe_ui::Theme::light(fonts);
    let (rx_c, tx_c) = network_colors(false);
    let (mut rx, mut tx) = (History::new(), History::new());
    for s in 0..=120u64 {
        rx.push(s * 1000, 600.0 * 1024.0);
        tx.push(s * 1000, 100.0 * 1024.0);
    }
    let mut surf = Surface::new(240, 100);
    let mut glyphs = GlyphCache::new(64 * 1024);
    let st = Style {
        color: rx_c,
        line: 2.0,
        grid: false,
        grid_ms: 0,
        top_label: None,
        span_ms: 120_000,
        max_gap_ms: 2500,
        max: (1 << 20) as f32,
    };
    let r = Rect::new(0, 0, 240, 100);
    let mut p = Painter::new();
    p.paint(
        &mut surf.canvas(),
        &mut glyphs,
        &theme,
        r,
        &rx,
        120_000,
        &st,
    );
    p.line(
        &mut surf.canvas(),
        r,
        &tx,
        120_000,
        &Style { color: tx_c, ..st },
    );
    p.legend(
        &mut surf.canvas(),
        &mut glyphs,
        &theme,
        r,
        "1 MiB/s",
        &[(rx_c, "in"), (tx_c, "out")],
    );
    let bg = theme.colors.surface.0;
    let col = |y: i32| surf.pixel(120, y).unwrap();
    // 600 KiB/s of 1 MiB/s is ~59 % up: the rx line crosses x=120 near y=41; tx near y=90.
    let first = (20..100).find(|&y| col(y) != bg).unwrap();
    assert!((38..=44).contains(&first), "rx line at {first}");
    let near = |c: u32, want: vibe_gfx::Color| {
        let d = |s: u32| ((c >> s) & 0xff) as i32 - ((want.0 >> s) & 0xff) as i32;
        d(16).abs() + d(8).abs() + d(0).abs() < 60
    };
    assert!(
        (86..=94).any(|y| near(col(y), tx_c)),
        "no tx line near y=90"
    );
    // The key draws its swatches at the top left, after the scale.
    assert!((40..160).any(|x| near(surf.pixel(x, 9).unwrap(), rx_c)));
    assert!((40..160).any(|x| near(surf.pixel(x, 9).unwrap(), tx_c)));
}
