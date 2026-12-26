//! Run one application through every path that applies, several times, and record what happened.
mod frames;
mod proc;

use crate::{app::{App, Kind}, launch::stop_flag, route::{self, Backend, Options, Route}, session::{Protocol, Session}};
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use frames::Watch;
use rustix::process::{kill_process, set_child_subreaper, waitpid, Pid, Signal, WaitOptions};
use serde::Serialize;
use std::{collections::BTreeMap, env, fs::{self, File}, io::{BufRead, IsTerminal, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, sync::atomic::{AtomicBool, Ordering}, thread::sleep, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

/// Time for the app to finish loading after its window appears.
const SETTLE: Duration = Duration::from_secs(1);
/// Below this many frames a rate or a cost per frame says nothing.
const ENOUGH_FRAMES: usize = 30;
/// What it takes to call one path better: this many runs, all of them ahead, by this share of the median.
const ENOUGH_RUNS: usize = 5;
const ENOUGH_GAIN: f64 = 0.10;

#[derive(clap::Args)]
pub struct Args {
    /// Measured runs of each path. One more, unmeasured, comes first to warm caches
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=100))] runs: u32,
    /// Seconds to measure in each run
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=600))] seconds: u64,
    /// Seconds to wait for a window
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=600))] timeout: u64,
    /// Use your real settings and files instead of an empty temporary profile.
    /// The app is started and stopped many times, so save your work first
    #[arg(long)] real_profile: bool,
    /// Afterwards open each path once more and ask you which features work
    #[arg(long)] check: bool,
    /// Where to write the results (JSON, one record per line)
    #[arg(long)] out: Option<PathBuf>,
    /// Also test this Bottles bottle; needs --real-profile
    #[arg(long)] bottle: Option<String>,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)] command: Vec<String>,
}

#[derive(Serialize, Default, Clone)]
struct Trial {
    path: String,
    run: u32,
    warmup: bool,
    /// A window appeared and the app was still running at the end. Not proof that every feature works.
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")] problem: Option<String>,
    /// How the first window reached the desktop, whatever the path was meant to use.
    seen_on: Option<&'static str>,
    /// False when the app ignored the path, for example an X11-only app that never used the translator.
    used_path: Option<bool>,
    /// "app": what the app submitted. "desktop": what was left after a translator, which may drop frames.
    frames_counted_at: Option<&'static str>,
    window_ms: Option<f64>,
    app_cpu_percent: Option<f64>,
    /// The desktop's own compositor and X server, including whatever they do for other windows.
    display_cpu_percent: Option<f64>,
    gpu_percent: Option<f64>,
    memory_mb: Option<f64>,
    frames: usize,
    fps: Option<f64>,
    frame_ms_median: Option<f64>,
    frame_ms_p99: Option<f64>,
    app_cpu_ms_per_frame: Option<f64>,
}

struct Scratch(PathBuf);
impl Drop for Scratch { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } } // does not follow links, such as Wine's z: drive

struct Bench<'a> { a: &'a Args, s: &'a Session, exe: PathBuf, home: Option<PathBuf>, log: PathBuf, stop: std::sync::Arc<AtomicBool> }

