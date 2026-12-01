//! The System Monitor window: an overview (CPU, memory, per-core and network graphs, system
//! figures) and a process table with a detail pane for the selected process.
//!
//! Sampling is one `every_visible` timer: while the window is minimized there is no wake-up
//! at all. A sample is two `sys_info` calls (system + process list; plus the thread list
//! when a process is selected) and one `net_info`, a few hundred integer operations and text
//! compares; only
//! labels and rows whose text changed are repainted, and graphs only while their page is
//! shown. Its own cost is shown in the status bar (and printed with `--trace`).
//!
//! "End process" needs a resource handle with `OPEN_PROCESS` among the startup handles (the
//! launcher passes one because `apps.conf` flags the monitor `process`); without it the button
//! stays disabled. The monitor's own ancestors (the compositor, init) are never ended from
//! here: that would take the desktop down.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use monitor::cpu::{CpuSampler, History, MAX_CPUS};
use monitor::fmt;
use monitor::graph::{Painter, Style, memory_color, network_colors};
use monitor::net::{Rates, peak, scale_for};
use monitor::table::{Col, ProcSample, Table, ThreadSample, Threads, state_name};
use vibe_app::{Context, SourceId, WindowOptions};
use vibe_rt::time::Instant;
use vibe_rt::{println, sysinfo};
use vibe_ui::*;

vibe_rt::entry!(main);

#[derive(Clone, Debug)]
enum Msg {
    Sample,
    Tab(usize),
    Rate(usize),
    Cpu(CanvasEvent),
    Mem(CanvasEvent),
    Cores(CanvasEvent),
    Net(CanvasEvent),
    Sort(usize),
    Select(usize),
    Filter,
    /// "End process" clicked.
    End,
    /// The window width changed (a zero-height canvas across the window reports it).
    Width(CanvasEvent),
}

const RATES_MS: [u64; 3] = [500, 1000, 2000];
/// Graph width in time.
const SPAN_MS: u64 = 120_000;
const CORE_ROW_H: i32 = 76;

/// Value labels of the detail pane, in order.
/// What the network card can show.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NetState {
    Unknown,
    NoAdapter,
    Off,
    Up,
}

const DETAIL_ROWS: [&str; 6] = [
    "State", "Started", "CPU now", "CPU time", "Memory", "Handles",
];

struct Monitor {
    cx: Context<Msg>,
    timer: SourceId,
    period: u64,
    trace: bool,
    me: u64,
    // Pages.
    overview: WidgetId,
    processes: WidgetId,
    tab: usize,
    // Overview.
    cpu_graph: WidgetId,
    mem_graph: WidgetId,
    cores: WidgetId,
    cpu_value: WidgetId,
    cpu_caption: WidgetId,
    mem_value: WidgetId,
    mem_caption: WidgetId,
    net_graph: WidgetId,
    net_rates: WidgetId,
    net_caption: WidgetId,
    tiles: [WidgetId; 4],
    // Processes.
    table: WidgetId,
    filter: WidgetId,
    detail: WidgetId,
    side: [WidgetId; 2],
    detail_empty: WidgetId,
    detail_name: WidgetId,
    detail_ids: WidgetId,
    detail_values: [WidgetId; 6],
    threads: WidgetId,
    selected: Option<u64>,
    end_button: WidgetId,
    /// Resource that opens processes by pid (from the launcher), if granted.
    resource: Option<vibe_rt::Handle>,
    /// Processes "End process" refuses: this process's ancestors.
    protected: Vec<u64>,
    /// (pid, private, shared) bytes of the last sample, for the detail pane.
    mem_split: Vec<(u64, u64, u64)>,
    // Status bar.
    status: WidgetId,
    cost: WidgetId,
    // Data.
    cpu: CpuSampler,
    ncpu: usize,
    cpu_hist: History,
    core_hist: [History; MAX_CPUS],
    mem_hist: History,
    net_state: NetState,
    net: Rates,
    net_rx: History,
    net_tx: History,
    /// Bytes received and sent since boot.
    net_totals: (u64, u64),
    /// Too narrow for the rates beside the title: they go in the caption.
    narrow: bool,
    last_ms: u64,
    last_switches: u64,
    total_ram: u64,
    painter: Painter,
    changed: Vec<usize>,
    text: String,
    text2: String,
    samples: u64,
    cost_ns: u64,
    own_cpu: f32,
}

