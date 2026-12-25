//! Real-time Wayland-to-X11 translator.
//!
//! To the application this is a small Wayland compositor. To the desktop it is an ordinary X11
//! client that opens one window per application window. Each surface update is copied into X11 as
//! it arrives and each X11 input event is sent on as a Wayland one.
//!
//! Buffers are read with pread rather than mmap: a client that shrinks its file mid-read gets a
//! failed read instead of crashing us with SIGBUS.
mod clipboard;
mod compose;
mod keymap;
mod wl;
mod x11;

use anyhow::{Context, Result};
use compose::{region_contains, Image, Rect};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::{collections::HashMap, os::fd::{AsFd, OwnedFd}, process::Command, sync::atomic::Ordering, sync::Arc, time::{Duration, Instant}};
use wayland_protocols::xdg::{decoration::zv1::server::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    shell::server::{xdg_popup::XdgPopup, xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, xdg_wm_base::XdgWmBase}};
use wayland_server::{backend::{ClientData, ObjectId}, protocol::{wl_buffer::WlBuffer, wl_callback::WlCallback, wl_compositor::WlCompositor,
    wl_data_device_manager::WlDataDeviceManager, wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
    wl_shm::WlShm, wl_subcompositor::WlSubcompositor, wl_surface::WlSurface}, Display, DisplayHandle, ListeningSocket, Resource};
use x11::X;

pub const FRAME: Duration = Duration::from_millis(16);

struct Client;
impl ClientData for Client {}

#[derive(Default)]
struct Pending {
    /// Some(None) means the client attached "no buffer".
    buffer: Option<Option<WlBuffer>>,
    callbacks: Vec<WlCallback>,
    input: Option<Option<Vec<(bool, Rect)>>>,
}

