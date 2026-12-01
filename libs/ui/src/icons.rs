//! Vector icons on a 24-unit grid, and [`IconCache`] which rasterizes each (icon, size) once.
//!
//! Icons are line icons with a consistent 1.9-unit round stroke (a few solid glyphs where a
//! filled shape reads better at 16 px, like play/pause). They are rasterized into coverage
//! masks, so one cached mask serves every colour and drawing an icon is a single masked blend.
//!
//! ```
//! use vibe_ui::{Icon, IconCache};
//! use vibe_gfx::{Color, Point, Surface};
//! let mut cache = IconCache::new();
//! let mut s = Surface::new(32, 32);
//! cache.draw(&mut s.canvas(), Icon::Folder, Point::new(8, 8), 16, Color::BLACK);
//! assert!(cache.len() == 1);
//! ```

use alloc::vec::Vec;
use core::f32::consts::{FRAC_PI_2, PI, TAU};

use vibe_gfx::{Canvas, Color, Mask, Path, Point, Rasterizer, Rect, Surface, Transform};

use crate::math::sin_cos;

/// A built-in icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum Icon {
    Folder,
    File,
    FileText,
    Image,
    Terminal,
    Settings,
    Search,
    Close,
    Minimize,
    Maximize,
    ChevronLeft,
    ChevronRight,
    ChevronUp,
    ChevronDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Plus,
    Minus,
    Check,
    Trash,
    Home,
    Refresh,
    Play,
    Pause,
    Info,
    Warning,
    Cpu,
    Memory,
    Clock,
    Power,
    Wifi,
    Volume,
    VolumeMute,
    Grid,
    Menu,
    More,
    Edit,
    Copy,
    Star,
    Sun,
    Moon,
    Download,
    Upload,
    Lock,
    User,
    Eye,
    Calculator,
    Note,
    Network,
}

impl Icon {
    /// Every icon, in declaration order.
    pub const ALL: &'static [Icon] = &[
        Icon::Folder,
        Icon::File,
        Icon::FileText,
        Icon::Image,
        Icon::Terminal,
        Icon::Settings,
        Icon::Search,
        Icon::Close,
        Icon::Minimize,
        Icon::Maximize,
        Icon::ChevronLeft,
        Icon::ChevronRight,
        Icon::ChevronUp,
        Icon::ChevronDown,
        Icon::ArrowLeft,
        Icon::ArrowRight,
        Icon::ArrowUp,
        Icon::ArrowDown,
        Icon::Plus,
        Icon::Minus,
        Icon::Check,
        Icon::Trash,
        Icon::Home,
        Icon::Refresh,
        Icon::Play,
        Icon::Pause,
        Icon::Info,
        Icon::Warning,
        Icon::Cpu,
        Icon::Memory,
        Icon::Clock,
        Icon::Power,
        Icon::Wifi,
        Icon::Volume,
        Icon::VolumeMute,
        Icon::Grid,
        Icon::Menu,
        Icon::More,
        Icon::Edit,
        Icon::Copy,
        Icon::Star,
        Icon::Sun,
        Icon::Moon,
        Icon::Download,
        Icon::Upload,
        Icon::Lock,
        Icon::User,
        Icon::Eye,
        Icon::Calculator,
        Icon::Note,
        Icon::Network,
    ];

    /// Stable lower-case names (kebab-case of the variant), parallel to [`Icon::ALL`]: used
    /// by text configuration such as the desktop's `/etc/apps.conf`.
    const NAMES: &'static [&'static str] = &[
        "folder",
        "file",
        "file-text",
        "image",
        "terminal",
        "settings",
        "search",
        "close",
        "minimize",
        "maximize",
        "chevron-left",
        "chevron-right",
        "chevron-up",
        "chevron-down",
        "arrow-left",
        "arrow-right",
        "arrow-up",
        "arrow-down",
        "plus",
        "minus",
        "check",
        "trash",
        "home",
        "refresh",
        "play",
        "pause",
        "info",
        "warning",
        "cpu",
        "memory",
        "clock",
        "power",
        "wifi",
        "volume",
        "volume-mute",
        "grid",
        "menu",
        "more",
        "edit",
        "copy",
        "star",
        "sun",
        "moon",
        "download",
        "upload",
        "lock",
        "user",
        "eye",
        "calculator",
        "note",
        "network",
    ];

    /// The icon's stable name, e.g. `"file-text"` for [`Icon::FileText`].
    pub fn name(self) -> &'static str {
        Icon::ALL.iter().position(|&i| i == self).map_or("", |k| Icon::NAMES[k])
    }

    /// The icon called `name` ([`Icon::name`]; ASCII case and `-`/`_` are not significant).
    pub fn from_name(name: &str) -> Option<Icon> {
        let same = |a: &str| {
            let norm = |c: u8| if c == b'_' { b'-' } else { c.to_ascii_lowercase() };
            a.len() == name.len() && a.bytes().zip(name.bytes()).all(|(x, y)| x == norm(y))
        };
        Icon::NAMES.iter().position(|n| same(n)).map(|k| Icon::ALL[k])
    }
}

