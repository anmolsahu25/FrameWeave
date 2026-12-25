//! The Wayland side: what each request from the application means.
use super::{compose::{Image, Rect}, Kind, Role, State, Surface, Window};
use std::{fs::File, os::unix::fs::FileExt, sync::{Arc, Mutex}};
use wayland_protocols::xdg::{decoration::zv1::server::{zxdg_decoration_manager_v1::{self, ZxdgDecorationManagerV1}, zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1}},
    shell::server::{xdg_popup::{self, XdgPopup}, xdg_positioner::{self, Anchor, ConstraintAdjustment, Gravity, XdgPositioner}, xdg_surface::{self, XdgSurface}, xdg_toplevel::{self, XdgToplevel}, xdg_wm_base::{self, XdgWmBase}}};
use wayland_server::{backend::ClientId, protocol::{wl_buffer::{self, WlBuffer}, wl_callback::{self, WlCallback}, wl_compositor::{self, WlCompositor}, wl_keyboard::{self, WlKeyboard},
    wl_output::{self, WlOutput}, wl_pointer::{self, WlPointer}, wl_region::{self, WlRegion}, wl_seat::{self, WlSeat}, wl_shm::{self, Format, WlShm}, wl_shm_pool::{self, WlShmPool},
    wl_subcompositor::{self, WlSubcompositor}, wl_subsurface::{self, WlSubsurface}, wl_surface::{self, WlSurface}, wl_touch::{self, WlTouch}},
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum};

const MAX_SIDE: i32 = 16384;