/// State a synchronised subsurface holds back until its parent commits.
#[derive(Default)]
struct Cached { image: Option<Option<Image>>, callbacks: Vec<WlCallback>, input: Option<Option<Vec<(bool, Rect)>>> }

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Role { #[default] None, Window(u32), Sub, Cursor }

struct Surface {
    res: WlSurface,
    pending: Pending,
    cached: Cached,
    image: Option<Image>,
    input: Option<Vec<(bool, Rect)>>,
    role: Role,
    /// Bottom to top, including this surface's own id.
    stack: Vec<ObjectId>,
    parent: Option<ObjectId>,
    pos: (i32, i32),
    next_pos: Option<(i32, i32)>,
    sync: bool,
}

enum Kind { Toplevel(XdgToplevel), Popup { popup: XdgPopup, parent: u32, rel: Rect, grab: bool } }

struct Window {
    id: u32,
    surface: ObjectId,
    xdg: XdgSurface,
    kind: Kind,
    /// Size of the X11 window.
    size: (i32, i32),
    /// Size of what the application last drew.
    content: (i32, i32),
    geometry: Option<Rect>,
    next_geometry: Option<Rect>,
    configured: bool,
    mapped: bool,
    sent_serial: u32,
    acked_serial: u32,
    maximized: bool,
    fullscreen: bool,
    /// X11 request number of our last resize; older ConfigureNotify events are stale.
    resize_seq: u16,
    limits: ((i32, i32), (i32, i32)),
}

pub struct State {
    dh: DisplayHandle,
    x: X,
    surfaces: HashMap<ObjectId, Surface>,
    windows: HashMap<u32, Window>,
    due: Vec<WlCallback>,
    dirty: Vec<ObjectId>,
    keyboards: Vec<WlKeyboard>,
    pointers: Vec<WlPointer>,
    serial: u32,
    focus: Option<ObjectId>,
    pressed: Vec<u32>,
    mods: (u32, u32, u32, u32),
    hover: Option<(ObjectId, u32)>,
    pointer_at: (u32, f64, f64),
    buttons: u32,
    cursor: Option<(ObjectId, i32, i32)>,
    cursor_id: u32,
    keymap: (Arc<OwnedFd>, u32),
    clip: clipboard::Clipboard,
    started: Instant,
}

impl State {
    fn serial(&mut self) -> u32 { self.serial = self.serial.wrapping_add(1).max(1); self.serial }
    fn now(&self) -> u32 { self.started.elapsed().as_millis() as u32 }

    fn root_of(&self, id: &ObjectId) -> ObjectId {
        let mut id = id.clone();
        while let Some(p) = self.surfaces.get(&id).and_then(|s| s.parent.clone()) { id = p; }
        id
    }
    fn synced(&self, id: &ObjectId) -> bool {
        let mut cur = Some(id.clone());
        while let Some(s) = cur.and_then(|i| self.surfaces.get(&i)) {
            if s.role != Role::Sub { return false; }
            if s.sync { return true; }
            cur = s.parent.clone();
        }
        false
    }

    fn commit(&mut self, id: &ObjectId) {
        let synced = self.synced(id);
        let Some(s) = self.surfaces.get_mut(id) else { return };
        let p = std::mem::take(&mut s.pending);
        if let Some(b) = p.buffer {
            let image = match b {
                None => None,
                Some(b) => {
                    let got = wl::read_buffer(&b);
                    if b.is_alive() { b.release(); }
                    match got {
                        Ok(i) => Some(i),
                        Err(e) => { eprintln!("frameweave: skipped an unreadable frame: {e}"); return; }
                    }
                }
            };
            s.cached.image = Some(image);
        }
        s.cached.callbacks.extend(p.callbacks);
        if p.input.is_some() { s.cached.input = p.input; }
        if !synced { self.apply(id); self.committed(id); }
    }

    fn apply(&mut self, id: &ObjectId) {
        let Some(s) = self.surfaces.get_mut(id) else { return };
        let c = std::mem::take(&mut s.cached);
        if let Some(i) = c.image { s.image = i; }
        if let Some(i) = c.input { s.input = i; }
        self.due.extend(c.callbacks);
        for child in s.stack.clone() {
            if child == *id { continue; }
            if let Some(c) = self.surfaces.get_mut(&child) { if let Some(p) = c.next_pos.take() { c.pos = p; } }
            if self.synced(&child) { self.apply(&child); }
        }
    }

    fn committed(&mut self, id: &ObjectId) {
        let root = self.root_of(id);
        match self.surfaces.get(&root).map(|s| s.role) {
            Some(Role::Cursor) => self.update_cursor(),
            Some(Role::Window(w)) => { if root == *id { self.window_commit(w); } if !self.dirty.contains(&root) { self.dirty.push(root); } }
            _ => {}
        }
    }

    /// The part of the surface the application calls its window, without shadows.
    fn view(&self, w: &Window) -> Option<Rect> {
        let img = self.surfaces.get(&w.surface)?.image.as_ref()?;
        Some(w.geometry.filter(|g| g.w > 0 && g.h > 0).unwrap_or(Rect { x: 0, y: 0, w: img.w, h: img.h }))
    }

    fn window_commit(&mut self, id: u32) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        if let Some(g) = w.next_geometry.take() { w.geometry = Some(g); }
        let has_image = self.surfaces.get(&w.surface).is_some_and(|s| s.image.is_some());
        if !w.configured {
            if has_image { w.xdg.post_error(wayland_protocols::xdg::shell::server::xdg_surface::Error::UnconfiguredBuffer, "buffer before first configure"); return; }
            w.configured = true;
            self.configure(id, None);
            return;
        }
        if !has_image {
            if w.mapped { w.mapped = false; w.configured = false; w.geometry = None; self.x.unmap(id); }
            return;
        }
        let w = &self.windows[&id];
        let Some(v) = self.view(w) else { return };
        let (new, first) = ((v.w, v.h), !w.mapped);
        // While the host is still resizing us, let it win; follow the app once it has caught up.
        let follow = w.acked_serial >= w.sent_serial;
        let resize = (first || follow) && new != w.size;
        let place = if let (Kind::Popup { parent, rel, .. }, true) = (&w.kind, first) { let (x, y) = self.x.origin(*parent); Some((x + rel.x, y + rel.y)) } else { None };
        let seq = if resize || place.is_some() { self.x.resize(id, place, new) } else { None };
        let w = self.windows.get_mut(&id).unwrap();
        w.content = new;
        if resize { w.size = new; }
        if let Some(s) = seq { w.resize_seq = s; }
        if first {
            w.mapped = true;
            if let Kind::Toplevel(_) = w.kind { self.x.limits(id, w.limits); if w.maximized { self.x.initial_state(id, "_NET_WM_STATE_MAXIMIZED"); } if w.fullscreen { self.x.initial_state(id, "_NET_WM_STATE_FULLSCREEN"); } }
            let grab = matches!(w.kind, Kind::Popup { grab: true, .. });
            self.x.map(id);
            if grab { self.x.grab(id); }
        }
    }

    fn configure(&mut self, id: u32, size: Option<(i32, i32)>) {
        use wayland_protocols::xdg::shell::server::xdg_toplevel::State as S;
        let serial = self.serial();
        let active = self.focus.clone();
        let Some(w) = self.windows.get_mut(&id) else { return };
        match &w.kind {
            Kind::Toplevel(t) => {
                let mut states = vec![];
                for (on, s) in [(w.maximized, S::Maximized), (w.fullscreen, S::Fullscreen), (active.as_ref() == Some(&w.surface), S::Activated)] {
                    if on { states.extend((s as u32).to_ne_bytes()); }
                }
                let (cw, ch) = size.unwrap_or(if w.mapped { w.size } else { (0, 0) });
                t.configure(cw, ch, states);
            }
            Kind::Popup { popup, rel, .. } => popup.configure(rel.x, rel.y, rel.w, rel.h),
        }
        w.sent_serial = serial;
        w.xdg.configure(serial);
    }

    fn compose(&self, id: &ObjectId, ox: i32, oy: i32, out: &mut Image, depth: u32) {
        let Some(s) = self.surfaces.get(id) else { return };
        let Some(img) = &s.image else { return };
        if depth > 32 { return; }
        for c in &s.stack {
            if c == id { out.blit(img, ox, oy); }
            else if let Some(k) = self.surfaces.get(c) { self.compose(c, ox.saturating_add(k.pos.0), oy.saturating_add(k.pos.1), out, depth + 1); }
        }
    }

    fn paint(&self, root: &ObjectId) {
        let Some(Role::Window(id)) = self.surfaces.get(root).map(|s| s.role) else { return };
        let Some(w) = self.windows.get(&id).filter(|w| w.mapped) else { return };
        let Some(v) = self.view(w) else { return };
        let s = &self.surfaces[root];
        let img = s.image.as_ref().unwrap();
        // XRGB buffers carry junk in the alpha byte, which only matters on a see-through window.
        if s.stack.len() == 1 && img.opaque != self.x.transparent() && (v.x, v.y, v.w, v.h) == (0, 0, img.w, img.h) { self.x.put(id, img); return; }
        let mut out = Image::black(v.w, v.h);
        self.compose(root, -v.x, -v.y, &mut out, 0);
        self.x.put(id, &out);
    }

    /// Topmost surface at a point, with the point in that surface's coordinates.
    fn pick(&self, id: &ObjectId, x: f64, y: f64, depth: u32) -> Option<(ObjectId, f64, f64)> {
        let s = self.surfaces.get(id)?;
        let img = s.image.as_ref()?;
        if depth > 32 { return None; }
        for c in s.stack.iter().rev() {
            if c == id {
                let inside = Rect { x: 0, y: 0, w: img.w, h: img.h }.contains(x, y);
                if inside && s.input.as_ref().is_none_or(|r| region_contains(r, x, y)) { return Some((id.clone(), x, y)); }
            } else if let Some(k) = self.surfaces.get(c) {
                if let Some(hit) = self.pick(c, x - k.pos.0 as f64, y - k.pos.1 as f64, depth + 1) { return Some(hit); }
            }
        }
        None
    }

    fn drop_window(&mut self, id: u32) {
        if let Some(w) = self.windows.remove(&id) {
            if let Some(s) = self.surfaces.get_mut(&w.surface) { s.role = Role::None; }
            self.x.destroy(id);
        }
    }

    fn drop_surface(&mut self, id: &ObjectId) {
        if self.focus.as_ref() == Some(id) { self.focus = None; self.pressed.clear(); }
        if self.hover.as_ref().is_some_and(|h| h.0 == *id) { self.hover = None; }
        if self.cursor.as_ref().is_some_and(|c| c.0 == *id) { self.cursor = None; }
        if let Some(s) = self.surfaces.remove(id) {
            if let Role::Window(w) = s.role { self.drop_window(w); }
            if let Some(p) = s.parent.and_then(|p| self.surfaces.get_mut(&p)) { p.stack.retain(|c| c != id); }
        }
        for s in self.surfaces.values_mut() { if s.parent.as_ref() == Some(id) { s.parent = None; } }
    }
}


