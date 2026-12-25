//! Text clipboard, both ways. Wayland apps are only offered it while focused.
use super::State;
use rustix::{fs::{fcntl_getfl, fcntl_setfl, OFlags}, io::Errno, pipe::{pipe_with, PipeFlags}};
use std::{io::Write, os::fd::{AsFd, BorrowedFd, OwnedFd}, sync::Mutex, thread};
use wayland_server::{backend::ClientId, protocol::{wl_data_device::{self, WlDataDevice}, wl_data_device_manager::{self, WlDataDeviceManager}, wl_data_offer::{self, WlDataOffer}, wl_data_source::{self, WlDataSource}, wl_seat::WlSeat},
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};
use x11rb::{connection::RequestConnection, protocol::xproto::*, wrapper::ConnectionExt as _};

const TEXT: [&str; 4] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING"];
/// X11 needs its INCR protocol above this; that is not implemented, so larger text is refused.
const MAX: usize = 200_000;

#[derive(Default)]
pub struct Clipboard {
    devices: Vec<WlDataDevice>,
    /// A Wayland app owns the clipboard.
    source: Option<WlDataSource>,
    /// An X11 app owns it.
    from_x: bool,
    /// Wayland data on its way to an X11 requestor.
    reading: Vec<(OwnedFd, Vec<u8>, SelectionRequestEvent)>,
    /// Wayland apps waiting for X11 data.
    waiting: Vec<OwnedFd>,
}
impl Clipboard { pub fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> { self.reading.iter().map(|r| r.0.as_fd()) } }

type Mimes = Mutex<Vec<String>>;
fn text_mime(s: &WlDataSource) -> Option<String> {
    let m = s.data::<Mimes>()?.lock().unwrap();
    TEXT.iter().find(|t| m.iter().any(|x| x == *t)).map(|t| t.to_string())
}

impl State {
    pub fn offer_clipboard(&mut self) {
        let Some(focus) = self.focus.clone() else { return };
        let mimes: Vec<String> = match &self.clip.source {
            Some(s) => s.data::<Mimes>().map(|m| m.lock().unwrap().clone()).unwrap_or_default(),
            None if self.clip.from_x => TEXT.iter().map(|s| s.to_string()).collect(),
            None => vec![],
        };
        for d in self.clip.devices.iter().filter(|d| d.id().same_client_as(&focus)) {
            if mimes.is_empty() { d.selection(None); continue; }
            let Ok(c) = self.dh.get_client(d.id()) else { continue };
            let Ok(o) = c.create_resource::<WlDataOffer, _, State>(&self.dh, d.version(), self.clip.source.clone()) else { continue };
            d.data_offer(&o);
            for m in &mimes { o.offer(m.clone()); }
            d.selection(Some(&o));
        }
    }
    pub fn x_clipboard_changed(&mut self, owner: Window) {
        if owner == self.x.helper { return; }
        if let Some(s) = self.clip.source.take() { if s.is_alive() { s.cancelled(); } }
        self.clip.from_x = owner != x11rb::NONE;
        self.offer_clipboard();
    }
    fn take_clipboard(&mut self, s: Option<WlDataSource>) {
        if let Some(old) = self.clip.source.take() { if old.is_alive() && Some(&old) != s.as_ref() { old.cancelled(); } }
        self.clip.from_x = false;
        let owner = if s.as_ref().is_some_and(|s| text_mime(s).is_some()) { self.x.helper } else { x11rb::NONE };
        self.clip.source = s;
        let _ = self.x.c.set_selection_owner(owner, self.x.atom("CLIPBOARD"), x11rb::CURRENT_TIME);
        self.offer_clipboard();
    }
    fn answer(&self, r: &SelectionRequestEvent, property: Atom) {
        let e = SelectionNotifyEvent { response_type: SELECTION_NOTIFY_EVENT, sequence: 0, time: r.time, requestor: r.requestor, selection: r.selection, target: r.target, property };
        let _ = self.x.c.send_event(false, r.requestor, EventMask::NO_EVENT, e);
    }
    pub fn x_wants_clipboard(&mut self, mut r: SelectionRequestEvent) {
        if r.property == x11rb::NONE { r.property = r.target; }
        let (utf8, targets) = (self.x.atom("UTF8_STRING"), self.x.atom("TARGETS"));
        if r.target == targets {
            let _ = self.x.c.change_property32(PropMode::REPLACE, r.requestor, r.property, AtomEnum::ATOM, &[targets, utf8]);
            return self.answer(&r, r.property);
        }
        let source = self.clip.source.clone().filter(|s| s.is_alive() && r.target == utf8);
        let pipe = pipe_with(PipeFlags::CLOEXEC);
        match (source.as_ref().and_then(text_mime), source, pipe) {
            (Some(m), Some(s), Ok((rd, wr))) if set_nonblocking(&rd).is_ok() => { s.send(m, wr.as_fd()); self.clip.reading.push((rd, vec![], r)); }
            _ => self.answer(&r, x11rb::NONE),
        }
    }
    pub fn clip_pump(&mut self) {
        let mut done = vec![];
        self.clip.reading.retain_mut(|(fd, data, r)| {
            let mut buf = [0; 65536];
            loop {
                match rustix::io::read(&*fd, &mut buf) {
                    Ok(0) => { done.push((std::mem::take(data), *r, true)); return false; }
                    Ok(n) if data.len() + n <= MAX => data.extend_from_slice(&buf[..n]),
                    Err(Errno::INTR) => {}
                    Err(Errno::AGAIN) => return true,
                    _ => { done.push((vec![], *r, false)); return false; }
                }
            }
        });
        for (data, r, ok) in done {
            if ok && data.len() < self.x.c.maximum_request_bytes() - 64 {
                let _ = self.x.c.change_property8(PropMode::REPLACE, r.requestor, r.property, r.target, &data);
                self.answer(&r, r.property);
            } else { eprintln!("frameweave: clipboard text over {MAX} bytes was not copied"); self.answer(&r, x11rb::NONE); }
        }
    }
    pub fn x_sent_clipboard(&mut self, e: SelectionNotifyEvent) {
        if e.requestor != self.x.helper { return; }
        let waiting = std::mem::take(&mut self.clip.waiting);
        if e.property == x11rb::NONE { return; } // dropping the pipes gives the app an empty paste
        let Some(p) = self.x.c.get_property(true, self.x.helper, e.property, AtomEnum::ANY, 0, MAX as u32 / 4).ok().and_then(|k| k.reply().ok()) else { return };
        if p.type_ == self.x.atom("INCR") || p.bytes_after > 0 { eprintln!("frameweave: clipboard text over {MAX} bytes was not pasted"); return; }
        // On threads: an app that never reads its pipe must not freeze everyone else.
        for fd in waiting { let v = p.value.clone(); thread::spawn(move || { let _ = std::fs::File::from(fd).write_all(&v); }); }
    }
}
fn set_nonblocking(fd: &OwnedFd) -> rustix::io::Result<()> { fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK) }

