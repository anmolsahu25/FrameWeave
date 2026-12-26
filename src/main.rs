mod app;
mod bench;
mod bridge;
mod launch;
mod route;
mod session;

use anyhow::{bail, Context, Result};
use app::{App, Kind};
use clap::{Parser, Subcommand};
use route::{Backend, Options};
use session::{Protocol, Session};

#[derive(Parser)]
#[command(version, about)]
struct Cli { #[command(subcommand)] cmd: Cmd }

#[derive(Subcommand)]
enum Cmd {
    /// Show the session, login manager, desktop and tools found
    Doctor { #[arg(long)] json: bool },
    /// Show what an application needs and how it would be run, without running it
    Inspect { #[arg(long)] json: bool, #[arg(long)] isolate: bool, #[arg(long)] bottle: Option<String>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)] command: Vec<String> },
    /// Run an application (Linux program, .desktop file, AppImage or Windows .exe)
    Run {
        /// Force one way of running it
        #[arg(long, value_enum)] backend: Option<Backend>,
        /// Refuse to share an X server with other X11 apps. This is not a full sandbox
        #[arg(long)] isolate: bool,
        /// Run a Windows program in this Bottles bottle
        #[arg(long)] bottle: Option<String>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)] command: Vec<String>,
    },
    /// Run one application through every path that applies and record the results
    Bench(bench::Args),
    /// Start the Wayland-to-X11 translator, optionally with a command inside it
    Bridge { #[arg(trailing_var_arg = true, allow_hyphen_values = true)] command: Vec<String> },
}

fn main() {
    match real_main() {
        Ok(code) => std::process::exit(code),
        Err(e) => { eprintln!("frameweave: {e:#}"); std::process::exit(1) }
    }
}

fn real_main() -> Result<i32> {
    let s = Session::detect();
    match Cli::parse().cmd {
        Cmd::Doctor { json: true } => println!("{}", serde_json::to_string_pretty(&s)?),
        Cmd::Doctor { json: false } => doctor(&s),
        Cmd::Inspect { json, isolate, bottle, command } => {
            let a = App::inspect(&command)?;
            let r = route::routes(&s, &a, &Options { isolate, bottle: bottle.as_deref() });
            if json { println!("{}", serde_json::to_string_pretty(&serde_json::json!({"app": a, "routes": r}))?); return Ok(0); }
            println!("{}\n  type      {:?}\n  toolkits  {:?}\n  speaks    {:?} ({})\n\nRoutes on this {:?} session, best first:", a.path.display(), a.kind, a.toolkits, a.speaks, a.why, s.protocol);
            if r.is_empty() { println!("  none: {}", no_route(&s, &a, isolate)); }
            for (i, r) in r.iter().enumerate() { println!("  {}. {:?}: {}", i + 1, r.backend, r.reason); }
        }
        Cmd::Run { backend, isolate, bottle, command } => {
            let a = App::inspect(&command)?;
            let r = route::routes(&s, &a, &Options { isolate, bottle: bottle.as_deref() });
            let chosen = match backend {
                Some(b) => r.iter().find(|r| r.backend == b).with_context(|| format!("{b:?} cannot run this app here; see `frameweave inspect`"))?,
                None => match r.first() { Some(r) => r, None => bail!("{}", no_route(&s, &a, isolate)) },
            };
            eprintln!("frameweave: {:?}: {}", chosen.backend, chosen.reason);
            return launch::run(&s, &a, chosen, bottle.as_deref());
        }
        Cmd::Bench(a) => return bench::run(&s, &a),
        Cmd::Bridge { command } => return bridge::run(&command, &[]),
    }
    Ok(0)
}

fn doctor(s: &Session) {
    let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "not found".into());
    println!("Session protocol  {:?}\nDesktop           {}\nLogin manager     {}\nWAYLAND_DISPLAY   {}\nDISPLAY           {}",
        s.protocol, show(&s.desktop), show(&s.login_manager), show(&s.wayland_display), show(&s.x11_display));
    println!("Login sessions    {}\n", if s.installed_sessions.is_empty() { "none found".into() } else { s.installed_sessions.join(", ") });
    println!("Can run here");
    let line = |name: &str, ok: bool, fix: &str| println!("  {} {name}{}", if ok { "yes" } else { "no " }, if ok { String::new() } else { format!("  ({fix})") });
    let (wl, x) = (s.protocol == Protocol::Wayland, s.protocol == Protocol::X11);
    let private = s.has("Xwayland") && s.has("xwayland-satellite");
    line("Wayland apps", wl || x, "log in to a graphical session");
    line("X11 apps", x || wl && (s.x11_display.is_some() || private), "install Xwayland");
    line("X11 apps, isolated from each other", wl && private, if x { "not possible on an X11 session" } else { "install Xwayland and xwayland-satellite" });
    line("Windows apps", s.has("wine") && (wl || x), "install wine, or name a bottle with --bottle");
}

fn no_route(s: &Session, a: &App, isolate: bool) -> &'static str {
    if s.protocol == Protocol::None { "no graphical session: neither WAYLAND_DISPLAY nor DISPLAY is set" }
    else if a.kind == Kind::Windows { "this is a Windows program and the `wine` command was not found: install Wine (Arch: sudo pacman -S wine), or name a bottle with --bottle" }
    else if isolate { "--isolate needs a Wayland session with Xwayland and xwayland-satellite installed" }
    else { "this app needs X11: install Xwayland, and xwayland-satellite if your compositor has no X11 support" }
}