macro_rules! global { ($t:ty) => { impl GlobalDispatch<$t, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, r: New<$t>, _: &(), i: &mut DataInit<'_, Self>) { i.init(r, ()); } } } }
macro_rules! inert { ($t:ty, $m:ident) => { impl Dispatch<$t, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &$t, _: $m::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {} } } }
global!(WlCompositor); global!(WlSubcompositor); global!(XdgWmBase); global!(ZxdgDecorationManagerV1);
inert!(WlCallback, wl_callback); inert!(WlOutput, wl_output); inert!(WlTouch, wl_touch);

// ---- pixels ----
pub struct Pool { file: Arc<File>, size: Mutex<i32> }
pub struct Buffer { file: Arc<File>, offset: i32, w: i32, h: i32, stride: i32, opaque: bool }

pub fn read_buffer(b: &WlBuffer) -> Result<Image, String> {
    let d = b.data::<Buffer>().ok_or("unknown buffer type")?;
    let (row, stride) = (d.w as usize * 4, d.stride as usize);
    let mut raw = vec![0; stride * (d.h as usize - 1) + row];
    d.file.read_exact_at(&mut raw, d.offset as u64).map_err(|e| e.to_string())?;
    if stride != row {
        for y in 1..d.h as usize { raw.copy_within(y * stride..y * stride + row, y * row); }
        raw.truncate(row * d.h as usize);
    }
    Ok(Image { w: d.w, h: d.h, data: raw, opaque: d.opaque })
}

/// True when a buffer of this shape lies wholly inside its pool.
fn fits(offset: i32, w: i32, h: i32, stride: i32, pool: i32) -> bool {
    offset >= 0 && (1..=MAX_SIDE).contains(&w) && (1..=MAX_SIDE).contains(&h) && stride as i64 >= w as i64 * 4
        && offset as i64 + stride as i64 * h as i64 <= pool as i64
}

impl GlobalDispatch<WlShm, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, r: New<WlShm>, _: &(), i: &mut DataInit<'_, Self>) {
        let s = i.init(r, ());
        s.format(Format::Argb8888); s.format(Format::Xrgb8888);
    }
}
impl Dispatch<WlShm, ()> for State {
    fn request(_: &mut Self, _: &Client, r: &WlShm, q: wl_shm::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        if let wl_shm::Request::CreatePool { id, fd, size } = q {
            i.init(id, Pool { file: Arc::new(File::from(fd)), size: Mutex::new(size) });
            if size <= 0 { r.post_error(wl_shm::Error::InvalidStride, "pool size must be positive"); }
        }
    }
}
impl Dispatch<WlShmPool, Pool> for State {
    fn request(_: &mut Self, _: &Client, r: &WlShmPool, q: wl_shm_pool::Request, p: &Pool, _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        match q {
            wl_shm_pool::Request::CreateBuffer { id, offset, width: w, height: h, stride, format } => {
                let ok = fits(offset, w, h, stride, *p.size.lock().unwrap());
                let known = matches!(format, WEnum::Value(Format::Argb8888 | Format::Xrgb8888));
                i.init(id, Buffer { file: p.file.clone(), offset, w, h, stride, opaque: format == WEnum::Value(Format::Xrgb8888) });
                if !known { r.post_error(wl_shm::Error::InvalidFormat, "format was not advertised"); }
                else if !ok { r.post_error(wl_shm::Error::InvalidStride, "buffer does not fit its pool"); }
            }
            wl_shm_pool::Request::Resize { size } => { let mut s = p.size.lock().unwrap(); *s = size.max(*s); }
            _ => {}
        }
    }
}
impl Dispatch<WlBuffer, Buffer> for State { fn request(_: &mut Self, _: &Client, _: &WlBuffer, _: wl_buffer::Request, _: &Buffer, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {} }

// ---- surfaces ----
type Region = Mutex<Vec<(bool, Rect)>>;
impl Dispatch<WlCompositor, ()> for State {
    fn request(s: &mut Self, _: &Client, _: &WlCompositor, q: wl_compositor::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        match q {
            wl_compositor::Request::CreateSurface { id } => {
                let res = i.init(id, ());
                let oid = res.id();
                s.surfaces.insert(oid.clone(), Surface { res, pending: Default::default(), cached: Default::default(), image: None, input: None, role: Role::None, stack: vec![oid], parent: None, pos: (0, 0), next_pos: None, sync: true });
            }
            wl_compositor::Request::CreateRegion { id } => { i.init(id, Region::default()); }
            _ => {}
        }
    }
}

impl Dispatch<WlRegion, Region> for State {
    fn request(_: &mut Self, _: &Client, _: &WlRegion, q: wl_region::Request, r: &Region, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        let (add, rect) = match q {
            wl_region::Request::Add { x, y, width: w, height: h } => (true, Rect { x, y, w, h }),
            wl_region::Request::Subtract { x, y, width: w, height: h } => (false, Rect { x, y, w, h }),
            _ => return,
        };
        r.lock().unwrap().push((add, rect));
    }
}
impl Dispatch<WlSurface, ()> for State {
    fn request(s: &mut Self, _: &Client, r: &WlSurface, q: wl_surface::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        use wl_surface::Request as Q;
        let Some(f) = s.surfaces.get_mut(&r.id()) else { return };
        match q {
            Q::Attach { buffer, .. } => f.pending.buffer = Some(buffer),
            Q::Frame { callback } => { let c = i.init(callback, ()); f.pending.callbacks.push(c); }
            Q::SetInputRegion { region } => f.pending.input = Some(region.and_then(|g| g.data::<Region>().map(|g| g.lock().unwrap().clone()))),
            Q::Commit => s.commit(&r.id()),
            _ => {}
        }
    }
    fn destroyed(s: &mut Self, _: ClientId, r: &WlSurface, _: &()) { s.drop_surface(&r.id()); }
}
impl Dispatch<WlSubcompositor, ()> for State {
    fn request(s: &mut Self, _: &Client, r: &WlSubcompositor, q: wl_subcompositor::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        if let wl_subcompositor::Request::GetSubsurface { id, surface, parent } = q {
            let (c, p) = (surface.id(), parent.id());
            i.init(id, surface.clone());
            let free = s.surfaces.get(&c).is_some_and(|x| matches!(x.role, Role::None | Role::Sub) && x.parent.is_none());
            // The parent chain must not lead back to the child, or every tree walk would loop.
            if !free || s.root_of(&p) == c { r.post_error(wl_subcompositor::Error::BadSurface, "surface cannot become this subsurface"); return; }
            if let Some(x) = s.surfaces.get_mut(&c) { x.role = Role::Sub; x.parent = Some(p.clone()); x.sync = true; }
            if let Some(x) = s.surfaces.get_mut(&p) { x.stack.push(c); }
        }
    }
}
impl Dispatch<WlSubsurface, WlSurface> for State {
    fn request(s: &mut Self, _: &Client, r: &WlSubsurface, q: wl_subsurface::Request, d: &WlSurface, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        use wl_subsurface::Request as Q;
        let id = d.id();
        match q {
            Q::SetPosition { x, y } => if let Some(f) = s.surfaces.get_mut(&id) { f.next_pos = Some((x, y)); },
            Q::SetSync => if let Some(f) = s.surfaces.get_mut(&id) { f.sync = true; },
            Q::SetDesync => {
                if let Some(f) = s.surfaces.get_mut(&id) { f.sync = false; }
                if !s.synced(&id) { s.apply(&id); s.committed(&id); }
            }
            Q::PlaceAbove { ref sibling } | Q::PlaceBelow { ref sibling } => {
                let above = matches!(q, Q::PlaceAbove { .. });
                let Some(p) = s.surfaces.get(&id).and_then(|f| f.parent.clone()).and_then(|p| s.surfaces.get_mut(&p)) else { return };
                if sibling.id() == id || !p.stack.contains(&sibling.id()) { r.post_error(wl_subsurface::Error::BadSurface, "not a sibling"); return; }
                p.stack.retain(|x| *x != id);
                let at = p.stack.iter().position(|x| *x == sibling.id()).unwrap() + above as usize;
                p.stack.insert(at, id);
            }
            _ => {}
        }
    }
    fn destroyed(s: &mut Self, _: ClientId, _: &WlSubsurface, d: &WlSurface) {
        let id = d.id();
        let root = s.root_of(&id);
        let Some(p) = s.surfaces.get_mut(&id).and_then(|f| f.parent.take()) else { return };
        if let Some(p) = s.surfaces.get_mut(&p) { p.stack.retain(|x| *x != id); }
        s.dirty.push(root);
    }
}

// ---- windows ----
impl Dispatch<XdgWmBase, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &XdgWmBase, q: xdg_wm_base::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        match q {
            xdg_wm_base::Request::CreatePositioner { id } => { i.init(id, Mutex::new(Positioner::default())); }
            xdg_wm_base::Request::GetXdgSurface { id, surface } => { i.init(id, surface); }
            _ => {}
        }
    }
}
impl State {
    fn window_of(&self, s: &WlSurface) -> Option<u32> { match self.surfaces.get(&s.id())?.role { Role::Window(w) => Some(w), _ => None } }
    fn add_window(&mut self, id: u32, surface: &WlSurface, xdg: &XdgSurface, kind: Kind) {
        if let Some(s) = self.surfaces.get_mut(&surface.id()) { s.role = Role::Window(id); }
        self.windows.insert(id, Window { id, surface: surface.id(), xdg: xdg.clone(), kind, size: (1, 1), content: (0, 0), geometry: None, next_geometry: None, configured: false, mapped: false,
            sent_serial: 0, acked_serial: 0, maximized: false, fullscreen: false, resize_seq: 0, limits: ((0, 0), (0, 0)) });
    }
}
impl Dispatch<XdgSurface, WlSurface> for State {
    fn request(s: &mut Self, _: &Client, r: &XdgSurface, q: xdg_surface::Request, d: &WlSurface, _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        use xdg_surface::Request as Q;
        let free = s.surfaces.get(&d.id()).is_some_and(|x| x.role == Role::None);
        match q {
            Q::GetToplevel { id } => {
                let win = s.x.new_id();
                let t = i.init(id, win);
                if !free { r.post_error(xdg_surface::Error::AlreadyConstructed, "surface already has a role"); return; }
                s.x.create(win, None);
                s.add_window(win, d, r, Kind::Toplevel(t));
            }
            Q::GetPopup { id, parent, positioner } => {
                let win = s.x.new_id();
                let popup = i.init(id, win);
                let pos = *positioner.data::<Mutex<Positioner>>().unwrap().lock().unwrap();
                if !free { r.post_error(xdg_surface::Error::AlreadyConstructed, "surface already has a role"); return; }
                let Some(pw) = parent.and_then(|p| s.window_of(p.data::<WlSurface>()?)) else { popup.popup_done(); return };
                let (ox, oy) = s.x.origin(pw);
                let rel = pos.place((ox, oy), s.x.screen_size());
                s.x.create(win, Some(pw));
                s.add_window(win, d, r, Kind::Popup { popup, parent: pw, rel, grab: false });
            }
            Q::SetWindowGeometry { x, y, width: w, height: h } => if let Some(k) = s.window_of(d).and_then(|w| s.windows.get_mut(&w)) {
                k.next_geometry = Some(Rect { x, y, w: w.min(MAX_SIDE), h: h.min(MAX_SIDE) });
            },
            Q::AckConfigure { serial } => if let Some(k) = s.window_of(d).and_then(|w| s.windows.get_mut(&w)) { k.acked_serial = serial; },
            _ => {}
        }
    }
}
impl Dispatch<XdgToplevel, u32> for State {
    fn request(s: &mut Self, _: &Client, _: &XdgToplevel, q: xdg_toplevel::Request, id: &u32, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        use xdg_toplevel::Request as Q;
        let id = *id;
        let Some(w) = s.windows.get_mut(&id) else { return };
        match q {
            Q::SetTitle { title } => s.x.title(id, &title),
            Q::SetAppId { app_id } => s.x.class(id, &app_id),
            Q::SetParent { parent } => { let p = parent.and_then(|p| p.data::<u32>().copied()); s.x.transient(id, p); }
            Q::SetMinSize { width, height } => { w.limits.0 = (width, height); let l = w.limits; s.x.limits(id, l); }
            Q::SetMaxSize { width, height } => { w.limits.1 = (width, height); let l = w.limits; s.x.limits(id, l); }
            Q::SetMaximized | Q::UnsetMaximized => { let on = matches!(q, Q::SetMaximized); if w.mapped { s.x.state(id, on, "_NET_WM_STATE_MAXIMIZED") } else { w.maximized = on } }
            Q::SetFullscreen { .. } | Q::UnsetFullscreen => { let on = matches!(q, Q::SetFullscreen { .. }); if w.mapped { s.x.state(id, on, "_NET_WM_STATE_FULLSCREEN") } else { w.fullscreen = on } }
            Q::SetMinimized => s.x.minimize(id),
            Q::Move { .. } => { s.x.drag(id, 8); s.buttons = 0; }
            Q::Resize { edges, .. } => {
                // xdg edges to _NET_WM_MOVERESIZE directions
                let dir = match u32::from(edges) { 1 => 1, 2 => 5, 4 => 7, 5 => 0, 6 => 6, 8 => 3, 9 => 2, 10 => 4, _ => return };
                s.x.drag(id, dir); s.buttons = 0;
            }
            _ => {}
        }
    }
    fn destroyed(s: &mut Self, _: ClientId, _: &XdgToplevel, id: &u32) { s.drop_window(*id); }
}
impl Dispatch<XdgPopup, u32> for State {
    fn request(s: &mut Self, _: &Client, _: &XdgPopup, q: xdg_popup::Request, id: &u32, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let (xdg_popup::Request::Grab { .. }, Some(Window { kind: Kind::Popup { grab, .. }, .. })) = (q, s.windows.get_mut(id)) { *grab = true; }
    }
    fn destroyed(s: &mut Self, _: ClientId, _: &XdgPopup, id: &u32) {
        let parent = match s.windows.get(id).map(|w| &w.kind) { Some(Kind::Popup { grab: true, parent, .. }) => Some(*parent), _ => None };
        s.drop_window(*id);
        if let Some(p) = parent {
            // Closing a submenu hands the grab back to the menu that opened it.
            if matches!(s.windows.get(&p), Some(Window { mapped: true, kind: Kind::Popup { grab: true, .. }, .. })) { s.x.grab(p); } else { s.x.ungrab(); }
        }
    }
}

