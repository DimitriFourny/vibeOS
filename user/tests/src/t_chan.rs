//! Channels and services.

use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::abi::{ReadResult, err as E, limits, rights, signals, sys as nr};
use vibe_rt::channel::Channel;
use vibe_rt::msg::{Decoder, Encoder, Message};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::{self, Vmo};
use vibe_rt::{AsHandle, Error, Handle, Result, service, sys};

use crate::{Test, check, check_eq, err, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "chan::basic_signals",
        f: basic,
    },
    Test {
        name: "chan::transfer_handles",
        f: transfer,
    },
    Test {
        name: "chan::transfer_rules",
        f: transfer_rules,
    },
    Test {
        name: "chan::limits_backpressure",
        f: limits_bp,
    },
    Test {
        name: "chan::buffer_too_small",
        f: too_small,
    },
    Test {
        name: "chan::flood_charge",
        f: flood,
    },
    Test {
        name: "chan::hostile_pointers",
        f: hostile,
    },
    Test {
        name: "chan::nested_channels_teardown",
        f: nested,
    },
    Test {
        name: "chan::typed_messages",
        f: typed,
    },
    Test {
        name: "chan::cross_process_echo",
        f: echo,
    },
    Test {
        name: "svc::register_connect",
        f: services,
    },
];

fn basic() {
    let (a, b) = Channel::create().unwrap();
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    check_eq!(b.read(&mut buf, &mut hs), Err(Error::SHOULD_WAIT));
    check_eq!(a.as_handle().signals().unwrap(), signals::WRITABLE);
    a.write(b"hello", &mut Vec::new()).unwrap();
    a.write(b"", &mut Vec::new()).unwrap();
    check!(b.as_handle().signals().unwrap() & signals::READABLE != 0);
    b.read(&mut buf, &mut hs).unwrap();
    check_eq!(&buf[..], b"hello");
    b.read(&mut buf, &mut hs).unwrap();
    check!(buf.is_empty());
    check_eq!(b.as_handle().signals().unwrap() & signals::READABLE, 0);
    // Messages queued before the peer closes stay readable, then PEER_CLOSED.
    a.write(b"last", &mut Vec::new()).unwrap();
    drop(a);
    let s = b.as_handle().signals().unwrap();
    check!(s & signals::PEER_CLOSED != 0 && s & signals::WRITABLE == 0);
    b.read(&mut buf, &mut hs).unwrap();
    check_eq!(&buf[..], b"last");
    check_eq!(b.read(&mut buf, &mut hs), Err(Error::PEER_CLOSED));
    check_eq!(b.write(b"x", &mut Vec::new()), Err(Error::PEER_CLOSED));
}

fn transfer() {
    let (a, b) = Channel::create().unwrap();
    let v = Vmo::create(4096).unwrap();
    let m = v.map(0, 4096, vmo::READ | vmo::WRITE).unwrap();
    // SAFETY: our mapping.
    unsafe { m.as_mut_ptr().write_volatile(42) };
    let koid = v.as_handle().info().unwrap().koid;
    let raw_v = v.as_handle().raw();
    let (c, d) = Channel::create().unwrap();
    let mut hs = vec![v.into_handle(), d.into_handle()];
    a.write(b"two handles", &mut hs).unwrap();
    check!(hs.is_empty());
    // The sender's handle values are gone.
    check_eq!(sys::handle_close(raw_v), Err(Error::BAD_HANDLE));
    let mut buf = Vec::new();
    let mut got = Vec::new();
    b.read(&mut buf, &mut got).unwrap();
    check_eq!(got.len(), 2);
    check_eq!(got[0].info().unwrap().koid, koid);
    let v2 = Vmo::from_handle(got.remove(0));
    let m2 = v2.map(0, 4096, vmo::READ).unwrap();
    // SAFETY: fresh mapping of the same VMO.
    unsafe { check_eq!(m2.as_ptr().read_volatile(), 42) };
    // The transferred channel end still talks to `c`.
    let d2 = Channel::from_handle(got.remove(0));
    c.write(b"via moved end", &mut Vec::new()).unwrap();
    d2.read(&mut buf, &mut got).unwrap();
    check_eq!(&buf[..], b"via moved end");
}

