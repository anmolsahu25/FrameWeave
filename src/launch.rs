//! Carry out a chosen route.
use crate::{app::{App, Kind}, bridge, route::{self, Backend, Route}, session::{Protocol, Session}};
use anyhow::{bail, Context, Result};
use std::{fs, os::unix::{fs::PermissionsExt, net::UnixStream, process::CommandExt}, path::PathBuf, process::{Child, Command, ExitStatus}, sync::{atomic::{AtomicBool, Ordering}, Arc}, thread, time::{Duration, Instant}};

pub fn run(s: &Session, a: &App, r: &Route, bottle: Option<&str>) -> Result<i32> {
    if a.kind != Kind::Windows && !executable(&a.path) { bail!("{} is not a program, or is not marked executable (chmod +x)", a.path.display()); }
    let (env, extra) = route::steer(a, r.target);
    match r.backend {
        Backend::Bridge => {
            let mut argv = vec![a.path.to_string_lossy().into_owned()];
            argv.extend(extra);
            argv.extend(a.args.iter().cloned());
            return bridge::run(&argv, &env);
        }
        Backend::PrivateXwayland => return private_xwayland(a, &env, &extra),
        _ => {}
    }
    let mut c = match r.backend {
        Backend::Bottles => {
            let mut c = if s.has("bottles-cli") { Command::new("bottles-cli") } else {
                let mut c = Command::new("flatpak"); c.args(["run", "--command=bottles-cli", "com.usebottles.bottles"]); c };
            c.args(["run", "-b", bottle.context("no bottle named")?, "-e"]).arg(&a.path).args(&a.args);
            c
        }
        Backend::Wine | Backend::WineWayland => {
            let mut c = Command::new("wine");
            match a.path.extension().map(|e| e.to_ascii_lowercase()).as_deref().and_then(|e| e.to_str()) {
                Some("msi") => { c.args(["msiexec", "/i"]); }
                // Not programs themselves: Wine has to open them. For a shortcut Wine ignores /wait and
                // returns at once with its own exit code; the program keeps running.
                Some("lnk" | "bat" | "cmd") => { c.args(["start", "/wait", "/unix"]); }
                _ => {}
            }
            c.arg(&a.path).args(&a.args);
            c
        }
        _ => { let mut c = Command::new(&a.path); c.args(extra).args(&a.args).envs(env); c }
    };
    // Hide the other protocol's socket so the app cannot quietly choose it.
    match r.target {
        Protocol::X11 => { c.env_remove("WAYLAND_DISPLAY"); }
        Protocol::Wayland if matches!(r.backend, Backend::WineWayland) || a.speaks == crate::app::Speaks::Wayland => { c.env_remove("DISPLAY"); }
        _ => {}
    }
    let mut kid = Reaper(c.spawn().with_context(|| format!("starting {:?}", c.get_program()))?);
    let stop = stop_flag(true)?;
    supervise(&mut kid, &stop)
}

fn executable(p: &std::path::Path) -> bool { fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0) }

pub fn code(s: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(1))
}

/// Set when we are asked to stop. Ctrl+C already reaches the application through the terminal, and
/// it may handle it (a shell does), so with an application running it is not a reason to stop.
pub fn stop_flag(has_app: bool) -> Result<Arc<AtomicBool>> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let stop = Arc::new(AtomicBool::new(false));
    for s in [SIGTERM, SIGHUP] { signal_hook::flag::register(s, stop.clone())?; }
    signal_hook::flag::register(SIGINT, if has_app { Arc::default() } else { stop.clone() })?;
    Ok(stop)
}

fn supervise(kid: &mut Reaper, stop: &AtomicBool) -> Result<i32> {
    loop {
        if let Some(s) = kid.0.try_wait()? { return Ok(code(s)); }
        if stop.load(Ordering::Relaxed) { return Ok(143); } // Reaper stops the application
        thread::sleep(Duration::from_millis(20));
    }
}

/// Stops the process when dropped, so no path out of FrameWeave leaves it behind.
pub struct Reaper(pub Child);
impl Drop for Reaper {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(None)) { return; } // already gone; its pid may be reused
        // SIGTERM lets the satellite stop its Xwayland and remove the socket.
        let _ = rustix::process::kill_process(rustix::process::Pid::from_child(&self.0), rustix::process::Signal::TERM);
        for _ in 0..40 { if matches!(self.0.try_wait(), Ok(Some(_))) { return } thread::sleep(Duration::from_millis(25)); }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn private_xwayland(a: &App, env: &[(&str, &str)], extra: &[String]) -> Result<i32> {
    let n = (20..200).find(|n| !socket(*n).exists() && !PathBuf::from(format!("/tmp/.X{n}-lock")).exists()).context("no free X display number")?;
    let mut sat = Reaper(Command::new("xwayland-satellite").arg(format!(":{n}")).env_remove("DISPLAY").process_group(0).spawn().context("starting xwayland-satellite")?);
    let stop = stop_flag(true)?;
    let end = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(socket(n)).is_err() {
        if let Some(st) = sat.0.try_wait()? { bail!("xwayland-satellite stopped early ({st})"); }
        if stop.load(Ordering::Relaxed) { return Ok(143); }
        if Instant::now() > end { bail!("private X server :{n} did not start within 10 s"); }
        thread::sleep(Duration::from_millis(20));
    }
    let mut kid = Reaper(Command::new(&a.path).args(extra).args(&a.args).envs(env.iter().copied())
        .env("DISPLAY", format!(":{n}")).env_remove("WAYLAND_DISPLAY").env_remove("XAUTHORITY").spawn().with_context(|| format!("starting {}", a.path.display()))?);
    supervise(&mut kid, &stop)
}

fn socket(n: u32) -> PathBuf { format!("/tmp/.X11-unix/X{n}").into() }