#[derive(Clone, Copy)]
pub struct Positioner { size: (i32, i32), anchor: Rect, edge: Anchor, gravity: Gravity, adjust: ConstraintAdjustment, offset: (i32, i32) }
impl Default for Positioner {
    fn default() -> Self { Positioner { size: (1, 1), anchor: Rect::default(), edge: Anchor::None, gravity: Gravity::None, adjust: ConstraintAdjustment::empty(), offset: (0, 0) } }
}
impl Positioner {
    /// Popup rectangle relative to its parent, kept on screen as far as the app allows.
    fn place(&self, origin: (i32, i32), screen: (i32, i32)) -> Rect {
        // -1 left/top, 0 centre, 1 right/bottom
        let dir = |v: u32| match v { 1 => (0, -1), 2 => (0, 1), 3 => (-1, 0), 4 => (1, 0), 5 => (-1, -1), 6 => (-1, 1), 7 => (1, -1), 8 => (1, 1), _ => (0, 0) };
        let (e, g) = (dir(self.edge as u32), dir(self.gravity as u32));
        let axis = |at: i32, len: i32, size: i32, off: i32, e: i32, g: i32| {
            at + match e { -1 => 0, 0 => len / 2, _ => len } + match g { -1 => -size, 0 => -size / 2, _ => 0 } + off
        };
        let fix = |at, len, size, off, e: i32, g: i32, o: i32, max: i32, flip, slide| {
            let p = axis(at, len, size, off, e, g);
            let ok = |p: i32| p + o >= 0 && p + o + size <= max;
            if ok(p) { return p; }
            if flip { let f = axis(at, len, size, -off, -e, -g); if ok(f) { return f; } }
            if slide { return p.min(max - size - o).max(-o); }
            p
        };
        use ConstraintAdjustment as C;
        let a = self.anchor;
        Rect {
            x: fix(a.x, a.w, self.size.0, self.offset.0, e.0, g.0, origin.0, screen.0, self.adjust.contains(C::FlipX), self.adjust.contains(C::SlideX)),
            y: fix(a.y, a.h, self.size.1, self.offset.1, e.1, g.1, origin.1, screen.1, self.adjust.contains(C::FlipY), self.adjust.contains(C::SlideY)),
            w: self.size.0, h: self.size.1,
        }
    }
}
impl Dispatch<XdgPositioner, Mutex<Positioner>> for State {
    fn request(_: &mut Self, _: &Client, r: &XdgPositioner, q: xdg_positioner::Request, d: &Mutex<Positioner>, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        use xdg_positioner::Request as Q;
        let mut p = d.lock().unwrap();
        // Bounds keep the placement arithmetic far from overflow.
        let ok = |v: i32| v.clamp(-1_000_000, 1_000_000);
        match q {
            Q::SetSize { width: w, height: h } => if w < 1 || h < 1 { r.post_error(xdg_positioner::Error::InvalidInput, "size must be positive") } else { p.size = (w.min(MAX_SIDE), h.min(MAX_SIDE)) },
            Q::SetAnchorRect { x, y, width: w, height: h } => p.anchor = Rect { x: ok(x), y: ok(y), w: ok(w), h: ok(h) },
            Q::SetAnchor { anchor: WEnum::Value(a) } => p.edge = a,
            Q::SetGravity { gravity: WEnum::Value(g) } => p.gravity = g,
            Q::SetConstraintAdjustment { constraint_adjustment: WEnum::Value(c) } => p.adjust = c,
            Q::SetOffset { x, y } => p.offset = (ok(x), ok(y)),
            _ => {}
        }
    }
}
impl Dispatch<ZxdgDecorationManagerV1, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &ZxdgDecorationManagerV1, q: zxdg_decoration_manager_v1::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, .. } = q {
            // The X11 window manager already draws a title bar.
            i.init(id, ()).configure(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        }
    }
}
inert!(ZxdgToplevelDecorationV1, zxdg_toplevel_decoration_v1);