fn transfer_rules() {
    let (a, b) = Channel::create().unwrap();
    let v = Vmo::create(4096).unwrap();
    let vr = v.as_handle().raw();
    // Sending an endpoint through itself or to its peer.
    check_eq!(
        sys::channel_write(a.as_handle().raw(), b"", &[a.as_handle().raw()]),
        Err(Error::INVALID)
    );
    check_eq!(
        sys::channel_write(a.as_handle().raw(), b"", &[b.as_handle().raw()]),
        Err(Error::INVALID)
    );
    // Duplicate entries, bad handle, missing TRANSFER: nothing moves.
    check_eq!(
        sys::channel_write(a.as_handle().raw(), b"", &[vr, vr]),
        Err(Error::INVALID)
    );
    check_eq!(
        sys::channel_write(a.as_handle().raw(), b"", &[vr, 0x4242]),
        Err(Error::BAD_HANDLE)
    );
    let nt = v.as_handle().duplicate(rights::READ | rights::MAP).unwrap();
    check_eq!(
        sys::channel_write(a.as_handle().raw(), b"", &[vr, nt.raw()]),
        Err(Error::ACCESS)
    );
    check!(v.as_handle().info().is_ok());
    check!(nt.info().is_ok());
    check_eq!(b.as_handle().signals().unwrap() & signals::READABLE, 0);
    // A write without WRITE right, a read without READ right.
    let wo = a
        .as_handle()
        .duplicate(rights::WRITE | rights::WAIT)
        .unwrap();
    let mut rr = ReadResult::default();
    check_eq!(
        sys::channel_read(wo.raw(), &mut [0u8; 4], &mut [], &mut rr),
        Err(Error::ACCESS)
    );
    let ro = a
        .as_handle()
        .duplicate(rights::READ | rights::WAIT)
        .unwrap();
    check_eq!(sys::channel_write(ro.raw(), b"x", &[]), Err(Error::ACCESS));
    // Channel ops on a non-channel.
    check_eq!(sys::channel_write(vr, b"x", &[]), Err(Error::WRONG_TYPE));
}

fn limits_bp() {
    let (a, b) = Channel::create().unwrap();
    let big = vec![0u8; limits::MSG_BYTES_MAX + 1];
    check_eq!(a.write(&big, &mut Vec::new()), Err(Error::INVALID));
    check!(
        a.write(&big[..limits::MSG_BYTES_MAX], &mut Vec::new())
            .is_ok()
    );
    let hv = [1u32; limits::MSG_HANDLES_MAX + 1];
    check_eq!(
        sys::channel_write(a.as_handle().raw(), b"", &hv),
        Err(Error::INVALID)
    );
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    b.read(&mut buf, &mut hs).unwrap();
    check_eq!(buf.len(), limits::MSG_BYTES_MAX);
    // Back-pressure: the queue fills, WRITABLE drops, reading restores it.
    let mut n = 0;
    loop {
        match a.write(b"x", &mut Vec::new()) {
            Ok(()) => n += 1,
            Err(e) => {
                check_eq!(e, Error::SHOULD_WAIT);
                break;
            }
        }
        check!(n <= limits::CHANNEL_QUEUE_MAX);
    }
    check_eq!(n, limits::CHANNEL_QUEUE_MAX);
    check_eq!(a.as_handle().signals().unwrap() & signals::WRITABLE, 0);
    // A blocked writer is woken by the reader on another thread.
    let t = vibe_rt::thread::spawn(move || {
        vibe_rt::time::sleep(Duration::from_millis(3));
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        b.read(&mut buf, &mut hs).unwrap();
        b
    })
    .unwrap();
    let s = a
        .as_handle()
        .wait(
            signals::WRITABLE,
            Some(Instant::after(Duration::from_secs(5))),
        )
        .unwrap();
    check!(s & signals::WRITABLE != 0);
    check!(a.write(b"y", &mut Vec::new()).is_ok());
    let b = t.join().unwrap();
    drop(b);
}

fn too_small() {
    let (a, b) = Channel::create().unwrap();
    let v = Vmo::create(4096).unwrap();
    a.write(b"0123456789", &mut vec![v.into_handle()]).unwrap();
    let br = b.as_handle().raw();
    let mut small = [0u8; 4];
    let mut hv = [0u32; 1];
    let mut rr = ReadResult::default();
    check_eq!(
        sys::channel_read(br, &mut small, &mut hv, &mut rr),
        Err(Error::BUFFER_TOO_SMALL)
    );
    check_eq!((rr.bytes, rr.handles), (10, 1));
    let mut big = [0u8; 16];
    check_eq!(
        sys::channel_read(br, &mut big, &mut [], &mut rr),
        Err(Error::BUFFER_TOO_SMALL)
    );
    // Still queued; a big enough read gets it.
    check!(sys::channel_read(br, &mut big, &mut hv, &mut rr).is_ok());
    check_eq!(&big[..10], b"0123456789");
    // SAFETY: the kernel moved this handle into our table.
    let h = unsafe { Handle::from_raw(hv[0]) };
    check!(h.info().is_ok());
    // Null `actual` is allowed.
    a.write(b"z", &mut Vec::new()).unwrap();
    check_eq!(
        raw(
            nr::CHANNEL_READ,
            [br as u64, big.as_mut_ptr() as u64, 16, 0, 0, 0]
        ),
        0
    );
    // A fault copying out received handles must close them instead of leaking into our table.
    let (x, y) = Channel::create().unwrap();
    a.write(b"h", &mut vec![x.into_handle()]).unwrap();
    check_eq!(
        raw(
            nr::CHANNEL_READ,
            [br as u64, big.as_mut_ptr() as u64, 16, limits::USER_MIN as u64, 1, 0]
        ),
        err(Error::FAULT.0)
    );
    check!(y.as_handle().signals().unwrap() & signals::PEER_CLOSED != 0);
}

