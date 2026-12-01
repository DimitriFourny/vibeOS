//! The desktop compositor against hostile clients. The test starts its own `/bin/compositor`
//! (with duplicates of the suite's display and input handles), attacks it through raw
//! protocol channels, and after every attack proves it is still alive and responsive with a
//! well-behaved `vibe_app` client (draw + commit, `FrameDone` within a bound). Finally the
//! compositor's memory must be back near its baseline (buffers released) and it is killed.

use alloc::vec;
use alloc::vec::Vec;

use vibe_app::{Connection, Window, WindowOptions};
use vibe_proto::{Damage, ErrorCode, Event, Request, WindowFlags, WindowKind};
use vibe_rt::abi::rights;
use vibe_rt::channel::Channel;
use vibe_rt::error::Error;
use vibe_rt::process::{Command, Process};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::Vmo;
use vibe_rt::{AsHandle, service};

use crate::{Test, check, check_eq, child};

pub static TESTS: &[Test] = &[Test {
    name: "desktop::hostile_clients",
    f: hostile_clients,
}];

/// A tiny xorshift for reproducible garbage.
struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }
}

fn encode(r: &Request) -> Vec<u8> {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    r.encode(&mut b, &mut h).expect("encode");
    b
}

fn send(ch: &Channel, r: &Request) {
    ch.write_blocking(&encode(r), &mut Vec::new())
        .expect("send");
}

/// A raw client after the handshake.
fn raw_client() -> Channel {
    let ch = service::connect("compositor").expect("connect");
    send(
        &ch,
        &Request::Hello {
            version: vibe_proto::VERSION,
            app_name: "hostile".into(),
            icon: 0,
        },
    );
    let ev = recv(&ch, 2000).expect("welcome");
    check!(matches!(ev, Event::Welcome { .. }), "{:?}", ev);
    ch
}

fn create(ch: &Channel, id: u32, w: u32, h: u32) {
    send(
        ch,
        &Request::CreateWindow {
            window: id,
            kind: WindowKind::Normal,
            parent: 0,
            flags: WindowFlags::RESIZABLE,
            title: "hostile".into(),
            width: w,
            height: h,
            min_width: 1,
            min_height: 1,
            max_width: 0,
            max_height: 0,
        },
    );
}

fn recv(ch: &Channel, ms: u64) -> Option<Event> {
    let (mut b, mut hs) = (Vec::new(), Vec::new());
    ch.recv(
        &mut b,
        &mut hs,
        Some(Instant::after(Duration::from_millis(ms))),
    )
    .ok()?;
    Event::decode(&b, &[]).ok()
}

/// Every event that arrives within `ms`.
fn drain(ch: &Channel, ms: u64) -> Vec<Event> {
    let end = Instant::after(Duration::from_millis(ms));
    let mut v = Vec::new();
    let (mut b, mut hs) = (Vec::new(), Vec::new());
    while ch.recv(&mut b, &mut hs, Some(end)).is_ok() {
        if let Ok(e) = Event::decode(&b, &[]) {
            v.push(e);
        }
    }
    v
}

fn attach(ch: &Channel, id: u32, vmo_bytes: usize, w: u32, h: u32, stride: u32) {
    let v = Vmo::create(vmo_bytes).expect("vmo");
    let r = Request::AttachBuffer {
        window: id,
        buffer: 0,
        width: w,
        height: h,
        stride,
    };
    ch.write_blocking(&encode(&r), &mut vec![v.into_handle()])
        .expect("attach");
}

fn commit(ch: &Channel, id: u32) -> Result<(), Error> {
    let r = Request::Commit {
        window: id,
        damage: Damage::from_rect(vibe_proto::Rect::new(0, 0, 4096, 4096)),
    };
    ch.write(&encode(&r), &mut Vec::new())
}

/// The well-behaved client: draws, commits, and must see its `FrameDone` within `ms`.
struct Probe {
    conn: Connection,
    win: Window,
    n: u32,
}

impl Probe {
    fn new() -> Probe {
        let mut conn = Connection::connect("probe", None).expect("probe connect");
        let win = conn
            .create_window(&WindowOptions::new("probe", 200, 120))
            .expect("probe window");
        let mut p = Probe { conn, win, n: 0 };
        p.check(3000);
        p
    }