/// A card with a title and a big value on one line; returns (value label, card content).
fn card_header(b: &mut Builder<'_, Msg>, title: &str, value: &mut WidgetId) {
    b.row().spacing(8).children(|b| {
        b.heading(title).fill();
        b.label("").role(TextRole::Title).bind(value);
    });
}

impl Monitor {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Monitor {
        let si = sysinfo::system().ok();
        let ncpu = si.map_or(1, |s| s.cpu_count as usize).clamp(1, MAX_CPUS);
        let trace = vibe_rt::process::args().any(|a| a == "--trace");
        let mut m = Monitor {
            cx: cx.clone(),
            timer: cx.every_visible(1000, Msg::Sample),
            period: 1000,
            trace,
            me: vibe_rt::process::pid(),
            overview: WidgetId::NONE,
            processes: WidgetId::NONE,
            tab: 0,
            cpu_graph: WidgetId::NONE,
            mem_graph: WidgetId::NONE,
            cores: WidgetId::NONE,
            cpu_value: WidgetId::NONE,
            cpu_caption: WidgetId::NONE,
            mem_value: WidgetId::NONE,
            mem_caption: WidgetId::NONE,
            net_graph: WidgetId::NONE,
            net_rates: WidgetId::NONE,
            net_caption: WidgetId::NONE,
            tiles: [WidgetId::NONE; 4],
            table: WidgetId::NONE,
            filter: WidgetId::NONE,
            detail: WidgetId::NONE,
            side: [WidgetId::NONE; 2],
            detail_empty: WidgetId::NONE,
            detail_name: WidgetId::NONE,
            detail_ids: WidgetId::NONE,
            detail_values: [WidgetId::NONE; 6],
            threads: WidgetId::NONE,
            selected: None,
            end_button: WidgetId::NONE,
            resource: vibe_rt::process::take_startup_handle_of_type(vibe_rt::abi::obj::RESOURCE),
            protected: Vec::new(),
            mem_split: Vec::new(),
            status: WidgetId::NONE,
            cost: WidgetId::NONE,
            cpu: CpuSampler::new(ncpu),
            ncpu,
            cpu_hist: History::new(),
            core_hist: core::array::from_fn(|_| History::new()),
            mem_hist: History::new(),
            net_state: NetState::Unknown,
            net: Rates::new(),
            net_rx: History::new(),
            net_tx: History::new(),
            net_totals: (0, 0),
            narrow: false,
            last_ms: 0,
            last_switches: 0,
            total_ram: si.map_or(0, |s| s.total_ram),
            painter: Painter::new(),
            changed: Vec::new(),
            text: String::new(),
            text2: String::new(),
            samples: 0,
            cost_ns: 0,
            own_cpu: 0.0,
        };
        let core_rows = ncpu.div_ceil(4) as i32;
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.canvas(Color::TRANSPARENT).height(0).on_event(Msg::Width);
                b.column()
                    .insets(Insets::new(16, 8, 16, 0))
                    .style(PanelStyle::Toolbar)
                    .children(|b| {
                        b.tabs(&["Overview", "Processes"], 0).on_select(Msg::Tab);
                    });
                b.stack().fill().children(|b| {
                    m.overview = b.column().fill().padding(16).spacing(12).children(|b| {
                        b.row()
                            .fill()
                            .spacing(12)
                            .align_items(Align::Stretch)
                            .children(|b| {
                                b.card().flex(3).spacing(8).children(|b| {
                                    card_header(b, "CPU", &mut m.cpu_value);
                                    b.canvas(Color::TRANSPARENT)
                                        .fill()
                                        .min_height(90)
                                        .on_event(Msg::Cpu)
                                        .bind(&mut m.cpu_graph);
                                    b.caption("").bind(&mut m.cpu_caption);
                                });
                                b.card().flex(2).spacing(8).children(|b| {
                                    card_header(b, "Memory", &mut m.mem_value);
                                    b.canvas(Color::TRANSPARENT)
                                        .fill()
                                        .min_height(90)
                                        .on_event(Msg::Mem)
                                        .bind(&mut m.mem_graph);
                                    b.caption("").bind(&mut m.mem_caption);
                                });
                            });
                        b.row()
                            .spacing(12)
                            .align_items(Align::Stretch)
                            .children(|b| {
                                b.card().flex(3).spacing(8).children(|b| {
                                    b.heading(if ncpu == 1 { "Processor" } else { "Processors" });
                                    b.canvas(Color::TRANSPARENT)
                                        .height(core_rows * CORE_ROW_H - 8)
                                        .on_event(Msg::Cores)
                                        .bind(&mut m.cores);
                                });
                                // No taller than the processors card beside it (one row of
                                // cores): the graph takes whatever height the row has.
                                b.card().flex(2).spacing(6).children(|b| {
                                    b.row().spacing(8).align_items(Align::Center).children(|b| {
                                        b.heading("Network").fill();
                                        b.label("").small().bind(&mut m.net_rates);
                                    });
                                    b.canvas(Color::TRANSPARENT)
                                        .fill()
                                        .min_height(40)
                                        .on_event(Msg::Net)
                                        .bind(&mut m.net_graph);
                                    b.caption("").bind(&mut m.net_caption);
                                });
                            });
                        b.row().spacing(12).children(|b| {
                            for (k, name) in ["Uptime", "Processes", "Threads", "Switches"]
                                .iter()
                                .enumerate()
                            {
                                b.card()
                                    .flex(1)
                                    .spacing(2)
                                    .insets(Insets::xy(16, 12))
                                    .children(|b| {
                                        b.caption(name);
                                        b.heading("").bind(&mut m.tiles[k]);
                                    });
                            }
                        });
                    });
                    m.processes = b.column().fill().visible(false).children(|b| {
                        b.row().insets(Insets::xy(16, 10)).spacing(8).children(|b| {
                            b.text_field("")
                                .placeholder("Filter by name or PID")
                                .width(260)
                                .on_change(Msg::Filter)
                                .bind(&mut m.filter);
                            b.spacer();
                            b.button("End process")
                                .icon(Icon::Close)
                                .enabled(false)
                                .on_click(Msg::End)
                                .tooltip(if m.resource.is_some() {
                                    "End the selected process (not the desktop's own)"
                                } else {
                                    "Not permitted: open the System Monitor from the launcher"
                                })
                                .bind(&mut m.end_button);
                        });
                        b.separator();
                        b.row().fill().align_items(Align::Stretch).children(|b| {
                            b.list(Table::new())
                                .columns(vec![
                                    Column::flex("Name", 1),
                                    Column::fixed("PID", 64).right(),
                                    Column::fixed("State", 96),
                                    Column::fixed("CPU", 84).right(),
                                    Column::fixed("Memory", 96).right(),
                                    Column::fixed("Threads", 96).right(),
                                ])
                                .header(true)
                                .fill()
                                .on_header_click(Msg::Sort)
                                .on_select(Msg::Select)
                                .bind(&mut m.table);
                            b.separator().width(1).bind(&mut m.side[0]);
                            b.column()
                                .width(300)
                                .style(PanelStyle::Window)
                                .bind(&mut m.side[1])
                                .children(|b| {
                                    m.detail_empty = b
                                        .column()
                                        .fill()
                                        .padding(24)
                                        .spacing(10)
                                        .justify(Justify::Center)
                                        .children(|b| {
                                            b.icon(Icon::Cpu, 32)
                                                .tone(Tone::Dim)
                                                .align(Align::Center);
                                            b.label(
                                                "Select a process to see its details and threads.",
                                            )
                                            .dim()
                                            .wrap()
                                            .text_align(TextAlign::Center);
                                        });
                                    m.detail = b
                                        .column()
                                        .fill()
                                        .padding(16)
                                        .spacing(10)
                                        .visible(false)
                                        .children(|b| {
                                            b.column().spacing(2).children(|b| {
                                                b.heading("").bind(&mut m.detail_name);
                                                b.caption("").bind(&mut m.detail_ids);
                                            });
                                            b.card().spacing(0).insets(Insets::xy(14, 6)).children(
                                                |b| {
                                                    for (k, name) in DETAIL_ROWS.iter().enumerate()
                                                    {
                                                        b.row()
                                                            .spacing(12)
                                                            .min_height(26)
                                                            .children(|b| {
                                                                b.label(name)
                                                                    .dim()
                                                                    .small()
                                                                    .width(70);
                                                                b.label("")
                                                                    .small()
                                                                    .fill()
                                                                    .bind(&mut m.detail_values[k]);
                                                            });
                                                    }
                                                },
                                            );
                                            b.label("Threads").dim().small();
                                            b.list(Threads::default())
                                                .columns(vec![
                                                    Column::flex("Name", 1),
                                                    Column::fixed("State", 84),
                                                    Column::fixed("CPU", 74).right(),
                                                ])
                                                .header(true)
                                                .row_height(26)
                                                .fill()
                                                .bind(&mut m.threads);
                                        });
                                });
                        });
                    });
                });
                b.row()
                    .insets(Insets::new(16, 6, 12, 6))
                    .spacing(12)
                    .style(PanelStyle::StatusBar)
                    .children(|b| {
                        b.label("").small().dim().fill().bind(&mut m.status);
                        b.label("").small().dim().bind(&mut m.cost);
                        b.segmented(&["0.5 s", "1 s", "2 s"], 1)
                            .on_select(Msg::Rate)
                            .tooltip("Update interval");
                    });
            });
        });
        ui.set_list_sort(m.table, Some((Col::Cpu.index(), true)));
        m.sample(ui);
        m
    }

    fn sample(&mut self, ui: &mut Ui<Msg>) {
        let t0 = Instant::now();
        let Ok(si) = sysinfo::system() else { return };
        let now_ms = si.uptime_ns / 1_000_000;
        // A pause (minimized) longer than a few periods: start the deltas afresh.
        if self.last_ms != 0 && now_ms.saturating_sub(self.last_ms) > 3 * self.period {
            self.cpu.reset();
            self.net.reset();
        }
        let dt_ms = now_ms.saturating_sub(self.last_ms);
        if let Some(load) = self.cpu.sample(si.uptime_ns, &si.idle_ns) {
            self.cpu_hist.push(now_ms, load.total);
            for c in 0..self.ncpu {
                self.core_hist[c].push(now_ms, load.per_cpu[c]);
            }
        }
        let used = si.total_ram.saturating_sub(si.free_ram);
        self.total_ram = si.total_ram;
        self.mem_hist
            .push(now_ms, used as f32 / si.total_ram.max(1) as f32);
        self.sample_net(ui, si.uptime_ns, now_ms);
        let procs = sysinfo::processes().unwrap_or_default();
        self.protected.clear();
        let mut up = procs.iter().find(|p| p.pid == self.me).map(|p| p.parent);
        while let Some(pid) = up.filter(|&p| p != 0 && !self.protected.contains(&p)) {
            self.protected.push(pid);
            up = procs.iter().find(|p| p.pid == pid).map(|p| p.parent);
        }
        self.mem_split.clear();
        self.mem_split.extend(
            procs
                .iter()
                .map(|p| (p.pid, p.private_bytes, p.shared_bytes)),
        );
        let mut proc_mem = 0;
        if let Some(t) = ui.list_model_mut_rows::<Table>(self.table) {
            let samples = procs.iter().map(|p| {
                // Private memory plus a share of shared buffers: the column adds up to what
                // processes really use (window buffers are mapped by the compositor too).
                proc_mem += p.pss_bytes;
                ProcSample {
                    pid: p.pid,
                    parent: p.parent,
                    name: sysinfo::name_str(&p.name),
                    state: p.state,
                    threads: p.threads,
                    cpu_ns: p.cpu_ns,
                    mem: p.pss_bytes,
                    handles: p.handles,
                    start_ns: p.start_ns,
                }
            });
            t.update(samples, si.uptime_ns, self.ncpu);
            self.own_cpu = t.find(self.me).map_or(0.0, |p| p.cpu);
        }
        self.refresh_table(ui);
        if self.tab == 1 {
            self.update_detail(ui, si.uptime_ns);
        }
        // Figures.
        let f = &mut self.text;
        if let Some((_, v)) = self.cpu_hist.last() {
            fmt::percent0(f, v);
            ui.set_text(self.cpu_value, f);
        }
        fmt::bytes(f, used);
        fmt::bytes(&mut self.text2, si.total_ram);
        let mem = format!("{} / {}", f, self.text2);
        ui.set_text(self.mem_value, &mem);
        let mut heap = String::new();
        fmt::bytes(&mut heap, si.kernel_heap);
        let mut pm = String::new();
        fmt::bytes(&mut pm, proc_mem);
        let mut free = String::new();
        fmt::bytes(&mut free, si.free_ram);
        ui.set_text(
            self.mem_caption,
            &format!("Apps {pm} \u{b7} kernel {heap} \u{b7} free {free}"),
        );
        ui.set_text(
            self.cpu_caption,
            &format!(
                "Last 2 minutes \u{b7} {} CPU{} \u{b7} {} processes",
                self.ncpu,
                if self.ncpu == 1 { "" } else { "s" },
                si.process_count
            ),
        );
        fmt::duration(f, si.uptime_ns);
        ui.set_text(self.tiles[0], f);
        fmt::int(f, si.process_count as u64);
        ui.set_text(self.tiles[1], f);
        fmt::int(f, si.thread_count as u64);
        ui.set_text(self.tiles[2], f);
        if self.last_switches != 0 && dt_ms > 0 {
            let rate = si.context_switches.saturating_sub(self.last_switches) * 1000 / dt_ms;
            ui.set_text(self.tiles[3], &format!("{rate} / s"));
        }
        self.last_switches = si.context_switches;
        self.last_ms = now_ms;
        let cpu_now = self.cpu_hist.last().map_or(0.0, |s| s.1);
        let mut cpu_txt = String::new();
        fmt::percent0(&mut cpu_txt, cpu_now);
        ui.set_text(
            self.status,
            &format!(
                "{} processes \u{b7} {} threads \u{b7} CPU {} \u{b7} memory {}",
                si.process_count, si.thread_count, cpu_txt, mem
            ),
        );
        let t_model = t0.elapsed().as_nanos() as u64;
        if self.tab == 0 {
            self.draw_graphs(ui);
        }
        // Own cost: CPU time of this sample (exponential average) and the share of the
        // machine this process used over the last interval.
        let cost = t0.elapsed().as_nanos() as u64;
        self.cost_ns = if self.samples == 0 {
            cost
        } else {
            (self.cost_ns * 7 + cost) / 8
        };
        self.samples += 1;
        fmt::percent(&mut self.text2, self.own_cpu);
        let own = format!(
            "Monitor: {} CPU \u{b7} {} \u{b5}s per update",
            self.text2,
            self.cost_ns / 1000
        );
        ui.set_text(self.cost, &own);
        if self.trace {
            let own_mem = ui
                .list_model::<Table>(self.table)
                .and_then(|t| t.find(self.me))
                .map_or(0, |p| p.mem);
            println!(
                "monitor: sample {} cost {} us (model {} us, graphs {} us) cpu {} procs {} own {} mem {} KiB net {} {} B/s top {}",
                self.samples,
                cost / 1000,
                t_model / 1000,
                (cost - t_model) / 1000,
                cpu_txt,
                procs.len(),
                self.text2,
                own_mem / 1024,
                self.net_rx.last().map_or(0, |s| s.1 as u64),
                self.net_tx.last().map_or(0, |s| s.1 as u64),
                self.top_name(ui)
            );
        }
    }

    /// One `net_info`: throughput since the last sample, totals, the card's texts.
    fn sample_net(&mut self, ui: &mut Ui<Msg>, uptime_ns: u64, now_ms: u64) {
        let i = vibe_rt::net::interface().ok();
        let state = match &i {
            Some(i) if i.present => NetState::Up,
            Some(i) if i.disabled => NetState::Off,
            _ => NetState::NoAdapter,
        };
        if state != self.net_state {
            self.net_state = state;
            self.net.reset();
            self.net_rx.clear();
            self.net_tx.clear();
        }
        let (rates, caption) = match (state, &i) {
            (NetState::Up, Some(i)) => {
                let (rx, tx) = (i.raw.rx_bytes, i.raw.tx_bytes);
                self.net_totals = (rx, tx);
                if let Some((r, t)) = self.net.sample(uptime_ns, rx, tx) {
                    self.net_rx.push(now_ms, r);
                    self.net_tx.push(now_ms, t);
                }
                let (r, t) = (
                    self.net_rx.last().map_or(0.0, |s| s.1),
                    self.net_tx.last().map_or(0.0, |s| s.1),
                );
                let mut a = String::new();
                fmt::rate(&mut a, r);
                fmt::rate(&mut self.text2, t);
                let rates = format!("{a} in \u{b7} {} out", self.text2);
                fmt::bytes(&mut a, rx);
                fmt::bytes(&mut self.text2, tx);
                (rates, format!("Total {a} in \u{b7} {} out", self.text2))
            }
            (NetState::Off, _) => (String::new(), String::from("net=off on the command line")),
            _ => (String::new(), String::new()),
        };
        if self.narrow {
            ui.set_text(self.net_caption, &rates);
        } else {
            ui.set_text(self.net_rates, &rates);
            ui.set_text(self.net_caption, &caption);
        }
    }

    /// Re-sorts / re-filters the table and repaints only the rows that changed; keeps the
    /// selected process selected wherever it moved.
    fn refresh_table(&mut self, ui: &mut Ui<Msg>) {
        self.changed.clear();
        let mut sel_row = None;
        if let Some(t) = ui.list_model_mut_rows::<Table>(self.table) {
            t.refresh(&mut self.changed);
            sel_row = self.selected.and_then(|pid| t.row_of(pid));
        }
        ui.list_rows_changed(self.table, self.changed.iter().copied());
        if ui.selected(self.table) != sel_row {
            ui.set_selected(self.table, sel_row);
        }
        let can_end = self.resource.is_some()
            && sel_row.is_some()
            && self.selected.is_some_and(|p| !self.protected.contains(&p));
        ui.set_enabled(self.end_button, can_end);
    }

    /// Ends the selected process through a handle opened by pid.
    fn end_selected(&mut self, ui: &mut Ui<Msg>) {
        let (Some(pid), Some(res)) = (self.selected, self.resource.as_ref()) else {
            return;
        };
        if self.protected.contains(&pid) {
            return;
        }
        let r = vibe_rt::process::Process::open(
            res,
            pid,
            vibe_rt::abi::rights::BASIC | vibe_rt::abi::rights::MANAGE,
        )
        .and_then(|p| p.kill());
        match r {
            Ok(()) => println!("monitor: ended pid {}", pid),
            Err(e) => println!("monitor: cannot end pid {}: {:?}", pid, e),
        }
        self.sample(ui);
    }

    /// Name in the first row (for `--trace`).
    fn top_name(&self, ui: &Ui<Msg>) -> String {
        let t = ui.list_model::<Table>(self.table);
        String::from(
            t.and_then(|t| t.lines().first())
                .map_or("-", |l| l.cells[0].as_str()),
        )
    }

    fn update_detail(&mut self, ui: &mut Ui<Msg>, uptime_ns: u64) {
        let p = self
            .selected
            .and_then(|pid| ui.list_model::<Table>(self.table)?.find(pid).cloned());
        ui.set_visible(self.detail, p.is_some());
        ui.set_visible(self.detail_empty, p.is_none());
        let Some(p) = p else { return };
        ui.set_text(self.detail_name, &p.name);
        ui.set_text(
            self.detail_ids,
            &format!("PID {} \u{b7} parent {}", p.pid, p.parent),
        );
        let mut s = String::new();
        let mut v: [String; 6] = Default::default();
        v[0].push_str(state_name(p.state));
        fmt::duration(&mut s, uptime_ns.saturating_sub(p.start_ns));
        v[1] = format!("{s} ago");
        fmt::percent(&mut v[2], p.cpu);
        fmt::cpu_time(&mut v[3], p.cpu_ns);
        fmt::bytes(&mut v[4], p.mem);
        // What it uses (private + its share of shared buffers), then what it maps shared.
        if let Some(&(_, _, shared)) = self.mem_split.iter().find(|m| m.0 == p.pid)
            && shared > 0
        {
            fmt::bytes(&mut s, shared);
            v[4].push_str(" \u{b7} ");
            v[4].push_str(&s);
            v[4].push_str(" shared");
        }
        fmt::int(&mut v[5], p.handles as u64);
        for (k, text) in v.iter().enumerate() {
            ui.set_text(self.detail_values[k], text);
        }
        let threads = sysinfo::threads().unwrap_or_default();
        self.changed.clear();
        if let Some(t) = ui.list_model_mut_rows::<Threads>(self.threads) {
            let samples = threads
                .iter()
                .filter(|t| t.pid == p.pid)
                .map(|t| ThreadSample {
                    tid: t.tid,
                    name: sysinfo::name_str(&t.name),
                    state: t.state,
                    cpu: t.cpu,
                    cpu_ns: t.cpu_ns,
                });
            // Thread times are read now, not at the last sample: stamp them with now.
            t.update(
                p.pid,
                samples,
                Instant::now().as_nanos(),
                self.ncpu,
                &mut self.changed,
            );
        }
        ui.list_rows_changed(self.threads, self.changed.iter().copied());
    }

    /// The graph style; `t` scales the line width.
    fn style(&self, t: &Theme, color: Color, label: Option<&'static str>) -> Style<'static> {
        Style {
            color,
            line: t.pxf(1.75),
            grid: true,
            grid_ms: 20_000,
            top_label: label,
            span_ms: SPAN_MS,
            max_gap_ms: self.period * 5 / 2,
            max: 1.0,
        }
    }

    fn draw_graphs(&mut self, ui: &mut Ui<Msg>) {
        self.draw_cpu(ui);
        self.draw_mem(ui);
        self.draw_cores(ui);
        self.draw_net(ui);
    }

    /// Received (filled) and sent (line) on one auto-scaled axis, or why there is nothing.
    fn draw_net(&mut self, ui: &mut Ui<Msg>) {
        let now = self.now_ms();
        let (rx_c, tx_c) = network_colors(ui.theme().dark);
        let top = peak(&self.net_rx, now, SPAN_MS).max(peak(&self.net_tx, now, SPAN_MS));
        let mut lead = String::new();
        fmt::scale(&mut lead, scale_for(top));
        let st = Style {
            top_label: None,
            max: scale_for(top) as f32,
            ..self.style(ui.theme(), rx_c, None)
        };
        let empty = match self.net_state {
            NetState::Up => None,
            NetState::Off => Some("Networking is off"),
            _ => Some("No network adapter"),
        };
        let (rx, tx, painter) = (&self.net_rx, &self.net_tx, &mut self.painter);
        ui.draw_canvas(self.net_graph, |d| {
            let t = *d.theme;
            let r = Rect::new(0, 0, d.size().w, d.size().h);
            if let Some(why) = empty {
                d.canvas.fill_rect(r, t.colors.surface);
                let st = vibe_gfx::TextStyle::new(t.fonts.ui, t.small_size, t.colors.text_dim);
                let w = vibe_gfx::measure(&st, why) as i32;
                let p = Point::new((r.w - w) / 2, r.h / 2 + t.px(4));
                vibe_gfx::draw_text(&mut d.canvas, d.glyphs, &st, p, why);
                return;
            }
            painter.paint(&mut d.canvas, d.glyphs, &t, r, rx, now, &st);
            painter.line(&mut d.canvas, r, tx, now, &Style { color: tx_c, ..st });
            painter.legend(
                &mut d.canvas,
                d.glyphs,
                &t,
                r,
                &lead,
                &[(rx_c, "in"), (tx_c, "out")],
            );
        });
    }

    fn now_ms(&self) -> u64 {
        self.last_ms
    }

    fn draw_cpu(&mut self, ui: &mut Ui<Msg>) {
        let (h, now) = (&self.cpu_hist, self.now_ms());
        let st = self.style(ui.theme(), ui.theme().colors.accent, Some("100 %"));
        let painter = &mut self.painter;
        ui.draw_canvas(self.cpu_graph, |d| {
            let r = Rect::new(0, 0, d.size().w, d.size().h);
            painter.paint(&mut d.canvas, d.glyphs, d.theme, r, h, now, &st);
        });
    }

    fn draw_mem(&mut self, ui: &mut Ui<Msg>) {
        let (h, now) = (&self.mem_hist, self.now_ms());
        let st = self.style(ui.theme(), memory_color(ui.theme().dark), None);
        let painter = &mut self.painter;
        ui.draw_canvas(self.mem_graph, |d| {
            let r = Rect::new(0, 0, d.size().w, d.size().h);
            painter.paint(&mut d.canvas, d.glyphs, d.theme, r, h, now, &st);
        });
    }

    fn draw_cores(&mut self, ui: &mut Ui<Msg>) {
        let now = self.now_ms();
        let st = Style {
            grid: false,
            line: ui.theme().pxf(1.5),
            ..self.style(ui.theme(), ui.theme().colors.accent, None)
        };
        let (n, hist, painter) = (self.ncpu, &self.core_hist, &mut self.painter);
        ui.draw_canvas(self.cores, |d| {
            let t = *d.theme;
            let size = d.size();
            d.canvas
                .fill_rect(Rect::new(0, 0, size.w, size.h), t.colors.surface);
            let px = |v: i32| t.px(v);
            let cols = n.min(4) as i32;
            let gap = px(16);
            let w = (size.w - gap * (cols - 1)) / cols;
            let small = vibe_gfx::TextStyle::new(t.fonts.ui, t.small_size, t.colors.text_dim);
            let strong = vibe_gfx::TextStyle::new(t.fonts.ui, t.small_size, t.colors.text);
            let mut s = String::new();
            for (c, h) in hist.iter().enumerate().take(n) {
                let (col, row) = ((c % 4) as i32, (c / 4) as i32);
                let x = col * (w + gap);
                let y = row * px(CORE_ROW_H);
                let label = format!("CPU {c}");
                vibe_gfx::draw_text(
                    &mut d.canvas,
                    d.glyphs,
                    &small,
                    Point::new(x, y + px(12)),
                    &label,
                );
                let v = h.last().map_or(0.0, |s| s.1);
                fmt::percent0(&mut s, v);
                let vw = vibe_gfx::measure(&strong, &s) as i32;
                vibe_gfx::draw_text(
                    &mut d.canvas,
                    d.glyphs,
                    &strong,
                    Point::new(x + w - vw, y + px(12)),
                    &s,
                );
                let g = Rect::new(x, y + px(20), w, px(CORE_ROW_H - 30));
                painter.paint(&mut d.canvas, d.glyphs, &t, g, h, now, &st);
                let l = t.line();
                d.canvas
                    .stroke_rounded_rect(g.outset(l), t.pxf(3.0), l as f32, t.colors.border);
            }
        });
    }
}

