#![no_std]
#![no_main]

mod efi;

use core::ffi::c_void;
use core::ptr;

use efi::{Handle, Status, SystemTable, Gop, GOP_GUID, SUCCESS};

fn gop(st: &SystemTable) -> Option<*mut Gop> {
    let mut p: *mut c_void = ptr::null_mut();
    let status = unsafe {
        ((*st.boot_services).locate_protocol)(
            &GOP_GUID,
            ptr::null_mut(),
            &mut p,
        )
    };
    if status == SUCCESS && !p.is_null() {
        Some(p.cast())
    } else {
        None
    }
}

fn draw(st: &SystemTable) {
    let Some(gop) = gop(st) else { return };
    let mode = unsafe { &*(*gop).mode };
    let info = unsafe { &*mode.info };
    let width = info.horizontal_resolution as usize;
    let height = info.vertical_resolution as usize;
    let stride = info.pixels_per_scan_line as usize;
    let fb = mode.frame_buffer_base as *mut u32;

    // Femboy OS purple background.
    for y in 0..height {
        for x in 0..width {
            let t = if width > 1 { x * 255 / (width - 1) } else { 0 };
            let r = 9u32 + t as u32 * 25 / 255;
            let g = 7u32 + t as u32 * 8 / 255;
            let b = 13u32 + t as u32 * 35 / 255;
            unsafe { fb.add(y * stride + x).write((r << 16) | (g << 8) | b); }
        }
    }

    // Centered purple/white "F" mark.
    let cx = width / 2;
    let cy = height / 2;
    let s = (width.min(height) / 10).max(24);
    let purple = 0xFFA78BFAu32;
    let white = 0xFFF5F3FFu32;

    for yy in 0..s * 3 {
        for xx in 0..s * 2 {
            let x = cx.saturating_sub(s) + xx;
            let y = cy.saturating_sub(s * 3 / 2) + yy;
            if x >= width || y >= height { continue; }
            let on = xx < s / 2
                || (yy < s / 2 && xx < s * 2)
                || (yy >= s && yy < s * 3 / 2 && xx < s * 3 / 2);
            if on {
                unsafe { fb.add(y * stride + x).write(purple); }
            }
        }
    }

    // Small white status bar below the mark.
    let bar_w = s * 3;
    let bar_h = (s / 6).max(3);
    for yy in 0..bar_h {
        for xx in 0..bar_w {
            let x = cx.saturating_sub(bar_w / 2) + xx;
            let y = cy + s * 2;
            if x < width && y + yy < height {
                unsafe { fb.add((y + yy) * stride + x).write(white); }
            }
        }
    }
}

#[unsafe(export_name = "efi_main")]
extern "efiapi" fn efi_main(_image: Handle, system_table: *mut SystemTable) -> Status {
    if system_table.is_null() {
        return efi::INVALID_PARAMETER;
    }

    let st = unsafe { &*system_table };
    draw(st);

    // Keep the VMware test image visibly alive after drawing.
    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack, preserves_flags)); }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack, preserves_flags)); }
    }
}
