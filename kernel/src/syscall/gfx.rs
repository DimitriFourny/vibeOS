//! Display, input and wall-clock syscalls (`vibe_abi::sys` 100..=127).

use alloc::vec;
use core::mem::size_of;

use vibe_abi::{
    DisplayInfo, DisplayRect, InputDeviceInfo, InputQueueInfo, display as dabi, input as iabi,
    rights, sys,
};

use super::SysResult;
use crate::drivers::display::Rect;
use crate::drivers::input::InputEvent;
use crate::drivers::rtc;
use crate::object::display::Display;
use crate::object::input_queue::{self, InputQueueObj};
use crate::object::{Error, KResult};
use crate::proc::usercopy::{
    check_range, copy_from_user, copy_to_user, slice_bytes, slice_bytes_mut, write_user,
};
use crate::proc::{self, usercopy};

/// Rights of the framebuffer VMO without / with the display handle's `WRITE`.
const FB_RIGHTS: u32 = rights::BASIC | rights::READ | rights::MAP;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::DISPLAY_INFO => display_info(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_FRAMEBUFFER => display_framebuffer(hv(a[0])?, a[1]),
        sys::DISPLAY_PRESENT => display_present(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_SET_CURSOR => display_set_cursor(hv(a[0])?, a[1], a[2], a[3]),
        sys::DISPLAY_MOVE_CURSOR => display_move_cursor(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_HIDE_CURSOR => {
            let d = display(hv(a[0])?, rights::WRITE)?;
            d.hide_cursor(proc::current().pid())?;
            Ok(0)
        }
        sys::DISPLAY_TRACK_CURSOR => display_track_cursor(hv(a[0])?, a[1]),
        sys::DISPLAY_SET_MODE => display_set_mode(hv(a[0])?, a[1], a[2]),
        sys::INPUT_READ => input_read(hv(a[0])?, a[1], a[2]),
        sys::INPUT_DEVICES => input_devices(hv(a[0])?, a[1], a[2]),
        sys::INPUT_INFO => input_info(hv(a[0])?, a[1], a[2]),
        sys::CLOCK_WALL => rtc::wall_ns().ok_or(Error::UNSUPPORTED),
        _ => Err(Error::NOSYS),
    }
}

fn hv(v: u64) -> KResult<u32> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

fn display(h: u32, r: u32) -> KResult<alloc::sync::Arc<Display>> {
    proc::current().get::<Display>(h, r)
}

fn display_info(h: u32, buf: u64, len: u64) -> SysResult {
    let d = display(h, rights::READ)?;
    if (len as usize) < size_of::<DisplayInfo>() {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    check_range(buf as usize, size_of::<DisplayInfo>())?;
    write_user(buf as usize, &d.info())?;
    Ok(size_of::<DisplayInfo>() as u64)
}

fn display_framebuffer(h: u32, cache: u64) -> SysResult {
    let p = proc::current();
    let e = p.handle(h)?;
    let d = crate::object::downcast::<Display>(e.obj.clone()).ok_or(Error::WRONG_TYPE)?;
    e.require(rights::MAP)?;
    let cache = u32::try_from(cache).map_err(|_| Error::INVALID)?;
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let vmo = d.framebuffer_vmo(cache)?;
    let r = FB_RIGHTS | (e.rights & rights::WRITE);
    p.add_handle(vmo, r).map(u64::from)
}

fn display_present(h: u32, rects: u64, n: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    let n = n as usize;
    if n > dabi::RECTS_MAX {
        return Err(Error::INVALID);
    }
    let mut raw = vec![DisplayRect::default(); n];
    copy_from_user(slice_bytes_mut(&mut raw), rects as usize)?;
    let rs: alloc::vec::Vec<Rect> = raw.iter().map(|r| Rect::new(r.x, r.y, r.w, r.h)).collect();
    d.present(&rs, proc::current().pid())
}

fn display_set_cursor(h: u32, image: u64, hot_x: u64, hot_y: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    let cs = dabi::CURSOR_SIZE as u64;
    if hot_x >= cs || hot_y >= cs {
        return Err(Error::INVALID);
    }
    let mut img = vec![0u32; (dabi::CURSOR_SIZE * dabi::CURSOR_SIZE) as usize];
    copy_from_user(slice_bytes_mut(&mut img), image as usize)?;
    d.set_cursor(&img, hot_x as u32, hot_y as u32, proc::current().pid())?;
    Ok(0)
}

fn display_move_cursor(h: u32, x: u64, y: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    // Coordinates are i32 in registers; anything outside the screen is clamped.
    d.move_cursor(x as i32 as i64, y as i32 as i64, proc::current().pid())?;
    Ok(0)
}

fn display_track_cursor(h: u32, enable: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    let on = match enable {
        0 => false,
        1 => true,
        _ => return Err(Error::INVALID),
    };
    Ok(d.track(on, proc::current().pid())? as u64)
}

fn display_set_mode(h: u32, w: u64, hgt: u64) -> SysResult {
    let d = display(h, rights::MANAGE)?;
    let (w, hgt) = (
        u32::try_from(w).map_err(|_| Error::INVALID)?,
        u32::try_from(hgt).map_err(|_| Error::INVALID)?,
    );
    d.set_mode(w, hgt)?;
    Ok(0)
}

fn input_queue(h: u32) -> KResult<alloc::sync::Arc<InputQueueObj>> {
    proc::current().get::<InputQueueObj>(h, rights::READ)
}

fn input_read(h: u32, buf: u64, cap: u64) -> SysResult {
    let q = input_queue(h)?;
    let cap = cap as usize;
    if cap == 0 || cap > iabi::READ_MAX {
        return Err(Error::INVALID);
    }
    check_range(buf as usize, cap * size_of::<vibe_abi::InputEvent>())?;
    let mut tmp = vec![InputEvent::default(); cap.min(256)];
    let mut out = vec![vibe_abi::InputEvent::default(); cap.min(256)];
    // Fault on a bad buffer *before* dequeuing anything, so no event is lost to it.
    let mut probed = 0;
    while probed < cap {
        let k = (cap - probed).min(out.len());
        copy_to_user(
            buf as usize + probed * size_of::<vibe_abi::InputEvent>(),
            slice_bytes(&out[..k]),
        )?;
        probed += k;
    }
    let mut done = 0;
    // Chunks of 256 keep the kernel buffer small; stop at the first short read.
    while done < cap {
        let want = (cap - done).min(tmp.len());
        let n = match q.read(&mut tmp[..want]) {
            Ok(n) => n,
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        };
        for (o, e) in out.iter_mut().zip(&tmp[..n]) {
            *o = input_queue::to_abi(e);
        }
        let at = buf as usize + done * size_of::<vibe_abi::InputEvent>();
        // Only fails if another thread unmapped the buffer meanwhile: its own fault.
        copy_to_user(at, slice_bytes(&out[..n]))?;
        done += n;
        if n < want {
            break;
        }
    }
    Ok(done as u64)
}

fn input_devices(h: u32, buf: u64, cap: u64) -> SysResult {
    let _q = input_queue(h)?;
    let all = input_queue::device_infos();
    let cap = (cap as usize).min(all.len());
    check_range(buf as usize, cap * size_of::<InputDeviceInfo>())?;
    copy_to_user(buf as usize, slice_bytes(&all[..cap]))?;
    Ok(all.len() as u64)
}

fn input_info(h: u32, buf: u64, len: u64) -> SysResult {
    let q = input_queue(h)?;
    if (len as usize) < size_of::<InputQueueInfo>() {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    usercopy::write_user(buf as usize, &q.info())?;
    Ok(size_of::<InputQueueInfo>() as u64)
}
