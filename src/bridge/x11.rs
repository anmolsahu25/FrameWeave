//! The X11 side: windows, painting, and turning X11 input into Wayland input.
use super::{compose::Image, keymap, Kind, State};
use anyhow::{Context, Result};
use rustix::fs::{memfd_create, MemfdFlags};
use std::{collections::HashMap, io::Write, os::fd::{AsFd, BorrowedFd, OwnedFd}, sync::Arc};
use wayland_server::{backend::ObjectId, protocol::{wl_keyboard::{KeyState, WlKeyboard}, wl_pointer::{Axis, AxisSource, ButtonState, WlPointer}}, Resource};
use x11rb::{connection::{Connection, RequestConnection}, protocol::{render::{self, ConnectionExt as _}, xfixes::{self, ConnectionExt as _}, xkb::{self, ConnectionExt as _}, xproto::*, Event},
    rust_connection::RustConnection, wrapper::ConnectionExt as _, properties::WmSizeHints};

pub struct X {
    pub c: RustConnection,
    root: Window,
    screen: Screen,
    gc: Gcontext,
    gc32: Option<(Gcontext, render::Pictformat)>,
    /// 32-bit visual and colormap, used for windows only while a compositing manager runs.
    argb: Option<(Visualid, Colormap)>,
    pub helper: Window,
    atoms: HashMap<String, Atom>,
}

const ATOMS: &[&str] = &["WM_PROTOCOLS", "WM_DELETE_WINDOW", "WM_CHANGE_STATE", "_NET_WM_NAME", "UTF8_STRING", "_NET_WM_STATE", "_NET_WM_STATE_FULLSCREEN", "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ", "_NET_WM_MOVERESIZE", "_NET_WM_WINDOW_TYPE", "_NET_WM_WINDOW_TYPE_POPUP_MENU", "CLIPBOARD", "TARGETS", "INCR", "FRAMEWEAVE_CLIP"];

impl X {
    pub fn connect() -> Result<Self> {
        let (c, n) = x11rb::connect(None)?;
        let screen = c.setup().roots[n].clone();
        let root = screen.root;
        let names: Vec<_> = ATOMS.iter().map(|a| c.intern_atom(false, a.as_bytes())).collect::<Result<_, _>>()?;
        let mut atoms = HashMap::new();
        for (a, k) in ATOMS.iter().zip(names) { atoms.insert(a.to_string(), k.reply()?.atom); }

        let gc = c.generate_id()?;
        c.create_gc(gc, root, &CreateGCAux::new().graphics_exposures(0))?;
        let helper = c.generate_id()?;
        c.create_window(0, helper, root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;

        c.xfixes_query_version(5, 0)?.reply().context("X server lacks XFixes")?;
        c.xfixes_select_selection_input(helper, atoms["CLIPBOARD"], xfixes::SelectionEventMask::SET_SELECTION_OWNER)?;
        c.xkb_use_extension(1, 0)?.reply().context("X server lacks XKB")?;
        let kbd: u16 = xkb::ID::USE_CORE_KBD.into();
        c.xkb_per_client_flags(kbd, xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT, xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT, 0u32.into(), 0u32.into(), 0u32.into())?.reply()?;
        let st = xkb::EventType::STATE_NOTIFY;
        c.xkb_select_events(kbd, 0u16.into(), st, 0u16.into(), 0u16.into(), &xkb::SelectEventsAux::new())?.check()?;

        // ARGB pointers need a 32-bit pixmap and a matching Render format.
        let gc32 = (|| {
            c.render_query_version(0, 11).ok()?.reply().ok()?;
            let f = c.render_query_pict_formats().ok()?.reply().ok()?;
            let f = f.formats.iter().find(|f| f.depth == 32 && f.direct.alpha_mask == 255 && f.direct.alpha_shift == 24 && f.direct.red_shift == 16)?.id;
            let (p, g) = (c.generate_id().ok()?, c.generate_id().ok()?);
            c.create_pixmap(32, p, root, 1, 1).ok()?;
            c.create_gc(g, p, &CreateGCAux::new()).ok()?;
            c.free_pixmap(p).ok()?;
            Some((g, f))
        })();
        let argb = (|| {
            let owner = c.intern_atom(false, format!("_NET_WM_CM_S{n}").as_bytes()).ok()?.reply().ok()?.atom;
            if gc32.is_none() || c.get_selection_owner(owner).ok()?.reply().ok()?.owner == x11rb::NONE { return None; }
            let v = screen.allowed_depths.iter().find(|d| d.depth == 32)?.visuals.iter().find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0xff0000)?.visual_id;
            let m = c.generate_id().ok()?;
            c.create_colormap(ColormapAlloc::NONE, m, root, v).ok()?;
            Some((v, m))
        })();
        anyhow::ensure!(screen.root_depth == 24, "the X11 screen is {}-bit; only 24-bit screens are supported", screen.root_depth);
        anyhow::ensure!(c.setup().image_byte_order == ImageOrder::LSB_FIRST, "big-endian X servers are not supported");
        c.prefetch_maximum_request_bytes();
        Ok(X { c, root, screen, gc, gc32, argb, helper, atoms })
    }
    pub fn atom(&self, n: &str) -> Atom { self.atoms[n] }
    pub fn fd(&self) -> BorrowedFd<'_> { self.c.stream().as_fd() }
    pub fn flush(&self) -> Result<()> { Ok(self.c.flush()?) }
    pub fn new_id(&self) -> u32 { self.c.generate_id().expect("X11 ids exhausted") }
    pub fn screen_size(&self) -> (i32, i32) { (self.screen.width_in_pixels as i32, self.screen.height_in_pixels as i32) }
    pub fn screen_mm(&self) -> (i32, i32) { (self.screen.width_in_millimeters as i32, self.screen.height_in_millimeters as i32) }