/// One drawing operation of an icon, in 24-unit grid coordinates.
pub enum IconOp {
    /// Fill the path (non-zero rule).
    Fill(Path),
    /// Stroke the path with round caps/joins, width in grid units.
    Stroke(Path, f32),
}

/// Standard stroke width in grid units.
const W: f32 = 1.9;

fn p() -> Path {
    Path::new()
}

fn stroke(ops: &mut Vec<IconOp>, path: Path) {
    ops.push(IconOp::Stroke(path, W));
}

fn polyline(pts: &[(f32, f32)]) -> Path {
    let mut path = p();
    for (i, &(x, y)) in pts.iter().enumerate() {
        if i == 0 {
            path.move_to(x, y);
        } else {
            path.line_to(x, y);
        }
    }
    path
}

fn dot(path: &mut Path, x: f32, y: f32, r: f32) {
    path.circle(x, y, r);
}

/// Appends the drawing operations of `icon` to `ops`.
pub fn icon_ops(icon: Icon, ops: &mut Vec<IconOp>) {
    use Icon::*;
    match icon {
        Folder => {
            let mut a = p();
            a.move_to(3.0, 7.0)
                .quad_to(3.0, 5.0, 5.0, 5.0)
                .line_to(9.2, 5.0)
                .line_to(11.2, 7.2)
                .line_to(19.0, 7.2)
                .quad_to(21.0, 7.2, 21.0, 9.2)
                .line_to(21.0, 17.0)
                .quad_to(21.0, 19.0, 19.0, 19.0)
                .line_to(5.0, 19.0)
                .quad_to(3.0, 19.0, 3.0, 17.0)
                .close();
            stroke(ops, a);
            stroke(ops, polyline(&[(3.0, 10.5), (21.0, 10.5)]));
        }
        File | FileText => {
            let mut a = p();
            a.move_to(13.5, 3.0)
                .line_to(7.0, 3.0)
                .quad_to(5.0, 3.0, 5.0, 5.0)
                .line_to(5.0, 19.0)
                .quad_to(5.0, 21.0, 7.0, 21.0)
                .line_to(17.0, 21.0)
                .quad_to(19.0, 21.0, 19.0, 19.0)
                .line_to(19.0, 8.5)
                .close();
            stroke(ops, a);
            stroke(ops, polyline(&[(13.5, 3.2), (13.5, 8.5), (18.8, 8.5)]));
            if icon == FileText {
                let mut l = polyline(&[(8.5, 13.0), (15.5, 13.0)]);
                l.move_to(8.5, 16.5).line_to(13.5, 16.5);
                stroke(ops, l);
            }
        }
        Image => {
            let mut f = p();
            f.rounded_rect(3.0, 4.0, 18.0, 16.0, 2.5);
            stroke(ops, f);
            stroke(ops, polyline(&[(3.5, 17.0), (9.0, 11.5), (13.0, 15.5), (15.5, 13.0), (20.5, 18.0)]));
            let mut d = p();
            dot(&mut d, 15.5, 8.8, 1.7);
            ops.push(IconOp::Fill(d));
        }
        Terminal => {
            let mut f = p();
            f.rounded_rect(2.5, 4.0, 19.0, 16.0, 2.5);
            stroke(ops, f);
            stroke(ops, polyline(&[(7.0, 9.5), (10.0, 12.0), (7.0, 14.5)]));
            stroke(ops, polyline(&[(12.5, 15.0), (17.0, 15.0)]));
        }
        Settings => {
            // Gear: 8 rounded teeth as one polygon, plus a hub.
            let mut g = p();
            let teeth = 8;
            let n = teeth * 4;
            for i in 0..n {
                let a = (i as f32 - 1.5) * TAU / n as f32;
                let r = if (i / 2) % 2 == 0 { 9.6 } else { 7.2 };
                let (s, c) = sin_cos(a);
                if i == 0 {
                    g.move_to(12.0 + r * c, 12.0 + r * s);
                } else {
                    g.line_to(12.0 + r * c, 12.0 + r * s);
                }
            }
            g.close();
            ops.push(IconOp::Stroke(g, 1.7));
            let mut h = p();
            h.circle(12.0, 12.0, 3.0);
            stroke(ops, h);
        }
        Search => {
            let mut c = p();
            c.circle(10.5, 10.5, 6.5);
            stroke(ops, c);
            ops.push(IconOp::Stroke(polyline(&[(15.5, 15.5), (20.5, 20.5)]), 2.2));
        }
        Close => {
            let mut x = polyline(&[(6.5, 6.5), (17.5, 17.5)]);
            x.move_to(17.5, 6.5).line_to(6.5, 17.5);
            stroke(ops, x);
        }
        Minimize => stroke(ops, polyline(&[(6.0, 12.0), (18.0, 12.0)])),
        Maximize => {
            let mut r = p();
            r.rounded_rect(5.5, 5.5, 13.0, 13.0, 2.0);
            stroke(ops, r);
        }
        ChevronLeft => stroke(ops, polyline(&[(14.5, 6.0), (8.5, 12.0), (14.5, 18.0)])),
        ChevronRight => stroke(ops, polyline(&[(9.5, 6.0), (15.5, 12.0), (9.5, 18.0)])),
        ChevronUp => stroke(ops, polyline(&[(6.0, 14.5), (12.0, 8.5), (18.0, 14.5)])),
        ChevronDown => stroke(ops, polyline(&[(6.0, 9.5), (12.0, 15.5), (18.0, 9.5)])),
        ArrowLeft | ArrowRight | ArrowUp | ArrowDown => {
            let mut a = polyline(&[(5.0, 12.0), (19.0, 12.0)]);
            a.move_to(13.0, 6.0).line_to(19.0, 12.0).line_to(13.0, 18.0);
            let rot = match icon {
                ArrowRight => 0.0,
                ArrowDown => FRAC_PI_2,
                ArrowLeft => PI,
                _ => -FRAC_PI_2,
            };
            let xf = Transform::translate(-12.0, -12.0)
                .then(&Transform::rotate(rot))
                .then(&Transform::translate(12.0, 12.0));
            let mut r = p();
            r.append(&a, &xf);
            stroke(ops, r);
        }
        Plus => {
            let mut a = polyline(&[(12.0, 5.0), (12.0, 19.0)]);
            a.move_to(5.0, 12.0).line_to(19.0, 12.0);
            stroke(ops, a);
        }
        Minus => stroke(ops, polyline(&[(5.0, 12.0), (19.0, 12.0)])),
        Check => ops.push(IconOp::Stroke(polyline(&[(5.0, 12.5), (10.0, 17.5), (19.0, 7.0)]), 2.2)),
        Trash => {
            let mut lid = polyline(&[(4.0, 6.5), (20.0, 6.5)]);
            lid.move_to(9.0, 6.5).line_to(9.5, 3.8).line_to(14.5, 3.8).line_to(15.0, 6.5);
            stroke(ops, lid);
            let mut body = p();
            body.move_to(6.0, 6.5)
                .line_to(7.0, 19.0)
                .quad_to(7.2, 20.5, 8.7, 20.5)
                .line_to(15.3, 20.5)
                .quad_to(16.8, 20.5, 17.0, 19.0)
                .line_to(18.0, 6.5);
            stroke(ops, body);
            let mut ribs = polyline(&[(10.3, 10.5), (10.3, 16.5)]);
            ribs.move_to(13.7, 10.5).line_to(13.7, 16.5);
            ops.push(IconOp::Stroke(ribs, 1.6));
        }
        Home => {
            let mut h = p();
            h.move_to(3.5, 11.0)
                .line_to(12.0, 3.8)
                .line_to(20.5, 11.0);
            stroke(ops, h);
            let mut b = p();
            b.move_to(5.8, 9.2)
                .line_to(5.8, 19.0)
                .quad_to(5.8, 20.5, 7.3, 20.5)
                .line_to(16.7, 20.5)
                .quad_to(18.2, 20.5, 18.2, 19.0)
                .line_to(18.2, 9.2);
            b.move_to(10.0, 20.5).line_to(10.0, 14.5).line_to(14.0, 14.5).line_to(14.0, 20.5);
            stroke(ops, b);
        }
        Refresh => {
            // A clockwise arc open at the top right, ending in a solid arrowhead at the top.
            let mut a = p();
            a.arc(12.0, 12.5, 7.5, -0.45, -PI / 2.0 + TAU);
            stroke(ops, a);
            let mut h = p();
            h.move_to(15.6, 5.0).line_to(10.6, 1.6).line_to(10.6, 8.4).close();
            ops.push(IconOp::Stroke(h.clone(), 1.0));
            ops.push(IconOp::Fill(h));
        }
        Play => {
            let mut t = p();
            t.move_to(8.0, 5.5).line_to(18.5, 12.0).line_to(8.0, 18.5).close();
            ops.push(IconOp::Stroke(t.clone(), 1.6));
            ops.push(IconOp::Fill(t));
        }
        Pause => {
            let mut r = p();
            r.rounded_rect(6.5, 5.0, 3.8, 14.0, 1.2);
            r.rounded_rect(13.7, 5.0, 3.8, 14.0, 1.2);
            ops.push(IconOp::Fill(r));
        }
        Info => {
            let mut c = p();
            c.circle(12.0, 12.0, 9.0);
            stroke(ops, c);
            stroke(ops, polyline(&[(12.0, 11.0), (12.0, 16.5)]));
            let mut d = p();
            dot(&mut d, 12.0, 7.8, 1.25);
            ops.push(IconOp::Fill(d));
        }
        Warning => {
            let mut t = p();
            t.move_to(12.0, 3.8)
                .line_to(21.0, 19.5)
                .line_to(3.0, 19.5)
                .close();
            stroke(ops, t);
            stroke(ops, polyline(&[(12.0, 9.5), (12.0, 13.8)]));
            let mut d = p();
            dot(&mut d, 12.0, 16.6, 1.2);
            ops.push(IconOp::Fill(d));
        }
        Cpu => {
            let mut r = p();
            r.rounded_rect(6.0, 6.0, 12.0, 12.0, 2.0);
            stroke(ops, r);
            let mut core = p();
            core.rounded_rect(9.5, 9.5, 5.0, 5.0, 0.8);
            ops.push(IconOp::Fill(core));
            let mut pins = p();
            for k in [9.5f32, 14.5] {
                pins.move_to(k, 3.0).line_to(k, 6.0);
                pins.move_to(k, 18.0).line_to(k, 21.0);
                pins.move_to(3.0, k).line_to(6.0, k);
                pins.move_to(18.0, k).line_to(21.0, k);
            }
            ops.push(IconOp::Stroke(pins, 1.7));
        }
        Memory => {
            let mut r = p();
            r.rounded_rect(2.5, 6.5, 19.0, 10.0, 1.8);
            stroke(ops, r);
            let mut chips = p();
            for x in [5.5f32, 10.25, 15.0] {
                chips.rect(x, 9.3, 3.5, 4.4);
            }
            ops.push(IconOp::Fill(chips));
            let mut pins = p();
            for x in [6.0f32, 9.0, 12.0, 15.0, 18.0] {
                pins.move_to(x, 16.5).line_to(x, 19.5);
            }
            ops.push(IconOp::Stroke(pins, 1.5));
        }
        Clock => {
            let mut c = p();
            c.circle(12.0, 12.0, 9.0);
            stroke(ops, c);
            stroke(ops, polyline(&[(12.0, 7.0), (12.0, 12.0), (15.5, 14.2)]));
        }
        Power => {
            let mut a = p();
            a.arc(12.0, 12.8, 7.8, -PI / 2.0 + 0.75, -PI / 2.0 + TAU - 0.75);
            stroke(ops, a);
            stroke(ops, polyline(&[(12.0, 3.2), (12.0, 11.5)]));
        }
        Wifi => {
            let mut a = p();
            for r in [4.6f32, 9.2] {
                let (s, c) = sin_cos(-PI * 0.75);
                a.move_to(12.0 + r * c, 18.5 + r * s);
                a.arc(12.0, 18.5, r, -PI * 0.75, -PI * 0.25);
            }
            let r = 13.8;
            let (s, c) = sin_cos(-PI * 0.75);
            a.move_to(12.0 + r * c, 18.5 + r * s);
            a.arc(12.0, 18.5, r, -PI * 0.75, -PI * 0.25);
            stroke(ops, a);
            let mut d = p();
            dot(&mut d, 12.0, 18.6, 1.5);
            ops.push(IconOp::Fill(d));
        }
        Volume | VolumeMute => {
            let mut s = p();
            s.move_to(3.5, 9.5)
                .line_to(7.0, 9.5)
                .line_to(11.5, 5.5)
                .line_to(11.5, 18.5)
                .line_to(7.0, 14.5)
                .line_to(3.5, 14.5)
                .close();
            ops.push(IconOp::Stroke(s.clone(), 1.7));
            ops.push(IconOp::Fill(s));
            if icon == Volume {
                let mut w = p();
                w.arc(13.0, 12.0, 3.6, -0.8, 0.8);
                let (s, c) = sin_cos(-0.85);
                w.move_to(13.0 + 7.4 * c, 12.0 + 7.4 * s);
                w.arc(13.0, 12.0, 7.4, -0.85, 0.85);
                stroke(ops, w);
            } else {
                let mut x = polyline(&[(15.5, 9.5), (20.5, 14.5)]);
                x.move_to(20.5, 9.5).line_to(15.5, 14.5);
                stroke(ops, x);
            }
        }
        Grid => {
            let mut g = p();
            for (x, y) in [(4.0f32, 4.0f32), (13.5, 4.0), (4.0, 13.5), (13.5, 13.5)] {
                g.rounded_rect(x, y, 6.5, 6.5, 1.6);
            }
            stroke(ops, g);
        }
        Menu => {
            let mut m = p();
            for y in [6.5f32, 12.0, 17.5] {
                m.move_to(4.5, y).line_to(19.5, y);
            }
            stroke(ops, m);
        }
        More => {
            let mut d = p();
            for x in [5.5f32, 12.0, 18.5] {
                dot(&mut d, x, 12.0, 1.7);
            }
            ops.push(IconOp::Fill(d));
        }
        Edit => {
            let mut e = p();
            e.move_to(4.5, 19.5)
                .line_to(5.2, 15.6)
                .line_to(15.6, 5.2)
                .quad_to(16.6, 4.2, 17.6, 5.2)
                .line_to(18.8, 6.4)
                .quad_to(19.8, 7.4, 18.8, 8.4)
                .line_to(8.4, 18.8)
                .close();
            stroke(ops, e);
            stroke(ops, polyline(&[(13.8, 7.0), (17.0, 10.2)]));
        }
        Copy => {
            let mut a = p();
            a.rounded_rect(8.5, 8.5, 12.0, 12.0, 2.0);
            stroke(ops, a);
            let mut b = p();
            b.move_to(15.5, 5.2)
                .quad_to(15.3, 3.5, 13.5, 3.5)
                .line_to(5.5, 3.5)
                .quad_to(3.5, 3.5, 3.5, 5.5)
                .line_to(3.5, 13.5)
                .quad_to(3.5, 15.3, 5.2, 15.5);
            stroke(ops, b);
        }
        Star => {
            let mut s = p();
            for i in 0..10 {
                let a = -FRAC_PI_2 + i as f32 * PI / 5.0;
                let r = if i % 2 == 0 { 9.0 } else { 4.1 };
                let (sn, c) = sin_cos(a);
                let (x, y) = (12.0 + r * c, 12.6 + r * sn);
                if i == 0 {
                    s.move_to(x, y);
                } else {
                    s.line_to(x, y);
                }
            }
            s.close();
            stroke(ops, s);
        }
        Sun => {
            let mut c = p();
            c.circle(12.0, 12.0, 4.0);
            stroke(ops, c);
            let mut rays = p();
            for i in 0..8 {
                let (s, co) = sin_cos(i as f32 * TAU / 8.0);
                rays.move_to(12.0 + 7.0 * co, 12.0 + 7.0 * s).line_to(12.0 + 9.3 * co, 12.0 + 9.3 * s);
            }
            stroke(ops, rays);
        }
        Moon => {
            // Crescent: outer circle (12,12) r8.5 minus circle (16.5,7.5) r7, as one outline.
            let mut m = p();
            m.arc(12.0, 12.0, 8.5, 0.1555, 4.5570);
            m.arc(16.5, 7.5, 7.0, 3.7320, 0.9805);
            m.close();
            stroke(ops, m);
        }
        Download | Upload => {
            let mut a = if icon == Download {
                let mut a = polyline(&[(12.0, 4.0), (12.0, 15.0)]);
                a.move_to(7.5, 10.5).line_to(12.0, 15.0).line_to(16.5, 10.5);
                a
            } else {
                let mut a = polyline(&[(12.0, 15.0), (12.0, 4.0)]);
                a.move_to(7.5, 8.5).line_to(12.0, 4.0).line_to(16.5, 8.5);
                a
            };
            a.move_to(4.5, 15.5).line_to(4.5, 18.5).quad_to(4.5, 20.0, 6.0, 20.0).line_to(18.0, 20.0)
                .quad_to(19.5, 20.0, 19.5, 18.5).line_to(19.5, 15.5);
            stroke(ops, a);
        }
        Lock => {
            let mut b = p();
            b.rounded_rect(5.0, 10.5, 14.0, 10.0, 2.2);
            stroke(ops, b);
            let mut s = p();
            s.move_to(8.0, 10.5).line_to(8.0, 8.0);
            s.arc(12.0, 8.0, 4.0, PI, TAU);
            s.line_to(16.0, 10.5);
            stroke(ops, s);
        }
        User => {
            let mut h = p();
            h.circle(12.0, 8.0, 4.0);
            stroke(ops, h);
            let mut b = p();
            b.move_to(4.5, 20.5).cubic_to(4.5, 16.0, 8.0, 14.2, 12.0, 14.2).cubic_to(16.0, 14.2, 19.5, 16.0, 19.5, 20.5);
            stroke(ops, b);
        }
        Eye => {
            let mut e = p();
            e.move_to(2.5, 12.0).cubic_to(5.0, 7.0, 8.5, 5.5, 12.0, 5.5).cubic_to(15.5, 5.5, 19.0, 7.0, 21.5, 12.0)
                .cubic_to(19.0, 17.0, 15.5, 18.5, 12.0, 18.5).cubic_to(8.5, 18.5, 5.0, 17.0, 2.5, 12.0).close();
            stroke(ops, e);
            let mut c = p();
            c.circle(12.0, 12.0, 3.0);
            stroke(ops, c);
        }
        Calculator => {
            let mut b = p();
            b.rounded_rect(5.0, 3.0, 14.0, 18.0, 2.2);
            stroke(ops, b);
            let mut s = p();
            s.rounded_rect(8.0, 6.0, 8.0, 3.5, 0.8);
            ops.push(IconOp::Fill(s));
            let mut d = p();
            for (x, y) in [(9.0f32, 13.0f32), (12.0, 13.0), (15.0, 13.0), (9.0, 17.0), (12.0, 17.0), (15.0, 17.0)] {
                dot(&mut d, x, y, 1.1);
            }
            ops.push(IconOp::Fill(d));
        }
        Note => {
            let mut b = p();
            b.move_to(19.0, 14.5)
                .line_to(19.0, 5.0)
                .quad_to(19.0, 3.5, 17.5, 3.5)
                .line_to(6.5, 3.5)
                .quad_to(5.0, 3.5, 5.0, 5.0)
                .line_to(5.0, 19.0)
                .quad_to(5.0, 20.5, 6.5, 20.5)
                .line_to(13.0, 20.5)
                .close();
            stroke(ops, b);
            stroke(ops, polyline(&[(13.0, 20.3), (13.0, 14.5), (18.8, 14.5)]));
            let mut l = polyline(&[(8.5, 8.0), (15.5, 8.0)]);
            l.move_to(8.5, 11.5).line_to(13.0, 11.5);
            stroke(ops, l);
        }
        Network => {
            // A wired network: one node linked to two.
            let mut n = p();
            n.rounded_rect(8.5, 3.5, 7.0, 5.5, 1.2);
            n.rounded_rect(3.0, 15.0, 7.0, 5.5, 1.2);
            n.rounded_rect(14.0, 15.0, 7.0, 5.5, 1.2);
            n.move_to(12.0, 9.0).line_to(12.0, 12.0);
            n.move_to(6.5, 15.0).line_to(6.5, 12.0).line_to(17.5, 12.0).line_to(17.5, 15.0);
            stroke(ops, n);
        }
    }
}