// ---- screen and input devices ----
impl GlobalDispatch<WlOutput, ()> for State {
    fn bind(s: &mut Self, _: &DisplayHandle, _: &Client, r: New<WlOutput>, _: &(), i: &mut DataInit<'_, Self>) {
        let o = i.init(r, ());
        let ((w, h), (mw, mh)) = (s.x.screen_size(), s.x.screen_mm());
        o.geometry(0, 0, mw, mh, wl_output::Subpixel::Unknown, "FrameWeave".into(), "X11".into(), wl_output::Transform::Normal);
        o.mode(wl_output::Mode::Current | wl_output::Mode::Preferred, w, h, 60_000);
        if o.version() >= 2 { o.scale(1); }
        if o.version() >= 4 { o.name("X11-1".into()); }
        if o.version() >= 2 { o.done(); }
    }
}
impl GlobalDispatch<WlSeat, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, r: New<WlSeat>, _: &(), i: &mut DataInit<'_, Self>) {
        let s = i.init(r, ());
        s.capabilities(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard);
        if s.version() >= 2 { s.name("seat0".into()); }
    }
}
impl Dispatch<WlSeat, ()> for State {
    fn request(s: &mut Self, _: &Client, _: &WlSeat, q: wl_seat::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        use std::os::fd::AsFd;
        match q {
            wl_seat::Request::GetPointer { id } => { let p = i.init(id, ()); s.pointers.push(p); }
            wl_seat::Request::GetKeyboard { id } => {
                let k = i.init(id, ());
                k.keymap(wl_keyboard::KeymapFormat::XkbV1, s.keymap.0.as_fd(), s.keymap.1);
                if k.version() >= 4 { k.repeat_info(25, 500); }
                s.keyboards.push(k.clone());
                if let Some(f) = s.focus.clone() { s.keyboard_enter(&k, &f); }
            }
            wl_seat::Request::GetTouch { id } => { i.init(id, ()); }
            _ => {}
        }
    }
}
impl Dispatch<WlKeyboard, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &WlKeyboard, _: wl_keyboard::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
    fn destroyed(s: &mut Self, _: ClientId, r: &WlKeyboard, _: &()) { s.keyboards.retain(|k| k != r); }
}
impl Dispatch<WlPointer, ()> for State {
    fn request(s: &mut Self, _: &Client, r: &WlPointer, q: wl_pointer::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let wl_pointer::Request::SetCursor { surface, hotspot_x, hotspot_y, .. } = q {
            // Only the application under the pointer may change it.
            let owner = s.hover.as_ref().and_then(|h| s.surfaces.get(&h.0)).is_some_and(|f| f.res.id().same_client_as(&r.id()));
            if !owner { return; }
            s.cursor = surface.map(|c| (c.id(), hotspot_x, hotspot_y));
            if let Some(c) = s.cursor.as_ref().map(|c| c.0.clone()) { if let Some(f) = s.surfaces.get_mut(&c) { if f.role == Role::None { f.role = Role::Cursor; } } }
            s.update_cursor();
        }
    }
    fn destroyed(s: &mut Self, _: ClientId, r: &WlPointer, _: &()) { s.pointers.retain(|p| p != r); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_buffers_outside_their_pool() {
        assert!(fits(0, 10, 10, 40, 400));
        assert!(!fits(4, 10, 10, 40, 400));
        assert!(!fits(0, 10, 10, 39, 400));
        assert!(!fits(-4, 10, 10, 40, 400));
        assert!(!fits(0, 0, 10, 40, 400));
        assert!(!fits(0, 16000, 16000, i32::MAX, i32::MAX));
    }
    #[test]
    fn popups_flip_then_slide() {
        let mut p = Positioner { size: (100, 50), anchor: Rect { x: 0, y: 0, w: 20, h: 20 }, edge: Anchor::BottomLeft, gravity: Gravity::BottomRight, ..Default::default() };
        assert_eq!(p.place((0, 0), (800, 600)), Rect { x: 0, y: 20, w: 100, h: 50 });
        p.adjust = ConstraintAdjustment::FlipY | ConstraintAdjustment::SlideX;
        assert_eq!(p.place((750, 560), (800, 600)), Rect { x: -50, y: -50, w: 100, h: 50 });
    }
}