pub fn run(command: &[String], env: &[(&'static str, &'static str)]) -> Result<i32> {
    let x = X::connect().context("the translator needs an X11 session (is DISPLAY set?)")?;
    let display: Display<State> = Display::new()?;
    let mut display = display;
    let dh = display.handle();
    dh.create_global::<State, WlCompositor, _>(5, ());
    dh.create_global::<State, WlSubcompositor, _>(1, ());
    dh.create_global::<State, WlShm, _>(1, ());
    dh.create_global::<State, WlOutput, _>(4, ());
    dh.create_global::<State, WlSeat, _>(7, ());
    dh.create_global::<State, WlDataDeviceManager, _>(3, ());
    dh.create_global::<State, XdgWmBase, _>(3, ());
    dh.create_global::<State, ZxdgDecorationManagerV1, _>(1, ());
    let socket = ListeningSocket::bind_auto("wayland-frameweave", 0..64).context("creating the Wayland socket (is XDG_RUNTIME_DIR set?)")?;
    let name = socket.socket_name().context("socket has no name")?.to_owned();
    eprintln!("frameweave: translating Wayland to X11 on WAYLAND_DISPLAY={}", name.to_string_lossy());

    let keymap = x.keymap()?;
    let mut st = State { dh: dh.clone(), clip: clipboard::Clipboard::default(), x, surfaces: HashMap::new(), windows: HashMap::new(), due: vec![], dirty: vec![], keyboards: vec![], pointers: vec![],
        serial: 0, focus: None, pressed: vec![], mods: (0, 0, 0, 0), hover: None, pointer_at: (0, 0.0, 0.0), buttons: 0, cursor: None, cursor_id: 0, keymap, started: Instant::now() };

    let mut child = match command.split_first() {
        None => None,
        Some((prog, args)) => {
            let mut c = Command::new(prog);
            c.args(args).envs(env.iter().copied()).env("WAYLAND_DISPLAY", &name).env_remove("WAYLAND_SOCKET");
            Some(crate::launch::Reaper(c.spawn().with_context(|| format!("starting {prog}"))?))
        }
    };
    let stop = crate::launch::stop_flag(child.is_some())?;
    let mut exit = None;
    let mut next_frame = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) { return Ok(143); }
        while let Some(stream) = socket.accept()? { display.handle().insert_client(stream, Arc::new(Client))?; }
        display.dispatch_clients(&mut st)?;
        st.x_events()?;
        if Instant::now() >= next_frame && (!st.due.is_empty() || !st.dirty.is_empty()) {
            for id in std::mem::take(&mut st.dirty) { st.paint(&id); }
            let t = st.now();
            for c in std::mem::take(&mut st.due) { if c.is_alive() { c.done(t); } }
            next_frame = Instant::now() + FRAME;
        }
        st.clip_pump();
        st.x.flush()?;
        // Flushing may have read X11 events into memory, where poll cannot see them.
        st.x_events()?;
        display.flush_clients()?;

        if let (Some(c), None) = (&mut child, exit) { exit = c.0.try_wait()?.map(crate::launch::code); }
        // A launcher may exit while its window lives on, so wait for the windows too.
        if let (Some(code), true) = (exit, st.windows.is_empty()) { return Ok(code); }

        let busy = !st.due.is_empty() || !st.dirty.is_empty();
        let wait = if busy { next_frame.saturating_duration_since(Instant::now()) } else { Duration::from_millis(200) };
        let mut fds = vec![PollFd::from_borrowed_fd(st.x.fd(), PollFlags::IN), PollFd::from_borrowed_fd(display.as_fd(), PollFlags::IN), PollFd::from_borrowed_fd(socket.as_fd(), PollFlags::IN)];
        fds.extend(st.clip.fds().map(|f| PollFd::from_borrowed_fd(f, PollFlags::IN)));
        match poll(&mut fds, Some(&Timespec { tv_sec: 0, tv_nsec: wait.as_nanos() as i64 })) { Ok(_) | Err(rustix::io::Errno::INTR) => {} Err(e) => return Err(e.into()) }
    }
}
