//! `cargo xtask e2e`, editor phase: the text editor on the real desktop, with a scratch disk
//! prepared on the host (`target/e2e/editor-disk.img`) and checked on the host afterwards:
//!
//! * the editor from the launcher: typed text (with Tab and auto-indent) is saved with
//!   Ctrl+S through the Save As dialog and the bytes on disk are exactly what was typed;
//! * the open dialog (Ctrl+O) with type-ahead opens a CRLF file; a line added and saved
//!   keeps every line ending CRLF, byte for byte;
//! * a UTF-8 file with accents, symbols and emoji stays byte-exact around an edit;
//! * closing with unsaved changes (Alt+F4 from the compositor, or Ctrl+W) asks (Save /
//!   Don't Save / Cancel): Cancel keeps the window, Don't Save closes it and leaves the file
//!   untouched;
//! * `/bin/editor <path>` opens the file; saving it to the read-only system image fails with
//!   a message and changes nothing;
//! * no temporary save files are left behind; no panics or protocol errors in the log.
//!
//! * the file manager opens a text file in the editor; after the save the file manager,
//!   focused again, refreshes and shows the new size.
//!
//! Screenshots: `target/e2e/editor-*.png`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::e2e::{Report, shot};
use crate::screenshot::Session;

const CRLF: &[u8] = b"Line one\r\nLine two\r\nLine three\r\n";
const UNICODE: &str = "Unicode \u{2014} \u{fc}n\u{ef}c\u{f6}d\u{e9} \u{2713}\nEmoji: \u{1F600} \u{1F389}\nMath: \u{2211} \u{221a} \u{2260} \u{2192}\n";
const KEEP: &str = "keep me\n";

const HANDOFF: &str = "Opened from the file manager.\n";

fn disk_path(out: &Path) -> PathBuf {
    out.join("editor-disk.img")
}

/// A fresh formatted data disk with the phase's files in `/home`.
pub fn prepare_disk(out: &Path) -> Result<String, String> {
    let img = disk_path(out);
    let _ = std::fs::remove_file(&img);
    let mut fs = vibe_fs::host::create_image(&img, 32 << 20)?;
    fs.mkdir_all("/home").map_err(|e| format!("mkdir: {e:?}"))?;
    for (p, d) in [
        ("/home/crlf.txt", CRLF),
        ("/home/unicode.txt", UNICODE.as_bytes()),
        ("/home/keep.txt", KEEP.as_bytes()),
        ("/home/handoff.txt", HANDOFF.as_bytes()),
    ] {
        fs.write_file(p, d).map_err(|e| format!("{p}: {e:?}"))?;
    }
    fs.unmount().map_err(|e| e.to_string())?;
    Ok(img.display().to_string())
}

/// After the session: every file holds exactly what the UI saved, nothing else was written,
/// and the volume is consistent.
pub fn check_disk(out: &Path, r: &mut Report) -> Result<(), String> {
    let img = disk_path(out);
    let want: [(&str, &[u8]); 5] = [
        (
            "/home/e2e.txt",
            b"Hello from the e2e test\nfn main() {\n    indented();\n    }",
        ),
        (
            "/home/crlf.txt",
            b"Line one\r\nLine two\r\nLine three\r\nLine four\r\n",
        ),
        ("/home/unicode.txt", UNICODE_SAVED.as_bytes()),
        ("/home/keep.txt", KEEP.as_bytes()),
        ("/home/handoff.txt", HANDOFF_SAVED.as_bytes()),
    ];
    for (p, w) in want {
        let got = host_read(&img, p)?;
        r.check(got == w, || {
            format!("{p} on disk is {:?}", String::from_utf8_lossy(&got))
        });
    }
    let names = host_list(&img, "/home")?;
    let temps: Vec<&String> = names.iter().filter(|n| n.contains(".~save-")).collect();
    r.check(temps.is_empty(), || {
        format!("temporary files left: {temps:?}")
    });
    let mut fs = vibe_fs::host::open_image(&img, true)?;
    let clean = fs.fsck().map_err(|e| format!("fsck: {e}"))?.is_clean();
    r.check(clean, || "fsck found errors on the editor disk".into());
    Ok(())
}