    pub fn create(&self, id: Window, popup_of: Option<Window>) {
        let ev = EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::KEY_PRESS | EventMask::KEY_RELEASE | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION | EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW | EventMask::FOCUS_CHANGE | EventMask::PROPERTY_CHANGE;
        // No background: the server must not clear between our frames, which would flicker.
        let aux = CreateWindowAux::new().event_mask(ev).bit_gravity(Gravity::NORTH_WEST).override_redirect(popup_of.is_some() as u32);
        let (depth, visual, aux) = match self.argb { Some((v, m)) => (32, v, aux.colormap(m).border_pixel(0)), None => (24, self.screen.root_visual, aux) };
        let _ = self.c.create_window(depth, id, self.root, 0, 0, 1, 1, 0, WindowClass::INPUT_OUTPUT, visual, &aux);
        let _ = self.c.change_property32(PropMode::REPLACE, id, self.atom("WM_PROTOCOLS"), AtomEnum::ATOM, &[self.atom("WM_DELETE_WINDOW")]);
        // Input hint set: window managers may focus us.
        let _ = self.c.change_property32(PropMode::REPLACE, id, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, &[1, 1, 0, 0, 0, 0, 0, 0, 0]);
        if let Some(p) = popup_of {
            self.transient(id, Some(p));
            let _ = self.c.change_property32(PropMode::REPLACE, id, self.atom("_NET_WM_WINDOW_TYPE"), AtomEnum::ATOM, &[self.atom("_NET_WM_WINDOW_TYPE_POPUP_MENU")]);
        }
    }
    pub fn destroy(&self, id: Window) { let _ = self.c.destroy_window(id); }
    pub fn map(&self, id: Window) { let _ = self.c.map_window(id); }
    pub fn unmap(&self, id: Window) { let _ = self.c.unmap_window(id); }
    pub fn grab(&self, id: Window) {
        let ev = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        // Owner events: clicks in our own windows arrive normally, clicks elsewhere arrive here.
        let _ = self.c.grab_pointer(true, id, ev, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, x11rb::NONE, x11rb::CURRENT_TIME);
    }
    pub fn ungrab(&self) { let _ = self.c.ungrab_pointer(x11rb::CURRENT_TIME); }
    pub fn origin(&self, id: Window) -> (i32, i32) {
        self.c.translate_coordinates(id, self.root, 0, 0).ok().and_then(|k| k.reply().ok()).map_or((0, 0), |r| (r.dst_x as i32, r.dst_y as i32))
    }
    /// Returns the request number, to recognise events that predate it.
    pub fn resize(&self, id: Window, pos: Option<(i32, i32)>, (w, h): (i32, i32)) -> Option<u16> {
        let mut a = ConfigureWindowAux::new().width(w as u32).height(h as u32);
        if let Some((x, y)) = pos { a = a.x(x).y(y); }
        self.c.configure_window(id, &a).ok().map(|k| k.sequence_number() as u16)
    }
    pub fn title(&self, id: Window, t: &str) {
        let _ = self.c.change_property8(PropMode::REPLACE, id, self.atom("_NET_WM_NAME"), self.atom("UTF8_STRING"), t.as_bytes());
        let _ = self.c.change_property8(PropMode::REPLACE, id, AtomEnum::WM_NAME, self.atom("UTF8_STRING"), t.as_bytes());
    }
    pub fn class(&self, id: Window, t: &str) {
        let t = t.replace('\0', "");
        let _ = self.c.change_property8(PropMode::REPLACE, id, AtomEnum::WM_CLASS, AtomEnum::STRING, format!("{t}\0{t}\0").as_bytes());
    }
    pub fn transient(&self, id: Window, p: Option<Window>) {
        let _ = match p { Some(p) => self.c.change_property32(PropMode::REPLACE, id, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[p]), None => self.c.delete_property(id, AtomEnum::WM_TRANSIENT_FOR.into()) };
    }
    pub fn limits(&self, id: Window, (min, max): ((i32, i32), (i32, i32))) {
        let mut h = WmSizeHints::new();
        if min.0 > 0 || min.1 > 0 { h.min_size = Some((min.0.max(1), min.1.max(1))); }
        if max.0 > 0 || max.1 > 0 { h.max_size = Some((if max.0 > 0 { max.0 } else { 32767 }, if max.1 > 0 { max.1 } else { 32767 })); }
        let _ = h.set_normal_hints(&self.c, id);
    }
    fn states(&self, name: &str) -> Vec<Atom> {
        if name.ends_with("MAXIMIZED") { vec![self.atom("_NET_WM_STATE_MAXIMIZED_VERT"), self.atom("_NET_WM_STATE_MAXIMIZED_HORZ")] } else { vec![self.atom(name)] }
    }
    pub fn initial_state(&self, id: Window, name: &str) { let _ = self.c.change_property32(PropMode::APPEND, id, self.atom("_NET_WM_STATE"), AtomEnum::ATOM, &self.states(name)); }
    fn ask_wm(&self, id: Window, kind: &str, data: [u32; 5]) {
        let e = ClientMessageEvent::new(32, id, self.atom(kind), data);
        let _ = self.c.send_event(false, self.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT, e);
    }
    pub fn state(&self, id: Window, on: bool, name: &str) {
        let s = self.states(name);
        self.ask_wm(id, "_NET_WM_STATE", [on as u32, s[0], s.get(1).copied().unwrap_or(0), 1, 0]);
    }
    pub fn minimize(&self, id: Window) { self.ask_wm(id, "WM_CHANGE_STATE", [3, 0, 0, 0, 0]); }
    /// Hand an interactive move (8) or resize (0-7) to the window manager.
    pub fn drag(&self, id: Window, dir: u32) {
        let Some(p) = self.c.query_pointer(self.root).ok().and_then(|k| k.reply().ok()) else { return };
        self.ungrab();
        self.ask_wm(id, "_NET_WM_MOVERESIZE", [p.root_x as u32, p.root_y as u32, dir, 1, 1]);
    }