/// Rasterizes `icon` at `size` pixels into a coverage mask (`size × size`).
pub fn rasterize_icon(icon: Icon, size: i32, raster: &mut Rasterizer) -> Mask {
    let size = size.clamp(1, 512);
    let mut ops = Vec::new();
    icon_ops(icon, &mut ops);
    // Render white-on-transparent, then keep the alpha channel as coverage.
    let mut surf = Surface::new(size, size);
    {
        let mut c = surf.canvas();
        let s = size as f32 / 24.0;
        let xf = Transform::scale(s, s);
        for op in &ops {
            match op {
                IconOp::Fill(path) => raster.fill_path(&mut c, path, &xf, Color::WHITE),
                // Never thinner than ~1.15 px, or small icons turn grey and blurry.
                IconOp::Stroke(path, w) => raster.stroke_path(&mut c, path, &xf, (w * s).max(1.15), Color::WHITE),
            }
        }
    }
    let data = surf.pixels().iter().map(|&px| (px >> 24) as u8).collect();
    Mask::from_vec(size, size, data).unwrap_or_default()
}

/// Rasterized icon masks keyed by (icon, pixel size). Colour is applied when drawing, so one
/// entry serves every colour; drawing a cached icon is one masked blend.
#[derive(Default)]
pub struct IconCache {
    entries: Vec<(Icon, u16, Mask)>,
    raster: Rasterizer,
}