pub fn run(s: &Session, a: &Args) -> Result<i32> {
    let app = App::inspect(&a.command)?;
    // Newer Flatpak gives the app its own compositor connection, which we would not see and would report as a failure.
    if app.kind == Kind::Flatpak { bail!("bench cannot measure Flatpak apps yet"); }
    if a.bottle.is_some() && !a.real_profile { bail!("--bottle needs --real-profile: bottles are part of your own files"); }
    let routes = route::routes(s, &app, &Options { isolate: false, bottle: a.bottle.as_deref() });
    if routes.is_empty() { bail!("no path can run this app here; see `frameweave inspect`"); }

    // Anything an app leaves running becomes our child instead of escaping measurement and clean-up.
    set_child_subreaper(Pid::from_raw(1))?;
    let scratch = Scratch(env::temp_dir().join(format!("frameweave-bench-{}-{}", std::process::id(), stamp())));
    { use std::os::unix::fs::DirBuilderExt; fs::DirBuilder::new().mode(0o700).create(&scratch.0)?; }
    let home = (!a.real_profile).then(|| scratch.0.join("home"));
    if let Some(h) = &home { fs::create_dir(h)?; }
    let name = app.path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let out = match &a.out { Some(p) => p.clone(), None => data_dir()?.join(format!("{name}-{}.jsonl", stamp())) };
    if let Some(d) = out.parent() { fs::create_dir_all(d)?; }
    let mut file = File::create_new(&out).with_context(|| format!("creating {} (existing results are never overwritten)", out.display()))?;
    let mut record = |kind: &str, v: serde_json::Value| -> Result<()> { writeln!(file, "{}", serde_json::json!({ "record": kind, "data": v }))?; Ok(file.flush()?) };

    let b = Bench { a, s, exe: env::current_exe()?, home, log: scratch.0.join("output.txt"), stop: stop_flag(false)? };
    record("setup", serde_json::json!({ "app": app, "host": host(s), "routes": routes, "fixed_order_choice": routes[0].backend, "runs": a.runs, "seconds": a.seconds, "real_profile": a.real_profile }))?;
    let total = routes.len() as u64 * (a.runs as u64 + 1);
    eprintln!("Testing {name} on {} path(s), about {} min. The app will open and close by itself; please leave the computer alone.", routes.len(), (total * (a.seconds + 4)).div_ceil(60));
    if a.real_profile { eprintln!("Using your real profile."); }

    if routes.iter().any(|r| matches!(r.backend, Backend::Wine | Backend::WineWayland)) { b.prepare_wine()?; }

    let mut trials = vec![];
    'all: for run in 0..=a.runs {
        // Rotate the order so that no path always runs first, on a cooler machine.
        for i in 0..routes.len() {
            let r = &routes[(i + run as usize) % routes.len()];
            let t = b.trial(r, run)?;
            if b.stop.load(Ordering::Relaxed) { break 'all; }
            let what = if t.warmup { "warm-up".into() } else { format!("run {run}/{}", a.runs) };
            eprintln!("  {what:<9} {:<17} {}", t.path, match &t.problem { Some(p) => format!("FAILED: {p}"), None => format!("window after {:.0} ms", t.window_ms.unwrap_or(0.0)) });
            record("run", serde_json::to_value(&t)?)?;
            trials.push(t);
        }
    }
    let stopped = b.stop.load(Ordering::Relaxed);
    if a.check && !stopped { for r in &routes { let v = b.check(r)?; record("check", v)?; } }
    summary(&routes, &trials);
    println!("\nResults: {}", out.display());
    if stopped { eprintln!("Stopped early; the finished runs were saved."); return Ok(130); }
    Ok(0)
}