    /// Whether windows can be see-through.
    pub fn transparent(&self) -> bool { self.argb.is_some() }
    pub fn put(&self, id: Drawable, img: &Image) {
        match (self.argb, self.gc32) { (Some(_), Some((gc, _))) => self.put_with(id, gc, 32, img), _ => self.put_with(id, self.gc, 24, img) }
    }
    fn put_with(&self, id: Drawable, gc: Gcontext, depth: u8, img: &Image) {
        let row = img.w as usize * 4;
        let rows = ((self.c.maximum_request_bytes() - 64) / row).max(1);
        for (i, part) in img.data.chunks(rows * row).enumerate() {
            let _ = self.c.put_image(ImageFormat::Z_PIXMAP, id, gc, img.w as u16, (part.len() / row) as u16, 0, (i * rows) as i16, 0, depth, part);
        }
    }

    /// Set the pointer shape for a window and free the previous one.
    fn cursor(&self, win: Window, img: Option<(&Image, i32, i32)>, old: u32) -> u32 {
        let blank = Image { w: 1, h: 1, data: vec![0; 4], opaque: false };
        let (img, hx, hy) = img.unwrap_or((&blank, 0, 0));
        let Some((gc, format)) = self.gc32 else { return 0 };
        if img.w > 256 || img.h > 256 { return old; }
        let made = (|| -> Result<u32> {
            let (p, pic, cur) = (self.c.generate_id()?, self.c.generate_id()?, self.c.generate_id()?);
            self.c.create_pixmap(32, p, self.root, img.w as u16, img.h as u16)?;
            self.put_with(p, gc, 32, img);
            self.c.render_create_picture(pic, p, format, &render::CreatePictureAux::new())?;
            self.c.render_create_cursor(cur, pic, hx.clamp(0, img.w - 1) as u16, hy.clamp(0, img.h - 1) as u16)?;
            self.c.render_free_picture(pic)?;
            self.c.free_pixmap(p)?;
            self.c.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(cur))?;
            if old != 0 { self.c.free_cursor(old)?; }
            Ok(cur)
        })();
        made.unwrap_or(old)
    }

    pub fn keymap(&self) -> Result<(Arc<OwnedFd>, u32)> {
        let s = self.c.setup();
        let k = self.c.get_keyboard_mapping(s.min_keycode, s.max_keycode - s.min_keycode + 1)?.reply()?;
        let m = self.c.get_modifier_mapping()?.reply()?;
        let text = keymap::build(s.min_keycode, k.keysyms_per_keycode as usize, &k.keysyms, &m.keycodes);
        if std::env::var_os("FRAMEWEAVE_DUMP_KEYMAP").is_some() { eprintln!("{text}"); }
        let fd = memfd_create("frameweave-keymap", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
        let mut f = std::fs::File::from(fd);
        f.write_all(text.as_bytes())?;
        f.write_all(&[0])?;
        let fd = OwnedFd::from(f);
        // Every client gets this same file, so none may change it.
        use rustix::fs::SealFlags as S;
        rustix::fs::fcntl_add_seals(&fd, S::SHRINK | S::GROW | S::WRITE | S::SEAL)?;
        Ok((Arc::new(fd), text.len() as u32 + 1))
    }
}