impl IconCache {
    /// An empty cache.
    pub fn new() -> IconCache {
        IconCache::default()
    }

    /// Number of cached masks.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The mask of `icon` at `size` px (rasterized on first use).
    pub fn get(&mut self, icon: Icon, size: i32) -> &Mask {
        let size = size.clamp(1, 512);
        let key = size as u16;
        let i = match self.entries.iter().position(|(i, s, _)| *i == icon && *s == key) {
            Some(i) => i,
            None => {
                let m = rasterize_icon(icon, size, &mut self.raster);
                self.entries.push((icon, key, m));
                self.entries.len() - 1
            }
        };
        &self.entries[i].2
    }

    /// Draws `icon` at `size` px with its top-left at `at`.
    pub fn draw(&mut self, canvas: &mut Canvas<'_>, icon: Icon, at: Point, size: i32, color: Color) {
        let m = self.get(icon, size);
        canvas.fill_mask(m, at, color);
    }

    /// Draws `icon` centred in `r`.
    pub fn draw_centered(&mut self, canvas: &mut Canvas<'_>, icon: Icon, r: Rect, size: i32, color: Color) {
        let at = Point::new(r.x + (r.w - size) / 2, r.y + (r.h - size) / 2);
        self.draw(canvas, icon, at, size, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_has_ink_inside_the_box() {
        let mut r = Rasterizer::new();
        for &icon in Icon::ALL {
            for size in [16, 24] {
                let m = rasterize_icon(icon, size, &mut r);
                let ink: u32 = m.data().iter().map(|&v| v as u32).sum();
                assert!(ink > 255 * 6, "{icon:?} at {size} has almost no ink");
                // Nothing touches the outermost ring of pixels heavily (icons keep a margin).
                let edge: u32 = (0..size).map(|i| m.get(i, 0) as u32 + m.get(0, i) as u32).sum();
                assert!(edge < 255 * 4, "{icon:?} at {size} touches the edge");
            }
        }
    }

    #[test]
    fn cache_reuses_masks() {
        let mut c = IconCache::new();
        let mut s = Surface::new(40, 40);
        c.draw(&mut s.canvas(), Icon::Home, Point::new(0, 0), 16, Color::BLACK);
        c.draw(&mut s.canvas(), Icon::Home, Point::new(20, 0), 16, Color::WHITE);
        assert_eq!(c.len(), 1);
        c.draw(&mut s.canvas(), Icon::Home, Point::new(0, 20), 20, Color::BLACK);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn names_round_trip() {
        assert_eq!(Icon::NAMES.len(), Icon::ALL.len());
        for &icon in Icon::ALL {
            let n = icon.name();
            assert!(!n.is_empty() && n.bytes().all(|c| c.is_ascii_lowercase() || c == b'-'));
            assert_eq!(Icon::from_name(n), Some(icon));
            // Debug name without the dashes matches too, ignoring case.
            let dbg = std::format!("{icon:?}");
            assert_eq!(n.replace('-', ""), dbg.to_lowercase());
        }
        assert_eq!(Icon::from_name("File_Text"), Some(Icon::FileText));
        assert_eq!(Icon::from_name("nope"), None);
        assert_eq!(Icon::from_name(""), None);
    }
}
