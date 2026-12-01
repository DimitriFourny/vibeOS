//! The modal layer: one subtree laid out over the whole window, above a dimmed backdrop,
//! that receives all input while it is open (dialogs). The window content underneath keeps
//! its state and is repainted as usual, it just gets no input and no focus.

use vibe_gfx::Color;

use crate::build::Builder;
use crate::node::{Align, WidgetId, NIL};
use crate::ui::Ui;
use crate::widgets::{Axis, Kind, Panel, PanelStyle};

impl<M: Clone + 'static> Ui<M> {
    /// Opens a modal layer (closing any open one): the window is dimmed and `f` builds the
    /// content, centred (usually one `card` with a fixed width). Input outside it is
    /// swallowed, Tab cycles inside it, Enter/Escape find default/cancel buttons inside it,
    /// [`Ui::on_key`] is suspended (see [`Ui::on_modal_key`]). Focus a widget of it with
    /// [`Ui::focus`]; the previous focus comes back on [`Ui::close_modal`].
    pub fn open_modal(&mut self, f: impl FnOnce(&mut Builder<'_, M>)) -> WidgetId {
        self.close_modal();
        let core = &mut self.core;
        core.close_popup(false);
        let dark = core.theme.dark;
        let mut scrim = Panel::new(Axis::Stack);
        scrim.style = PanelStyle::Fill(Color::BLACK.fade(if dark { 110 } else { 64 }));
        let root = core.alloc(Kind::Panel(scrim));
        let holder = core.alloc(Kind::Panel(Panel::new(Axis::Column)));
        core.nodes[holder as usize].lp.align = Some(Align::Center);
        core.nodes[holder as usize].parent = root;
        core.nodes[root as usize].children.push(holder);
        core.modal = root;
        core.modal_restore = core.focused;
        core.set_focus(NIL, false);
        if core.capture != NIL {
            core.capture = NIL;
        }
        core.pointer_reset();
        core.full = true;
        f(&mut Builder::new(self, holder));
        self.core.id(root)
    }

    /// Closes the modal layer (no effect if none is open) and gives the focus back.
    pub fn close_modal(&mut self) {
        let m = self.core.modal;
        if m == NIL {
            return;
        }
        self.core.close_popup(false);
        self.core.set_focus(NIL, false);
        self.core.free_subtree(m);
        self.core.modal = NIL;
        self.core.full = true;
        self.modal_key_hook = None;
        let core = &self.core;
        self.handlers.retain(|(id, _, _)| core.index(*id).is_some());
        let r = core::mem::replace(&mut self.core.modal_restore, NIL);
        if r != NIL && self.core.nodes[r as usize].alive && self.core.shown(r as usize) {
            self.core.set_focus(r, false);
        }
        self.core.pointer_reset();
    }

    /// True while a modal layer is open.
    pub fn modal_open(&self) -> bool {
        self.core.modal != NIL
    }

    /// Like [`Ui::on_key`] (keys nothing in the dialog used, with the focused widget), for the
    /// open modal layer; removed when it closes.
    pub fn on_modal_key(&mut self, f: impl FnMut(crate::event::Key, crate::event::Modifiers, Option<WidgetId>) -> Option<M> + 'static) {
        self.modal_key_hook = Some(alloc::boxed::Box::new(f));
        self.core.want_keys = true;
    }
}
