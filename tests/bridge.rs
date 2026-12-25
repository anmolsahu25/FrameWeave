//! Drives the translator over a raw Wayland socket, including clients that misbehave.
//! Needs Xvfb. Without it these tests fail rather than silently pass.
use rustix::{fs::{ftruncate, memfd_create, MemfdFlags}, net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags}};
use std::{collections::HashMap, fs::File, io::{IoSlice, Read, Write}, mem::MaybeUninit, os::{fd::{AsFd, OwnedFd}, unix::net::UnixStream}, path::PathBuf, process::{Child, Command, Stdio}, thread::sleep, time::{Duration, Instant}};
use x11rb::{connection::Connection, protocol::xproto::*, rust_connection::RustConnection};

struct Rig { xvfb: Child, bridge: Child, dir: PathBuf, x: RustConnection }
impl Drop for Rig { fn drop(&mut self) { for c in [&mut self.bridge, &mut self.xvfb] { let _ = rustix::process::kill_process(rustix::process::Pid::from_child(c), rustix::process::Signal::TERM); let _ = c.wait(); } let _ = std::fs::remove_dir_all(&self.dir); } }

fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
    loop { if let Some(v) = f() { return v; } assert!(Instant::now() < end, "timed out waiting for {what}"); sleep(Duration::from_millis(20)); }
}