impl Bench<'_> {
    /// Wine builds or updates its folder on first use. Stopping it half way leaves it broken, so let it finish first.
    fn prepare_wine(&self) -> Result<()> {
        eprintln!("Preparing Wine; if it offers to install Mono or Gecko, answer as you like.");
        let mut c = Command::new("wine");
        c.args(["wineboot", "-u"]);
        self.surroundings(&mut c)?;
        let mut child = c.spawn().context("starting wine")?;
        let start = Instant::now();
        let mut done = None;
        while !self.stop.load(Ordering::Relaxed) {
            if done.is_none() { done = child.try_wait()?; }
            if done.is_some() && proc::descendants(std::process::id()).is_empty() { break; }
            if start.elapsed() > Duration::from_secs(300) { self.close(child); bail!("Wine did not finish preparing within 5 minutes{}", self.last_words()); }
            sleep(Duration::from_millis(50));
        }
        self.close(child);
        match done { Some(e) if !e.success() => bail!("Wine could not prepare its folder ({e}){}", self.last_words()), _ => Ok(()) }
    }

    fn command(&self, r: &Route, w: Option<&Watch>) -> Result<Command> {
        let mut c = Command::new(&self.exe);
        c.args(["run", "--backend", &label(r.backend)]);
        if let Some(b) = &self.a.bottle { c.args(["--bottle", b]); }
        c.arg("--").args(&self.a.command);
        if let Some(n) = w.and_then(Watch::socket_name) { c.env("WAYLAND_DISPLAY", n); }
        self.surroundings(&mut c)?;
        Ok(c)
    }

    /// Profile and output, the same for everything we start.
    fn surroundings(&self, c: &mut Command) -> Result<()> {
        if let Some(h) = &self.home {
            // The X11 password file usually lives in the real home.
            if env::var_os("XAUTHORITY").is_none() {
                if let Some(p) = env::var_os("HOME").map(|h| Path::new(&h).join(".Xauthority")).filter(|p| p.exists()) { c.env("XAUTHORITY", p); }
            }
            for v in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "WINEPREFIX"] { c.env_remove(v); }
            c.env("HOME", h);
        }
        let log = File::create(&self.log)?;
        c.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        Ok(())
    }

    fn wait(&self, d: Duration) { let end = Instant::now() + d; while Instant::now() < end && !self.stop.load(Ordering::Relaxed) { sleep(Duration::from_millis(20).min(end.saturating_duration_since(Instant::now()))); } }

    fn trial(&self, r: &Route, run: u32) -> Result<Trial> {
        let mut t = Trial { path: label(r.backend), run, warmup: run == 0, ..Default::default() };
        let me = std::process::id();
        self.wait(Duration::from_secs(1)); // let the desktop finish closing the previous window

        let w = Watch::start(self.s.wayland_display.as_deref(), self.s.x11_display.as_deref())?;
        let mut cmd = self.command(r, Some(&w))?;
        let start = Instant::now();
        let mut child = cmd.spawn().context("starting frameweave")?;
        // The first Wine start builds a whole Windows folder tree.
        let limit = Duration::from_secs(if t.warmup { self.a.timeout.max(120) } else { self.a.timeout });
        let mut exit = None;
        let problem = loop {
            if self.stop.load(Ordering::Relaxed) { break Some("stopped".to_string()); }
            if exit.is_none() { exit = child.try_wait()?; }
            if w.log.lock().unwrap().window.is_some() { break None; }
            if let (Some(e), true) = (exit, proc::descendants(me).is_empty()) {
                break Some(if e.success() { "closed without opening a window; if it is already running, close that copy first".into() } else { format!("stopped before opening a window ({e}){}", self.last_words()) });
            }
            if start.elapsed() > limit { break Some(format!("no window after {} s{}", limit.as_secs(), self.last_words())); }
            sleep(Duration::from_millis(10));
        };
        if let Some((at, on)) = w.log.lock().unwrap().window { t.window_ms = Some((at - start).as_secs_f64() * 1000.0); t.seen_on = Some(on);
            t.used_path = Some(on == arrives_as(r));
            t.frames_counted_at = Some(if on == "bridge" || r.backend == Backend::PrivateXwayland && on == "wayland" { "desktop" } else { "app" });
        }
        t.problem = problem;
        if t.problem.is_none() {
            self.wait(SETTLE);
            let servers = proc::display_servers(self.s);
            let (d0, u0, from) = (proc::usage(&servers), proc::usage(&proc::descendants(me)), Instant::now());
            self.wait(Duration::from_secs(self.a.seconds));
            let pids = proc::descendants(me);
            let (d1, u1, to) = (proc::usage(&servers), proc::usage(&pids), Instant::now());
            let ms = (to - from).as_secs_f64() * 1000.0;
            if exit.is_none() { exit = child.try_wait()?; }
            // A launcher may end while the app goes on; an app is over when nothing is left.
            if pids.is_empty() { t.problem = Some(format!("window opened, then the app ended{}{}", exit.map(|e| format!(" ({e})")).unwrap_or_default(), self.last_words())); }
            else {
                let cpu = u1.cpu_ms(&u0);
                t.app_cpu_percent = Some(cpu * 100.0 / ms);
                t.display_cpu_percent = d1.cpu_known().then(|| d1.cpu_ms(&d0) * 100.0 / ms);
                t.gpu_percent = u1.gpu_ms(&u0).map(|g| g * 100.0 / ms);
                t.memory_mb = Some(proc::memory_mb(&pids));
                let f = w.log.lock().unwrap().busiest(from, to);
                t.frames = f.len();
                if f.len() >= ENOUGH_FRAMES {
                    let mut gaps: Vec<f64> = f.windows(2).map(|p| (p[1] - p[0]).as_secs_f64() * 1000.0).collect();
                    gaps.sort_by(f64::total_cmp);
                    t.fps = Some(f.len() as f64 * 1000.0 / ms);
                    t.frame_ms_median = Some(quantile(&gaps, 0.5));
                    t.frame_ms_p99 = Some(quantile(&gaps, 0.99));
                    t.app_cpu_ms_per_frame = Some(cpu / f.len() as f64);
                }
            }
        }
        t.ok = t.problem.is_none();
        self.close(child);
        Ok(t)
    }

    fn last_words(&self) -> String {
        let s = String::from_utf8_lossy(&fs::read(&self.log).unwrap_or_default()).into_owned();
        s.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("frameweave: ") || l.starts_with("frameweave: ") && l.contains("not")).map(|l| format!(": {}", l.trim().chars().take(160).collect::<String>())).unwrap_or_default()
    }

    /// Ask everything we started to stop, insist after a few seconds, and leave nothing behind.
    fn close(&self, mut child: std::process::Child) {
        let me = std::process::id();
        for (signal, tries) in [(Signal::TERM, 150), (Signal::KILL, 100)] {
            for i in 0..tries {
                let left = proc::descendants(me);
                if left.is_empty() { break; }
                if i % 25 == 0 { for p in left { if let Some(p) = Pid::from_raw(p as i32) { let _ = kill_process(p, signal); } } }
                sleep(Duration::from_millis(20));
                let _ = child.try_wait();
            }
        }
        let _ = child.wait();
        while let Ok(Some(_)) = waitpid(None, WaitOptions::NOHANG) {}
    }

    fn check(&self, r: &Route) -> Result<serde_json::Value> {
        const ASK: [(&str, &str); 5] = [("display", "Does the window look right"), ("input", "Do keyboard and mouse work"), ("clipboard", "Does copy and paste to and from another app work"),
            ("screen_share", "Does screen sharing or a screenshot work"), ("shortcuts", "Do its global shortcuts work while another window is active")];
        if !std::io::stdin().is_terminal() { bail!("--check asks questions, so it needs a terminal"); }
        println!("\nPath {}: the app is opening. Try it, then answer y, n, or Enter for \"does not apply\".", label(r.backend));
        let child = self.command(r, None)?.spawn()?;
        let mut answers = BTreeMap::new();
        for (key, q) in ASK {
            if self.stop.load(Ordering::Relaxed) { break; }
            print!("  {q}? "); std::io::stdout().flush()?;
            let mut l = String::new();
            std::io::stdin().lock().read_line(&mut l)?;
            answers.insert(key, match l.trim().to_lowercase().as_str() { "y" | "yes" => Some(true), "n" | "no" => Some(false), _ => None });
        }
        self.close(child);
        Ok(serde_json::json!({ "path": label(r.backend), "works": answers }))
    }
}