    fn check(&mut self, ms: u64) {
        let end = Instant::after(Duration::from_millis(ms));
        let _ = self.win.apply_configure(&mut self.conn);
        // A frame may still be owed from the previous round.
        while self.win.awaiting_frame() && Instant::now() < end {
            while let Ok(Some(e)) = self.conn.poll() {
                self.win.handle(&e);
            }
            let _ = self.conn.wait(Some(end), &mut []);
        }
        let _ = self.win.apply_configure(&mut self.conn);
        check!(self.win.can_draw(), "probe cannot draw");
        self.n += 1;
        let color = 0xFF00_0000 | (self.n * 0x0040_2010);
        if let Some(mut c) = self.win.canvas() {
            c.clear(vibe_gfx::Color(color));
        }
        let s = self.win.size();
        self.win
            .commit(
                &mut self.conn,
                &vibe_gfx::Region::from_rect(vibe_gfx::Rect::new(0, 0, s.w, s.h)),
            )
            .expect("probe commit");
        let frames = self.win.frames();
        while self.win.frames() == frames {
            check!(
                Instant::now() < end,
                "compositor unresponsive: no FrameDone within {} ms (round {})",
                ms,
                self.n
            );
            match self.conn.poll() {
                Ok(Some(e)) => {
                    self.win.handle(&e);
                }
                Ok(None) => {
                    let _ = self.conn.wait(Some(end), &mut []);
                }
                Err(e) => crate::fail(
                    file!(),
                    line!(),
                    format_args!("probe lost the compositor: {:?}", e),
                ),
            }
        }
    }
}

fn mem_of(p: &Process) -> u64 {
    p.info().map_or(0, |i| i.mem_bytes)
}

/// Reads (and drops) events until the compositor closes the channel or `ms` pass.
fn closed_within(ch: &Channel, ms: u64) -> bool {
    let end = Instant::after(Duration::from_millis(ms));
    let (mut b, mut hs) = (Vec::new(), Vec::new());
    loop {
        match ch.recv(&mut b, &mut hs, Some(end)) {
            Ok(()) => continue,
            Err(Error::PEER_CLOSED) => return true,
            Err(_) => return false,
        }
    }
}

