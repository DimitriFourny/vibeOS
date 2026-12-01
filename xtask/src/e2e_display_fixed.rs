//! `cargo xtask e2e`, display phase on a display whose mode is fixed by firmware (see
//! `e2e_display.rs`): boot 1 checks the desktop reports it, offers nothing else, and that the
//! UI scale still works.

use std::time::Duration;

use crate::e2e::{Report, shot};
use crate::e2e_display::{Phase, click, launcher_icon, sleep};
use crate::screenshot::Session;

/// Boot 1 on a fixed-mode display (see the module docs). `s` has Settings open.
/// The scale control's segments, below the content top: 305 px as in `e2e_display.rs`, plus
/// the line of the fixed-resolution explanation above them.
const SCALE_Y: i32 = 305 + 27;

pub(crate) fn run(
    p: &mut Phase<'_>,
    r: &mut Report,
    mut s: Session,
    c0: (i32, i32),
) -> Result<(), String> {
    let (w, h) = s.screen;
    let startup = s.find_serial(" apps, layout ").unwrap_or_default();
    r.check(
        startup.contains(&format!("compositor: {w}x{h}")) && startup.contains("fixed mode"),
        || format!("fixed: startup line {startup:?}"),
    );
    // Display page: Settings explains why only the current mode is offered.
    click(&mut s, c0.0 + 80, c0.1 + 71 + 38)?;
    // (Settings logs it once, when it builds the page at startup.)
    let fixed = s.find_serial("settings: resolution fixed at");
    r.check(
        fixed
            .as_ref()
            .is_some_and(|l| l.ends_with(&format!("fixed at {w}x{h}"))),
        || format!("fixed: Settings did not report the fixed mode: {fixed:?}"),
    );
    sleep(300);
    // Pick from the list anyway (focus it from the 100 % scale segment): nothing changes.
    let mark = s.position();
    click(&mut s, c0.0 + 240 + 103 / 2, c0.1 + SCALE_Y)?;
    sleep(200);
    s.chord(&["shift", "tab"])?;
    sleep(100);
    s.chord(&["alt", "down"])?;
    sleep(300);
    s.chord(&["down"])?;
    sleep(60);
    s.chord(&["ret"])?;
    sleep(1000);
    let after: Vec<String> = s.serial_lines()[mark..].to_vec();
    r.check(
        !after.iter().any(|l| {
            l.contains("compositor: mode ") || l.contains("resolution") && l.contains("requested")
        }),
        || format!("fixed: a mode switch was attempted: {after:?}"),
    );
    let img = shot(&mut s, "display-fixed-01", p.out)?;
    // The explanation is on screen (danger-toned text under the resolution list).
    let mut red = 0;
    for y in c0.1 + 195..c0.1 + 222 {
        for x in c0.0 + 230..c0.0 + 730 {
            if x >= 0 && y >= 0 && (x as u32) < img.w && (y as u32) < img.h {
                let c = img.at(x as u32, y as u32);
                let (cr, cg, cb) = ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
                if cr > cg + 60 && cr > cb + 30 {
                    red += 1;
                }
            }
        }
    }
    r.check(red >= 30, || {
        format!("fixed: no explanation under the resolution list ({red} px)")
    });
    r.check((img.w, img.h) == (w, h), || {
        format!(
            "fixed: screen {}x{} after picking from the list",
            img.w, img.h
        )
    });
    // The UI scale still works on a fixed mode (the largest one this screen allows).
    let scales = [100, 125, 150, 175, 200];
    let k = scales
        .iter()
        .rposition(|&p| (w * 100 / p) >= 800 && (h * 100 / p) >= 480)
        .unwrap_or(0);
    if k > 0 {
        s.chord(&["esc"])?;
        sleep(200);
        let mark = s.position();
        click(
            &mut s,
            c0.0 + 240 + 103 * (2 * k as i32 + 1) / 2,
            c0.1 + SCALE_Y,
        )?;
        let want = format!("compositor: display {w}x{h} scale {} %", scales[k]);
        let ok = s.wait_serial(&want, Duration::from_secs(10));
        s.rewind(mark);
        r.check(ok.is_ok(), || format!("fixed: no \"{want}\""));
        sleep(600);
        let img = shot(&mut s, "display-fixed-02-scaled", p.out)?;
        let i = launcher_icon(&img, scales[k] as i32);
        r.check(i >= 12, || {
            format!("fixed: no panel at {} % ({i} px icon)", scales[k])
        });
    } else {
        eprintln!("e2e: display: {w}x{h} allows only 100 %: scale check skipped");
    }
    p.finish(s, "fixed");
    eprintln!(
        "e2e: display: fixed mode {w}x{h}: boots 2-4 (resolution persistence, --res boots) do not apply, skipped"
    );
    Ok(())
}