const UNICODE_SAVED: &str = concat!(
    "Unicode \u{2014} \u{fc}n\u{ef}c\u{f6}d\u{e9} \u{2713}\nEmoji: \u{1F600} \u{1F389}\nMath: \u{2211} \u{221a} \u{2260} \u{2192}\n",
    "ascii tail"
);
const HANDOFF_SAVED: &str = "Opened from the file manager.\nEdited in the editor.";

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Reads a file of the (synced) scratch disk from the host.
fn host_read(img: &Path, path: &str) -> Result<Vec<u8>, String> {
    let mut fs = vibe_fs::host::open_image(img, true)?;
    fs.read_file(path)
        .map_err(|e| format!("host read {path}: {e:?}"))
}

fn host_list(img: &Path, dir: &str) -> Result<Vec<String>, String> {
    let mut fs = vibe_fs::host::open_image(img, true)?;
    let ino = fs.resolve(dir).map_err(|e| format!("{dir}: {e:?}"))?;
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some((e, next)) = fs
        .readdir(ino, cursor)
        .map_err(|e| format!("readdir: {e:?}"))?
    {
        out.push(e.name().to_string());
        cursor = next;
    }
    Ok(out)
}

fn luma(c: u32) -> u32 {
    (((c >> 16) & 0xff) * 299 + ((c >> 8) & 0xff) * 587 + (c & 0xff) * 114) / 1000
}

/// Starts `/bin/editor <path>` from the serial shell and waits for it to open `path`.
///
/// Serial input can be lost while a TCG guest is busy, so the line is sent again — but only
/// if the shell never echoed it (a slow echo is waited for, a lost line is not).
fn launch(s: &mut Session, path: &str) -> Result<(), String> {
    launch_as(s, path, path)
}

/// The same with the argument as typed (`arg`, possibly relative to the shell's working
/// directory) and the absolute `path` the editor must report.
fn launch_as(s: &mut Session, arg: &str, path: &str) -> Result<(), String> {
    let cmd = format!("run /bin/editor {arg} &");
    for _ in 0..4 {
        let seen = s.serial_lines().len();
        s.serial_line(&cmd)?;
        if s.wait_serial(&format!("editor: opened {path}"), Duration::from_secs(15))
            .is_ok()
        {
            s.wait_serial("editor: window shown", Duration::from_secs(20))?;
            sleep(300);
            return Ok(());
        }
        if s.serial_lines()[seen..]
            .iter()
            .any(|l| l.contains("/bin/editor"))
        {
            return Err(format!("/bin/editor {path} started but did not open it"));
        }
    }
    Err(format!("the shell did not start /bin/editor {path}"))
}

/// `... content 191,66 898x578 ...` of a `wmlog` window line.
fn content_rect(line: &str) -> Option<(i32, i32, i32, i32)> {
    let rest = line.split(" content ").nth(1)?;
    let mut f = rest.split_whitespace();
    let (x, y) = f.next()?.split_once(',')?;
    let (w, h) = f.next()?.split_once('x')?;
    Some((
        x.parse().ok()?,
        y.parse().ok()?,
        w.parse().ok()?,
        h.parse().ok()?,
    ))
}