impl App for Monitor {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Sample => self.sample(ui),
            Msg::Tab(i) => {
                self.tab = i;
                ui.set_visible(self.overview, i == 0);
                ui.set_visible(self.processes, i == 1);
                if i == 0 {
                    self.draw_graphs(ui);
                } else {
                    let up = self.last_ms * 1_000_000;
                    self.update_detail(ui, up);
                }
            }
            Msg::Rate(i) => {
                let p = RATES_MS[i.min(2)];
                if p != self.period {
                    self.cx.cancel(self.timer);
                    self.period = p;
                    self.timer = self.cx.every_visible(p, Msg::Sample);
                }
            }
            Msg::Cpu(CanvasEvent::Resized(_)) => self.draw_cpu(ui),
            Msg::Mem(CanvasEvent::Resized(_)) => self.draw_mem(ui),
            Msg::Cores(CanvasEvent::Resized(_)) => self.draw_cores(ui),
            Msg::Net(CanvasEvent::Resized(_)) => self.draw_net(ui),
            Msg::Width(CanvasEvent::Resized(sz)) => {
                // The detail pane needs room beside a readable table; the cost figure
                // gives way to the status text in narrow windows. (Logical widths.)
                let sz = Size::new(ui.scale().logical(sz.w), ui.scale().logical(sz.h));
                let wide = sz.w >= 820;
                for id in self.side {
                    ui.set_visible(id, wide);
                }
                ui.set_visible(self.cost, sz.w >= 760);
                let role = if sz.w >= 760 { TextRole::Title } else { TextRole::Heading };
                ui.set_role(self.cpu_value, role);
                ui.set_role(self.mem_value, role);
                // The rates move from beside the network title to its caption.
                self.narrow = sz.w < 760;
                ui.set_visible(self.net_rates, !self.narrow);
            }
            Msg::Width(_) => {}
            Msg::Cpu(_) | Msg::Mem(_) | Msg::Cores(_) | Msg::Net(_) => {}
            Msg::Sort(i) => {
                let Some(col) = Col::from_index(i) else {
                    return;
                };
                let mut sort = None;
                if let Some(t) = ui.list_model_mut_rows::<Table>(self.table) {
                    t.click_column(col);
                    sort = Some(t.sort());
                }
                ui.set_list_sort(self.table, sort.map(|(c, d)| (c.index(), d)));
                self.refresh_table(ui);
                if self.trace
                    && let Some((c, d)) = sort
                {
                    println!(
                        "monitor: sort {:?} {} top {}",
                        c,
                        if d { "desc" } else { "asc" },
                        self.top_name(ui)
                    );
                }
            }
            Msg::End => self.end_selected(ui),
            Msg::Select(k) => {
                self.selected = ui.list_model::<Table>(self.table).and_then(|t| t.pid_at(k));
                let can_end = self.resource.is_some()
                    && self.selected.is_some_and(|p| !self.protected.contains(&p));
                ui.set_enabled(self.end_button, can_end);
                if self.trace {
                    println!("monitor: selected pid {}", self.selected.unwrap_or(0));
                }
                let up = self.last_ms * 1_000_000;
                self.update_detail(ui, up);
            }
            Msg::Filter => {
                let f = String::from(ui.text(self.filter));
                if let Some(t) = ui.list_model_mut_rows::<Table>(self.table) {
                    t.set_filter(&f);
                }
                self.refresh_table(ui);
                if self.trace {
                    let rows = ui
                        .list_model::<Table>(self.table)
                        .map_or(0, |t| t.lines().len());
                    println!(
                        "monitor: filter \"{}\" rows {} top {}",
                        f,
                        rows,
                        self.top_name(ui)
                    );
                }
            }
        }
    }
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("System Monitor", 860, 600)
            .app("System Monitor", Icon::Cpu)
            .min_size(560, 420),
        Monitor::new,
    )
}