impl State {
    pub fn x_events(&mut self) -> Result<()> {
        // During a drag the server can queue many sizes; only the newest matters.
        let mut sizes: HashMap<Window, ConfigureNotifyEvent> = HashMap::new();
        while let Some(e) = self.x.c.poll_for_event().context("the X server closed the connection")? {
            match e {
                Event::ConfigureNotify(e) => { sizes.insert(e.window, e); }
                e => self.x_event(e),
            }
        }
        for (_, e) in sizes { self.host_resized(e); }
        Ok(())
    }

    fn host_resized(&mut self, e: ConfigureNotifyEvent) {
        let Some(w) = self.windows.get_mut(&e.window) else { return };
        let new = (e.width as i32, e.height as i32);
        if !w.mapped || matches!(w.kind, Kind::Popup { .. }) || new == w.size || (e.sequence.wrapping_sub(w.resize_seq) as i16) < 0 { return; }
        w.size = new;
        let id = w.id;
        if new != w.content { self.configure(id, Some(new)); }
    }

    fn x_event(&mut self, e: Event) {
        match e {
            Event::Expose(e) if e.count == 0 => if let Some(s) = self.windows.get(&e.window).map(|w| w.surface.clone()) { if !self.dirty.contains(&s) { self.dirty.push(s); } },
            Event::ClientMessage(e) if e.data.as_data32()[0] == self.x.atom("WM_DELETE_WINDOW") => if let Some(Kind::Toplevel(t)) = self.windows.get(&e.window).map(|w| &w.kind) { t.close(); },
            Event::PropertyNotify(e) if e.atom == self.x.atom("_NET_WM_STATE") => self.wm_state(e.window),
            Event::FocusIn(e) if e.mode != NotifyMode::GRAB && e.detail != NotifyDetail::POINTER => self.set_focus(self.windows.get(&e.event).map(|w| w.surface.clone())),
            Event::FocusOut(e) if e.mode != NotifyMode::GRAB && e.detail != NotifyDetail::POINTER => {
                if self.windows.get(&e.event).is_some_and(|w| Some(&w.surface) == self.focus.as_ref()) { self.set_focus(None); }
            }
            Event::KeyPress(e) => self.key(e.detail as u32, true),
            Event::KeyRelease(e) => self.key(e.detail as u32, false),
            Event::XkbStateNotify(e) => {
                self.mods = (u16::from(e.base_mods) as u32, u16::from(e.latched_mods) as u32, u16::from(e.locked_mods) as u32, u8::from(e.group) as u32);
                self.send_mods();
            }
            Event::MotionNotify(e) => { self.motion(e.event, e.event_x as f64, e.event_y as f64); }
            Event::EnterNotify(e) if e.mode == NotifyMode::NORMAL || e.mode == NotifyMode::UNGRAB => { self.motion(e.event, e.event_x as f64, e.event_y as f64); }
            Event::LeaveNotify(e) if e.mode == NotifyMode::NORMAL && self.buttons == 0 && self.pointer_at.0 == e.event => self.set_hover(None, 0.0, 0.0),
            Event::ButtonPress(e) => self.button(e, true),
            Event::ButtonRelease(e) => self.button(e, false),
            Event::XfixesSelectionNotify(e) => self.x_clipboard_changed(e.owner),
            Event::SelectionRequest(e) => self.x_wants_clipboard(e),
            Event::SelectionNotify(e) => self.x_sent_clipboard(e),
            Event::Error(e) if std::env::var_os("FRAMEWEAVE_DEBUG").is_some() => eprintln!("frameweave: X11 error {e:?}"),
            _ => {}
        }
    }