fn hostile_clients() {
    let (Some(d), Some(q)) = (crate::t_display::display(), crate::t_display::input()) else {
        return;
    };
    let comp = Command::new("/bin/compositor")
        .arg("reducemotion")
        .handle(d.as_handle().duplicate(rights::SAME).unwrap())
        .handle(q.as_handle().duplicate(rights::SAME).unwrap())
        .spawn()
        .expect("spawn compositor");
    let alive = |p: &Process| p.try_wait().ok().flatten().is_none();
    let mut probe = Probe::new();
    let base_mem = mem_of(&comp);

    // 1. Garbage bytes: errors, then disconnected after too many; others unaffected.
    let g = raw_client();
    let mut rng = Rng(0x1234_5678);
    for _ in 0..200 {
        let n = 1 + (rng.next() % 300) as usize;
        let bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        if g.write_blocking(&bytes, &mut Vec::new()).is_err() {
            break;
        }
    }
    check!(
        closed_within(&g, 3000),
        "garbage client was not disconnected"
    );
    check!(alive(&comp));
    probe.check(2000);

    // 2. Buffers that lie: too small, wrong object, stride < width, oversized.
    let b = raw_client();
    create(&b, 1, 100, 100);
    check!(matches!(
        recv(&b, 2000),
        Some(Event::Configure { window: 1, .. })
    ));
    attach(&b, 1, 4096, 100, 100, 100); // 40000 bytes declared, 4096 real
    let ev = drain(&b, 300);
    check!(
        ev.contains(&Event::Error {
            code: ErrorCode::BadValue,
            window: 1
        }),
        "{:?}",
        ev
    );
    check!(commit(&b, 1).is_ok());
    let ev = drain(&b, 300);
    check!(
        ev.contains(&Event::Error {
            code: ErrorCode::NoBuffer,
            window: 1
        }),
        "{:?}",
        ev
    );
    // A channel handle instead of a VMO.
    let (x, _y) = Channel::create().unwrap();
    let r = Request::AttachBuffer {
        window: 1,
        buffer: 0,
        width: 10,
        height: 10,
        stride: 10,
    };
    b.write_blocking(&encode(&r), &mut vec![x.into_handle()])
        .unwrap();
    attach(&b, 1, 64 * 64 * 4, 64, 64, 32); // stride < width
    attach(&b, 1, 4096, 9000, 1, 9000); // wider than allowed, VMO too small anyway
    let ev = drain(&b, 300);
    let bad = ev
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::Error {
                    code: ErrorCode::BadValue,
                    ..
                }
            )
        })
        .count();
    check_eq!(bad, 3);
    // A good buffer still works afterwards, and its pixels show.
    attach(&b, 1, 100 * 100 * 4, 100, 100, 100);
    check!(commit(&b, 1).is_ok());
    let ev = drain(&b, 500);
    check!(
        ev.iter()
            .any(|e| matches!(e, Event::FrameDone { window: 1, .. })),
        "{:?}",
        ev
    );
    check!(alive(&comp));
    probe.check(2000);
    drop(b);

    // 3. A commit flood without waiting for FrameDone: the flooder is throttled through its
    //    full channel while others keep their frame rate.
    let f = raw_client();
    create(&f, 1, 640, 480);
    check!(matches!(
        recv(&f, 2000),
        Some(Event::Configure { window: 1, .. })
    ));
    attach(&f, 1, 640 * 480 * 4, 640, 480, 640);
    let (mut sent, mut full) = (0, 0);
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(1000) {
        match commit(&f, 1) {
            Ok(()) => sent += 1,
            Err(Error::SHOULD_WAIT) => {
                full += 1;
                probe.check(1000);
            }
            Err(e) => crate::fail(file!(), line!(), format_args!("flood write: {:?}", e)),
        }
    }
    check!(
        sent > 64 && full > 0,
        "flood: {} commits, {} times full",
        sent,
        full
    );
    check!(alive(&comp));
    probe.check(2000);
    //    ... and a client that never reads its events (each request below produces one) is
    //    disconnected instead of making the compositor buffer without bound.
    let req = encode(&Request::GetClipboard);
    let t0 = Instant::now();
    let dropped = loop {
        if t0.elapsed() > Duration::from_secs(10) {
            break false;
        }
        match f.write_blocking(&req, &mut Vec::new()) {
            Ok(()) => {}
            Err(Error::PEER_CLOSED) => break true,
            Err(_) => break false,
        }
    };
    check!(dropped, "the client that never reads was not disconnected");
    check!(alive(&comp));
    probe.check(2000);

    // 4. Dying mid-frame: a child floods commits and is killed; a client vanishes right after
    //    attaching + committing.
    for _ in 0..3 {
        let c = child("wm_flood", &[], Vec::new(), None);
        vibe_rt::time::sleep(Duration::from_millis(150));
        let _ = c.kill();
        let _ = c.wait();
        let v = raw_client();
        create(&v, 1, 300, 200);
        attach(&v, 1, 300 * 200 * 4, 300, 200, 300);
        let _ = commit(&v, 1);
        drop(v);
        probe.check(2000);
    }
    check!(alive(&comp));

    // 5. Many clients at once, each with a window, then all gone.
    let many: Vec<Channel> = (0..20)
        .map(|_| {
            let c = raw_client();
            create(&c, 1, 120, 80);
            attach(&c, 1, 120 * 80 * 4, 120, 80, 120);
            let _ = commit(&c, 1);
            c
        })
        .collect();
    probe.check(3000);
    drop(many);
    probe.check(2000);

    // Buffers of gone clients were released: memory is back near the baseline.
    vibe_rt::time::sleep(Duration::from_millis(500));
    probe.check(2000);
    let mem = mem_of(&comp);
    check!(
        mem < base_mem + 6 * 1024 * 1024,
        "compositor memory {} KiB, baseline {} KiB",
        mem / 1024,
        base_mem / 1024
    );
    drop(probe);
    comp.kill().unwrap();
    let _ = comp.wait();
    // The service name is free again.
    vibe_rt::time::sleep(Duration::from_millis(50));
    check_eq!(service::connect("compositor").err(), Some(Error::NOT_FOUND));
}

/// `tests child:wm_flood`: connects, creates a window and commits as fast as it can
/// (blocking writes) until killed.
pub fn flood_child() -> i32 {
    let Ok(ch) = service::connect("compositor") else {
        return 1;
    };
    send(
        &ch,
        &Request::Hello {
            version: vibe_proto::VERSION,
            app_name: "flood".into(),
            icon: 0,
        },
    );
    create(&ch, 1, 400, 300);
    attach(&ch, 1, 400 * 300 * 4, 400, 300, 400);
    let msg = encode(&Request::Commit {
        window: 1,
        damage: Damage::from_rect(vibe_proto::Rect::new(0, 0, 400, 300)),
    });
    loop {
        if ch.write_blocking(&msg, &mut Vec::new()).is_err() {
            return 0;
        }
        // Read (and drop) events now and then so we are throttled, not disconnected.
        let (mut b, mut hs) = (Vec::new(), Vec::new());
        while ch.read(&mut b, &mut hs).is_ok() {}
    }
}