fn flood() {
    // A process may not pin more than CHANNEL_BYTES_PER_PROCESS of unread data in the kernel.
    let chunk = vec![7u8; limits::MSG_BYTES_MAX];
    let mut chans = Vec::new();
    let mut total = 0usize;
    let e = 'outer: loop {
        let (a, b) = Channel::create().unwrap();
        for _ in 0..limits::CHANNEL_QUEUE_MAX {
            match a.write(&chunk, &mut Vec::new()) {
                Ok(()) => total += chunk.len(),
                Err(e) => {
                    chans.push((a, b));
                    break 'outer e;
                }
            }
        }
        chans.push((a, b));
        check!(total <= limits::CHANNEL_BYTES_PER_PROCESS);
    };
    check_eq!(e, Error::LIMIT);
    check!(total + chunk.len() > limits::CHANNEL_BYTES_PER_PROCESS);
    // Closing the receivers releases the charge.
    chans.clear();
    let (a, _b) = Channel::create().unwrap();
    check!(a.write(&chunk, &mut Vec::new()).is_ok());
}

fn hostile() {
    let (a, b) = Channel::create().unwrap();
    let (ar, br) = (a.as_handle().raw() as u64, b.as_handle().raw() as u64);
    for p in [
        0u64,
        1,
        0xffff_0000_0000_0000,
        0x7000_0000_0000,
        u64::MAX - 3,
    ] {
        check_eq!(raw(nr::CHANNEL_CREATE, [p, 0, 0, 0, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::CHANNEL_WRITE, [ar, p, 8, 0, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::CHANNEL_WRITE, [ar, 0, 0, p, 2, 0]), err(E::FAULT));
    }
    // Reads into bad buffers: the message is consumed but nothing crashes.
    for p in [0u64, 0xffff_0000_0000_0000, 0x7000_0000_0000] {
        a.write(b"abc", &mut Vec::new()).unwrap();
        check_eq!(raw(nr::CHANNEL_READ, [br, p, 16, 0, 0, 0]), err(E::FAULT));
        let r = raw(nr::CHANNEL_READ, [br, 0, 0, 0, 0, p]);
        check!(r < 0);
    }
    // Huge sizes.
    check_eq!(
        raw(nr::CHANNEL_WRITE, [ar, 0x1000_0000, u64::MAX, 0, 0, 0]),
        err(E::INVALID)
    );
    check_eq!(
        raw(
            nr::CHANNEL_WRITE,
            [ar, 0x1000_0000, 8, 0x1000_0000, u64::MAX, 0]
        ),
        err(E::INVALID)
    );
    check_eq!(
        raw(nr::CHANNEL_READ, [br, 0x1000_0000, u64::MAX, 0, 0, 0]),
        err(E::FAULT)
    );
    check_eq!(
        raw(nr::CHANNEL_READ, [br, 0, 0, 0x1000_0000, u64::MAX, 0]),
        err(E::FAULT)
    );
    // A handle that points to the wrong place.
    check_eq!(
        raw(nr::CHANNEL_WRITE, [0xdead, 0, 0, 0, 0, 0]),
        err(E::BAD_HANDLE)
    );
}

fn nested() {
    // A chain where each message holds the reading end of the next channel. Dropping
    // the head must not recurse on the kernel stack. (Depth 900: each parked handle is
    // charged `HANDLE_CHARGE` to the writer, which caps one process at ~990 in flight.)
    let (first_w, first_r) = Channel::create().unwrap();
    let mut w = first_w;
    for _ in 0..900 {
        let (nw, nr) = Channel::create().unwrap();
        w.write(b"", &mut vec![nr.into_handle()]).unwrap();
        w = nw;
    }
    drop(w);
    drop(first_r);
    vibe_rt::time::sleep(Duration::from_millis(1));
}

#[derive(Debug, PartialEq)]
enum Req {
    Hello {
        version: u32,
        name: alloc::string::String,
    },
    Point(i32, i32, f32),
}

impl Message for Req {
    fn encode(&self, e: &mut Encoder) {
        match self {
            Req::Hello { version, name } => {
                e.u8(1).u32(*version).str(name);
            }
            Req::Point(x, y, z) => {
                e.u8(2).i32(*x).i32(*y).f32(*z);
            }
        }
    }
    fn decode(d: &mut Decoder) -> Result<Self> {
        Ok(match d.u8()? {
            1 => Req::Hello {
                version: d.u32()?,
                name: d.string()?,
            },
            2 => Req::Point(d.i32()?, d.i32()?, d.f32()?),
            _ => return Err(Error::DECODE),
        })
    }
}

fn typed() {
    let (a, b) = Channel::create().unwrap();
    let m1 = Req::Hello {
        version: 3,
        name: "vibe".into(),
    };
    a.send(&m1).unwrap();
    a.send(&Req::Point(-5, 7, 1.5)).unwrap();
    check_eq!(b.receive::<Req>(None).unwrap(), m1);
    check_eq!(b.receive::<Req>(None).unwrap(), Req::Point(-5, 7, 1.5));
    a.write(&[9, 1, 2], &mut Vec::new()).unwrap();
    check_eq!(b.receive::<Req>(None).err(), Some(Error::DECODE));
    a.write(&[1, 1], &mut Vec::new()).unwrap();
    check_eq!(b.receive::<Req>(None).err(), Some(Error::DECODE));
}

fn echo() {
    let (a, b) = Channel::create().unwrap();
    let p = crate::child("echo", &[], vec![b.into_handle()], None);
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    for i in 0..200u32 {
        let msg = i.to_le_bytes();
        let v = Vmo::create(4096).unwrap();
        a.write_blocking(&msg, &mut vec![v.into_handle()]).unwrap();
        a.recv(&mut buf, &mut hs, None).unwrap();
        check_eq!(&buf[..], &msg[..]);
        check_eq!(hs.len(), 1);
    }
    drop(a);
    check_eq!(p.wait().unwrap(), 0);
}

fn services() {
    let (ready, theirs) = Channel::create().unwrap();
    let p = crate::child("server", &["test.echo"], vec![theirs.into_handle()], None);
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    ready.recv(&mut buf, &mut hs, None).unwrap();
    check_eq!(
        service::register("test.echo").err(),
        Some(Error::ALREADY_EXISTS)
    );
    for i in 0..5u8 {
        let c = service::connect("test.echo").unwrap();
        c.write(&[i], &mut Vec::new()).unwrap();
        c.recv(&mut buf, &mut hs, None).unwrap();
        check_eq!(buf[0], i);
        let pid = u64::from_le_bytes(buf[1..9].try_into().unwrap());
        check_eq!(pid, vibe_rt::process::pid());
    }
    for bad in [
        "",
        "has space",
        "slash/no",
        "0123456789012345678901234567890123",
    ] {
        check_eq!(service::connect(bad).err(), Some(Error::INVALID));
        check_eq!(service::register(bad).err(), Some(Error::INVALID));
    }
    check_eq!(
        service::connect("no.such.service").err(),
        Some(Error::NOT_FOUND)
    );
    check_eq!(raw(nr::SERVICE_CONNECT, [0, 5, 0, 0, 0, 0]), err(E::FAULT));
    check_eq!(
        raw(nr::SERVICE_REGISTER, [0xffff_0000_0000_0000, 5, 0, 0, 0, 0]),
        err(E::FAULT)
    );
    // Server gone -> name gone; it can be registered again.
    drop(ready);
    check_eq!(p.wait().unwrap(), 0);
    check_eq!(service::connect("test.echo").err(), Some(Error::NOT_FOUND));
    let l = service::register("test.echo").unwrap();
    let c = service::connect("test.echo").unwrap();
    let (s, pid) = l.accept().unwrap();
    check_eq!(pid, vibe_rt::process::pid());
    c.write(b"ping", &mut Vec::new()).unwrap();
    s.recv(&mut buf, &mut hs, None).unwrap();
    check_eq!(&buf[..], b"ping");
    // The listener is read-only.
    check_eq!(
        sys::channel_write(l.as_handle().raw(), b"x", &[]),
        Err(Error::ACCESS)
    );
}