/// Waits until the compositor reports no window (`wmlog`): the editor closed.
fn wait_exit(s: &mut Session) -> Result<(), String> {
    s.wait_serial("compositor: windows 0 ", Duration::from_secs(5))
        .map(drop)
}

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    let img = disk_path(out);
    // Let the desktop settle (a busy guest drops serial input).
    sleep(1000);

    // 1. From the launcher, untitled: type, Ctrl+S → Save As (name typed), bytes on disk.
    s.chord(&["alt", "f1"])?;
    sleep(400);
    s.type_text("edi")?;
    s.chord(&["ret"])?;
    s.wait_serial("editor: window shown", Duration::from_secs(20))?;
    sleep(400);
    let before = shot(s, "editor-01-new", out)?;
    s.type_text("Hello from the e2e test")?;
    s.chord(&["ret"])?;
    s.type_text("fn main() {")?;
    s.chord(&["ret"])?;
    s.chord(&["tab"])?;
    s.type_text("indented();")?;
    s.chord(&["ret"])?;
    s.type_text("}")?;
    sleep(200);
    let typed = shot(s, "editor-02-typed", out)?;
    // Text drawn: many more dark pixels in the window's upper-left text area: the first
    // lines below the toolbar, from the window's content rectangle (`wmlog`), wherever the
    // screen size put the window.
    let (ax, ay) = s
        .serial_lines()
        .iter()
        .rev()
        .find(|l| l.contains("compositor: window c"))
        .and_then(|l| content_rect(l))
        .map_or((300, 120), |(x, y, _, _)| (x, y + 40));
    let (ax, ay) = (ax.max(0) as u32, ay.max(0) as u32);
    let dark = |img: &crate::e2e::Image| {
        let mut n = 0;
        for y in ay..(ay + 140).min(img.h) {
            for x in ax..(ax + 500).min(img.w) {
                if luma(img.at(x, y)) < 110 {
                    n += 1;
                }
            }
        }
        n
    };
    let (a, b) = (dark(&before), dark(&typed));
    r.check(b > a + 300, || {
        format!("typed text not drawn: {a} -> {b} dark pixels")
    });
    s.chord(&["ctrl", "s"])?;
    sleep(600);
    shot(s, "editor-03-save-as", out)?;
    // The name field has "Untitled" selected (".txt" kept).
    s.type_text("e2e")?;
    s.chord(&["ret"])?;
    s.wait_serial("editor: saved /data/home/e2e.txt", Duration::from_secs(10))?;
    let want = b"Hello from the e2e test\nfn main() {\n    indented();\n    }";
    let got = host_read(&img, "/home/e2e.txt")?;
    r.check(got == want, || {
        format!("e2e.txt on disk is {:?}", String::from_utf8_lossy(&got))
    });

    // 2. The open dialog with type-ahead: the CRLF file; add a line; CRLF kept.
    s.chord(&["ctrl", "o"])?;
    s.wait_serial("editor: choosing a file to open", Duration::from_secs(5))?;
    sleep(400);
    shot(s, "editor-04-open-dialog", out)?;
    s.type_text("cr")?;
    sleep(100);
    s.chord(&["ret"])?;
    let l = s.wait_serial("editor: opened /data/home/crlf.txt", Duration::from_secs(5))?;
    r.check(l.contains("CRLF"), || format!("CRLF not detected: {l}"));
    s.chord(&["ctrl", "end"])?;
    s.type_text("Line four")?;
    s.chord(&["ret"])?;
    s.chord(&["ctrl", "s"])?;
    s.wait_serial("editor: saved /data/home/crlf.txt", Duration::from_secs(5))?;
    let got = host_read(&img, "/home/crlf.txt")?;
    r.check(
        got == b"Line one\r\nLine two\r\nLine three\r\nLine four\r\n",
        || format!("crlf.txt on disk is {:?}", String::from_utf8_lossy(&got)),
    );
    sleep(200);
    shot(s, "editor-05-crlf", out)?;

    // 3. Unicode stays byte-exact around an edit (from the dialog's path field this time).
    s.chord(&["ctrl", "o"])?;
    s.wait_serial("editor: choosing a file to open", Duration::from_secs(5))?;
    sleep(300);
    s.chord(&["shift", "tab"])?;
    s.chord(&["shift", "tab"])?;
    s.chord(&["shift", "tab"])?;
    s.chord(&["ctrl", "a"])?;
    s.type_text("/data/home/unicode.txt")?;
    s.chord(&["ret"])?;
    s.wait_serial(
        "editor: opened /data/home/unicode.txt",
        Duration::from_secs(5),
    )?;
    s.chord(&["ctrl", "end"])?;
    s.type_text("ascii tail")?;
    s.chord(&["ctrl", "s"])?;
    s.wait_serial(
        "editor: saved /data/home/unicode.txt",
        Duration::from_secs(5),
    )?;
    let got = host_read(&img, "/home/unicode.txt")?;
    let want = format!("{UNICODE}ascii tail");
    r.check(got == want.as_bytes(), || {
        format!("unicode.txt on disk is {:?}", String::from_utf8_lossy(&got))
    });
    sleep(200);
    shot(s, "editor-06-unicode", out)?;

    // 4. Unsaved changes: Cancel keeps the window, Don't Save closes without writing.
    s.type_text(" more")?;
    // The compositor's close (Alt+F4) asks too.
    s.chord(&["alt", "f4"])?;
    s.wait_serial(
        "editor: unsaved changes in unicode.txt, asking",
        Duration::from_secs(5),
    )?;
    sleep(300);
    shot(s, "editor-07-unsaved", out)?;
    s.chord(&["esc"])?;
    sleep(200);
    s.chord(&["ctrl", "w"])?;
    s.wait_serial(
        "editor: unsaved changes in unicode.txt, asking",
        Duration::from_secs(5),
    )?;
    sleep(200);
    // Buttons: Cancel, Don't Save, Save (focused). Shift+Tab to Don't Save, Space.
    s.chord(&["shift", "tab"])?;
    s.chord(&["spc"])?;
    s.wait_serial(
        "editor: closing without saving unicode.txt",
        Duration::from_secs(5),
    )?;
    wait_exit(s)?;
    let got = host_read(&img, "/home/unicode.txt")?;
    r.check(got == want.as_bytes(), || {
        "Don't Save changed the file".into()
    });

    // A relative path is taken from the working directory (the shell's is `/data`), not
    // from the home folder: `editor home/unicode.txt` must not look for `home/home/...`.
    launch_as(s, "home/unicode.txt", "/data/home/unicode.txt")?;
    s.chord(&["ctrl", "w"])?;
    wait_exit(s)?;

    // 5. `/bin/editor <path>` (the file manager's contract) on the read-only system image:
    //    saving fails with a message, nothing is written.
    launch(s, "/etc/apps.conf")?;
    s.type_text("# edited")?;
    s.chord(&["ctrl", "s"])?;
    let l = s.wait_serial("editor: save /etc/apps.conf failed", Duration::from_secs(5))?;
    r.check(l.contains("READ_ONLY"), || format!("unexpected error: {l}"));
    sleep(300);
    shot(s, "editor-08-readonly-error", out)?;
    s.chord(&["esc"])?;
    sleep(100);
    s.chord(&["ctrl", "w"])?;
    s.wait_serial(
        "editor: unsaved changes in apps.conf, asking",
        Duration::from_secs(5),
    )?;
    s.chord(&["shift", "tab"])?;
    s.chord(&["spc"])?;
    wait_exit(s)?;

    // 6. The file manager hands a text file to the editor; after saving and closing it, the
    //    file manager (focused again) shows the new size.
    let t = Duration::from_secs(10);
    s.serial_line("run /bin/files /data/home &")?;
    s.wait_serial("files: listed /data/home (", Duration::from_secs(15))?;
    let w = s.wait_serial("\"Files \u{2014} Home\"", t)?;
    let (fx, fy, fw, fh) = content_rect(&w).ok_or_else(|| format!("no geometry in {w:?}"))?;
    sleep(1100);
    s.type_text("hand")?; // type-ahead selects handoff.txt
    sleep(400);
    let status = |img: &crate::e2e::Image| -> Vec<u32> {
        let mut v = Vec::new();
        for y in (fy + fh - 28)..(fy + fh - 4) {
            for x in fx..(fx + fw) {
                v.push(img.at(x as u32, y as u32));
            }
        }
        v
    };
    let before = status(&shot(s, "editor-09-files-before", out)?);
    s.chord(&["ret"])?;
    s.wait_serial("files: opened /data/home/handoff.txt with /bin/editor", t)?;
    s.wait_serial("editor: opened /data/home/handoff.txt", t)?;
    s.wait_serial("editor: window shown", t)?;
    sleep(400);
    shot(s, "editor-10-handoff", out)?;
    s.chord(&["ctrl", "end"])?;
    s.type_text("Edited in the editor.")?;
    s.chord(&["ctrl", "s"])?;
    s.wait_serial("editor: saved /data/home/handoff.txt", t)?;
    s.chord(&["ctrl", "w"])?;
    let l = s.wait_serial("files: listed /data/home (", t)?;
    r.check(l.contains("(refresh)"), || {
        format!("files did not refresh on refocus: {l}")
    });
    sleep(500);
    let after = status(&shot(s, "editor-11-files-after", out)?);
    r.check(before != after, || {
        "the file manager's status bar did not change after the save".into()
    });
    s.chord(&["alt", "f4"])?;
    wait_exit(s)?;

    // 7. Clean log (the files themselves are checked from the host after the session).
    let _ = &img;
    let log = s.serial_lines();
    let bad: Vec<&String> = log
        .iter()
        .filter(|l| {
            l.contains("panic in pid")
                || l.contains("compositor error")
                || l.contains("cannot launch")
        })
        .collect();
    r.check(bad.is_empty(), || format!("bad log lines: {bad:?}"));
    Ok(r)
}
