//! The window's widget tree (built once) and the handles the app keeps to it.

use files_core::listing::Listing;
use vibe_ui::*;

use crate::app::{Cmd, Msg};
use crate::places::Places;

/// Sidebar width.
pub const SIDEBAR_W: i32 = 188;

#[derive(Default)]
pub struct W {
    pub back: WidgetId,
    pub forward: WidgetId,
    pub up: WidgetId,
    pub path: WidgetId,
    pub search: WidgetId,
    pub new_folder: WidgetId,
    pub refresh: WidgetId,
    pub more: WidgetId,
    pub info: WidgetId,
    pub info_error: WidgetId,
    pub info_note: WidgetId,
    pub info_text: WidgetId,
    pub sidebar: WidgetId,
    pub favourites: WidgetId,
    pub locations: WidgetId,
    pub list: WidgetId,
    pub empty: WidgetId,
    pub empty_icon: WidgetId,
    pub empty_title: WidgetId,
    pub empty_detail: WidgetId,
    pub opbar: WidgetId,
    pub op_text: WidgetId,
    pub op_progress: WidgetId,
    pub lock: WidgetId,
    pub status: WidgetId,
    pub free: WidgetId,
    pub usage: WidgetId,
}

fn section(b: &mut Builder<'_, Msg>, title: &str) {
    b.row().insets(Insets::new(12, 10, 0, 4)).children(|b| {
        b.label(title).small().dim();
    });
}

pub fn build(ui: &mut Ui<Msg>, w: &mut W, favourites: Places, locations: Places, listing: Listing) {
    let (nf, nl) = (favourites.0.len() as i32, locations.0.len() as i32);
    let cols = listing.columns();
    ui.build(|b| {
        b.stack().fill().children(|b| {
            b.column().fill().children(|b| {
                // Toolbar.
                b.row()
                    .insets(Insets::xy(10, 8))
                    .spacing(4)
                    .style(PanelStyle::Toolbar)
                    .children(|b| {
                        b.icon_button(Icon::ChevronLeft)
                            .tooltip("Back (Alt+Left)")
                            .on_click(Msg::Back)
                            .bind(&mut w.back);
                        b.icon_button(Icon::ChevronRight)
                            .tooltip("Forward (Alt+Right)")
                            .on_click(Msg::Forward)
                            .bind(&mut w.forward);
                        b.icon_button(Icon::ArrowUp)
                            .tooltip("Enclosing folder (Alt+Up)")
                            .on_click(Msg::Up)
                            .bind(&mut w.up);
                        b.text_field("")
                            .fill()
                            .min_width(80)
                            .on_submit(Msg::PathSubmit)
                            .bind(&mut w.path);
                        b.text_field("")
                            .placeholder("Filter")
                            .width(168)
                            .on_change(Msg::Filter)
                            .bind(&mut w.search);
                        b.icon_button(Icon::Plus)
                            .tooltip("New folder (Ctrl+Shift+N)")
                            .on_click(Msg::Cmd(Cmd::NewFolder))
                            .bind(&mut w.new_folder);
                        b.icon_button(Icon::Refresh)
                            .tooltip("Refresh (F5)")
                            .on_click(Msg::Refresh)
                            .bind(&mut w.refresh);
                        b.icon_button(Icon::More)
                            .tooltip("More")
                            .on_click(Msg::More)
                            .bind(&mut w.more);
                    });
                // Messages (errors, notes), hidden until needed.
                b.row()
                    .insets(Insets::new(16, 6, 8, 6))
                    .spacing(10)
                    .style(PanelStyle::Toolbar)
                    .visible(false)
                    .bind(&mut w.info)
                    .children(|b| {
                        b.icon(Icon::Warning, 18)
                            .tone(Tone::Danger)
                            .bind(&mut w.info_error);
                        b.icon(Icon::Info, 18)
                            .tone(Tone::Accent)
                            .bind(&mut w.info_note);
                        b.label("").max_lines(2).fill().bind(&mut w.info_text);
                        b.icon_button(Icon::Close)
                            .tooltip("Dismiss")
                            .on_click(Msg::DismissInfo);
                    });
                b.row().fill().align_items(Align::Stretch).children(|b| {
                    b.column()
                        .width(SIDEBAR_W)
                        .insets(Insets::new(8, 4, 8, 8))
                        .style(PanelStyle::Sidebar)
                        .bind(&mut w.sidebar)
                        .children(|b| {
                            section(b, "PLACES");
                            b.list(favourites)
                                .row_height(32)
                                .height(32 * nf)
                                .transparent()
                                .on_select(Msg::Place)
                                .bind(&mut w.favourites);
                            section(b, "LOCATIONS");
                            b.list(locations)
                                .row_height(32)
                                .height(32 * nl)
                                .transparent()
                                .on_select(Msg::Location)
                                .bind(&mut w.locations);
                            b.spacer();
                        });
                    b.stack().fill().children(|b| {
                        b.list(listing)
                            .columns(cols)
                            .header(true)
                            .fill()
                            .multi_select()
                            .on_select(|_| Msg::Select)
                            .on_activate(Msg::Activate)
                            .on_context_menu(Msg::Context)
                            .on_header_click(Msg::Header)
                            .bind(&mut w.list);
                        // Empty / error state, over the list (labels let clicks through).
                        b.column()
                            .fill()
                            .insets(Insets::new(24, 30, 24, 24))
                            .spacing(8)
                            .justify(Justify::Center)
                            .align_items(Align::Center)
                            .visible(false)
                            .bind(&mut w.empty)
                            .children(|b| {
                                b.icon(Icon::Folder, 44)
                                    .tone(Tone::Dim)
                                    .bind(&mut w.empty_icon);
                                b.heading("This folder is empty").bind(&mut w.empty_title);
                                b.label("")
                                    .dim()
                                    .text_align(TextAlign::Center)
                                    .max_lines(3)
                                    .bind(&mut w.empty_detail);
                            });
                    });
                });
                // A long operation in progress.
                b.row()
                    .insets(Insets::new(14, 6, 10, 6))
                    .spacing(12)
                    .style(PanelStyle::StatusBar)
                    .visible(false)
                    .bind(&mut w.opbar)
                    .children(|b| {
                        b.label("").small().fill().bind(&mut w.op_text);
                        b.progress(0.0).width(180).bind(&mut w.op_progress);
                        b.button("Cancel").flat().on_click(Msg::CancelOp);
                    });
                b.row()
                    .insets(Insets::xy(14, 6))
                    .spacing(8)
                    .style(PanelStyle::StatusBar)
                    .children(|b| {
                        b.icon(Icon::Lock, 14)
                            .tone(Tone::Dim)
                            .visible(false)
                            .bind(&mut w.lock);
                        b.label("").small().dim().fill().bind(&mut w.status);
                        b.label("").small().dim().bind(&mut w.free);
                        b.progress(0.0).width(72).bind(&mut w.usage);
                    });
            });
        });
    });
}
