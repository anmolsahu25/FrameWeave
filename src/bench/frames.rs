//! When did a window appear, and when was each frame submitted? Watched from outside the app,
//! at its display connection, so it works for any unmodified program.
//!
//! Wayland: we sit between the app and the compositor, pass everything on untouched, and read
//! along. X11: a second X11 client watches the app's windows through the Damage extension.
use super::proc;
use anyhow::{Context, Result};
use rustix::{event::{poll, PollFd, PollFlags, Timespec}, net::{recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags}};
use std::{collections::HashMap, env, fs, io::{IoSlice, IoSliceMut}, mem::MaybeUninit, net::Shutdown, os::{fd::{AsFd, OwnedFd}, unix::net::{UnixListener, UnixStream}}, path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}, thread::{self, JoinHandle}, time::Instant};
use x11rb::{connection::Connection, protocol::{damage::{self, ConnectionExt as _}, res::{self, ConnectionExt as _}, xproto::*, Event}, rust_connection::RustConnection};

#[derive(Default)]
pub struct Log {
    /// First window, and how it reached the desktop: "wayland", "x11", or "bridge" for FrameWeave's own translator.
    pub window: Option<(Instant, &'static str)>,
    /// First picture in a window. X11 announces windows before they are drawn, so this is the fair start time.
    pub first_frame: Option<Instant>,
    /// (drawing area, time)
    pub frames: Vec<((u32, u32), Instant)>,
}
pub type Shared = Arc<Mutex<Log>>;

impl Log {
    /// Frame times of the busiest drawing area, so cursors and side panels do not inflate the rate.
    pub fn busiest(&self, from: Instant, to: Instant) -> Vec<Instant> {
        let mut by: HashMap<(u32, u32), Vec<Instant>> = HashMap::new();
        for (k, t) in &self.frames { if *t >= from && *t < to { by.entry(*k).or_default().push(*t); } }
        by.into_values().max_by_key(Vec::len).unwrap_or_default()
    }
}

// ---- Wayland ----
#[derive(Clone, Copy, PartialEq)]
enum Iface { Registry, Compositor, Shell, Surface { window: bool, buffer: bool } }

/// Follows just enough of the protocol to recognise windows and frames.
struct Reader { conn: u32, objects: HashMap<u32, Iface>, up: Vec<u8>, down: Vec<u8>, log: Shared, lost: bool }

impl Reader {
    fn feed(&mut self, up: bool, bytes: &[u8]) {
        if self.lost { return; }
        let mut buf = std::mem::take(if up { &mut self.up } else { &mut self.down });
        buf.extend_from_slice(bytes);
        let mut at = 0;
        while buf.len() - at >= 8 {
            let w = |i: usize| u32::from_ne_bytes(buf[at + i * 4..at + i * 4 + 4].try_into().unwrap());
            let (id, op, len) = (w(0), w(1) & 0xffff, (w(1) >> 16) as usize);
            if len < 8 || len % 4 != 0 { self.lost = true; return; }
            if buf.len() - at < len { break; }
            let args: Vec<u32> = (2..len / 4).map(w).collect();
            if up { self.request(id, op, &args); } else if (id, op) == (1, 1) { if let Some(a) = args.first() { self.objects.remove(a); } }
            at += len;
        }
        buf.drain(..at);
        *(if up { &mut self.up } else { &mut self.down }) = buf;
    }

