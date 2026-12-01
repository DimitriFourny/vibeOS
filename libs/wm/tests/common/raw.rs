//! Direct engine driver for tests: typed requests, solid-colour buffers, event capture.

#![allow(dead_code)]

use std::collections::HashMap;

use vibe_gfx::Surface;
use vibe_proto::{Damage, Event, Request, WindowFlags, WindowKind};
use vibe_wm::*;

pub fn fonts() -> Fonts {
    use std::sync::OnceLock;
    static F: OnceLock<Fonts> = OnceLock::new();
    *F.get_or_init(|| Fonts {
        ui: vibe_ui::leak_font(include_bytes!("../../../../assets/fonts/Lato-Regular.ttf")).unwrap(),
        light: vibe_ui::leak_font(include_bytes!("../../../../assets/fonts/Lato-Light.ttf")).unwrap(),
        mono: vibe_ui::leak_font(include_bytes!("../../../../assets/fonts/SourceCodePro-Regular.ttf")).unwrap(),
    })
}

#[derive(Default)]
pub struct Mem {
    pub bufs: HashMap<(ClientId, u32), Vec<u32>>,
    /// Make every read fail (hostile / broken mapping).
    pub broken: bool,
}

impl ClientMemory for Mem {
    fn read(&self, client: ClientId, buffer: u32, offset: usize, dst: &mut [u32]) -> bool {
        if self.broken {
            return false;
        }
        match self.bufs.get(&(client, buffer)).and_then(|b| b.get(offset..offset + dst.len())) {
            Some(s) => {
                dst.copy_from_slice(s);
                true
            }
            None => false,
        }
    }
}

pub struct Raw {
    pub eng: Engine,
    pub mem: Mem,
    pub now: u64,
    pub log: Vec<(ClientId, Event)>,
    pub actions: Vec<HostAction>,
    pub fb: Surface<'static>,
    next_handle: u32,
}

impl Raw {
    pub fn new() -> Raw {
        Raw::with(Config { apps: vec![AppEntry::new("Terminal", Icon::Terminal, "/bin/term"), AppEntry::new("Files", Icon::Folder, "/bin/files")], ..Config::default() })
    }

    pub fn with(cfg: Config) -> Raw {
        let size = cfg.screen;
        Raw { eng: Engine::new(cfg, fonts()), mem: Mem::default(), now: 1000, log: Vec::new(), actions: Vec::new(), fb: Surface::new(size.w, size.h), next_handle: 1 }
    }

    pub fn req(&mut self, c: ClientId, r: Request) {
        self.eng.client_request(self.now, c, r, &self.mem);
        self.drain();
    }

    pub fn drain(&mut self) {
        while let Some(e) = self.eng.next_event() {
            self.log.push(e);
        }
        while let Some(a) = self.eng.next_action() {
            self.actions.push(a);
        }
    }

    /// Events for `c` since the last call (clears them from the log).
    pub fn take(&mut self, c: ClientId) -> Vec<Event> {
        let mut out = Vec::new();
        self.log.retain(|(id, e)| {
            if *id == c {
                out.push(e.clone());
                false
            } else {
                true
            }
        });
        out
    }

    pub fn client(&mut self) -> ClientId {
        let c = self.eng.client_connected().unwrap();
        self.req(c, Request::Hello { version: vibe_proto::VERSION, app_name: "test".into(), icon: 0 });
        c
    }

    pub fn create(&mut self, c: ClientId, id: u32, w: u32, h: u32) {
        self.create_ex(c, id, w, h, (1, 1), (0, 0), WindowFlags::RESIZABLE);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_ex(&mut self, c: ClientId, id: u32, w: u32, h: u32, min: (u32, u32), max: (u32, u32), flags: WindowFlags) {
        self.req(
            c,
            Request::CreateWindow {
                window: id,
                kind: WindowKind::Normal,
                parent: 0,
                flags,
                title: format!("win {id}"),
                width: w,
                height: h,
                min_width: min.0,
                min_height: min.1,
                max_width: max.0,
                max_height: max.1,
            },
        );
    }

    /// Attaches a fresh `w×h` buffer filled with `color` and commits it fully.
    pub fn show(&mut self, c: ClientId, id: u32, w: u32, h: u32, color: u32) -> u32 {
        let handle = self.next_handle;
        self.next_handle += 1;
        self.mem.bufs.insert((c, handle), vec![color; (w * h) as usize]);
        self.req(c, Request::AttachBuffer { window: id, buffer: handle, width: w, height: h, stride: w });
        self.req(c, Request::Commit { window: id, damage: Damage::from_rect(vibe_proto::Rect::new(0, 0, w as i32, h as i32)) });
        handle
    }

    /// Creates and shows a window; returns its configured size.
    pub fn window(&mut self, c: ClientId, id: u32, w: u32, h: u32) -> (u32, u32) {
        self.create(c, id, w, h);
        let (cw, ch) = self.last_configure(c, id).expect("configure");
        self.show(c, id, cw, ch, 0xFF30_6070);
        (cw, ch)
    }

    pub fn last_configure(&mut self, c: ClientId, id: u32) -> Option<(u32, u32)> {
        self.log.iter().rev().find_map(|(cc, e)| match e {
            Event::Configure { window, width, height, .. } if *cc == c && *window == id => Some((*width, *height)),
            _ => None,
        })
    }

    pub fn info(&self, c: ClientId, id: u32) -> WindowInfo {
        self.eng.windows().into_iter().find(|w| w.client == c && w.id == id).expect("window")
    }

    pub fn frame(&mut self) -> Region {
        self.eng.tick(self.now);
        let r = self.eng.render(self.now, &mut self.fb.canvas());
        self.drain();
        r
    }

    /// Lets `ms` pass, rendering frames as they come due.
    pub fn wait(&mut self, ms: u64) {
        let end = self.now + ms;
        while self.now < end {
            self.now = (self.now + 8).min(end);
            self.eng.tick(self.now);
            if self.eng.frame_due(self.now) {
                self.frame();
            }
            self.drain();
        }
    }

    pub fn move_to(&mut self, x: i32, y: i32) {
        self.now += 5;
        self.eng.pointer_motion(self.now, x, y);
        self.drain();
    }

    pub fn button(&mut self, down: bool) {
        self.now += 5;
        self.eng.pointer_button(self.now, vibe_proto::Button::Left, down);
        self.drain();
    }

    pub fn click(&mut self, x: i32, y: i32) {
        self.move_to(x, y);
        self.button(true);
        self.button(false);
    }

    pub fn drag(&mut self, from: (i32, i32), to: (i32, i32)) {
        self.move_to(from.0, from.1);
        self.button(true);
        for k in 1..=4 {
            self.move_to(from.0 + (to.0 - from.0) * k / 4, from.1 + (to.1 - from.1) * k / 4);
        }
        self.button(false);
    }

    pub fn key(&mut self, code: u16, down: bool) {
        self.now += 5;
        self.eng.key(self.now, code, down);
        self.drain();
    }

    pub fn tap(&mut self, code: u16) {
        self.key(code, true);
        self.key(code, false);
    }
}