    fn wm_state(&mut self, id: Window) {
        let Some(s) = self.x.c.get_property(false, id, self.x.atom("_NET_WM_STATE"), AtomEnum::ATOM, 0, 64).ok().and_then(|k| k.reply().ok()) else { return };
        let v: Vec<u32> = s.value32().map(|v| v.collect()).unwrap_or_default();
        let max = v.contains(&self.x.atom("_NET_WM_STATE_MAXIMIZED_VERT")) && v.contains(&self.x.atom("_NET_WM_STATE_MAXIMIZED_HORZ"));
        let full = v.contains(&self.x.atom("_NET_WM_STATE_FULLSCREEN"));
        let Some(w) = self.windows.get_mut(&id).filter(|w| w.mapped) else { return };
        if (w.maximized, w.fullscreen) != (max, full) { w.maximized = max; w.fullscreen = full; self.configure(id, None); }
    }

    // ---- keyboard ----
    fn keyboards_of(&self, s: &ObjectId) -> Vec<WlKeyboard> { self.keyboards.iter().filter(|k| k.id().same_client_as(s)).cloned().collect() }

    fn set_focus(&mut self, new: Option<ObjectId>) {
        if new == self.focus { return; }
        let old = self.focus.take();
        self.pressed.clear();
        if let Some(o) = &old {
            let serial = self.serial();
            if let Some(s) = self.surfaces.get(o) { for k in self.keyboards_of(o) { k.leave(serial, &s.res); } }
        }
        self.focus = new.clone();
        if let Some(n) = &new {
            self.offer_clipboard();
            for k in self.keyboards_of(n) { self.keyboard_enter(&k, n); }
        }
        // Applications draw active and inactive title bars differently.
        let ids: Vec<u32> = self.windows.values().filter(|w| w.mapped && matches!(w.kind, Kind::Toplevel(_)) && (Some(&w.surface) == old.as_ref() || Some(&w.surface) == new.as_ref())).map(|w| w.id).collect();
        for id in ids { self.configure(id, None); }
    }
    pub fn keyboard_enter(&mut self, k: &WlKeyboard, s: &ObjectId) {
        if !k.id().same_client_as(s) { return; }
        let serial = self.serial();
        let Some(f) = self.surfaces.get(s) else { return };
        k.enter(serial, &f.res, self.pressed.iter().flat_map(|c| (c - 8).to_ne_bytes()).collect());
        let m = self.mods;
        k.modifiers(serial, m.0, m.1, m.2, m.3);
    }
    fn send_mods(&mut self) {
        let (serial, m) = (self.serial(), self.mods);
        if let Some(f) = &self.focus { for k in self.keyboards_of(f) { k.modifiers(serial, m.0, m.1, m.2, m.3); } }
    }
    fn key(&mut self, code: u32, down: bool) {
        if code < 8 || down == self.pressed.contains(&code) { return; } // X11 auto-repeat; Wayland apps repeat by themselves
        if down { self.pressed.push(code); } else { self.pressed.retain(|c| *c != code); }
        let (serial, t) = (self.serial(), self.now());
        if let Some(f) = &self.focus { for k in self.keyboards_of(f) { k.key(serial, t, code - 8, if down { KeyState::Pressed } else { KeyState::Released }); } }
    }

    // ---- pointer ----
    fn hover_pointers(&self) -> Vec<WlPointer> {
        self.hover.as_ref().map(|(h, _)| self.pointers.iter().filter(|p| p.id().same_client_as(h)).cloned().collect()).unwrap_or_default()
    }
    fn frame(&self) { for p in self.hover_pointers() { if p.version() >= 5 { p.frame(); } } }