    fn request(&mut self, id: u32, op: u32, a: &[u32]) {
        if (id, op) == (1, 1) { if let Some(n) = a.first() { self.objects.insert(*n, Iface::Registry); } return; }
        match (self.objects.get(&id).copied(), op) {
            // bind(name, interface: string, version, new id)
            (Some(Iface::Registry), 0) if a.len() >= 5 => {
                let len = a[1] as usize;
                let text: Vec<u8> = a[2..].iter().flat_map(|v| v.to_ne_bytes()).take(len.saturating_sub(1)).collect();
                let kind = match text.as_slice() { b"wl_compositor" => Iface::Compositor, b"xdg_wm_base" => Iface::Shell, _ => return };
                self.objects.insert(*a.last().unwrap(), kind);
            }
            (Some(Iface::Compositor), 0) if !a.is_empty() => { self.objects.insert(a[0], Iface::Surface { window: false, buffer: false }); }
            (Some(Iface::Shell), 2) if a.len() == 2 => if let Some(Iface::Surface { window, .. }) = self.objects.get_mut(&a[1]) { *window = true; },
            (Some(Iface::Surface { window, .. }), 1) if !a.is_empty() => { self.objects.insert(id, Iface::Surface { window, buffer: a[0] != 0 }); }
            (Some(Iface::Surface { window, buffer: true }), 6) => {
                self.objects.insert(id, Iface::Surface { window, buffer: false });
                let now = Instant::now();
                let mut log = self.log.lock().unwrap();
                if window && log.window.is_none() { log.window = Some((now, "wayland")); log.first_frame = Some(now); }
                log.frames.push(((self.conn, id), now));
            }
            _ => {}
        }
    }
}

/// Copy one direction, file descriptors included, until either side closes.
fn pump(from: UnixStream, to: UnixStream, up: bool, reader: Arc<Mutex<Reader>>) {
    let mut buf = vec![0; 65536];
    let _ = (|| -> rustix::io::Result<()> {
        loop {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(253))];
            let mut anc = RecvAncillaryBuffer::new(&mut space);
            let got = match recvmsg(&from, &mut [IoSliceMut::new(&mut buf)], &mut anc, RecvFlags::CMSG_CLOEXEC) { Err(rustix::io::Errno::INTR) => continue, r => r? };
            if got.bytes == 0 || got.flags.contains(ReturnFlags::CTRUNC) { return Ok(()); }
            let fds: Vec<OwnedFd> = anc.drain().filter_map(|m| if let RecvAncillaryMessage::ScmRights(f) = m { Some(f) } else { None }).flatten().collect();
            // Read before passing on: a deleted id may be reused the moment the app hears of it.
            reader.lock().unwrap().feed(up, &buf[..got.bytes]);
            let borrowed: Vec<_> = fds.iter().map(|f| f.as_fd()).collect();
            let mut done = 0;
            while done < got.bytes {
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(253))];
                let mut anc = SendAncillaryBuffer::new(&mut space);
                if done == 0 && !borrowed.is_empty() { anc.push(SendAncillaryMessage::ScmRights(&borrowed)); }
                match sendmsg(&to, &[IoSlice::new(&buf[done..got.bytes])], &mut anc, SendFlags::NOSIGNAL) { Ok(n) => done += n, Err(rustix::io::Errno::INTR) => {} Err(e) => return Err(e) }
            }
        }
    })();
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

fn runtime(name: &str) -> Result<PathBuf> { Ok(PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?).join(name)) }

pub struct Watch { stop: Arc<AtomicBool>, threads: Vec<JoinHandle<()>>, socket: Option<PathBuf>, pub log: Shared }

impl Watch {
    /// Must run before the application starts.
    pub fn start(wayland: Option<&str>, x11: Option<&str>) -> Result<Watch> {
        let mut w = Watch { stop: Arc::default(), threads: vec![], socket: None, log: Shared::default() };
        if let Some(name) = wayland {
            let real = runtime(name)?; // join() keeps an absolute name as it is
            let path = runtime(&format!("frameweave-bench-{}", std::process::id()))?;
            let _ = fs::remove_file(&path);
            let l = UnixListener::bind(&path).context("creating the measuring socket")?;
            l.set_nonblocking(true)?;
            w.socket = Some(path);
            let (stop, log) = (w.stop.clone(), w.log.clone());
            w.threads.push(thread::spawn(move || {
                let mut conn = 0;
                while !stop.load(Ordering::Relaxed) {
                    let _ = poll(&mut [PollFd::new(&l, PollFlags::IN)], Some(&Timespec { tv_sec: 0, tv_nsec: 50_000_000 }));
                    let Ok((app, _)) = l.accept() else { continue };
                    let _ = app.set_nonblocking(false);
                    let Ok(host) = UnixStream::connect(&real) else { continue };
                    let (Ok(a2), Ok(h2)) = (app.try_clone(), host.try_clone()) else { continue };
                    conn += 1;
                    let r = Arc::new(Mutex::new(Reader { conn, objects: HashMap::new(), up: vec![], down: vec![], log: log.clone(), lost: false }));
                    let r2 = r.clone();
                    thread::spawn(move || pump(app, host, true, r));
                    thread::spawn(move || pump(h2, a2, false, r2));
                }
            }));
        }
        if let Some(d) = x11 {
            let x = XWatch::connect(d).with_context(|| format!("watching X11 display {d}"))?;
            let (stop, log) = (w.stop.clone(), w.log.clone());
            w.threads.push(thread::spawn(move || x.run(&stop, &log)));
        }
        Ok(w)
    }
    pub fn socket_name(&self) -> Option<String> { Some(self.socket.as_ref()?.file_name()?.to_string_lossy().into_owned()) }
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) { let _ = t.join(); }
        if let Some(s) = &self.socket { let _ = fs::remove_file(s); }
    }
}