/// How a window reaches the desktop when the app really takes this path.
fn arrives_as(r: &Route) -> &'static str {
    match r.backend {
        Backend::Bridge => "bridge",
        Backend::HostXwayland => "x11",
        Backend::PrivateXwayland | Backend::WineWayland => "wayland",
        _ if r.target == Protocol::Wayland => "wayland",
        _ => "x11",
    }
}

fn label(b: Backend) -> String { b.to_possible_value().map(|v| v.get_name().to_string()).unwrap_or_default() }
fn stamp() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) }
fn data_dir() -> Result<PathBuf> {
    let base = env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    Ok(match base { Some(b) => b, None => PathBuf::from(env::var_os("HOME").context("HOME is not set; use --out")?).join(".local/share") }.join("frameweave/bench"))
}

fn host(s: &Session) -> serde_json::Value {
    let read = |p: &str| fs::read_to_string(p).unwrap_or_default();
    let field = |text: String, key: &str, sep: char| text.lines().find(|l| l.starts_with(key)).and_then(|l| Some(l.split_once(sep)?.1.trim().trim_matches('"').to_string()));
    let mut gpus: Vec<String> = fs::read_dir("/sys/class/drm").into_iter().flatten().flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.strip_prefix("card").is_some_and(|n| n.parse::<u32>().is_ok())))
        .filter_map(|e| Some(fs::read_link(e.path().join("device/driver")).ok()?.file_name()?.to_string_lossy().into_owned())).collect();
    gpus.sort();
    let version = |t: &str, arg: &str| s.has(t).then(|| Command::new(t).arg(arg).stdin(Stdio::null()).output().ok()).flatten().filter(|o| o.status.success()).and_then(|o| {
        let text = [o.stdout, o.stderr].concat();
        String::from_utf8_lossy(&text).lines().find(|l| l.chars().any(|c| c.is_ascii_digit())).map(|l| l.trim().to_string())
    });
    serde_json::json!({
        "frameweave": env!("CARGO_PKG_VERSION"), "system": field(read("/etc/os-release"), "PRETTY_NAME", '='), "kernel": read("/proc/sys/kernel/osrelease").trim(),
        "processor": field(read("/proc/cpuinfo"), "model name", ':'), "cores": std::thread::available_parallelism().map_or(0, |n| n.get()), "gpu_drivers": gpus,
        "protocol": s.protocol, "desktop": s.desktop, "wine": version("wine", "--version"), "xwayland": version("Xwayland", "-version"), "satellite": version("xwayland-satellite", "--version"),
    })
}