impl GlobalDispatch<WlDataDeviceManager, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, r: New<WlDataDeviceManager>, _: &(), i: &mut DataInit<'_, Self>) { i.init(r, ()); }
}
impl Dispatch<WlDataDeviceManager, ()> for State {
    fn request(s: &mut Self, _: &Client, _: &WlDataDeviceManager, q: wl_data_device_manager::Request, _: &(), _: &DisplayHandle, i: &mut DataInit<'_, Self>) {
        match q {
            wl_data_device_manager::Request::CreateDataSource { id } => { i.init(id, Mimes::default()); }
            wl_data_device_manager::Request::GetDataDevice { id, seat } => { let _: WlSeat = seat; let d = i.init(id, ()); s.clip.devices.push(d); s.offer_clipboard(); }
            _ => {}
        }
    }
}
impl Dispatch<WlDataDevice, ()> for State {
    fn request(s: &mut Self, _: &Client, r: &WlDataDevice, q: wl_data_device::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match q {
            // Only the focused app may replace the clipboard.
            wl_data_device::Request::SetSelection { source, .. } if s.focus.as_ref().is_some_and(|f| f.same_client_as(&r.id())) => s.take_clipboard(source),
            // Drag and drop is not translated yet: tell the app straight away.
            wl_data_device::Request::StartDrag { source: Some(d), .. } => d.cancelled(),
            _ => {}
        }
    }
    fn destroyed(s: &mut Self, _: ClientId, r: &WlDataDevice, _: &()) { s.clip.devices.retain(|d| d != r); }
}
impl Dispatch<WlDataSource, Mimes> for State {
    fn request(_: &mut Self, _: &Client, _: &WlDataSource, q: wl_data_source::Request, d: &Mimes, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let wl_data_source::Request::Offer { mime_type } = q { d.lock().unwrap().push(mime_type); }
    }
    fn destroyed(s: &mut Self, _: ClientId, r: &WlDataSource, _: &Mimes) { if s.clip.source.as_ref() == Some(r) { s.take_clipboard(None); } }
}
/// The data is the Wayland source behind the offer, or None when X11 owns the clipboard.
impl Dispatch<WlDataOffer, Option<WlDataSource>> for State {
    fn request(s: &mut Self, _: &Client, _: &WlDataOffer, q: wl_data_offer::Request, d: &Option<WlDataSource>, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let wl_data_offer::Request::Receive { mime_type, fd } = q {
            match d {
                Some(src) => if src.is_alive() { src.send(mime_type, fd.as_fd()); },
                None => {
                    s.clip.waiting.push(fd);
                    let _ = s.x.c.convert_selection(s.x.helper, s.x.atom("CLIPBOARD"), s.x.atom("UTF8_STRING"), s.x.atom("FRAMEWEAVE_CLIP"), x11rb::CURRENT_TIME);
                }
            }
        }
    }
}