impl Rig {
    fn new(n: u32) -> Rig {
        let dir = std::env::temp_dir().join(format!("frameweave-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let display = format!(":{n}");
        let xvfb = Command::new("Xvfb").args([&display, "-screen", "0", "640x480x24"]).stderr(Stdio::null()).spawn().expect("these tests need Xvfb");
        let x = until("Xvfb", || RustConnection::connect(Some(&display)).ok()).0;
        let bridge = Command::new(env!("CARGO_BIN_EXE_frameweave")).arg("bridge").env("DISPLAY", &display).env("XDG_RUNTIME_DIR", &dir).env_remove("WAYLAND_DISPLAY").spawn().unwrap();
        let r = Rig { xvfb, bridge, dir, x };
        until("bridge socket", || UnixStream::connect(r.socket()).ok());
        r
    }
    fn socket(&self) -> PathBuf { self.dir.join("wayland-frameweave-0") }
    fn alive(&mut self) { assert!(self.bridge.try_wait().unwrap().is_none(), "translator died"); }
    /// The mapped window of this size, if its middle pixel has this colour.
    fn shows(&self, w: u16, h: u16, rgb: [u8; 3]) -> bool {
        let root = self.x.setup().roots[0].root;
        self.x.query_tree(root).unwrap().reply().unwrap().children.into_iter().any(|c| (|| {
            let g = self.x.get_geometry(c).ok()?.reply().ok()?;
            if (g.width, g.height) != (w, h) { return None; }
            let i = self.x.get_image(ImageFormat::Z_PIXMAP, c, w as i16 / 2, h as i16 / 2, 1, 1, !0).ok()?.reply().ok()?;
            Some(i.data[..3] == [rgb[2], rgb[1], rgb[0]])
        })().unwrap_or(false))
    }
}

// Ids must be handed out in order: 1 display, 2 registry, 3 the first sync, then these.
const COMPOSITOR: u32 = 4; const SHM: u32 = 5; const WM: u32 = 6; const SUB: u32 = 7;
struct Wl { s: UnixStream, buf: Vec<u8>, next: u32 }
impl Wl {
    fn new(r: &Rig) -> Wl {
        let s = UnixStream::connect(r.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut c = Wl { s, buf: vec![], next: 2 };
        c.send(1, 1, &[2]); // get_registry
        let mut names = HashMap::new();
        c.sync(|obj, op, b| if (obj, op) == (2, 0) {
            let len = u32::from_ne_bytes(b[4..8].try_into().unwrap()) as usize;
            names.insert(String::from_utf8(b[8..8 + len - 1].to_vec()).unwrap(), u32::from_ne_bytes(b[..4].try_into().unwrap()));
        }).unwrap();
        for (iface, id) in [("wl_compositor", COMPOSITOR), ("wl_shm", SHM), ("xdg_wm_base", WM), ("wl_subcompositor", SUB)] {
            let mut a = vec![names[iface], iface.len() as u32 + 1];
            let mut t = iface.as_bytes().to_vec(); t.push(0); while t.len() % 4 != 0 { t.push(0); }
            a.extend(t.chunks(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap())));
            a.extend([1, id]);
            c.send(2, 0, &a);
        }
        c.next = SUB;
        c
    }
    fn id(&mut self) -> u32 { self.next += 1; self.next }
    fn msg(obj: u32, op: u32, args: &[u32]) -> Vec<u8> {
        [&[obj, ((args.len() as u32 * 4 + 8) << 16) | op][..], args].concat().iter().flat_map(|v| v.to_ne_bytes()).collect()
    }
    fn send(&mut self, obj: u32, op: u32, args: &[u32]) { let _ = self.s.write_all(&Self::msg(obj, op, args)); }
    fn send_fd(&mut self, obj: u32, op: u32, args: &[u32], fd: &OwnedFd) {
        let fds = [fd.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut anc = SendAncillaryBuffer::new(&mut space);
        assert!(anc.push(SendAncillaryMessage::ScmRights(&fds)));
        sendmsg(&self.s, &[IoSlice::new(&Self::msg(obj, op, args))], &mut anc, SendFlags::empty()).unwrap();
    }
    /// Round trip. Err means the translator reported a protocol error or hung up on this client.
    fn sync(&mut self, mut f: impl FnMut(u32, u32, &[u8])) -> Result<(), String> {
        let cb = self.id();
        self.send(1, 0, &[cb]);
        loop {
            while self.buf.len() >= 8 {
                let obj = u32::from_ne_bytes(self.buf[..4].try_into().unwrap());
                let w = u32::from_ne_bytes(self.buf[4..8].try_into().unwrap());
                let len = (w >> 16) as usize;
                if self.buf.len() < len { break; }
                let m: Vec<u8> = self.buf.drain(..len).collect();
                if obj == cb { return Ok(()); }
                if (obj, w & 0xffff) == (1, 0) { return Err(String::from_utf8_lossy(&m[20..]).into_owned()); }
                f(obj, w & 0xffff, &m[8..]);
            }
            let mut b = [0; 4096];
            match self.s.read(&mut b) { Ok(n) if n > 0 => self.buf.extend(&b[..n]), e => return Err(format!("disconnected: {e:?}")) }
        }
    }
    fn surface(&mut self) -> u32 { let s = self.id(); self.send(COMPOSITOR, 0, &[s]); s }
    fn buffer(&mut self, w: u32, h: u32, claimed: u32, real: u64, rgb: [u8; 3]) -> (u32, File) {
        let fd = memfd_create("t", MemfdFlags::CLOEXEC).unwrap();
        ftruncate(&fd, real).unwrap();
        let (pool, buf) = (self.id(), self.id());
        self.send_fd(SHM, 0, &[pool, claimed], &fd);
        let mut f = File::from(fd);
        f.write_all(&[rgb[2], rgb[1], rgb[0], 255].repeat(real as usize / 4)).unwrap();
        self.send(pool, 0, &[buf, 0, w, h, w * 4, 1]);
        (buf, f)
    }
    /// A window that has done its configure handshake and may attach buffers.
    fn window(&mut self) -> u32 {
        let (s, x, t) = (self.surface(), self.id(), self.id());
        self.send(WM, 2, &[x, s]);
        self.send(x, 1, &[t]);
        self.send(s, 6, &[]);
        let mut serial = 0;
        self.sync(|o, op, b| if (o, op) == (x, 0) { serial = u32::from_ne_bytes(b[..4].try_into().unwrap()); }).unwrap();
        assert_ne!(serial, 0, "no configure");
        self.send(x, 4, &[serial]);
        s
    }
    fn show(&mut self, s: u32, b: u32) { self.send(s, 1, &[b, 0, 0]); self.send(s, 6, &[]); }
}

fn healthy(r: &mut Rig, w: u16, rgb: [u8; 3]) {
    let mut c = Wl::new(r);
    let s = c.window();
    let (b, _f) = c.buffer(w as u32, 50, w as u32 * 200, w as u64 * 200, rgb);
    c.show(s, b);
    c.sync(|_, _, _| {}).unwrap();
    until("a healthy window to be painted", || r.shows(w, 50, rgb).then_some(()));
    r.alive();
}

#[test]
fn paints_the_right_pixels_and_cleans_up() {
    let mut r = Rig::new(231);
    healthy(&mut r, 120, [200, 100, 50]);
    until("the window to close with its app", || (!r.shows(120, 50, [200, 100, 50])).then_some(()));
}

#[test]
fn survives_hostile_clients() {
    let mut r = Rig::new(232);
    // The file is shorter than promised: a memory-mapping compositor would crash here.
    let mut c = Wl::new(&r);
    let s = c.window();
    let (b, _f) = c.buffer(100, 100, 40_000, 4_000, [1, 2, 3]);
    c.show(s, b);
    c.sync(|_, _, _| {}).unwrap();
    healthy(&mut r, 121, [10, 20, 30]);

    let mut c = Wl::new(&r);
    let (_, _f) = c.buffer(100, 100, 4_000, 4_000, [0; 3]);
    assert!(c.sync(|_, _, _| {}).unwrap_err().contains("fit"));

    // Two surfaces that are each other's parent.
    let mut c = Wl::new(&r);
    let (a, b, i, j) = (c.surface(), c.surface(), c.id(), c.id());
    c.send(SUB, 1, &[i, a, b]);
    c.send(SUB, 1, &[j, b, a]);
    assert!(c.sync(|_, _, _| {}).is_err());

    let mut c = Wl::new(&r);
    let _ = c.s.write_all(&[0xff; 512]);
    let _ = c.sync(|_, _, _| {});
    drop(Wl::new(&r)); // vanishes without a word
    healthy(&mut r, 122, [90, 80, 70]);
}