    fn set_hover(&mut self, new: Option<(ObjectId, u32)>, x: f64, y: f64) {
        if self.hover == new { return; }
        let serial = self.serial();
        if let Some(s) = self.hover.as_ref().and_then(|h| self.surfaces.get(&h.0)) { for p in self.hover_pointers() { p.leave(serial, &s.res); } self.frame(); }
        self.hover = new;
        if let Some(s) = self.hover.as_ref().and_then(|h| self.surfaces.get(&h.0)) { for p in self.hover_pointers() { p.enter(serial, &s.res, x, y); } self.frame(); }
    }
    /// Where a surface's origin sits inside its X11 window.
    fn offset(&self, id: &ObjectId, win: Window) -> (f64, f64) {
        let g = self.windows.get(&win).and_then(|w| w.geometry).unwrap_or_default();
        let (mut x, mut y, mut cur) = (-g.x as f64, -g.y as f64, Some(id.clone()));
        while let Some(s) = cur.and_then(|c| self.surfaces.get(&c)) { x += s.pos.0 as f64; y += s.pos.1 as f64; cur = s.parent.clone(); }
        (x, y)
    }
    fn motion(&mut self, win: Window, x: f64, y: f64) {
        self.pointer_at = (win, x, y);
        let t = self.now();
        // A held button keeps its surface, so drags continue past the edge.
        if let (Some((h, w)), true) = (self.hover.clone(), self.buttons > 0) {
            if w == win {
                let o = self.offset(&h, w);
                for p in self.hover_pointers() { p.motion(t, x - o.0, y - o.1); }
                return self.frame();
            }
        }
        let Some(w) = self.windows.get(&win) else { return self.set_hover(None, 0.0, 0.0) };
        let g = w.geometry.unwrap_or_default();
        match self.pick(&w.surface, x + g.x as f64, y + g.y as f64, 0) {
            None => self.set_hover(None, 0.0, 0.0),
            Some((id, sx, sy)) => {
                let next = Some((id, win));
                if self.hover == next { for p in self.hover_pointers() { p.motion(t, sx, sy); } self.frame(); } else { self.set_hover(next, sx, sy); }
            }
        }
    }
    fn button(&mut self, e: ButtonPressEvent, down: bool) {
        // A click outside every window of the app closes its open menus, innermost first.
        let inside = self.windows.get(&e.event).is_some_and(|w| e.event_x >= 0 && e.event_y >= 0 && (e.event_x as i32) < w.size.0 && (e.event_y as i32) < w.size.1);
        if down && !inside && self.buttons == 0 {
            let mut open: Vec<_> = self.windows.values().filter_map(|w| match &w.kind { Kind::Popup { popup, grab: true, .. } => Some((w.id, popup.clone())), _ => None }).collect();
            open.sort_by_key(|p| std::cmp::Reverse(p.0));
            for (_, p) in open { p.popup_done(); }
            self.x.ungrab();
            return;
        }
        if self.buttons == 0 { self.motion(e.event, e.event_x as f64, e.event_y as f64); }
        let (serial, t) = (self.serial(), self.now());
        let scroll = match e.detail { 4 => Some((Axis::VerticalScroll, -1)), 5 => Some((Axis::VerticalScroll, 1)), 6 => Some((Axis::HorizontalScroll, -1)), 7 => Some((Axis::HorizontalScroll, 1)), _ => None };
        if let Some((axis, n)) = scroll {
            if !down { return; }
            for p in self.hover_pointers() {
                if p.version() >= 5 { p.axis_source(AxisSource::Wheel); p.axis_discrete(axis, n); }
                p.axis(t, axis, n as f64 * 15.0);
            }
            return self.frame();
        }
        // Linux input codes for left, middle, right, back, forward
        let code = match e.detail { 1 => 0x110, 2 => 0x112, 3 => 0x111, 8 => 0x113, 9 => 0x114, _ => return };
        self.buttons = if down { self.buttons + 1 } else { self.buttons.saturating_sub(1) };
        for p in self.hover_pointers() { p.button(serial, t, code, if down { ButtonState::Pressed } else { ButtonState::Released }); }
        self.frame();
        if self.buttons == 0 { self.motion(e.event, e.event_x as f64, e.event_y as f64); }
    }
    pub fn update_cursor(&mut self) {
        let Some((_, win)) = self.hover else { return };
        let img = self.cursor.as_ref().and_then(|(id, x, y)| Some((self.surfaces.get(id)?.image.as_ref()?, *x, *y)));
        if self.cursor.is_some() && img.is_none() { return; } // its picture has not arrived yet
        self.cursor_id = self.x.cursor(win, img, self.cursor_id);
    }
}