fn quantile(sorted: &[f64], q: f64) -> f64 { sorted.get(((sorted.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0) }

type Metric = (&'static str, fn(&Trial) -> Option<f64>, bool);
/// Metrics that mean something different depending on where they were observed.
const DEPENDS_ON_PLACE: [&str; 3] = ["window ms", "FPS", "CPU ms/frame"];
/// Name, value, and whether less is better.
const METRICS: [Metric; 7] = [("window ms", |t| t.window_ms, true), ("app CPU %", |t| t.app_cpu_percent, true), ("display CPU %", |t| t.display_cpu_percent, true), ("GPU %", |t| t.gpu_percent, true),
    ("memory MB", |t| t.memory_mb, true), ("FPS", |t| t.fps, false), ("CPU ms/frame", |t| t.app_cpu_ms_per_frame, true)];

/// Sorted values of one metric for one path, or None unless every measured run succeeded and has it.
fn values(trials: &[Trial], path: &str, f: fn(&Trial) -> Option<f64>) -> Option<Vec<f64>> {
    let mut v = trials.iter().filter(|t| t.path == path && !t.warmup).map(|t| if t.ok { f(t) } else { None }).collect::<Option<Vec<_>>>()?;
    v.sort_by(f64::total_cmp);
    (!v.is_empty()).then_some(v)
}

/// The best path that beats `base` in every single run (the ranges do not touch) and by a margin worth having.
fn clearly_better(trials: &[Trial], base: &str, others: &[String], m: &Metric) -> Option<String> {
    let b = values(trials, base, m.1)?;
    let mid = |v: &[f64]| quantile(v, 0.5);
    // X11 announces a window before it is drawn, Wayland only with its first picture.
    let place = |p: &str| trials.iter().find(|t| t.path == p && !t.warmup).and_then(|t| if m.0 == "window ms" { t.seen_on } else { t.frames_counted_at });
    let fair = |p: &str| (!DEPENDS_ON_PLACE.contains(&m.0) || place(p) == place(base)) && !trials.iter().any(|t| t.path == p && !t.warmup && t.used_path == Some(false));
    others.iter().filter(|p| *p != base && fair(p)).filter_map(|p| Some((p, values(trials, p, m.1)?)))
        .filter(|(_, v)| v.len() >= ENOUGH_RUNS && b.len() >= ENOUGH_RUNS && (mid(v) - mid(&b)).abs() >= ENOUGH_GAIN * mid(&b).abs() && if m.2 { v[v.len() - 1] < b[0] } else { v[0] > b[b.len() - 1] })
        .min_by(|x, y| if m.2 { mid(&x.1).total_cmp(&mid(&y.1)) } else { mid(&y.1).total_cmp(&mid(&x.1)) })
        .map(|(p, v)| format!("{p} ({:.1} against {:.1})", mid(&v), mid(&b)))
}

fn summary(routes: &[Route], trials: &[Trial]) {
    let paths: Vec<String> = routes.iter().map(|r| label(r.backend)).collect();
    println!("\nMedian of the measured runs\n{:<17} {:>5} {:>8}{}", "path", "ok", "seen on", METRICS.iter().map(|m| format!(" {:>13}", m.0)).collect::<String>());
    for p in &paths {
        let mine: Vec<&Trial> = trials.iter().filter(|t| t.path == *p && !t.warmup).collect();
        let ok = mine.iter().filter(|t| t.ok).count();
        let cells: String = METRICS.iter().map(|m| {
            let mut v: Vec<f64> = mine.iter().filter(|t| t.ok).filter_map(|t| (m.1)(t)).collect();
            v.sort_by(f64::total_cmp);
            format!(" {:>13}", if v.is_empty() { "-".into() } else { format!("{:.1}", quantile(&v, 0.5)) })
        }).collect();
        println!("{p:<17} {:>5} {:>8}{cells}", format!("{ok}/{}", mine.len()), mine.iter().find_map(|t| t.seen_on).unwrap_or("-"));
    }
    for p in &paths { if trials.iter().any(|t| t.path == *p && !t.warmup && t.used_path == Some(false)) { println!("Note: the app did not really use {p}; its window arrived another way (see \"seen on\")."); } }
    let done = |p: &String| { let m: Vec<_> = trials.iter().filter(|t| t.path == *p && !t.warmup).collect(); !m.is_empty() && m.iter().all(|t| t.ok) };
    println!("\nThe fixed order picks {}.", paths[0]);
    if !done(&paths[0]) {
        match paths.iter().find(|p| done(p)) { Some(p) if trials.iter().any(|t| t.path == paths[0] && !t.warmup && t.ok) => println!("It failed in some runs, while {p} always opened."),
            Some(p) => println!("It never opened, while {p} always did: the fixed order is wrong here."), None => println!("No path opened reliably.") }
    } else if paths.len() < 2 { println!("There was no other path to compare it with."); }
    else if trials.iter().filter(|t| t.path == paths[0] && !t.warmup).count() < ENOUGH_RUNS { println!("Too few runs to compare paths; use --runs {ENOUGH_RUNS} or more."); }
    else {
        let wins: Vec<String> = METRICS.iter().filter_map(|m| Some(format!("  {:<13} {}", m.0, clearly_better(trials, &paths[0], &paths, m)?))).collect();
        if wins.is_empty() { println!("No other path was clearly better on anything measured."); } else { println!("Clearly better (in every run, by 10% or more) on:\n{}", wins.join("\n")); }
    }
    if trials.iter().any(|t| t.ok) && trials.iter().all(|t| t.fps.is_none()) { println!("The app sat idle (under {ENOUGH_FRAMES} frames per run), so this compares starting and memory only, not drawing."); }
    if trials.iter().any(|t| t.fps.is_some()) {
        let mut at: Vec<_> = trials.iter().filter_map(|t| t.frames_counted_at).collect(); at.sort_unstable(); at.dedup();
        if at.len() > 1 { println!("Frames were counted before translation on some paths and after it on others, so FPS and CPU ms/frame were not compared between those."); }
        println!("If frame rates differ, compare CPU ms/frame, not CPU %: a path that draws less looks cheaper."); }
    let mut on: Vec<_> = trials.iter().filter_map(|t| t.seen_on).collect(); on.sort_unstable(); on.dedup();
    if on.len() > 1 { println!("Window times were compared only between paths with the same \"seen on\": X11 and Wayland announce windows at different moments."); }
    println!("\"ok\" means a window opened and stayed open. Use --check to record whether features work.");
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(path: &str, ms: f64, ok: bool) -> Trial { Trial { path: path.into(), run: 1, ok, window_ms: Some(ms), ..Default::default() } }
    #[test]
    fn a_win_needs_every_run_a_real_margin_and_no_failures() {
        let names = ["a".to_string(), "b".to_string()];
        let set = |b: [f64; 5]| -> Vec<Trial> { [100.0, 101.0, 102.0, 103.0, 104.0].map(|m| t("a", m, true)).into_iter().chain(b.map(|m| t("b", m, true))).collect() };
        let win = |v: &[Trial]| clearly_better(v, "a", &names, &METRICS[0]);
        let good = set([70.0, 71.0, 72.0, 73.0, 74.0]);
        assert_eq!(win(&good).unwrap(), "b (72.0 against 102.0)");
        assert!(win(&set([70.0, 71.0, 72.0, 73.0, 100.0])).is_none()); // ranges touch
        assert!(win(&set([95.0, 96.0, 97.0, 98.0, 99.0])).is_none()); // always ahead, but by too little
        assert!(win(&good[..9]).is_none()); // too few runs
        let mut ignored = good.clone();
        ignored[5].used_path = Some(false);
        assert!(win(&ignored).is_none());
        let mut failed = good.clone();
        failed[5].ok = false;
        assert!(win(&failed).is_none());
    }
}