// ---- X11 ----
struct XWatch { c: RustConnection }
impl XWatch {
    fn connect(d: &str) -> Result<Self> {
        let (c, n) = x11rb::connect(Some(d))?;
        c.damage_query_version(1, 1)?.reply().context("no Damage extension")?;
        c.res_query_version(1, 2)?.reply().context("no X-Resource extension")?;
        let root = c.setup().roots[n].root;
        c.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY))?.check()?;
        Ok(XWatch { c })
    }
    /// The desktop's X server also shows everyone else's windows; keep only our app's.
    fn owner(&self, w: Window) -> Option<u32> {
        let spec = res::ClientIdSpec { client: w, mask: res::ClientIdMask::LOCAL_CLIENT_PID };
        let pid = self.c.res_query_client_ids(&[spec]).ok().and_then(|k| k.reply().ok()).and_then(|r| r.ids.first()?.value.first().copied());
        pid.filter(|p| proc::descendants(std::process::id()).contains(p))
    }
    fn run(&self, stop: &AtomicBool, log: &Shared) {
        let mut damaged: HashMap<Window, u16> = HashMap::new();
        while !stop.load(Ordering::Relaxed) {
            while let Ok(Some(e)) = self.c.poll_for_event() {
                match e {
                    Event::CreateNotify(e) if !e.override_redirect && self.owner(e.window).is_some() => {
                        let _ = self.c.change_window_attributes(e.window, &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY));
                        // It may have been mapped before we asked to be told.
                        let seen = self.c.get_window_attributes(e.window).ok().and_then(|k| k.reply().ok()).is_some_and(|a| a.map_state == MapState::VIEWABLE);
                        if seen { self.mapped(e.window, &mut damaged, log); }
                    }
                    Event::MapNotify(e) if e.event == e.window => self.mapped(e.window, &mut damaged, log),
                    Event::DamageNotify(e) if damaged.get(&e.drawable) == Some(&e.sequence) => {}
                    Event::DamageNotify(e) => {
                        let _ = self.c.damage_subtract(e.damage, x11rb::NONE, x11rb::NONE);
                        let now = Instant::now();
                        let mut log = log.lock().unwrap();
                        log.first_frame.get_or_insert(now);
                        log.frames.push(((0, e.drawable), now));
                    }
                    _ => {}
                }
            }
            if self.c.flush().is_err() { return; }
            let _ = poll(&mut [PollFd::new(self.c.stream(), PollFlags::IN)], Some(&Timespec { tv_sec: 0, tv_nsec: 20_000_000 }));
        }
    }
    fn mapped(&self, w: Window, damaged: &mut HashMap<Window, u16>, log: &Shared) {
        if damaged.contains_key(&w) { return; }
        let now = Instant::now();
        let Some(g) = self.c.get_geometry(w).ok().and_then(|k| k.reply().ok()) else { return };
        if g.width < 32 || g.height < 32 { return; } // helper windows
        let Ok(d) = self.c.generate_id() else { return };
        // The server at once reports the whole window as damaged, though nothing was drawn. Clear that in
        // the same breath, and remember the request so that its event can be told from a real picture.
        let Ok(created) = self.c.damage_create(d, w, damage::ReportLevel::NON_EMPTY).map(|k| k.sequence_number() as u16) else { return };
        let _ = self.c.damage_subtract(d, x11rb::NONE, x11rb::NONE);
        let _ = self.c.flush(); // before the slower lookup below, or a quick first picture is missed
        let exe = |p: &str| fs::read_link(format!("/proc/{p}/exe")).ok();
        let how = if self.owner(w).and_then(|p| exe(&p.to_string())).is_some_and(|e| Some(e) == exe("self")) { "bridge" } else { "x11" };
        damaged.insert(w, created);
        log.lock().unwrap().window.get_or_insert((now, how));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn msg(id: u32, op: u32, a: &[u32]) -> Vec<u8> { [&[id, ((a.len() as u32 * 4 + 8) << 16) | op][..], a].concat().iter().flat_map(|v| v.to_ne_bytes()).collect() }
    fn bind(iface: &str, new: u32) -> Vec<u8> {
        let mut t = iface.as_bytes().to_vec(); t.push(0); while t.len() % 4 != 0 { t.push(0); }
        let mut a = vec![1, iface.len() as u32 + 1];
        a.extend(t.chunks(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap())));
        a.extend([1, new]);
        msg(2, 0, &a)
    }
    #[test]
    fn counts_frames_split_at_any_byte_and_survives_id_reuse() {
        let log = Shared::default();
        let mut r = Reader { conn: 1, objects: HashMap::new(), up: vec![], down: vec![], log: log.clone(), lost: false };
        let s: Vec<u8> = [msg(1, 1, &[2]), bind("wl_compositor", 3), bind("xdg_wm_base", 4), msg(3, 0, &[5]), msg(4, 2, &[6, 5]),
            msg(5, 6, &[]),                                   // commit without a buffer is not a frame
            msg(5, 1, &[9, 0, 0]), msg(5, 6, &[]),            // a frame
            msg(5, 1, &[0, 0, 0]), msg(5, 6, &[])].concat();  // hiding is not a frame
        for b in &s { r.feed(true, &[*b]); }
        assert_eq!(log.lock().unwrap().frames.len(), 1);
        assert_eq!(log.lock().unwrap().window.unwrap().1, "wayland");
        // Id 5 is released and becomes something else whose request 6 means nothing to us.
        r.feed(false, &msg(1, 1, &[5]));
        r.feed(true, &[msg(5, 1, &[9, 0, 0]), msg(5, 6, &[])].concat());
        assert_eq!(log.lock().unwrap().frames.len(), 1);
    }
}
